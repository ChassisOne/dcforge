//! Locating and reading devcontainer.json, ported from upstream's `configContainer.ts`,
//! `configurationCommonUtils.ts` and `getWorkspaceConfiguration`.

use crate::error::{Error, Result};
use crate::js::{get_str, truthy, Obj};
use crate::subst::Context;
use crate::{jsonc, paths};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};

/// Where to look for the configuration, from the command line. Paths are absolute.
#[derive(Clone, Debug, Default)]
pub struct Location {
    pub workspace_folder: Option<String>,
    pub config_file: Option<String>,
    pub override_config: Option<String>,
    pub mount_git_root: bool,
    /// Mounts a Git worktree where relative paths to its repository are valid.
    pub mount_worktree_common_dir: bool,
    /// Whether to mount the repository of a Git worktree where the worktree expects it.
    pub mount_worktree_repository: bool,
    /// Whether the container also has the workspace at the path of the host, and uses that.
    pub same_path: bool,
    /// Consistency of the workspace mount; `None` is the default for reading.
    pub consistency: Option<String>,
}

/// The configuration before (`raw`) and after substitution.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub config: Obj,
    pub raw: Obj,
    pub context: Context,
}

impl Config {
    /// Substitutes again after more has become known.
    pub fn update(&mut self, change: impl FnOnce(&mut Context)) -> Result<()> {
        change(&mut self.context);
        self.config = self.context.apply_obj(&self.config)?;
        Ok(())
    }

    /// Where it was read from, or would be if it is overridden.
    pub fn path(&self) -> Option<&str> {
        self.config.get("configFilePath")?.get("fsPath")?.as_str()
    }
}

#[derive(Clone, Debug, Default)]
pub struct WorkspaceConfig {
    pub folder: Option<Value>,
    pub mount: Option<Value>,
    pub additional_mount: Option<String>,
}

impl WorkspaceConfig {
    pub fn to_json(&self) -> Value {
        let mut o = Obj::new();
        let additional = self.additional_mount.clone().map(Value::from);
        for (key, value) in [
            ("workspaceFolder", self.folder.clone()),
            ("workspaceMount", self.mount.clone()),
            ("additionalMountString", additional),
        ] {
            if let Some(value) = value {
                o.insert(key.into(), value);
            }
        }
        Value::Object(o)
    }

    pub fn folder_str(&self) -> Option<&str> {
        self.folder
            .as_ref()
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }
}

/// A configuration that was found.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub config: Config,
    pub workspace: WorkspaceConfig,
}

impl Location {
    /// The folder containing the workspace, which can be given as a .code-workspace file.
    pub fn workspace_root(&self) -> Option<&str> {
        let folder = self.workspace_folder.as_deref()?;
        Some(if folder.ends_with(".code-workspace") {
            paths::dirname(folder)
        } else {
            folder
        })
    }

    fn default_config_path(&self) -> Option<String> {
        Some(paths::resolve(
            self.workspace_root()?,
            ".devcontainer/devcontainer.json",
        ))
    }

    /// The path that identifies the configuration, also when it is overridden.
    pub fn config_path(&self) -> Option<String> {
        if self.config_file.is_some() {
            return self.config_file.clone();
        }
        let Some(root) = self.workspace_root() else {
            return self.override_config.clone();
        };
        [".devcontainer/devcontainer.json", ".devcontainer.json"]
            .iter()
            .map(|p| paths::resolve(root, p))
            .find(|p| Path::new(p).is_file())
            .or_else(|| {
                self.override_config
                    .as_ref()
                    .and_then(|_| self.default_config_path())
            })
    }

    pub fn not_found(&self) -> Error {
        match self.config_path().or_else(|| self.default_config_path()) {
            Some(path) => Error::described(format!("Dev container config ({path}) not found.")),
            None => Error::described("No dev container config and no workspace found."),
        }
    }

    /// A warning if the file has syntax errors. Upstream uses what it can read of such files.
    pub fn syntax_warning(&self) -> Option<String> {
        let path = self.config_path()?;
        let path = self.override_config.as_ref().unwrap_or(&path);
        let content = std::fs::read(path).ok().filter(|c| !c.is_empty())?;
        let (line, column) = jsonc::first_error(&String::from_utf8_lossy(&content))?;
        Some(format!(
            "Warning: {path}:{line}:{column}: syntax error. Settings near it can be missing."
        ))
    }

    /// Reads the configuration; `None` if there is none.
    pub fn load(&self) -> Result<Option<Loaded>> {
        let Some(config_path) = self.config_path() else {
            return Ok(None);
        };
        let content = match std::fs::read(self.override_config.as_ref().unwrap_or(&config_path)) {
            Ok(content) if !content.is_empty() => content,
            _ => return Ok(None),
        };
        let Some(Value::Object(raw)) = jsonc::parse(&String::from_utf8_lossy(&content)) else {
            return Err(Error::described(format!(
                "Dev container config ({config_path}) must contain a JSON object literal."
            )));
        };
        let raw = update_from_old_properties(raw);
        let mut workspace = self.workspace_config(&raw);
        let context = Context {
            local_workspace_folder: self.workspace_root().map(str::to_owned),
            container_workspace_folder: workspace.folder_str().map(str::to_owned),
            config_file: Some(config_path.clone()),
            ..Default::default()
        }
        .resolve_container_folder()?;
        let mut context = context;
        let same_path = self.workspace_root().filter(|_| self.same_path);
        let configured_mount = raw.get("workspaceMount").filter(|_| same_path.is_some());
        // Where the configuration has the workspace.
        let configured_mount = configured_mount.map(|m| context.apply(m)).transpose()?;
        if let Some(root) = same_path {
            context.container_workspace_folder = Some(root.to_owned());
        }
        let mut config = context.apply_obj(&raw)?;
        if let Some(root) = same_path {
            config.insert("workspaceFolder".into(), root.into());
        }
        if let Some(mount) = configured_mount {
            config.insert("workspaceMount".into(), mount);
        }
        if let Some(folder @ Value::String(_)) = config.get("workspaceFolder") {
            workspace.folder = Some(folder.clone());
        }
        if let Some(mount) = config.get("workspaceMount") {
            workspace.mount = Some(mount.clone());
        }
        // Upstream serializes a VS Code URI, with this scheme for paths it looked up itself.
        let looked_up = self.config_file.is_none() && self.workspace_folder.is_some();
        let scheme = if looked_up { "vscode-fileHost" } else { "file" };
        config.insert(
            "configFilePath".into(),
            json!({ "$mid": 1, "fsPath": config_path, "path": config_path, "scheme": scheme }),
        );
        Ok(Some(Loaded {
            config: Config {
                config,
                raw,
                context,
            },
            workspace,
        }))
    }

    /// The folder that is mounted for the workspace: that of the Git repository, or its own.
    pub fn mounted_root(&self) -> Option<String> {
        let root = self.workspace_root()?;
        let git_root = self.mount_git_root.then(|| git_root(root)).flatten();
        Some(git_root.unwrap_or_else(|| root.to_owned()))
    }

    fn workspace_config(&self, config: &Obj) -> WorkspaceConfig {
        let folder = config.get("workspaceFolder").filter(|v| truthy(v)).cloned();
        if config.contains_key("dockerComposeFile") {
            let folder = Some(folder.unwrap_or_else(|| "/".into()));
            return WorkspaceConfig {
                folder,
                ..Default::default()
            };
        }
        let mut result = WorkspaceConfig {
            folder: config.get("workspaceFolder").cloned(),
            mount: config.get("workspaceMount").cloned(),
            additional_mount: None,
        };
        let Some(root) = self.workspace_root() else {
            return result;
        };
        if folder.is_some() && result.mount.is_some() {
            return result;
        }
        let host_folder = self.mounted_root().unwrap_or_else(|| root.to_owned());
        let mut container_folder = join("/workspaces", paths::basename(&host_folder));
        if self.mount_git_root && self.mount_worktree_common_dir {
            if let Some((folder, host_common, container_common)) = worktree_folders(&host_folder) {
                container_folder = folder;
                result.additional_mount = Some(self.bind_mount(&host_common, &container_common));
            }
        }
        if folder.is_none() {
            let relative = paths::relative(&host_folder, root);
            result.folder = Some(join(&container_folder, &relative).into());
        }
        if result.mount.is_none() {
            result.mount = Some(self.bind_mount(&host_folder, &container_folder).into());
        }
        result
    }

    fn bind_mount(&self, source: &str, target: &str) -> String {
        let quote = |s: &str| if s.contains(',') { "\"" } else { "" };
        let (s, t) = (quote(source), quote(target));
        // Podman does not tolerate consistency=.
        let consistency = if cfg!(target_os = "linux") {
            String::new()
        } else {
            format!(
                ",consistency={}",
                self.consistency.as_deref().unwrap_or("consistent")
            )
        };
        format!("type=bind,{s}source={source}{s},{t}target={target}{t}{consistency}")
    }
}

fn join(base: &str, path: &str) -> String {
    paths::resolve(base, path)
}

/// The root of the Git repository, preserving symlinks (unlike `--show-toplevel`).
fn git_root(folder: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-cdup"])
        .current_dir(folder)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let up = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    output.status.success().then(|| paths::resolve(folder, &up))
}

/// For a Git worktree using relative paths: the container folder to mount it at, and where its
/// common dir is on the host and in the container.
fn worktree_folders(host_folder: &str) -> Option<(String, String, String)> {
    let dot_git = std::fs::read_to_string(Path::new(host_folder).join(".git")).ok()?;
    let git_dir = dot_git
        .lines()
        .find_map(|l| l.strip_prefix("gitdir:"))?
        .trim_start();
    if git_dir.is_empty() || git_dir.starts_with('/') {
        return None;
    }
    let common = |folder: &str| paths::resolve(&paths::resolve(folder, git_dir), "../..");
    let host_common = common(host_folder);
    let mut segments = Vec::new();
    let mut current = host_folder;
    while !host_common.starts_with(&format!("{current}/")) && current != "/" {
        segments.push(paths::basename(current));
        current = paths::dirname(current);
    }
    segments.reverse();
    let container_folder = join("/workspaces", &segments.join("/"));
    let container_common = common(&container_folder);
    Some((container_folder, host_common, container_common))
}

/// Moves `extensions`, `settings` and `devPort` to `customizations.vscode`.
fn update_from_old_properties(mut config: Obj) -> Obj {
    let extensions = config.get("extensions").filter(|v| truthy(v)).cloned();
    let settings = config.get("settings").filter(|v| truthy(v)).cloned();
    let dev_port = config.get("devPort").cloned();
    if extensions.is_none() && settings.is_none() && dev_port.is_none() {
        return config;
    }
    let mut customizations = match config.get("customizations") {
        Some(Value::Object(o)) => o.clone(),
        _ => Obj::new(),
    };
    let mut vscode = match customizations.get("vscode") {
        Some(Value::Object(o)) => o.clone(),
        _ => Obj::new(),
    };
    if let Some(extensions) = extensions {
        let mut all = match vscode.get("extensions") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        match extensions {
            Value::Array(a) => all.extend(a),
            other => all.push(other),
        }
        vscode.insert("extensions".into(), all.into());
        config.shift_remove("extensions");
    }
    if let Some(settings) = settings {
        let mut all = settings.as_object().cloned().unwrap_or_default();
        if let Some(Value::Object(existing)) = vscode.get("settings") {
            all.extend(existing.clone());
        }
        vscode.insert("settings".into(), all.into());
        config.shift_remove("settings");
    }
    if let Some(port) = dev_port.filter(|_| !vscode.contains_key("devPort")) {
        vscode.insert("devPort".into(), port);
        config.shift_remove("devPort");
    }
    customizations.insert("vscode".into(), vscode.into());
    config.insert("customizations".into(), customizations.into());
    config
}

pub fn is_dockerfile_config(config: &Obj) -> bool {
    config.contains_key("dockerFile") || build(config).is_some_and(|b| b.contains_key("dockerfile"))
}

pub fn build(config: &Obj) -> Option<&Obj> {
    config.get("build").and_then(Value::as_object)
}

/// The paths of the Dockerfile and the build context.
pub fn dockerfile_paths(config: &Obj) -> (String, String) {
    let config_path = config
        .get("configFilePath")
        .and_then(|u| u.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("/");
    let folder = paths::dirname(config_path);
    let (dockerfile, context) = if config.contains_key("dockerFile") {
        (get_str(config, "dockerFile"), get_str(config, "context"))
    } else {
        let build = build(config);
        (
            build.and_then(|b| get_str(b, "dockerfile")),
            build.and_then(|b| get_str(b, "context")),
        )
    };
    let dockerfile = paths::resolve(folder, dockerfile.unwrap_or(""));
    let context = match context {
        Some(context) => paths::resolve(folder, context),
        None => paths::dirname(&dockerfile).to_owned(),
    };
    (dockerfile, context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Obj {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn migrates_old_properties() {
        let old = obj(json!({
            "extensions": ["b"], "name": "n", "settings": {"x": 1, "y": 1}, "devPort": 1,
            "customizations": {"vscode": {"extensions": ["a"], "settings": {"y": 2}}}
        }));
        assert_eq!(
            Value::Object(update_from_old_properties(old)),
            json!({"name": "n", "customizations": {"vscode": {
                "extensions": ["a", "b"], "settings": {"x": 1, "y": 2}, "devPort": 1}}})
        );
    }

    #[test]
    fn dockerfile_and_context() {
        let uri = json!({"$mid": 1, "path": "/p/.devcontainer/devcontainer.json"});
        let c = obj(json!({"build": {"dockerfile": "x/Dockerfile"}, "configFilePath": uri}));
        assert_eq!(
            dockerfile_paths(&c),
            (
                "/p/.devcontainer/x/Dockerfile".into(),
                "/p/.devcontainer/x".into()
            )
        );
        let c = obj(json!({"dockerFile": "../Dockerfile", "context": "..", "configFilePath": uri}));
        assert_eq!(dockerfile_paths(&c), ("/p/Dockerfile".into(), "/p".into()));
        assert!(is_dockerfile_config(&c));
        assert!(!is_dockerfile_config(&obj(
            json!({"image": "x", "build": {}})
        )));
    }

    #[test]
    fn keeps_configured_workspace() {
        let location = Location {
            workspace_folder: Some("/nonexistent/proj".into()),
            ..Default::default()
        };
        let c = location.workspace_config(&obj(json!({"workspaceFolder": "/w"})));
        assert_eq!(c.folder, Some("/w".into()));
        let mount = c.mount.unwrap();
        assert!(mount
            .as_str()
            .unwrap()
            .starts_with("type=bind,source=/nonexistent/proj,target=/workspaces/proj"));
        let c = location.workspace_config(&obj(json!({"dockerComposeFile": "x"})));
        assert_eq!((c.folder, c.mount), (Some("/".into()), None));
    }
}
