//! Which configurations the user knows. Agents can change `devcontainer.json` and what it uses in
//! their workspace, but these decide what runs on the host and what the container can reach there.
//! So environments are only created on their own if the user has run `task up` with the same.

use super::Task;
use crate::bridge::place::AGENT_VARIABLE;
use crate::bridge::{self, settings};
use crate::compose::Project;
use crate::docker::Docker;
use crate::error::{Error, Result};
use crate::integrate::repos;
use crate::js::{get_str, str_list, Obj};
use crate::log::Level;
use crate::{config, jsonc, lifecycle, lockfile, paths, process, worktree, yaml};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// In `config_dir()`.
const RECORDS: &str = "approved.json";
/// For each repository.
const KEEP: usize = 50;
const MAX_FILES: usize = 200;
const MAX_FOLDERS: usize = 20;
/// Files that are larger are not searched for others.
const MAX_SCRIPT: usize = 256 * 1024;
const COMPOSE_VALUES: &str = "the values of variables in the Docker Compose files";

/// Whether an agent runs this.
pub fn is_agent() -> bool {
    const VARIABLES: [&str; 4] = [
        AGENT_VARIABLE,
        "CLAUDECODE",
        "CODEX_THREAD_ID",
        "CODEX_SANDBOX",
    ];
    VARIABLES
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

/// What runs on the host, and what the container can reach there. The names are for people, and
/// the values are hashes.
#[derive(Clone, Debug, PartialEq)]
pub struct Fingerprint(BTreeMap<String, String>);

impl Fingerprint {
    /// The names of what is different.
    pub fn changes(&self, other: &Self) -> Vec<String> {
        let names: BTreeSet<_> = self.0.keys().chain(other.0.keys()).collect();
        let changed = names
            .into_iter()
            .filter(|name| self.0.get(*name) != other.0.get(*name));
        changed.cloned().collect()
    }

    fn from_json(value: &Value) -> Self {
        let entries = value.as_object().into_iter().flatten();
        let entry = |(name, hash): (&String, &Value)| Some((name.clone(), hash.as_str()?.into()));
        Fingerprint(entries.filter_map(entry).collect())
    }
}

/// An error if it can't be known, such as an `include` with a variable. Then it is not approved.
pub fn fingerprint(task: &Task, docker: &Docker) -> Result<Fingerprint> {
    let location = task.location();
    let loaded = location.load()?.ok_or_else(|| location.not_found())?;
    let config = &loaded.config.config;
    let mut collector = Collector {
        root: root(task),
        workspace: task.workspace.clone(),
        entries: BTreeMap::new(),
    };
    collector.file(&task.config);
    collector.file(&lockfile::path(&task.config));
    collector.features(config, paths::dirname(&task.config))?;
    let is_single = config::is_dockerfile_config(config) || config.contains_key("image");
    if config::is_dockerfile_config(config) {
        let (dockerfile, context) = config::dockerfile_paths(config);
        collector.file(&dockerfile);
        collector.mounted(&context);
    }
    let run_args = str_list(config.get("runArgs"));
    let mounts = config.get("mounts").and_then(Value::as_array);
    let mounts = mounts.into_iter().flatten();
    let mounts = mounts.chain(config.get("workspaceMount"));
    for mount in worktree::single_mounts(mounts, &run_args) {
        collector.mounted(&mount.source);
    }
    if !is_single && config.contains_key("dockerComposeFile") {
        // Not the name of the task, which is in the names of volumes.
        let project = Project::read_as(docker, &loaded.config, Some("dcforge"))?;
        let files = project.files();
        for file in files.iter().filter(|f| f.starts_with('/')) {
            collector.compose_file(file, 0)?;
        }
        collector.compose_values(project.resolved());
    }
    collector.commands(config.get("initializeCommand"))?;
    Ok(Fingerprint(collector.entries))
}

struct Collector {
    /// The folder of the repository or worktree. All its worktrees have the same names.
    root: String,
    workspace: String,
    entries: BTreeMap<String, String>,
}

fn is_not_git(path: &str) -> bool {
    path != ".git" && !path.starts_with(".git/")
}

/// The entry for a mounted path in the repository.
fn mounted_path(path: &str, root: &str) -> Option<(String, String)> {
    let name = worktree::strip_folder(path, root)?;
    if name.is_empty() || !is_not_git(name) {
        return None;
    }
    let real = real_path(path);
    let value = match worktree::strip_folder(&real, &real_path(root)) {
        Some(inside) => format!("inside {inside}"),
        None => real,
    };
    Some((format!("the mounted path {name}"), value))
}

fn hash(content: &[u8]) -> String {
    format!("{:x}", Sha256::digest(content))
}

impl Collector {
    fn name(&self, path: &str) -> String {
        let inside = worktree::strip_folder(path, &self.root);
        inside.unwrap_or(path).to_owned()
    }

    fn is_inside(&self, path: &str) -> bool {
        worktree::strip_folder(path, &self.root).is_some_and(is_not_git)
    }

    /// Returns its content.
    fn file(&mut self, path: &str) -> Option<Vec<u8>> {
        let is_file = std::fs::metadata(path).is_ok_and(|i| i.is_file());
        let content = is_file.then(|| std::fs::read(path).ok()).flatten();
        let value = content.as_deref().map_or_else(|| "none".into(), hash);
        self.entries.insert(self.name(path), value);
        content
    }

    /// A path of the host that containers get. Links in the workspace can lead anywhere.
    fn mounted(&mut self, path: &str) {
        self.entries.extend(mounted_path(path, &self.root));
    }

    /// The Features in the workspace.
    fn features(&mut self, config: &Obj, folder: &str) -> Result<()> {
        let names = |value: Option<&Value>| -> Vec<String> {
            let features = value.and_then(Value::as_object).into_iter();
            let names = features.flat_map(|features| features.keys().cloned());
            names.filter(|id| id.starts_with('.')).collect()
        };
        let mut waiting = names(config.get("features"));
        let mut known = HashSet::new();
        while let Some(id) = waiting.pop() {
            if !known.insert(id.clone()) {
                continue;
            }
            let path = paths::resolve(folder, &format!("{id}/devcontainer-feature.json"));
            let content = self.file(&path).unwrap_or_default();
            let Some(feature) = jsonc::parse(&String::from_utf8_lossy(&content)) else {
                continue;
            };
            waiting.extend(names(feature.get("dependsOn")));
            let mounts = feature.get("mounts").and_then(Value::as_array);
            for mount in mounts.into_iter().flatten() {
                let text = mount.to_string();
                let text = text.replace("${localWorkspaceFolder}", &self.workspace);
                let mount = serde_json::from_str(&text).unwrap_or_default();
                if let Some(mount) = worktree::Mount::parse(&mount) {
                    self.mounted(&mount.source);
                }
            }
            if known.len() > MAX_FILES {
                return Err(too_many());
            }
        }
        Ok(())
    }

    /// The file and those that it includes or extends.
    fn compose_file(&mut self, path: &str, depth: usize) -> Result<()> {
        if self.entries.contains_key(&self.name(path)) {
            return Ok(());
        }
        if depth > 20 || self.entries.len() > MAX_FILES {
            return Err(too_many());
        }
        let Some(content) = self.file(path) else {
            return Ok(());
        };
        let text = String::from_utf8_lossy(&content);
        // The tags that Compose has itself.
        let text = text.replace("!reset", "").replace("!override", "");
        if text.trim().is_empty() {
            return Ok(());
        }
        let value = yaml::parse(&text);
        let value = value.map_err(|e| Error::described(format!("'{path}' can't be read: {e}")))?;
        let mut others = Vec::new();
        for include in value["include"].as_array().into_iter().flatten() {
            match include {
                Value::Object(include) => others.extend(texts(include.get("path"))),
                include => others.extend(texts(Some(include))),
            }
        }
        for (_, service) in value["services"].as_object().into_iter().flatten() {
            others.extend(texts(service["extends"].get("file")));
        }
        for other in others {
            if other.contains('$') || other.contains("://") {
                let text = format!("'{path}' uses '{other}', which can't be known before.");
                return Err(Error::described(text));
            }
            let other = paths::resolve(paths::dirname(path), &other);
            self.compose_file(&other, depth + 1)?;
        }
        Ok(())
    }

    /// Variables can change it, for example from `.env`. That file itself has passwords, and new
    /// worktrees don't have it.
    fn compose_values(&mut self, resolved: &Obj) {
        let mut resolved = resolved.clone();
        resolved.remove("name");
        let services = resolved.get_mut("services").and_then(Value::as_object_mut);
        for (_, service) in services.into_iter().flatten() {
            let Some(service) = service.as_object_mut() else {
                continue;
            };
            if let Some(build) = service.get_mut("build").and_then(Value::as_object_mut) {
                build.remove("args");
                let context = get_str(build, "context").filter(|c| c.starts_with('/'));
                if let Some(context) = context.map(str::to_owned) {
                    self.mounted(&context);
                    if !build.contains_key("dockerfile_inline") {
                        let file = get_str(build, "dockerfile").unwrap_or("Dockerfile");
                        self.file(&paths::resolve(&context, file));
                    }
                }
            }
            for mount in worktree::service_mounts(service, std::iter::empty()) {
                self.mounted(&mount.source);
            }
            for name in [
                "environment",
                "env_file",
                "command",
                "entrypoint",
                "healthcheck",
                "labels",
                "ports",
                "container_name",
            ] {
                service.remove(name);
            }
        }
        for kind in ["configs", "secrets"] {
            let entries = resolved.get(kind).and_then(Value::as_object);
            let entries = entries.into_iter().flatten();
            let files = entries.filter_map(|(_, e)| e["file"].as_str().map(str::to_owned));
            for file in files.collect::<Vec<_>>() {
                self.mounted(&file);
            }
        }
        let text = Value::Object(resolved).to_string();
        let text = text.replace(&self.root, "${root}");
        self.entries
            .insert(COMPOSE_VALUES.into(), hash(text.as_bytes()));
    }

    /// The files in the workspace that `initializeCommand` uses, and those that these use. Paths
    /// that a script puts together are not found.
    fn commands(&mut self, command: Option<&Value>) -> Result<()> {
        let commands = command.map(lifecycle::parse_command).unwrap_or_default();
        let mut waiting: Vec<Script> = Vec::new();
        for (_, command) in commands {
            waiting.push(Script {
                text: command.join(" "),
                folder: self.workspace.clone(),
                is_command: true,
            });
        }
        let mut known = HashSet::new();
        while let Some(script) = waiting.pop() {
            let mut folders = vec![
                self.workspace.clone(),
                script.folder.clone(),
                self.root.clone(),
            ];
            folders.dedup();
            for segment in segments(&script.text) {
                self.segment(&segment, &script, &mut folders, &mut known, &mut waiting);
                if known.len() > MAX_FILES {
                    return Err(too_many());
                }
            }
        }
        Ok(())
    }

    /// The files that a pattern stands for, or those in a folder that a program gets.
    fn expanded(&self, word: &str, words: &[&str], bases: &[String]) -> Vec<String> {
        // They only need the folder, or files that `tool_files` knows.
        let is_tool = |w: &&str| !tool_files(paths::basename(w)).is_empty();
        let takes_folder = matches!(words.first(), Some(&("cd" | "pushd" | "git")));
        let is_pattern = |part: &str| part.contains(['*', '?', '[']);
        let mut found = Vec::new();
        for base in bases {
            let mut paths = vec![base.clone()];
            for part in word.split('/').filter(|p| !p.is_empty()) {
                paths = if is_pattern(part) {
                    paths.iter().flat_map(|p| files_in(p)).collect()
                } else {
                    let next = paths.iter().map(|p| paths::resolve(p, part));
                    next.filter(|p| Path::new(p).exists()).collect()
                };
                paths.truncate(MAX_FILES * 5);
            }
            if !is_pattern(word) {
                paths.retain(|p| !bases.contains(p));
                if takes_folder || words.iter().any(is_tool) {
                    continue;
                }
                paths = paths.iter().flat_map(|p| files_in(p)).collect();
            }
            found.extend(paths.into_iter().filter(|p| self.is_inside(p)));
        }
        found
    }

    fn segment(
        &mut self,
        segment: &str,
        script: &Script,
        folders: &mut Vec<String>,
        known: &mut HashSet<String>,
        waiting: &mut Vec<Script>,
    ) {
        let words = used_words(segment);
        // `cd` changes what the next ones mean.
        let bases = folders.clone();
        let mut found = Vec::new();
        for word in &words {
            found.extend(self.expanded(word, &words, &bases));
            // For example of `"$folder"/a.sh`.
            let after = word.split_once('/').map(|(_, after)| after);
            for path in [Some(*word), after].into_iter().flatten() {
                for base in &bases {
                    let path = paths::resolve(base, path);
                    if path == self.root || !self.is_inside(&path) {
                        continue;
                    }
                    if Path::new(&path).is_dir() {
                        if !folders.contains(&path) && folders.len() < MAX_FOLDERS {
                            folders.push(path);
                        }
                        continue;
                    }
                    let is_import = word.starts_with("./") || word.starts_with("../");
                    let endings = ["", ".js", ".mjs", ".cjs", ".ts", ".py", ".sh", "/index.js"];
                    let endings = &endings[..if is_import { endings.len() } else { 1 }];
                    found.extend(endings.iter().map(|ending| format!("{path}{ending}")));
                }
            }
        }
        for path in found {
            if !Path::new(&path).is_file() || !known.insert(path.clone()) {
                continue;
            }
            let content = self.file(&path).unwrap_or_default();
            if script.is_command || is_script(&path, &content) {
                waiting.extend(Script::new(&path, &content));
            }
        }
        for tool in &words {
            let names = tool_files(paths::basename(tool));
            let paths = folders.iter();
            let paths = paths.flat_map(|f| names.iter().map(move |n| format!("{f}/{n}")));
            for path in paths.filter(|p| Path::new(p).is_file()) {
                if path.ends_with("/package.json") {
                    known.insert(path.clone());
                    let content = self.file(&path).unwrap_or_default();
                    for (name, text) in package_scripts(&content, &words) {
                        if known.insert(format!("{path}:{name}")) {
                            waiting.push(Script {
                                text,
                                folder: paths::dirname(&path).to_owned(),
                                is_command: true,
                            });
                        }
                    }
                } else if known.insert(path.clone()) {
                    let content = self.file(&path).unwrap_or_default();
                    if !path.contains("lock") {
                        waiting.extend(Script::new(&path, &content));
                    }
                }
            }
        }
    }
}

/// The files of the folder.
fn files_in(folder: &str) -> Vec<String> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect()
}

struct Script {
    text: String,
    folder: String,
    /// The text is from the command itself, not only from a file that it uses.
    is_command: bool,
}

impl Script {
    fn new(path: &str, content: &[u8]) -> Option<Self> {
        (content.len() <= MAX_SCRIPT).then(|| Script {
            text: String::from_utf8_lossy(content).into_owned(),
            folder: paths::dirname(path).to_owned(),
            is_command: false,
        })
    }
}

fn too_many() -> Error {
    Error::described(format!(
        "The configuration uses more than {MAX_FILES} files."
    ))
}

fn texts(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.clone()],
        value => str_list(value),
    }
}

/// Also if the last parts don't exist, as Docker creates them.
fn real_path(path: &str) -> String {
    let mut folders = Path::new(path).ancestors();
    let found = folders.find_map(|f| Some((f, std::fs::canonicalize(f).ok()?)));
    let Some((folder, real)) = found else {
        return path.to_owned();
    };
    let rest = Path::new(path).strip_prefix(folder).unwrap_or(folder);
    real.join(rest)
        .to_string_lossy()
        .trim_end_matches('/')
        .to_owned()
}

fn is_script(path: &str, content: &[u8]) -> bool {
    const ENDINGS: [&str; 12] = [
        "sh", "bash", "zsh", "fish", "py", "js", "mjs", "cjs", "ts", "rb", "pl", "mk",
    ];
    let ending = Path::new(path).extension().and_then(|e| e.to_str());
    let mode = std::fs::metadata(path).map_or(0, |i| i.permissions().mode());
    content.starts_with(b"#!") || mode & 0o111 != 0 || ending.is_some_and(|e| ENDINGS.contains(&e))
}

/// Roughly the simple commands of a script, without comments.
fn segments(text: &str) -> Vec<String> {
    let lines = text.lines().map(str::trim);
    let lines = lines.filter(|l| !l.starts_with('#') || l.starts_with("#!"));
    let lines: Vec<_> = lines.filter(|l| !l.starts_with("//")).collect();
    let text = lines.join("\n").replace("\\\n", " ");
    let text = text.replace("&>", ">").replace(">&", ">");
    let is_end = |c: char| ";|&()`\n".contains(c);
    let segments = text.split(is_end).filter(|s| !s.trim().is_empty());
    segments.map(str::to_owned).collect()
}

/// The words of a simple command that could be programs or their data. Not the files that it only
/// creates or looks for, because their content is different in each worktree.
fn used_words(segment: &str) -> Vec<&str> {
    let is_end = |c: char| c.is_whitespace() || "'\"={}$,<".contains(c);
    let mut words: Vec<&str> = Vec::new();
    let mut is_target = false;
    for text in segment.split_inclusive('>') {
        let (text, is_redirect) = match text.strip_suffix('>') {
            Some(text) => (text, true),
            None => (text, false),
        };
        let own = text.split(is_end).filter(|w| !w.is_empty());
        let targets = usize::from(is_target && !text.trim().is_empty());
        words.extend(own.skip(targets));
        is_target = is_redirect;
    }
    let prefixes = ["if", "then", "elif", "else", "do", "while", "until", "!"];
    let start = words.iter().position(|w| !prefixes.contains(w));
    let mut words = words.split_off(start.unwrap_or(words.len()));
    // The text of `sh -c` is a command too.
    let is_shell = |w: &&str| ["sh", "bash", "zsh"].contains(&paths::basename(w));
    let has_text = |w: &&str| w.starts_with('-') && w.ends_with('c');
    if words.first().is_some_and(is_shell) && words.get(1).is_some_and(has_text) {
        words.drain(..2);
    }
    match words.first() {
        Some(&("test" | "[" | "[[" | "touch" | "mkdir" | "rm" | "ls" | "echo" | "printf")) => {
            words.clear();
        }
        Some(&("cp" | "mv" | "ln")) => {
            words.pop();
            let is_data = |w: &&str| matches!(paths::basename(w), ".env" | ".env.local");
            words.retain(|w| !is_data(w));
        }
        _ => {}
    }
    words
}

/// What a tool reads in the folder where it runs.
fn tool_files(tool: &str) -> &'static [&'static str] {
    match tool {
        "npm" | "npx" => &[
            "package.json",
            "package-lock.json",
            "npm-shrinkwrap.json",
            ".npmrc",
        ],
        "pnpm" | "pnpx" => &[
            "package.json",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            ".npmrc",
            ".pnpmfile.cjs",
        ],
        "yarn" => &["package.json", "yarn.lock", ".yarnrc", ".yarnrc.yml"],
        "bun" | "bunx" => &["package.json", "bun.lock", "bun.lockb", "bunfig.toml"],
        "make" | "gmake" => &["GNUmakefile", "makefile", "Makefile"],
        "just" => &["justfile", "Justfile", ".justfile"],
        "task" => &["Taskfile.yml", "Taskfile.yaml", "taskfile.yml"],
        "docker" | "docker-compose" | "podman" => &[
            "compose.yaml",
            "compose.yml",
            "compose.override.yaml",
            "compose.override.yml",
            "docker-compose.yml",
            "docker-compose.yaml",
            "docker-compose.override.yml",
        ],
        _ => &[],
    }
}

/// Those that the command names, and those that run with the installation.
fn package_scripts(content: &[u8], words: &[&str]) -> Vec<(String, String)> {
    let value: Value = serde_json::from_slice(content).unwrap_or_default();
    let scripts = value["scripts"].as_object().into_iter().flatten();
    let is_used = |name: &str| {
        let name = name.strip_prefix("pre").unwrap_or(name);
        let name = name.strip_prefix("post").unwrap_or(name);
        ["install", "pare", "publish"].contains(&name) || words.contains(&name)
    };
    let used = scripts.filter(|(name, _)| is_used(name) || words.contains(&name.as_str()));
    let used = used.filter_map(|(name, text)| Some((name.clone(), text.as_str()?.to_owned())));
    used.collect()
}

#[derive(Debug)]
enum Approval {
    Approved,
    /// With the names of what is different.
    Changed(Vec<String>),
    /// Nothing of the repository was approved.
    Never,
}

/// Docker follows links again at each start of a container. Returns a mount of a stopped one that
/// now leads out of the workspace, which is not approved.
pub fn changed_mount(task: &Task, container: &Value) -> Result<Option<String>> {
    records()?.changed_mount(task, container)
}

/// For the user, about names of what changed.
pub fn changed_text(names: &[String]) -> String {
    format!(
        "The dev container configuration changed since you last approved it: {}.",
        names.join(", ")
    )
}

fn not_known(what: &str, error: impl std::fmt::Display) -> String {
    let error = error.to_string();
    format!("{what} is not known: {}.", error.trim_end_matches('.'))
}

/// For the user, about a configuration that is not approved.
pub fn hint(task: &Task, now: &Result<Fingerprint>) -> Option<String> {
    let why = match now.as_ref().map(|now| check(task, now)) {
        Ok(Ok(Approval::Approved)) => return None,
        Ok(Ok(Approval::Changed(names))) => changed_text(&names),
        Ok(Ok(Approval::Never)) => {
            "You have not approved the dev container configuration of this repository yet.".into()
        }
        Ok(Err(e)) => not_known("What you approved", e),
        Err(e) => not_known("What the dev container configuration uses", e),
    };
    Some(format!(
        "{why} Review it, then run 'dcforge task up' in a terminal."
    ))
}

/// For a user who runs something at a terminal, and with that approves what is there now. The names
/// are for people.
pub fn approve_now(task: &Task, docker: &Docker) -> Result<Vec<String>> {
    let now = fingerprint(task, docker)?;
    approve(task, &now)?;
    // Files that would be used if they were there count too.
    let root = root(task);
    let is_there = |name: &String| name == COMPOSE_VALUES || Path::new(&root).join(name).exists();
    Ok(now.0.into_keys().filter(is_there).collect())
}

/// Whether a user runs this at a terminal.
pub fn is_user() -> bool {
    process::stdin_is_terminal() && !is_agent()
}

/// Watches the files between the check and their use.
#[derive(Debug)]
pub struct Guard {
    task: Task,
    /// The last known state. None if it can't be known, which only a user can accept.
    known: RefCell<Option<Fingerprint>>,
    by_user: bool,
}

impl Guard {
    /// For the user, who approves what is there now.
    pub fn of_user(task: &Task, docker: &Docker) -> Self {
        let now = fingerprint(task, docker).and_then(|now| {
            approve(task, &now)?;
            Ok(now)
        });
        if let Err(e) = &now {
            let text = format!("This configuration can't be approved for agents: {e}");
            docker.log.write(&text, Level::Info);
        }
        Guard {
            task: task.clone(),
            known: RefCell::new(now.ok()),
            by_user: true,
        }
    }

    /// For a configuration that is approved.
    pub fn of_approved(task: &Task, known: Fingerprint) -> Self {
        Guard {
            task: task.clone(),
            known: RefCell::new(Some(known)),
            by_user: false,
        }
    }

    /// An error if something is different.
    pub fn check(&self, docker: &Docker) -> Result<()> {
        let mut known = self.known.borrow_mut();
        let Some(old) = known.as_ref() else {
            return Ok(());
        };
        let now = fingerprint(&self.task, docker)?;
        if *old == now {
            return Ok(());
        }
        if !self.by_user && matches!(check(&self.task, &now)?, Approval::Approved) {
            *known = Some(now);
            return Ok(());
        }
        let names = old.changes(&now).join(", ");
        Err(Error::described(format!("The dev container configuration changed while the environment was being created: {names}. Review it, then run 'dcforge task up' in a terminal.")))
    }

    /// After `initializeCommand`, which can create files. If the user ran it, these are approved.
    pub fn check_after_command(&self, docker: &Docker) -> Result<()> {
        if !self.by_user {
            return self.check(docker);
        }
        let Ok(now) = fingerprint(&self.task, docker) else {
            return Ok(());
        };
        let old = self.known.replace(None);
        // Not what is in use already.
        let is_same = |old: &Fingerprint| !old.changes(&now).contains(&self.config_name());
        if old.as_ref().map_or(true, is_same) {
            approve(&self.task, &now)?;
            self.known.replace(Some(now));
            return Ok(());
        }
        self.known.replace(old);
        self.check(docker)
    }

    fn config_name(&self) -> String {
        let root = root(&self.task);
        let inside = worktree::strip_folder(&self.task.config, &root);
        inside.unwrap_or(&self.task.config).to_owned()
    }
}

fn check(task: &Task, now: &Fingerprint) -> Result<Approval> {
    records()?.check(task, now)
}

fn approve(task: &Task, now: &Fingerprint) -> Result<()> {
    records()?.approve(task, now)
}

fn records() -> Result<Records> {
    let folder = bridge::config_dir()?;
    Ok(Records { folder })
}

struct Records {
    folder: String,
}

impl Records {
    fn path(&self) -> String {
        format!("{}/{RECORDS}", self.folder)
    }

    /// The approved ones of all repositories.
    fn read(&self) -> Result<Obj> {
        let value = settings::read(&self.path())?.unwrap_or_default();
        Ok(value["repos"].as_object().cloned().unwrap_or_default())
    }

    fn check(&self, task: &Task, now: &Fingerprint) -> Result<Approval> {
        let repos = self.read()?;
        let known = repos.get(&key(task)).and_then(Value::as_array);
        let known = known.into_iter().flatten().map(Fingerprint::from_json);
        let changes = known.map(|k| k.changes(now)).min_by_key(Vec::len);
        Ok(match changes {
            None => Approval::Never,
            Some(changes) if changes.is_empty() => Approval::Approved,
            Some(changes) => Approval::Changed(changes),
        })
    }

    fn changed_mount(&self, task: &Task, container: &Value) -> Result<Option<String>> {
        let root = root(task);
        let mounts = container["Mounts"].as_array().into_iter().flatten();
        let mounts = mounts.filter(|m| m["Type"] == "bind");
        let sources = mounts.filter_map(|m| m["Source"].as_str());
        // Docker Desktop has it at another path.
        let sources = sources.map(|s| s.strip_prefix("/host_mnt").unwrap_or(s));
        let changed = |source: &str| {
            let (name, value) = mounted_path(source, &root)?;
            let inside = value.strip_prefix("inside ");
            (!inside.is_some_and(is_not_git)).then_some((name, value))
        };
        let changed: Vec<_> = sources.filter_map(changed).collect();
        if changed.is_empty() {
            return Ok(None);
        }
        let repos = self.read()?;
        let known = repos.get(&key(task)).and_then(Value::as_array);
        let known: Vec<_> = known.into_iter().flatten().collect();
        let is_known = |(name, value): &(String, String)| known.iter().any(|k| k[name] == **value);
        let mut unknown = changed.into_iter().filter(|c| !is_known(c));
        Ok(unknown.next().map(|(name, _)| name))
    }

    fn approve(&self, task: &Task, now: &Fingerprint) -> Result<()> {
        let path = self.path();
        let _lock = settings::lock(&path)?;
        let mut repos = self.read()?;
        let known = repos.entry(key(task)).or_insert_with(|| json!([]));
        let new = json!(now.0);
        if let Some(known) = known.as_array_mut() {
            known.retain(|k| *k != new);
            known.push(new);
            known.drain(..known.len().saturating_sub(KEEP));
        }
        settings::write(&path, "repos", repos)
    }
}

/// The folder of the repository or worktree.
fn root(task: &Task) -> String {
    let root = worktree::repository(&task.workspace).map(|(root, _)| root);
    root.unwrap_or_else(|| task.workspace.clone())
}

/// All worktrees of a repository share what is approved.
fn key(task: &Task) -> String {
    repos::common_dir(&task.workspace).unwrap_or_else(|| task.workspace.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use crate::log::Log;
    use std::sync::OnceLock;

    const FILE: &str = ".devcontainer/devcontainer.json";
    const RESOLVED: &str = "compose.resolved";

    /// A workspace, and a Docker CLI that prints a file as the resolved configuration.
    struct Setup {
        root: String,
        docker: Docker,
        _folder: BuildFolder,
    }

    impl Setup {
        fn new(files: &[(&str, &str)]) -> Self {
            let folder = BuildFolder::create().unwrap();
            let root = std::fs::canonicalize(&folder.0).unwrap();
            let root = root.to_string_lossy().into_owned();
            let script = format!("#!/bin/sh\ncase \"$*\" in\n'compose version --short') echo 2.40.0 ;;\n*config) sed \"s|ROOT|$PWD|\" {RESOLVED} ;;\nesac\n");
            let fake = format!("{root}/docker");
            paths::write_new(fake.as_ref(), script.as_bytes(), 0o755).unwrap();
            let setup = Setup {
                docker: docker(&fake),
                root,
                _folder: folder,
            };
            for (name, content) in files {
                setup.write(name, content);
            }
            setup
        }

        fn path(&self, name: &str) -> String {
            format!("{}/w/{name}", self.root)
        }

        fn write(&self, name: &str, content: &str) {
            let path = self.path(name);
            std::fs::create_dir_all(paths::dirname(&path)).unwrap();
            std::fs::write(path, content).unwrap();
        }

        fn in_folder(&self, folder: &str) -> Result<Fingerprint> {
            let task = Task::resolve(&format!("{}/{folder}", self.root), None).unwrap();
            let mut docker = docker(&self.docker.path);
            docker.cwd.clone_from(&task.workspace);
            fingerprint(&task, &docker)
        }

        fn fingerprint(&self) -> Fingerprint {
            self.in_folder("w").unwrap()
        }

        /// The names of what is different after the change.
        fn changes(&self, name: &str, content: &str) -> Vec<String> {
            let old = self.fingerprint();
            let before = std::fs::read(self.path(name)).ok();
            self.write(name, content);
            let changes = old.changes(&self.fingerprint());
            match before {
                Some(before) => std::fs::write(self.path(name), before).unwrap(),
                None => std::fs::remove_file(self.path(name)).unwrap(),
            }
            changes
        }
    }

    fn docker(path: &str) -> Docker {
        Docker {
            path: path.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: "/".into(),
            log: Log::silent(),
            compose_path: "docker-compose".into(),
            compose_env_files: Vec::new(),
            compose_profiles: Vec::new(),
            compose: OnceLock::new(),
            podman: OnceLock::new(),
            task: None,
        }
    }

    #[test]
    fn error_in_sentence() {
        for text in ["No such program", "No such program."] {
            assert_eq!(
                not_known("This", text),
                "This is not known: No such program."
            );
        }
    }

    #[test]
    fn covers_single_container() {
        let setup = Setup::new(&[
            (
                FILE,
                r#"{"build": {"dockerfile": "Dockerfile"}, "features": {"./own": {}, "ghcr.io/a/b:1": {}}, // c
                "mounts": ["source=${localWorkspaceFolder}/data,target=/data,type=bind"], "runArgs": ["-v", "${localWorkspaceFolder}/more:/more"]}"#,
            ),
            (".devcontainer/Dockerfile", "FROM a\n"),
            (
                ".devcontainer/own/devcontainer-feature.json",
                r#"{"id": "own"}"#,
            ),
            ("data/x", ""),
        ]);
        for (name, content) in [
            (FILE, r#"{"image": "b", "initializeCommand": "touch x"}"#),
            (
                ".devcontainer/Dockerfile",
                "FROM a\nLABEL devcontainer.metadata='{\"privileged\": true}'\n",
            ),
            (
                ".devcontainer/own/devcontainer-feature.json",
                r#"{"id": "own", "mounts": ["source=/,target=/host,type=bind"]}"#,
            ),
            (".devcontainer/devcontainer-lock.json", "{}"),
        ] {
            let changes = setup.changes(name, content);
            assert!(changes.contains(&name.to_owned()), "{name}: {changes:?}");
        }
        assert_eq!(setup.changes("src/main.c", "x"), [""; 0]);
        // Docker follows links of the source on the host.
        for name in ["data", "more"] {
            let old = setup.fingerprint();
            let _ = std::fs::remove_dir_all(setup.path(name));
            std::os::unix::fs::symlink("/", setup.path(name)).unwrap();
            assert_eq!(
                old.changes(&setup.fingerprint()),
                [format!("the mounted path {name}")]
            );
        }
    }

    const COMPOSE: &str = "services:\n  app:\n    image: a\n    volumes: [{type: bind, source: ROOT/data, target: /data}]\n    environment: {PASSWORD: one}\n  db:\n    build: {context: ROOT/db, dockerfile: Dockerfile, args: {A: one}}\n    ports: ['1']\n";

    #[test]
    fn covers_compose() {
        let setup = Setup::new(&[
            (FILE, r#"{"dockerComposeFile": ["../a.yml", "b.yml"], "service": "app"}"#),
            ("a.yml", "include:\n  - inc/c.yml\n  - path: [inc/d.yml]\nservices:\n  app:\n    extends: {file: e.yml, service: x}\n    ports: !override []\n"),
            (".devcontainer/b.yml", "services: {}\n"),
            ("inc/c.yml", "include: [f.yml]\n"),
            ("inc/d.yml", "services: {}\n"),
            ("inc/f.yml", "services: {}\n"),
            ("e.yml", "services: {x: {image: a}}\n"),
            ("db/Dockerfile", "FROM a\n"),
            (RESOLVED, COMPOSE),
        ]);
        for name in [
            "a.yml",
            ".devcontainer/b.yml",
            "inc/c.yml",
            "inc/d.yml",
            "inc/f.yml",
            "e.yml",
            "db/Dockerfile",
        ] {
            let content = if name == "db/Dockerfile" {
                "FROM b"
            } else {
                "services: {b: {image: b}}\n"
            };
            let changes = setup.changes(name, content);
            assert!(changes.contains(&name.to_owned()), "{name}: {changes:?}");
        }
        // What `.env` changes.
        let resolved = |from: &str, to: &str| setup.changes(RESOLVED, &COMPOSE.replace(from, to));
        const NAME: &str = "the values of variables in the Docker Compose files";
        assert_eq!(
            resolved("ROOT/data", "/etc"),
            ["the mounted path data", NAME]
        );
        assert_eq!(
            resolved("image: a", "image: a\n    privileged: true"),
            [NAME]
        );
        for (from, to) in [
            ("PASSWORD: one", "PASSWORD: two"),
            ("A: one", "A: two"),
            ("['1']", "['2']"),
        ] {
            assert_eq!(resolved(from, to), [""; 0], "{to}");
        }
    }

    #[test]
    fn covers_initialize_command() {
        let command = "test -f .env || cp .env.example .env; ./a.sh && cd web && npm run gen && make -C tools";
        let config = json!({"image": "a", "initializeCommand": command}).to_string();
        let setup = Setup::new(&[
            (FILE, &config),
            (".env.example", "A=1"),
            (
                "a.sh",
                "#!/bin/sh\n# docs.md\n. \"$(dirname \"$0\")/lib/b.sh\"\nid -u > out.txt\n",
            ),
            ("lib/b.sh", "sh lib/c\n"),
            ("lib/c", "echo\n"),
            ("docs.md", ""),
            (
                "web/package.json",
                r#"{"scripts": {"gen": "node gen.js", "other": "node other.js", "postinstall": "node post.js"}, "main": "main.js"}"#,
            ),
            ("web/package-lock.json", "{}"),
            ("web/gen.js", "require('./part')"),
            ("web/part.js", ""),
            ("web/post.js", ""),
            ("tools/Makefile", "all:\n\t./x.sh\n"),
            ("tools/x.sh", ""),
        ]);
        for name in [
            ".env.example",
            "a.sh",
            "lib/b.sh",
            "lib/c",
            "web/package.json",
            "web/package-lock.json",
            "web/gen.js",
            "web/part.js",
            "web/post.js",
            "tools/Makefile",
            "tools/x.sh",
        ] {
            let changes = setup.changes(name, "touch planted");
            assert!(changes.contains(&name.to_owned()), "{name}: {changes:?}");
        }
        for name in [
            "docs.md",
            "web/main.js",
            "web/other.js",
            ".env",
            "out.txt",
            "src/new.c",
        ] {
            assert_eq!(setup.changes(name, "SECRET=1"), [""; 0], "{name}");
        }
        for command in [
            json!(["sh", "lib/c"]),
            json!({"x": "sh lib/c", "y": ["true"]}),
        ] {
            setup.write(
                FILE,
                &json!({"image": "a", "initializeCommand": command}).to_string(),
            );
            assert_eq!(setup.changes("lib/c", "x"), ["lib/c"]);
        }
        // A sourced file is a program.
        setup.write(
            FILE,
            r#"{"image": "a", "initializeCommand": "set -a; . ./.env; cp $(. .env.b) x"}"#,
        );
        assert_eq!(setup.changes(".env", "touch x"), [".env"]);
        assert_eq!(setup.changes(".env.b", "touch x"), [".env.b"]);
    }

    /// The command runs what is in a folder, without its name.
    #[test]
    fn covers_folders_of_scripts() {
        for command in [
            "for f in .devcontainer/init.d/*.sh; do sh \"$f\"; done",
            "run-parts .devcontainer/init.d",
        ] {
            let config = json!({"image": "a", "initializeCommand": command}).to_string();
            let setup = Setup::new(&[
                (FILE, &config),
                (".devcontainer/init.d/a.sh", "sh lib/b\n"),
                ("lib/b", ""),
            ]);
            for name in [
                ".devcontainer/init.d/a.sh",
                ".devcontainer/init.d/new.sh",
                "lib/b",
            ] {
                let changes = setup.changes(name, "x");
                assert!(changes.contains(&name.to_owned()), "{command}: {changes:?}");
            }
            assert_eq!(setup.changes("lib/c", "x"), [""; 0]);
        }
        let config = json!({"image": "a", "initializeCommand": "sh scripts/*/run"}).to_string();
        let setup = Setup::new(&[(FILE, &config), ("scripts/a/run", "")]);
        assert_eq!(setup.changes("scripts/b/run", "x"), ["scripts/b/run"]);
    }

    #[test]
    fn changed_mounts_of_containers() {
        let setup = Setup::new(&[
            (
                FILE,
                r#"{"image": "a", "mounts": ["source=${localWorkspaceFolder}/data,target=/data,type=bind"]}"#,
            ),
            ("data/x", ""),
            ("other/x", ""),
            (".git/config", ""),
        ]);
        let task = Task::resolve(&setup.path(""), None).unwrap();
        let records = Records {
            folder: setup.root.clone(),
        };
        let details = json!({"Mounts": [
            {"Type": "bind", "Source": task.workspace}, {"Type": "volume", "Source": "/x"},
            {"Type": "bind", "Source": "/etc"}, {"Type": "bind", "Source": setup.path("data")},
        ]});
        let changed = || records.changed_mount(&task, &details).unwrap();
        assert_eq!(changed(), None);
        let link = |target: &str| {
            let _ = std::fs::remove_dir_all(setup.path("data"));
            let _ = std::fs::remove_file(setup.path("data"));
            std::os::unix::fs::symlink(target, setup.path("data")).unwrap();
        };
        link("other");
        assert_eq!(changed(), None);
        for target in ["/etc", ".git"] {
            link(target);
            assert_eq!(changed().as_deref(), Some("the mounted path data"));
        }
        records.approve(&task, &setup.fingerprint()).unwrap();
        assert_eq!(changed(), None);
    }

    #[test]
    fn unknown_is_not_approved() {
        let setup = Setup::new(&[
            (FILE, r#"{"dockerComposeFile": "a.yml", "service": "app"}"#),
            (".devcontainer/a.yml", "include: ['${X}']\n"),
            (RESOLVED, COMPOSE),
        ]);
        let error = |text: &str| {
            let message = setup.in_folder("w").unwrap_err().message;
            assert!(message.contains(text), "{message}");
        };
        error("${X}");
        setup.write(
            ".devcontainer/a.yml",
            "services:\n  app:\n    extends: {file: '$X/a.yml', service: b}\n",
        );
        error("$X/a.yml");
        setup.write(".devcontainer/a.yml", "a: [");
        error("a.yml");
        let command = (0..300).map(|i| format!("s/{i}.sh")).collect::<Vec<_>>();
        for file in &command {
            setup.write(file, "");
        }
        setup.write(
            FILE,
            &json!({"image": "a", "initializeCommand": command}).to_string(),
        );
        error("200");
    }

    #[test]
    fn worktrees_have_the_same() {
        let setup = Setup::new(&[
            (
                FILE,
                r#"{"dockerComposeFile": "a.yml", "service": "app", "mounts": ["source=${localWorkspaceFolder}/data,target=/data,type=bind"], "initializeCommand": "./a.sh"}"#,
            ),
            (".devcontainer/a.yml", "services: {}\n"),
            ("a.sh", "x"),
            ("db/Dockerfile", "FROM a\n"),
            (RESOLVED, COMPOSE),
        ]);
        let git = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            command.args(["-c", "user.name=t", "-c", "user.email=t@localhost"]);
            let status = command.args(args).current_dir(setup.path("")).status();
            assert!(status.unwrap().success(), "{args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        git(&["worktree", "add", "-q", "../t"]);
        assert_eq!(setup.fingerprint(), setup.in_folder("t").unwrap());
        let task = |name: &str| Task::resolve(&format!("{}/{name}", setup.root), None).unwrap();
        let records = Records {
            folder: setup.root.clone(),
        };
        let old = setup.fingerprint();
        assert!(matches!(
            records.check(&task("w"), &old).unwrap(),
            Approval::Never
        ));
        records.approve(&task("w"), &old).unwrap();
        assert!(matches!(
            records.check(&task("t"), &old).unwrap(),
            Approval::Approved
        ));
        setup.write("a.sh", "y");
        let new = setup.fingerprint();
        let Approval::Changed(names) = records.check(&task("t"), &new).unwrap() else {
            panic!()
        };
        assert_eq!(names, ["a.sh"]);
        records.approve(&task("t"), &new).unwrap();
        for known in [&old, &new] {
            assert!(matches!(
                records.check(&task("w"), known).unwrap(),
                Approval::Approved
            ));
        }
        // Only the last ones are kept.
        for i in 0..KEEP {
            let other = Fingerprint([("x".to_owned(), i.to_string())].into());
            records.approve(&task("w"), &other).unwrap();
        }
        assert!(matches!(
            records.check(&task("w"), &old).unwrap(),
            Approval::Changed(_)
        ));
    }
}
