//! Runs the commands of coding agents in the environments of tasks.
//!
//! A daemon on the host keeps `docker exec` processes ready. Its clients only need to write in one
//! folder, so they work in the sandboxes of agents.

mod claude;
mod client;
mod codex;
mod daemon;
pub mod place;
mod pool;
pub mod protocol;
mod session;
pub mod settings;

use crate::docker::Docker;
use crate::error::{Error, Result};
use crate::integrate::repos::Repo;
use crate::options::Args;
use crate::task::approval;
use crate::task::start::is_running;
use crate::{paths, worktree};
use protocol::Request;
pub use session::WORKSPACE_VARIABLE;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// The exit code if dcforge could not run the command.
pub const UNREACHABLE: u8 = 125;
/// The exit code if the repository does not use task environments.
pub const NOT_ENABLED: u8 = 126;

/// `dcforge bridge exec`. The text is for a shell.
pub fn run_exec(args: &Args, command: &[String]) -> ExitCode {
    let request = Request {
        version: client::VERSION.into(),
        cwd: paths::cwd(),
        command: command.join(" "),
        tty: client::has_terminal(),
        agent: false,
    };
    match client::run(&request) {
        Ok(finished) => {
            if let (Some(file), Some(cwd)) = (args.path("cwd-file"), finished.cwd) {
                if let Err(e) = std::fs::write(&file, cwd) {
                    eprintln!("dcforge: {}", Error::open(&e, &file));
                }
            }
            finished.code.into()
        }
        Err(e) => {
            eprintln!("dcforge: {e}");
            UNREACHABLE.into()
        }
    }
}

/// `dcforge bridge claude`.
pub fn run_claude(line: &str) -> ExitCode {
    claude::run(line)
}

/// `dcforge hook claude`.
pub fn run_claude_hook(event: &str, is_shared: bool) -> ExitCode {
    session::run_hook("claude", event, is_shared)
}

/// `dcforge bridge codex`.
pub fn run_codex(command: &str) -> ExitCode {
    codex::run(command)
}

/// `dcforge hook codex`.
pub fn run_codex_hook(is_shared: bool) -> ExitCode {
    session::run_codex_hook(is_shared)
}

/// Why the environment of the folder needs the user, who has to approve its configuration.
pub fn approval_hint(folder: &str, repo: &Repo) -> Option<String> {
    session::hint(folder, repo)
}

/// Approves the configuration of the folder if a user runs this at a terminal, and returns the
/// names of what belongs to it.
pub fn approve(folder: &str, repo: &Repo) -> Option<Vec<String>> {
    approval::is_user()
        .then(|| session::approve(folder, repo))
        .flatten()
}

/// The Docker that the environments of the repository use.
pub fn docker(repo: &Repo) -> Docker {
    daemon::docker(repo, None)
}

/// The folder with the configuration for commands in a folder.
pub fn configured_folder(folder: &str) -> String {
    let root = worktree::repository(folder).map(|(root, _)| root);
    daemon::configured_folder(folder, root.as_deref().unwrap_or(folder))
}

/// How commands get to an environment.
pub enum Channel {
    NotCreated,
    NotRunning,
    /// How long a command took that does nothing.
    Works(Duration),
}

/// Does not start the environment.
pub fn check_channel(folder: &str, repo: &Repo) -> Result<Channel> {
    let base = daemon::configured_folder(folder, &repo.root);
    let Some((_, container)) = daemon::find_container(&base, repo)? else {
        return Ok(Channel::NotCreated);
    };
    if !is_running(&container) {
        return Ok(Channel::NotRunning);
    }
    let request = Request {
        version: client::VERSION.into(),
        cwd: folder.to_owned(),
        command: "true".into(),
        tty: false,
        agent: false,
    };
    without_input();
    // The first one also prepares the others.
    client::run(&request)?;
    let started = Instant::now();
    let finished = client::run(&request)?;
    if finished.code != 0 {
        let text = format!(
            "A command that does nothing ended with the exit code {}.",
            finished.code
        );
        return Err(Error::described(text));
    }
    Ok(Channel::Works(started.elapsed()))
}

/// Commands that we start get no input.
fn without_input() {
    if let Ok(null) = File::open("/dev/null") {
        // SAFETY: Both are open.
        unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) };
    }
}

/// Starts the daemon for an agent outside of its sandbox, which could not do that.
pub fn ensure_daemon() -> Result<()> {
    client::ensure_daemon()
}

/// `dcforge daemon`.
pub fn run_daemon() -> ExitCode {
    daemon::serve()
}

/// For a command of an agent that does not run.
fn refuse(message: impl std::fmt::Display) -> ExitCode {
    let message = message.to_string();
    let message = message.trim_start_matches("dcforge: ");
    let missing = if message.contains("The command did not run.") {
        ""
    } else {
        "\nThe command did not run."
    };
    eprintln!("dcforge: {message}{missing}");
    UNREACHABLE.into()
}

/// Whether a sandbox can be the reason.
fn is_sandbox_error(e: &std::io::Error) -> bool {
    let codes = [libc::EPERM, libc::EROFS, libc::EACCES];
    e.raw_os_error().is_some_and(|code| codes.contains(&code))
}

/// The folder for what decides which commands run and where. Sandboxes of agents can't write to it.
pub fn config_dir() -> Result<String> {
    let given = |name| {
        std::env::var(name)
            .ok()
            .filter(|p: &String| p.starts_with('/'))
    };
    let folder = given("DCFORGE_CONFIG_DIR");
    let folder = folder.or_else(|| Some(format!("{}/.config/dcforge", given("HOME")?)));
    let error = || Error::described("HOME is not set, so there is no folder for the settings.");
    let folder = folder.ok_or_else(error)?;
    std::fs::create_dir_all(&folder).map_err(|e| Error::open(&e, &folder))?;
    Ok(folder)
}

/// Opens a file of `run_dir`, which is created if necessary. A sandbox could leave links there, and
/// these are not followed.
pub fn run_file(folder: Option<&str>, name: &str) -> Result<File> {
    let mut path = run_dir()?;
    if let Some(folder) = folder {
        path = format!("{path}/{folder}");
        own_folder(&path)?;
    }
    path = format!("{path}/{name}");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut opened = options.open(&path);
    let is_link = std::fs::symlink_metadata(&path).is_ok_and(|i| i.file_type().is_symlink());
    if opened.is_err() && is_link {
        std::fs::remove_file(&path)?;
        opened = options.open(&path);
    }
    let file = opened.map_err(|e| Error::open(&e, &path))?;
    if !file.metadata()?.is_file() {
        return Err(Error::described(format!(
            "'{path}' is not a file. Remove it."
        )));
    }
    Ok(file)
}

/// The folder for what is only needed while something runs. Sandboxes of agents can write to it, so
/// nothing in it decides what is allowed. Not in `TMPDIR`, which sandboxes change.
pub fn run_dir() -> Result<String> {
    let given = std::env::var("DCFORGE_RUN_DIR").ok();
    // SAFETY: Always succeeds.
    let user = unsafe { libc::geteuid() };
    let given = given.filter(|path| path.starts_with('/'));
    let path = given.unwrap_or_else(|| format!("/tmp/dcforge-{user}"));
    own_folder(&path)?;
    Ok(path)
}

/// Creates a folder that only we can use. All users can create folders in `/tmp`.
fn own_folder(path: &str) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        result => return Ok(result?),
    }
    let info = std::fs::symlink_metadata(path)?;
    // SAFETY: Always succeeds.
    let user = unsafe { libc::geteuid() };
    if info.is_dir() && info.uid() == user && info.permissions().mode() & 0o077 == 0 {
        return Ok(());
    }
    Err(Error::described(format!("'{path}' is not a folder that only you can use. Remove it, or set DCFORGE_RUN_DIR to another folder.")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;

    #[test]
    fn run_dir_refuses_foreign_folder() {
        let folder = BuildFolder::create().unwrap();
        let path = |name: &str| folder.0.join(name).to_str().unwrap().to_owned();
        let new = path("new");
        for _ in 0..2 {
            own_folder(&new).unwrap();
        }
        let mode = std::fs::metadata(&new).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::os::unix::fs::symlink(&new, path("link")).unwrap();
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(path("file"), "").unwrap();
        for name in ["link", "new", "file"] {
            let error = own_folder(&path(name)).unwrap_err();
            assert!(error.message.contains("DCFORGE_RUN_DIR"), "{error}");
        }
    }
}
