//! Repositories that use task environments only as long as an agent of `dcforge task run` runs.
//!
//! Each has a file in `config_dir()`, where sandboxes of agents can't write, that is locked until
//! the process ends. A process ID would not help, as processes in sandboxes can't see ours.

use super::repos::Repo;
use crate::bridge::settings;
use crate::error::{Error, Result};
use crate::paths;
use serde_json::Value;
use std::fs::File;
use std::os::fd::AsRawFd;

const FOLDER: &str = "sessions";

/// Ends when it is dropped, or with the process.
pub struct Session {
    /// Without the extension.
    path: String,
    _lock: File,
}

impl Session {
    pub fn start(config_dir: &str, repo: &Repo) -> Result<Self> {
        let folder = format!("{config_dir}/{FOLDER}");
        std::fs::create_dir_all(&folder).map_err(|e| Error::open(&e, &folder))?;
        for path in files(&folder).filter(|path| !is_locked(path)) {
            remove(path.trim_end_matches(".json"));
        }
        let path = format!("{folder}/{}", paths::unique_name());
        let mut session = repo.to_json();
        session["root"] = repo.root.clone().into();
        session["commonDir"] = repo.common_dir.clone().into();
        // Others only see it when it is locked.
        let new = format!("{path}.new");
        settings::write(&new, "session", session)?;
        let lock = File::open(&new).map_err(|e| Error::open(&e, &new))?;
        flock(&lock, libc::LOCK_EX)?;
        std::fs::rename(&new, format!("{path}.json")).map_err(|e| Error::open(&e, &new))?;
        Ok(Session { path, _lock: lock })
    }

    /// Writes a file for the agent, which is removed with the session.
    pub fn write_settings(&self, value: &Value) -> Result<String> {
        let path = settings_path(&self.path);
        paths::write_new(path.as_ref(), format!("{value:#}\n").as_bytes(), 0o600)?;
        Ok(path)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        remove(&self.path);
    }
}

fn settings_path(path: &str) -> String {
    format!("{path}.settings")
}

fn remove(path: &str) {
    let _ = std::fs::remove_file(settings_path(path));
    let _ = std::fs::remove_file(format!("{path}.json"));
}

fn files(folder: &str) -> impl Iterator<Item = String> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let paths = entries.map(|entry| entry.path().to_string_lossy().into_owned());
    paths.filter(|path| path.ends_with(".json"))
}

fn flock(file: &File, operation: i32) -> std::io::Result<()> {
    // SAFETY: The file is open.
    match unsafe { libc::flock(file.as_raw_fd(), operation) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Whether its process still runs. If that is not known, it is safer to think so.
fn is_locked(path: &str) -> bool {
    match File::open(path) {
        Ok(file) => flock(&file, libc::LOCK_SH | libc::LOCK_NB).is_err(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// The repository of the sessions that run in a folder, with the tools of all of them.
pub fn find(config_dir: &str, root: &str, common_dir: &str) -> Option<Repo> {
    let read = |path: String| {
        let value = settings::read(&path).ok()??;
        let session = &value["session"];
        let is_here = session["root"] == *root && session["commonDir"] == *common_dir;
        (is_here && is_locked(&path)).then(|| Repo::from_json(root, common_dir, session))
    };
    let sessions = files(&format!("{config_dir}/{FOLDER}")).filter_map(read);
    sessions.reduce(|mut repo, other| {
        repo.add_tools(&other.tools);
        repo
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use serde_json::json;

    #[test]
    fn sessions_end() {
        let folder = BuildFolder::create().unwrap();
        let config = folder.0.to_str().unwrap();
        let repo = |tool: &str| Repo {
            root: "/w".into(),
            common_dir: "/r/.git".into(),
            tools: vec![tool.into()],
            docker_path: Some("podman".into()),
            ..Repo::default()
        };
        let find = |root: &str| find(config, root, "/r/.git");
        assert_eq!(find("/w"), None);
        let claude = Session::start(config, &repo("claude")).unwrap();
        assert_eq!(find("/w"), Some(repo("claude")));
        assert_eq!(find("/other"), None);
        let settings = claude.write_settings(&json!({"a": 1})).unwrap();
        let codex = Session::start(config, &repo("codex")).unwrap();
        let mut tools = find("/w").unwrap().tools;
        tools.sort();
        assert_eq!(tools, ["claude", "codex"]);
        drop(claude);
        assert_eq!(find("/w"), Some(repo("codex")));
        assert!(!std::path::Path::new(&settings).exists());
        drop(codex);
        assert_eq!(find("/w"), None);
    }

    #[test]
    fn removes_sessions_of_killed_processes() {
        let folder = BuildFolder::create().unwrap();
        let config = folder.0.to_str().unwrap();
        let old = folder.0.join(FOLDER);
        std::fs::create_dir(&old).unwrap();
        let text = json!({"version": 1, "session": {"root": "/w", "commonDir": "/r/.git", "tools": ["claude"]}});
        std::fs::write(old.join("1.json"), text.to_string()).unwrap();
        std::fs::write(old.join("1.settings"), "{}").unwrap();
        assert_eq!(find(config, "/w", "/r/.git"), None);
        let session = Session::start(config, &Repo::default()).unwrap();
        assert_eq!(std::fs::read_dir(&old).unwrap().count(), 1);
        drop(session);
        assert_eq!(std::fs::read_dir(&old).unwrap().count(), 0);
    }
}
