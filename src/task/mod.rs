//! Task environments: each workspace folder, usually a Git worktree, has its own dev container,
//! Docker Compose project, ports and volumes. What belongs to a task is only known by its labels.

pub mod approval;
pub mod cli;
pub mod compose;
pub mod git_view;
pub mod names;
pub mod ports;
pub mod protect;
pub mod start;
pub mod state;
pub mod volumes;
pub mod workspace;

use crate::config::Location;
use crate::docker::{CONFIG_FILE_LABEL, HOST_FOLDER_LABEL};
use crate::error::{Error, Result};
use crate::{bridge, paths, worktree};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::os::fd::AsRawFd;
use std::path::Path;

pub const TASK_LABEL: &str = "dev.dcforge.task";
pub const REPO_LABEL: &str = "dev.dcforge.task.repo";
pub const WORKSPACE_LABEL: &str = "dev.dcforge.task.workspace";
pub const CONFIG_LABEL: &str = "dev.dcforge.task.config";
pub const SCHEMA_LABEL: &str = "dev.dcforge.task.schema";
/// Changes when containers of older versions can't be used anymore.
pub const SCHEMA: &str = "2";

/// A workspace folder with one of its configurations.
#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub id: String,
    pub repo: String,
    pub worktree: String,
    /// The folder without symbolic links.
    pub workspace: String,
    pub config: String,
}

pub fn compute_id(workspace: &str, config: &str) -> String {
    let hash = Sha256::digest(format!("{workspace}\n{config}").as_bytes());
    let hash: Vec<_> = hash.iter().take(6).map(|b| format!("{b:02x}")).collect();
    hash.concat()
}

/// Keeps what is allowed in the names of Docker Compose projects, and the hash at the end if the
/// name is too long.
pub fn sanitize_project_name(raw: &str) -> String {
    const MAX: usize = 63;
    let valid = |c: &char| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_');
    let name: String = raw.to_lowercase().chars().filter(valid).collect();
    let name = name.trim_start_matches(['-', '_']);
    if name.len() <= MAX {
        return name.to_owned();
    }
    let hash = name.rfind('-').map_or("", |i| &name[i..]);
    let hash = if hash.len() < MAX { hash } else { "" };
    format!("{}{hash}", &name[..MAX - hash.len()])
}

/// The name of the repository's main folder, else that of the workspace folder.
pub fn repo_name(workspace: &str) -> String {
    let own = paths::basename(workspace);
    if !Path::new(workspace).join(".git").is_file() {
        return own.to_owned();
    }
    let Some(common) = worktree::common_dir(workspace) else {
        return own.to_owned();
    };
    let name = match common.strip_suffix("/.git") {
        Some(main) => paths::basename(main),
        None => paths::basename(common.trim_end_matches(".git")),
    };
    if name.is_empty() { own } else { name }.to_owned()
}

/// Without links in its folder. The file itself can be one, and is used under this name.
fn real_file(path: &str) -> Result<String> {
    let folder = canonical(paths::dirname(path))?;
    Ok(paths::resolve(&folder, paths::basename(path)))
}

fn canonical(path: &str) -> Result<String> {
    let path = std::fs::canonicalize(path).map_err(|e| Error::open(&e, path))?;
    Ok(path.to_string_lossy().into_owned())
}

impl Task {
    /// Finds the configuration like `up` does.
    pub fn resolve(workspace_folder: &str, config_file: Option<&str>) -> Result<Self> {
        let given = Location {
            workspace_folder: Some(workspace_folder.to_owned()),
            ..Default::default()
        };
        let folder = given.workspace_root().unwrap_or(workspace_folder);
        let workspace = canonical(folder)?;
        let location = Location {
            workspace_folder: Some(workspace.clone()),
            config_file: config_file.map(str::to_owned),
            ..Default::default()
        };
        let config = location.config_path().filter(|p| Path::new(p).is_file());
        let config = config.ok_or_else(|| location.not_found())?;
        let inside = config.strip_prefix(&format!("{folder}/"));
        let config = match inside {
            Some(path) => paths::resolve(&workspace, path),
            None if config.starts_with(&format!("{workspace}/")) => config,
            None => real_file(&config)?,
        };
        Ok(Task {
            id: compute_id(&workspace, &config),
            repo: repo_name(&workspace),
            worktree: paths::basename(&workspace).to_owned(),
            workspace,
            config,
        })
    }

    pub fn location(&self) -> Location {
        Location {
            workspace_folder: Some(self.workspace.clone()),
            config_file: Some(self.config.clone()),
            mount_git_root: true,
            mount_worktree_repository: true,
            same_path: true,
            consistency: Some("cached".into()),
            ..Default::default()
        }
    }

    /// From the labels of one of its containers, also if the folder is gone.
    pub fn from_labels(labels: &Value) -> Option<Self> {
        let get = |name: &str| labels[name].as_str().map(str::to_owned);
        let workspace = get(WORKSPACE_LABEL)?;
        Some(Task {
            id: get(TASK_LABEL)?,
            repo: get(REPO_LABEL)?,
            worktree: paths::basename(&workspace).to_owned(),
            workspace,
            config: get(CONFIG_LABEL)?,
        })
    }

    /// For people.
    pub fn name(&self) -> String {
        format!("{}/{}", self.repo, self.worktree)
    }

    /// The labels that identify the dev container.
    pub fn id_labels(&self) -> Vec<String> {
        vec![
            format!("{HOST_FOLDER_LABEL}={}", self.workspace),
            format!("{CONFIG_FILE_LABEL}={}", self.config),
            self.id_label(),
        ]
    }

    /// The label of everything that belongs to the task.
    pub fn id_label(&self) -> String {
        format!("{TASK_LABEL}={}", self.id)
    }

    pub fn extra_labels(&self) -> Vec<String> {
        vec![
            format!("{REPO_LABEL}={}", self.repo),
            format!("{WORKSPACE_LABEL}={}", self.workspace),
            format!("{CONFIG_LABEL}={}", self.config),
            format!("{SCHEMA_LABEL}={SCHEMA}"),
        ]
    }

    pub fn labels(&self) -> Vec<String> {
        [self.id_labels(), self.extra_labels()].concat()
    }

    /// The part of the ID in names.
    pub fn short_id(&self) -> &str {
        &self.id[..self.id.len().min(8)]
    }

    pub fn compose_project(&self) -> String {
        let id = self.short_id();
        sanitize_project_name(&if self.repo == self.worktree {
            format!("{}-{id}", self.repo)
        } else {
            format!("{}-{}-{id}", self.repo, self.worktree)
        })
    }

    pub fn volume_prefix(&self) -> String {
        format!("dcforge-{}-", self.id)
    }

    /// Waits until no other process changes the environment. It ends with the process, also when
    /// that is killed.
    pub fn lock(&self) -> Result<TaskLock> {
        TaskLock::new(&self.id)
    }
}

/// Held until it is dropped.
pub struct TaskLock {
    _file: std::fs::File,
}

impl TaskLock {
    /// For the ID of a task.
    pub fn new(id: &str) -> Result<Self> {
        let lock = Self::open(id, libc::LOCK_EX)?;
        lock.ok_or_else(|| Error::new("The lock of the task is in use."))
    }

    /// `None` if another process has it.
    pub fn try_new(id: &str) -> Result<Option<Self>> {
        Self::open(id, libc::LOCK_EX | libc::LOCK_NB)
    }

    fn open(id: &str, operation: i32) -> Result<Option<Self>> {
        let file = bridge::run_file(Some("locks"), &format!("{id}.lock"))?;
        // SAFETY: The file is open.
        while unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::Interrupted => {}
                std::io::ErrorKind::WouldBlock => return Ok(None),
                _ => return Err(e.into()),
            }
        }
        Ok(Some(TaskLock { _file: file }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[test]
    fn ids_are_stable_and_short() {
        let config = "/w/app/.devcontainer/devcontainer.json";
        let id = compute_id("/w/app", config);
        assert_eq!(id.len(), 12);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(id, compute_id("/w/app", config));
        assert_ne!(
            id,
            compute_id("/w/app2", "/w/app2/.devcontainer/devcontainer.json")
        );
        assert_ne!(
            id,
            compute_id("/w/app", "/w/app/.devcontainer/other/devcontainer.json")
        );
    }

    #[test]
    fn project_names_are_valid() {
        let sanitize = sanitize_project_name;
        assert_eq!(
            sanitize("My Repo-feature/X-0123abcd"),
            "myrepo-featurex-0123abcd"
        );
        assert_eq!(sanitize("-_app-0123abcd"), "app-0123abcd");
        assert_eq!(sanitize("仓库-wt-0123abcd"), "wt-0123abcd");
        let long = sanitize(&format!("{}-0123abcd", "a".repeat(100)));
        assert!(long.len() <= 63 && long.ends_with("-0123abcd"), "{long}");
    }

    #[test]
    fn same_task_through_symlink() {
        let folder = BuildFolder::create().unwrap();
        let (real, link) = (folder.0.join("real"), folder.0.join("link"));
        std::fs::create_dir_all(real.join(".devcontainer")).unwrap();
        std::fs::write(real.join(".devcontainer/devcontainer.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let task = Task::resolve(real.to_str().unwrap(), None).unwrap();
        assert_eq!(Task::resolve(link.to_str().unwrap(), None).unwrap(), task);
        let canonical = std::fs::canonicalize(&real).unwrap();
        assert_eq!(task.workspace, canonical.to_str().unwrap());
        // The configuration can also be given.
        let config = link.join(".devcontainer/devcontainer.json");
        let given = Task::resolve(link.to_str().unwrap(), config.to_str()).unwrap();
        assert_eq!(given, task);
        // It can be a link itself, and paths in it are relative to that.
        std::fs::create_dir(real.join(".devcontainer/b")).unwrap();
        let config = real.join(".devcontainer/b/devcontainer.json");
        std::os::unix::fs::symlink("../devcontainer.json", &config).unwrap();
        let other = Task::resolve(real.to_str().unwrap(), config.to_str()).unwrap();
        let expected = canonical.join(".devcontainer/b/devcontainer.json");
        assert_eq!(other.config, expected.to_str().unwrap());
        assert_ne!(other.id, task.id);
        let error = Task::resolve(folder.0.to_str().unwrap(), None).unwrap_err();
        assert!(error.message.contains("not found"), "{error}");
    }

    #[test]
    fn repo_names() {
        let folder = BuildFolder::create().unwrap();
        let root = folder.0.to_str().unwrap();
        let link = |tree: &str, common: &str| {
            let git_dir = format!("{root}/{common}/worktrees/{tree}");
            for dir in [&git_dir, &format!("{root}/{tree}")] {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(format!("{git_dir}/commondir"), "../..\n").unwrap();
            let text = format!("gitdir: {git_dir}\n");
            std::fs::write(format!("{root}/{tree}/.git"), text).unwrap();
        };
        link("t", "main/.git");
        link("b", "bare.git");
        std::fs::create_dir(format!("{root}/none")).unwrap();
        let name = |tree: &str| repo_name(&format!("{root}/{tree}"));
        assert_eq!(name("t"), "main");
        assert_eq!(name("main"), "main");
        assert_eq!(name("b"), "bare");
        assert_eq!(name("none"), "none");
    }

    #[test]
    fn labels_of_a_task() {
        let task = Task {
            id: "0123456789ab".into(),
            repo: "r".into(),
            worktree: "w".into(),
            workspace: "/x/w".into(),
            config: "/x/w/.devcontainer/devcontainer.json".into(),
        };
        assert_eq!(
            task.id_labels(),
            [
                "devcontainer.local_folder=/x/w",
                "devcontainer.config_file=/x/w/.devcontainer/devcontainer.json",
                "dev.dcforge.task=0123456789ab"
            ]
        );
        assert_eq!(
            task.extra_labels(),
            [
                "dev.dcforge.task.repo=r",
                "dev.dcforge.task.workspace=/x/w",
                "dev.dcforge.task.config=/x/w/.devcontainer/devcontainer.json",
                "dev.dcforge.task.schema=2"
            ]
        );
        assert_eq!(task.labels().len(), 7);
        assert_eq!(task.name(), "r/w");
        assert_eq!(task.compose_project(), "r-w-01234567");
        assert_eq!(task.volume_prefix(), "dcforge-0123456789ab-");
        let main = Task {
            worktree: "r".into(),
            ..task
        };
        assert_eq!(main.compose_project(), "r-01234567");
    }

    #[test]
    fn lock_is_exclusive() {
        let task = Task {
            id: format!("test-{}", paths::unique_name()),
            repo: String::new(),
            worktree: String::new(),
            workspace: String::new(),
            config: String::new(),
        };
        let released = AtomicBool::new(false);
        let lock = task.lock().unwrap();
        std::thread::scope(|scope| {
            assert!(TaskLock::try_new(&task.id).unwrap().is_none());
            let waiting = scope.spawn(|| {
                let _lock = task.lock().unwrap();
                released.load(Ordering::SeqCst)
            });
            std::thread::sleep(Duration::from_millis(200));
            assert!(!waiting.is_finished());
            released.store(true, Ordering::SeqCst);
            drop(lock);
            assert!(waiting.join().unwrap());
        });
        let folder = bridge::run_dir().unwrap();
        std::fs::remove_file(format!("{folder}/locks/{}.lock", task.id)).unwrap();
    }
}
