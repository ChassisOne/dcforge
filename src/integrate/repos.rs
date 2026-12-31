//! Which repositories use task environments. That needs a mark in Git's configuration and a record
//! on this computer. Sandboxes of agents can change the mark, but not the record, so a changed mark
//! is an error and never a reason to run commands on the host.

use super::sessions::{self, Session};
use crate::bridge::{self, settings};
use crate::docker::Docker;
use crate::error::{Error, Result};
use crate::js::{str_list, Obj};
use crate::log::Log;
use crate::{paths, process, worktree};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

const FILE: &str = "repos.json";
/// The `.git` folders, one in each line, for scripts that can't read JSON.
const LIST: &str = "enabled";

#[derive(Debug)]
pub enum Enabled {
    No,
    Yes(Repo),
    /// For the user.
    Broken(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Repo {
    /// The folder of the repository or linked worktree.
    pub root: String,
    /// The `.git` folder that all worktrees share.
    pub common_dir: String,
    pub tools: Vec<String>,
    pub docker_path: Option<String>,
    pub docker_host: Option<String>,
    pub docker_context: Option<String>,
}

impl Repo {
    /// The variables for the same Docker as when the repository was enabled.
    pub fn docker_env(&self) -> Vec<(&'static str, Option<String>)> {
        if self.docker_host.is_none() && self.docker_context.is_none() {
            return Vec::new();
        }
        vec![
            ("DOCKER_HOST", self.docker_host.clone()),
            ("DOCKER_CONTEXT", self.docker_context.clone()),
        ]
    }

    pub(super) fn from_json(root: &str, common_dir: &str, value: &Value) -> Self {
        let text = |name: &str| value[name].as_str().map(str::to_owned);
        Repo {
            root: root.to_owned(),
            common_dir: common_dir.to_owned(),
            tools: str_list(value.get("tools")),
            docker_path: text("dockerPath"),
            docker_host: text("dockerHost"),
            docker_context: text("dockerContext"),
        }
    }

    pub(super) fn add_tools(&mut self, tools: &[String]) {
        for tool in tools {
            if !self.tools.contains(tool) {
                self.tools.push(tool.clone());
            }
        }
    }

    fn set_docker(&mut self, docker: &Docker) {
        let variable = |name| std::env::var(name).ok();
        (self.docker_host, self.docker_context) =
            docker_settings(docker, variable("DOCKER_HOST"), variable("DOCKER_CONTEXT"));
        let is_path = docker.path.contains('/');
        let path = is_path.then(|| paths::absolute(&docker.path));
        self.docker_path = Some(path.unwrap_or_else(|| docker.path.clone()));
    }

    pub(super) fn to_json(&self) -> Value {
        json!({
            "tools": self.tools,
            "dockerPath": self.docker_path,
            "dockerHost": self.docker_host,
            "dockerContext": self.docker_context,
        })
    }
}

/// For a folder in a repository. A repository in another one, such as a submodule, that is not
/// enabled itself belongs to the one around it.
pub fn enabled(folder: &str) -> Enabled {
    match bridge::config_dir() {
        Ok(config) => Records::new(config).enabled(folder),
        Err(e) => Enabled::Broken(e.to_string()),
    }
}

pub fn enable(folder: &str, tool: &str, docker: &Docker) -> Result<()> {
    Records::new(bridge::config_dir()?).enable(folder, tool, docker)
}

pub fn disable(folder: &str, tool: &str) -> Result<()> {
    Records::new(bridge::config_dir()?).disable(folder, tool)
}

/// Enables the repository or linked worktree of the folder for a tool until the result is dropped.
pub fn start_session(folder: &str, tool: &str, docker: &Docker) -> Result<Session> {
    let (root, common_dir) = repository(folder)?;
    let mut repo = Repo {
        root,
        common_dir,
        tools: vec![tool.to_owned()],
        ..Repo::default()
    };
    repo.set_docker(docker);
    Session::start(&bridge::config_dir()?, &repo)
}

/// What is known about the repository of a folder.
pub struct State {
    /// The folder of the repository or linked worktree.
    pub root: String,
    pub common_dir: String,
    pub is_marked: bool,
    pub tools: Vec<String>,
    /// The tools of other repositories that still exist.
    pub elsewhere: Vec<String>,
}

pub fn state(folder: &str) -> Result<State> {
    Records::new(bridge::config_dir()?).state(folder)
}

struct Records {
    folder: String,
}

impl Records {
    fn new(folder: String) -> Self {
        Records { folder }
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.folder)
    }

    fn enabled(&self, folder: &str) -> Enabled {
        let mut records = None;
        let folders = Path::new(folder).ancestors();
        for root in folders.filter(|f| f.join(".git").exists()) {
            let root = root.to_string_lossy();
            let Some(common) = common_dir(&root) else {
                continue;
            };
            let is_marked = mark(&common).is_some_and(|mark| mark == "true");
            let repo = match records.get_or_insert_with(|| self.read()) {
                Ok(repos) => repos
                    .get(&common)
                    .map(|repo| Repo::from_json(&root, &common, repo)),
                Err(e) if is_marked || self.is_listed(&common) => {
                    return Enabled::Broken(e.to_string());
                }
                Err(_) => None,
            };
            let session = sessions::find(&self.folder, &root, &common);
            return match (is_marked, repo) {
                (true, Some(mut repo)) => {
                    repo.add_tools(&session.map(|s| s.tools).unwrap_or_default());
                    Enabled::Yes(repo)
                }
                (true, None) => Enabled::Broken("This repository is marked for task environments, but not integrated on this computer (or it was moved). Run 'dcforge integrate'.".into()),
                (false, Some(_)) => Enabled::Broken("dcforge.tasks is missing in the Git configuration of this repository. Run 'dcforge integrate' again, or 'dcforge integrate --remove'.".into()),
                (false, None) => match session {
                    Some(repo) => Enabled::Yes(repo),
                    None => continue,
                },
            };
        }
        match self.owner(folder) {
            Some(common) => Enabled::Broken(format!("This folder belongs to a repository with task environments, but its '{common}' was moved or replaced. Put it back, or run 'dcforge integrate --remove'.")),
            None => Enabled::No,
        }
    }

    /// The `.git` folder that should be there according to the records. Containers with a main
    /// checkout can move it.
    fn owner(&self, folder: &str) -> Option<String> {
        let list = std::fs::read_to_string(self.path(LIST)).ok()?;
        let pointer = |folder: &Path| std::fs::read_to_string(folder.join(".git")).ok();
        let pointers: Vec<_> = Path::new(folder).ancestors().filter_map(pointer).collect();
        let is_owner = |common: &&str| {
            let main = common.strip_suffix("/.git");
            // That of a linked worktree.
            let data = format!("gitdir: {common}/worktrees/");
            main.is_some_and(|main| Path::new(folder).starts_with(main))
                || pointers.iter().any(|p| p.starts_with(&data))
        };
        list.lines().find(is_owner).map(str::to_owned)
    }

    fn enable(&self, folder: &str, tool: &str, docker: &Docker) -> Result<()> {
        let _lock = settings::lock(&self.path(FILE))?;
        let (root, common) = repository(folder)?;
        let mut repos = self.read()?;
        let old = repos.get(&common).unwrap_or(&Value::Null);
        let mut repo = Repo::from_json(&root, &common, old);
        repo.add_tools(&[tool.to_owned()]);
        repo.set_docker(docker);
        repos.insert(common, repo.to_json());
        self.write(&repos)?;
        git_config(&root, &["dcforge.tasks", "true"], &docker.log)
    }

    /// The folder of the repository, and its `.git` folder, also if that was moved.
    fn find(&self, folder: &str, repos: &Obj) -> Result<(String, String)> {
        let found = repository(folder);
        let is_known = |(_, common): &(String, String)| repos.contains_key(common);
        let owner = || {
            let real = std::fs::canonicalize(folder).ok()?;
            Some((folder.to_owned(), self.owner(&real.to_string_lossy())?))
        };
        match found {
            Ok(found) if is_known(&found) => Ok(found),
            found => owner().map_or(found, Ok),
        }
    }

    fn state(&self, folder: &str) -> Result<State> {
        let repos = self.read()?;
        let (root, common_dir) = self.find(folder, &repos)?;
        let others = repos
            .iter()
            .filter(|(common, _)| **common != common_dir && Path::new(common).is_dir());
        let elsewhere = others.flat_map(|(_, repo)| str_list(repo.get("tools")));
        Ok(State {
            is_marked: mark(&common_dir).is_some(),
            tools: str_list(repos.get(&common_dir).and_then(|repo| repo.get("tools"))),
            elsewhere: elsewhere.collect(),
            root,
            common_dir,
        })
    }

    fn disable(&self, folder: &str, tool: &str) -> Result<()> {
        let _lock = settings::lock(&self.path(FILE))?;
        let mut repos = self.read()?;
        let (root, common) = self.find(folder, &repos)?;
        if let Some(old) = repos.get(&common) {
            let mut repo = Repo::from_json(&root, &common, old);
            repo.tools.retain(|t| t != tool);
            if repo.tools.is_empty() {
                // First the mark, so that a failure in between is an error for commands.
                unmark(&root, &common)?;
                repos.remove(&common);
            } else {
                repos.insert(common, repo.to_json());
            }
            self.write(&repos)?;
        } else {
            unmark(&root, &common)?;
        }
        Ok(())
    }

    /// The values of the `.git` folders.
    fn read(&self) -> Result<Obj> {
        let value = settings::read(&self.path(FILE))?.unwrap_or_default();
        Ok(value["repos"].as_object().cloned().unwrap_or_default())
    }

    fn write(&self, repos: &Obj) -> Result<()> {
        let list = repos.keys().fold(String::new(), |list, c| list + c + "\n");
        settings::write(&self.path(FILE), "repos", repos.clone())?;
        settings::replace(&self.path(LIST), &list)
    }

    fn is_listed(&self, common: &str) -> bool {
        let list = std::fs::read_to_string(self.path(LIST));
        list.is_ok_and(|list| list.lines().any(|line| line == common))
    }
}

/// The `.git` folder of the worktree or repository, without symbolic links.
pub fn common_dir(root: &str) -> Option<String> {
    let (_, common) = worktree::repository(root)?;
    let common = std::fs::canonicalize(common).ok()?;
    Some(common.to_string_lossy().into_owned())
}

/// The folder of the repository or worktree, and the `.git` folder.
fn repository(folder: &str) -> Result<(String, String)> {
    let real = std::fs::canonicalize(folder).map_err(|e| Error::open(&e, folder))?;
    let real = real.to_string_lossy();
    let root = worktree::repository(&real).map(|(root, _)| root);
    let found = root.and_then(|root| {
        let common = common_dir(&root)?;
        Some((root, common))
    });
    found.ok_or_else(|| Error::described(format!("'{folder}' is not in a Git repository.")))
}

/// `dcforge.tasks` in the configuration of the repository.
fn mark(common: &str) -> Option<String> {
    let text = std::fs::read_to_string(format!("{common}/config")).unwrap_or_default();
    worktree::config_value(&text, "dcforge", "tasks")
}

fn unmark(root: &str, common: &str) -> Result<()> {
    if mark(common).is_none() {
        return Ok(());
    }
    git_config(root, &["--unset-all", "dcforge.tasks"], &Log::silent())
}

fn git_config(root: &str, args: &[&str], log: &Log) -> Result<()> {
    let mut command = Command::new("git");
    command.args(["-C", root, "config", "--local"]).args(args);
    process::capture(&mut command, log).map(drop)
}

/// What `DOCKER_HOST` and `DOCKER_CONTEXT` have to be to get the same Docker later.
fn docker_settings(
    docker: &Docker,
    host: Option<String>,
    context: Option<String>,
) -> (Option<String>, Option<String>) {
    let host = host.filter(|h| !h.is_empty());
    if host.is_some() {
        return (host, None);
    }
    let context = context.filter(|c| !c.is_empty()).or_else(|| {
        // Podman has none.
        let name = docker.capture(&["context", "show"]).ok()?;
        Some(name.trim().to_owned()).filter(|n| !n.is_empty())
    });
    (None, context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use crate::log::Log;
    use std::sync::OnceLock;

    /// A repository `main` with the worktree `t`, another one `other`, and a folder for the records.
    struct Setup {
        root: String,
        records: Records,
        _folder: BuildFolder,
    }

    impl Setup {
        fn new() -> Self {
            let folder = BuildFolder::create().unwrap();
            let root = std::fs::canonicalize(&folder.0).unwrap();
            let root = root.to_string_lossy().into_owned();
            let setup = Setup {
                records: Records::new(format!("{root}/config")),
                root,
                _folder: folder,
            };
            std::fs::create_dir(&setup.records.folder).unwrap();
            for name in ["main", "other"] {
                setup.git(&["init", "-q", name]);
            }
            setup.git(&["-C", "main", "commit", "-q", "--allow-empty", "-m", "one"]);
            setup.git(&["-C", "main", "worktree", "add", "-q", "../t"]);
            setup
        }

        fn git(&self, args: &[&str]) {
            let mut command = std::process::Command::new("git");
            command.args(["-c", "user.name=t", "-c", "user.email=t@localhost"]);
            let status = command.args(args).current_dir(&self.root).status().unwrap();
            assert!(status.success(), "{args:?}");
        }

        fn path(&self, name: &str) -> String {
            format!("{}/{name}", self.root)
        }

        fn enabled(&self, name: &str) -> Enabled {
            self.records.enabled(&self.path(name))
        }

        fn enable(&self, name: &str, tool: &str) {
            let docker = docker("docker");
            self.records
                .enable(&self.path(name), tool, &docker)
                .unwrap();
        }

        fn broken(&self, name: &str) -> String {
            match self.enabled(name) {
                Enabled::Broken(text) => text,
                other => panic!("{other:?}"),
            }
        }

        fn repo(&self, name: &str) -> Repo {
            match self.enabled(name) {
                Enabled::Yes(repo) => repo,
                other => panic!("{other:?}"),
            }
        }

        /// The list for scripts.
        fn list(&self) -> String {
            std::fs::read_to_string(format!("{}/enabled", self.records.folder)).unwrap()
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
    fn enabled_with_mark_and_record() {
        let setup = Setup::new();
        setup.enable("main", "claude");
        std::fs::create_dir(setup.path("t/sub")).unwrap();
        let repo = setup.repo("main");
        assert_eq!(repo.common_dir, setup.path("main/.git"));
        assert_eq!(
            (repo.root, repo.tools),
            (setup.path("main"), vec!["claude".to_owned()])
        );
        // A linked worktree is the same repository.
        let repo = setup.repo("t/sub");
        assert_eq!(repo.common_dir, setup.path("main/.git"));
        assert_eq!(repo.root, setup.path("t"));
        assert_eq!(setup.list(), format!("{}\n", setup.path("main/.git")));
        assert!(matches!(setup.enabled("other"), Enabled::No));
        assert!(matches!(setup.records.enabled("/"), Enabled::No));
    }

    #[test]
    fn mark_alone_is_broken() {
        let setup = Setup::new();
        setup.git(&["-C", "main", "config", "dcforge.tasks", "true"]);
        assert_eq!(setup.broken("t"), "This repository is marked for task environments, but not integrated on this computer (or it was moved). Run 'dcforge integrate'.");
        setup.enable("other", "claude");
        std::fs::rename(setup.path("other"), setup.path("moved")).unwrap();
        assert!(setup.broken("moved").contains("it was moved"));
        setup.git(&["-C", "main", "config", "dcforge.tasks", "false"]);
        assert!(matches!(setup.enabled("t"), Enabled::No));
    }

    #[test]
    fn record_alone_is_broken() {
        let setup = Setup::new();
        setup.enable("main", "claude");
        setup.git(&["-C", "main", "config", "--unset", "dcforge.tasks"]);
        assert_eq!(setup.broken("t"), "dcforge.tasks is missing in the Git configuration of this repository. Run 'dcforge integrate' again, or 'dcforge integrate --remove'.");
        setup.git(&["-C", "main", "config", "dcforge.tasks", "false"]);
        setup.broken("t");
    }

    #[test]
    fn neither_is_not_enabled() {
        let setup = Setup::new();
        for name in ["main", "t", "other", "none"] {
            assert!(matches!(setup.enabled(name), Enabled::No), "{name}");
        }
    }

    /// A container with a main checkout can move or replace its `.git`.
    #[test]
    fn moved_git_folder_is_broken() {
        let setup = Setup::new();
        setup.enable("main", "claude");
        std::fs::create_dir(setup.path("main/sub")).unwrap();
        std::fs::rename(setup.path("main/.git"), setup.path("main/.git-x")).unwrap();
        for name in ["main", "main/sub", "t"] {
            assert!(
                setup.broken(name).contains(&setup.path("main/.git")),
                "{name}"
            );
        }
        setup.git(&["init", "-q", "main/new"]);
        std::fs::write(setup.path("main/.git"), "gitdir: new/.git\n").unwrap();
        setup.broken("main/sub");
        assert!(matches!(setup.enabled("other"), Enabled::No));
        // The user can still remove it.
        setup
            .records
            .disable(&setup.path("main/sub"), "claude")
            .unwrap();
        for name in ["main", "t"] {
            assert!(matches!(setup.enabled(name), Enabled::No), "{name}");
        }
    }

    /// A repository in another one, such as a submodule, belongs to the environment around it.
    #[test]
    fn inner_repository_is_that_around_it() {
        let setup = Setup::new();
        setup.enable("main", "claude");
        setup.git(&["init", "-q", "main/inner"]);
        assert_eq!(setup.repo("main/inner").root, setup.path("main"));
    }

    #[test]
    fn broken_records() {
        let setup = Setup::new();
        setup.enable("main", "claude");
        let file = format!("{}/repos.json", setup.records.folder);
        let text = std::fs::read_to_string(&file).unwrap();
        for broken in [
            &text[..text.len() - 5],
            &text.replace("\"version\": 1", "\"version\": 2"),
        ] {
            std::fs::write(&file, broken).unwrap();
            assert!(setup.broken("t").contains("repos.json"));
            let error = setup
                .records
                .enable(&setup.path("other"), "codex", &docker("docker"));
            assert!(error.unwrap_err().message.contains("repos.json"));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), *broken);
            assert!(matches!(setup.enabled("other"), Enabled::No));
        }
    }

    #[test]
    fn tools_can_be_removed() {
        let setup = Setup::new();
        for (name, tool) in [
            ("main", "claude"),
            ("t", "codex"),
            ("t", "codex"),
            ("other", "codex"),
        ] {
            setup.enable(name, tool);
        }
        assert_eq!(setup.repo("t").tools, ["claude", "codex"]);
        assert_eq!(setup.list().lines().count(), 2);
        // Whether another repository still uses the tool.
        let disable = |name: &str, tool: &str| {
            let path = setup.path(name);
            setup.records.disable(&path, tool).unwrap();
            let state = setup.records.state(&path).unwrap();
            state.elsewhere.iter().any(|t| t == tool)
        };
        assert!(disable("t", "codex"));
        assert_eq!(setup.repo("main").tools, ["claude"]);
        assert!(!disable("main", "claude"));
        assert!(matches!(setup.enabled("t"), Enabled::No));
        assert_eq!(setup.list(), format!("{}\n", setup.path("other/.git")));
        assert!(!disable("main", "claude"));
        assert!(!disable("other", "codex"));
    }

    #[test]
    fn docker_is_remembered() {
        let setup = Setup::new();
        let fake = setup.path("docker");
        let script = "#!/bin/sh\n[ \"$*\" = 'context show' ] && echo colima\n";
        crate::paths::write_new(fake.as_ref(), script.as_bytes(), 0o755).unwrap();
        let settings = |host: Option<&str>, context: Option<&str>| {
            let text = |v: Option<&str>| v.map(str::to_owned);
            docker_settings(&docker(&fake), text(host), text(context))
        };
        let expected = |host: Option<&str>, context: Option<&str>| {
            (host.map(str::to_owned), context.map(str::to_owned))
        };
        // `DOCKER_HOST` counts more for the CLI.
        assert_eq!(
            settings(Some("tcp://a"), Some("b")),
            expected(Some("tcp://a"), None)
        );
        assert_eq!(settings(Some(""), Some("b")), expected(None, Some("b")));
        assert_eq!(settings(None, None), expected(None, Some("colima")));
        let repo = Repo {
            docker_context: Some("b".into()),
            ..Default::default()
        };
        assert_eq!(
            repo.docker_env(),
            [
                ("DOCKER_HOST", None),
                ("DOCKER_CONTEXT", Some("b".to_owned()))
            ]
        );
        assert_eq!(Repo::default().docker_env(), []);
    }

    #[test]
    fn concurrent_changes_are_kept() {
        let setup = Setup::new();
        let tools: Vec<String> = (0..16).map(|i| format!("tool{i:02}")).collect();
        std::thread::scope(|scope| {
            for tool in &tools {
                let setup = &setup;
                scope.spawn(move || {
                    // Without the lock of Git's configuration, which has its own.
                    let docker = docker("docker");
                    let records = Records::new(setup.records.folder.clone());
                    records.enable(&setup.path("main"), tool, &docker).unwrap();
                });
            }
        });
        let mut found = setup.repo("main").tools;
        found.sort();
        assert_eq!(found, tools);
    }
}
