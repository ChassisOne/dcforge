//! The Docker CLI invocations, ported from upstream's `dockerUtils.ts`.

use crate::compose::ComposeCli;
use crate::error::{Error, Result};
use crate::log::{Level, Log};
use crate::process;
use crate::semver::Version;
use crate::subst::env_list_to_obj;
use regex::Regex;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

pub const HOST_FOLDER_LABEL: &str = "devcontainer.local_folder";
pub const CONFIG_FILE_LABEL: &str = "devcontainer.config_file";

pub struct Docker {
    pub path: String,
    /// Global arguments, inserted before every subcommand.
    pub args: Vec<String>,
    /// Variables for the CLI and Docker Compose. Those without a value are removed.
    pub env: Vec<(&'static str, Option<String>)>,
    /// Working directory for the CLI.
    pub cwd: String,
    pub log: Log,
    /// The standalone Docker Compose to use if there is no plugin.
    pub compose_path: String,
    /// Files with variables for Docker Compose, instead of `.env`.
    pub compose_env_files: Vec<String>,
    /// The profiles of Docker Compose to use.
    pub compose_profiles: Vec<String>,
    /// Docker Compose once it has been looked up.
    pub compose: OnceLock<ComposeCli>,
    /// Whether the CLI is Podman's once it has been looked up.
    pub podman: OnceLock<bool>,
    /// The ID of the task that images are built for, which they then have in their names.
    pub task: Option<String>,
}

impl Docker {
    /// The label for images of a task. Containers inherit it, so it does not say that they belong
    /// to the task.
    pub fn image_labels(&self) -> Vec<String> {
        let label = |id: &String| format!("{}={id}", crate::task::TASK_LABEL);
        self.task.iter().map(label).collect()
    }

    pub fn command(&self) -> Command {
        self.program(&self.path, &self.args)
    }

    /// Runs another program where the CLI would run.
    pub fn program(&self, path: &str, args: &[String]) -> Command {
        let mut cmd = Command::new(path);
        cmd.args(args);
        for (name, value) in &self.env {
            match value {
                Some(value) => cmd.env(name, value),
                None => cmd.env_remove(name),
            };
        }
        if Path::new(&self.cwd).is_dir() {
            cmd.current_dir(&self.cwd);
        }
        cmd
    }

    pub fn capture<S: AsRef<str>>(&self, args: &[S]) -> Result<String> {
        let mut cmd = self.command();
        cmd.args(args.iter().map(AsRef::as_ref));
        process::capture(&mut cmd, &self.log)
    }

    /// Runs a command showing its output.
    pub fn show<S: AsRef<str>>(&self, args: &[S]) -> Result<()> {
        let mut cmd = self.command();
        cmd.args(args.iter().map(AsRef::as_ref));
        process::show(&mut cmd, &self.log)
    }

    fn inspect(&self, kind: &str, names: &[String]) -> Result<Vec<Value>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = vec!["inspect".to_owned(), "--type".into(), kind.into()];
        args.extend_from_slice(names);
        let stdout = self.capture(&args)?;
        match serde_json::from_str(&stdout) {
            Ok(Value::Array(a)) => Ok(a),
            _ => Err(Error::new(format!(
                "Unexpected output of docker inspect: {stdout}"
            ))),
        }
    }

    pub fn inspect_container(&self, id: &str) -> Result<Value> {
        let details = self.inspect("container", &[id.to_owned()])?;
        details
            .into_iter()
            .next()
            .ok_or_else(|| Error::new(format!("No such container: {id}")))
    }

    /// Inspects an image, pulling it if necessary.
    pub fn inspect_image(&self, name: &str, pull: bool) -> Result<Value> {
        let inspect = || {
            let images = self.inspect("image", &[name.to_owned()])?;
            images
                .into_iter()
                .next()
                .ok_or_else(|| Error::new(format!("No such image: {name}")))
        };
        let error = match inspect() {
            Err(e) if pull => e,
            result => return result,
        };
        const ATTEMPTS: u32 = 5;
        for attempt in 0.. {
            match self.show(&["pull", name]) {
                Ok(()) => break,
                Err(e) if attempt + 1 == ATTEMPTS => {
                    self.log.error(&error.message);
                    return Err(e);
                }
                Err(e) => {
                    let text = format!("Retrying (Attempt {attempt}) with error '{e}'");
                    self.log.write(&text, Level::Warning);
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
        inspect()
    }

    /// The containers with all the labels (`name=value`), latest first.
    pub fn containers(&self, labels: &[String]) -> Result<Vec<Value>> {
        let mut args = vec!["ps".to_owned(), "-q".into(), "-a".into()];
        for label in labels {
            args.extend(["--filter".to_owned(), format!("label={label}")]);
        }
        let stdout = self.capture(&args)?;
        let ids: Vec<_> = stdout
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        let mut containers = self.inspect("container", &ids)?;
        containers.retain(|c| c["State"]["Status"] != "removing");
        Ok(containers)
    }

    pub fn find_container(&self, labels: &[String]) -> Result<Option<Value>> {
        Ok(self.containers(labels)?.into_iter().next())
    }

    pub fn remove_container(&self, id: &str) -> Result<()> {
        const ATTEMPTS: u32 = 7;
        for attempt in 1.. {
            match self.capture(&["rm", "-f", id]) {
                // https://github.com/microsoft/vscode-remote-release/issues/6509
                Err(e)
                    if attempt < ATTEMPTS
                        && e.output.to_lowercase().contains("already in progress") =>
                {
                    std::thread::sleep(Duration::from_secs(1));
                }
                result => return result.map(drop),
            }
        }
        unreachable!()
    }

    pub fn is_podman(&self) -> bool {
        *self.podman.get_or_init(|| {
            self.capture(&["-v"])
                .is_ok_and(|v| v.to_lowercase().contains("podman"))
        })
    }

    /// Whether Podman maps our user to another one in containers. Not known counts as yes.
    pub fn is_rootless_podman(&self) -> bool {
        let args = ["info", "-f", "{{.Host.Security.Rootless}}"];
        self.is_podman() && self.capture(&args).map_or(true, |o| o.trim() != "false")
    }

    /// The version in the output of a command.
    fn version(&self, args: &[&str]) -> Option<Option<Version>> {
        let output = self.capture(args).ok()?;
        let regex = Regex::new(r"\d+\.\d+\.\d+").expect("valid pattern");
        Some(regex.find(&output).and_then(|m| Version::parse(m.as_str())))
    }

    /// The version of buildx if there is one, which might be unknown.
    pub fn buildx_version(&self) -> Option<Option<Version>> {
        self.version(&["buildx", "version"])
    }

    pub fn engine_version(&self) -> Option<Version> {
        let args = ["version", "--format", "{{.Server.Version}}"];
        self.version(&args).flatten()
    }

    pub fn has_nvidia_runtime(&self) -> bool {
        match self.capture(&["info", "-f", "{{.Runtimes.nvidia}}"]) {
            Ok(stdout) => stdout.contains("nvidia-container-runtime"),
            Err(e) => {
                let text = format!(
                    "Could not detect GPU support: {e}. Use '--gpu-availability all' to enable GPU support."
                );
                self.log.write(&text, Level::Warning);
                false
            }
        }
    }

    /// Finds the container and the labels identifying it.
    pub fn find_container_and_labels(
        &self,
        container_id: Option<&str>,
        id_labels: Option<&[String]>,
        workspace_folder: Option<&str>,
        config_file: Option<&str>,
        remove_with_old_labels: bool,
    ) -> Result<(Option<Value>, Vec<String>)> {
        if let Some(labels) = id_labels {
            let container = match container_id {
                Some(id) => Some(self.inspect_container(id)?),
                None => self.find_container(labels)?,
            };
            return Ok((container, labels.to_vec()));
        }
        let or_undefined = |s: Option<&str>| s.unwrap_or("undefined").to_owned();
        let folder_label = format!("{HOST_FOLDER_LABEL}={}", or_undefined(workspace_folder));
        let config_label = format!("{CONFIG_FILE_LABEL}={}", or_undefined(config_file));
        let old_labels = vec![folder_label.clone()];
        let new_labels = vec![folder_label, config_label];
        let container_config = |c: &Value| {
            c["Config"]["Labels"][CONFIG_FILE_LABEL]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };

        let mut container = match (container_id, workspace_folder, config_file) {
            (Some(id), ..) => Some(self.inspect_container(id)?),
            (None, Some(_), Some(config_file)) => {
                // Upstream queries both label sets, but the old one includes all containers.
                let mut containers = self.containers(&old_labels)?;
                let matching = containers
                    .iter()
                    .position(|c| container_config(c).as_deref() == Some(config_file));
                match matching {
                    Some(i) => Some(containers.swap_remove(i)),
                    // From a version that did not set the config file label.
                    None => containers
                        .into_iter()
                        .next()
                        .filter(|c| container_config(c).is_none()),
                }
            }
            _ => {
                return Err(Error::new(
                    "Either containerId or workspaceFolder and configFile must be provided.",
                ))
            }
        };
        let is_old = container
            .as_ref()
            .is_some_and(|c| container_config(c).is_none());
        if is_old && remove_with_old_labels {
            // It will be recreated with the new labels.
            if let Some(container) = container.take() {
                self.remove_container(id(&container))?;
            }
        }
        let labels = if container.is_some() && is_old {
            old_labels
        } else {
            new_labels
        };
        Ok((container, labels))
    }
}

pub fn id(container: &Value) -> &str {
    container["Id"].as_str().unwrap_or("")
}

/// The folder in the container's labels if the container belongs to another workspace. A container
/// without the labels belongs to nobody. With `id_labels`, these decide if the container has them.
pub fn owner_mismatch(
    container: &Value,
    workspace_root: &str,
    id_labels: Option<&[String]>,
) -> Option<String> {
    let label = |name: &str| container["Config"]["Labels"][name].as_str();
    let id_labels = id_labels.unwrap_or_default();
    let id_labels = id_labels.iter().filter_map(|l| l.split_once('='));
    let known: Vec<_> = id_labels
        .filter_map(|(name, value)| Some((name, value, label(name)?)))
        .collect();
    let folder = label(HOST_FOLDER_LABEL).filter(|f| !f.is_empty());
    if let Some((name, _, other)) = known.iter().find(|(_, value, other)| value != other) {
        let label = || format!("{name}={other}");
        return Some(folder.map_or_else(label, str::to_owned));
    }
    let real = |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let is_ours = |folder: &str| folder == workspace_root || real(folder) == real(workspace_root);
    folder
        .filter(|f| known.is_empty() && !is_ours(f))
        .map(str::to_owned)
}

/// The error for a container of Docker Compose that belongs to another workspace.
pub fn owner_error(project: &str, other: &str) -> Error {
    Error::described(format!("The Docker Compose project '{project}' belongs to the dev container of another folder: {other}. dcforge does not use, stop or remove it. Give this folder its own project name, for example with COMPOSE_PROJECT_NAME, or use 'dcforge task up'."))
}

/// The environment from a `docker inspect` result.
pub fn env(details: &Value) -> crate::js::Obj {
    let list = details["Config"]["Env"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    env_list_to_obj(list.iter().filter_map(Value::as_str))
}

/// The user from a `docker inspect` result.
pub fn user(details: &Value) -> &str {
    details["Config"]["User"]
        .as_str()
        .filter(|u| !u.is_empty())
        .unwrap_or("root")
}

/// Turns a name into a valid image name.
pub fn to_image_name(name: &str) -> String {
    let valid = |c: &char| matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-');
    let name: String = name.to_lowercase().chars().filter(valid).collect();
    // https://docs.docker.com/engine/reference/commandline/tag/#extended-description
    regex::Regex::new(r"(\.[._-]|_[.-]|__[._-]|-+[._])[._-]*")
        .expect("valid pattern")
        .replace_all(&name, |c: &regex::Captures| {
            c[1][..c[1].len() - 1].to_owned()
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn image_names() {
        assert_eq!(to_image_name("vsc-My Proj!-1a"), "vsc-myproj-1a");
        assert_eq!(to_image_name("vsc-.hidden-1"), "vsc-hidden-1");
        assert_eq!(to_image_name("a..b__c___d--e_-f"), "a.b__c__d--e_f");
    }

    #[test]
    fn owners() {
        let container = |labels: Value| json!({"Config": {"Labels": labels}});
        let mine = container(json!({"devcontainer.local_folder": "/a/one"}));
        assert_eq!(owner_mismatch(&mine, "/a/one", None), None);
        assert_eq!(owner_mismatch(&mine, "/a/two", None), Some("/a/one".into()));
        let unknown = container(json!({}));
        assert_eq!(owner_mismatch(&unknown, "/a/two", None), None);
        let ids = ["x.id=1".to_owned()];
        let with_id = |id: &str| container(json!({ "x.id": id }));
        assert_eq!(owner_mismatch(&with_id("1"), "/a/two", Some(&ids)), None);
        assert!(owner_mismatch(&with_id("2"), "/a/two", Some(&ids)).is_some());
        // The labels decide if they are there, else the folder.
        let both = container(json!({"x.id": "1", "devcontainer.local_folder": "/a/one"}));
        assert_eq!(owner_mismatch(&both, "/a/two", Some(&ids)), None);
        assert_eq!(owner_mismatch(&mine, "/a/one", Some(&ids)), None);
        assert!(owner_mismatch(&mine, "/a/two", Some(&ids)).is_some());
        assert_eq!(owner_mismatch(&unknown, "/a/two", Some(&ids)), None);
    }
}
