//! `dcforge daemon`: runs the requests of clients in the environments of tasks.
//!
//! It never runs anything of a request on the host, never reads a configuration in a workspace, and
//! never creates an environment: a client can be in a sandbox and the daemon is not.

use super::place::{self, place, Place, Side};
use super::pool::{self, Pool, Template};
use super::protocol::{
    input, is_closed, make_pipe, open_pipe, read_frame, reply, set_blocking, write_frame, Finished,
    Marks, Piece, Request,
};
use super::{client, config_dir, run_dir, run_file, session, NOT_ENABLED, UNREACHABLE};
use crate::docker::{self, Docker};
use crate::error::{Error, Result};
use crate::integrate::repos::{self, Enabled, Repo};
use crate::log::Log;
use crate::task::start::{self, is_dev_container, is_running, start_existing};
use crate::task::{protect, workspace, Task, TaskLock, TASK_LABEL, WORKSPACE_LABEL};
use crate::{exec, paths, worktree};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ExitCode, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// Ends without requests for this time.
const IDLE: Duration = Duration::from_secs(12 * 60 * 60);
/// Processes wait for the commands of a task for this time after the last one.
const KEEP_READY: Duration = Duration::from_secs(10 * 60);
/// Between TERM and KILL.
const GRACE: Duration = Duration::from_secs(2);

const CREATING: &str =
    "The task environment is still being created. The command did not run. Try again in a minute.";
const NO_ENVIRONMENT: &str = "This worktree has no task environment. The command did not run. Create it with 'dcforge task up'.";

/// The exit code and the reason if a command did not run.
type Refusal = (u8, String);

fn unreachable(e: impl std::fmt::Display) -> Refusal {
    (UNREACHABLE, format!("{e}\nThe command did not run."))
}

/// With what the command that failed said.
fn failed(e: impl Into<Error>) -> Refusal {
    let e = e.into();
    match e.output.trim() {
        "" => unreachable(e),
        output => unreachable(format!("{e}\n{output}")),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Daemon {
    /// By the folder of the task or of its repository.
    environments: Mutex<HashMap<String, Arc<Mutex<Environment>>>>,
    /// The requests that are not finished.
    running: AtomicUsize,
    log: Mutex<Option<File>>,
}

#[derive(Default)]
struct Environment {
    ready: Option<Ready>,
    identity: Option<Identity>,
    last_used: Option<Instant>,
}

/// A running container.
struct Ready {
    repo: Repo,
    task: Task,
    container: Value,
    docker: Arc<Docker>,
    pool: Arc<Pool>,
    terminal: Arc<Template>,
    guard: Option<protect::State>,
}

/// Who commits, as Git on the host has it.
struct Identity {
    time: Instant,
    config: Option<(u64, i64)>,
    values: Vec<(String, String)>,
}

pub fn serve() -> ExitCode {
    // In a sandbox it could not use Docker, but would keep others from starting.
    if !can_write_config() {
        return ExitCode::from(3);
    }
    match Daemon::default().serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dcforge: {e}");
            ExitCode::FAILURE
        }
    }
}

fn can_write_config() -> bool {
    let Ok(folder) = config_dir() else {
        return false;
    };
    let path = format!("{folder}/.{}", paths::unique_name());
    let is_written = std::fs::write(&path, "").is_ok();
    let _ = std::fs::remove_file(&path);
    is_written
}

/// The only daemon of the folder has it.
fn only_one() -> Result<Option<File>> {
    let started = Instant::now();
    // The last one can still be ending.
    while started.elapsed() < Duration::from_secs(3) {
        let mut file = run_file(None, "daemon.lock")?;
        // SAFETY: The file is open.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            file.rewind()?;
            file.set_len(0)?;
            file.write_all(format!("{} {}\n", client::VERSION, std::process::id()).as_bytes())?;
            return Ok(Some(file));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(None)
}

fn open_log() -> Option<File> {
    const MAX: u64 = 1 << 20;
    let mut file = run_file(None, "daemon.log").ok()?;
    if file.metadata().ok()?.len() > MAX {
        file.set_len(0).ok()?;
    }
    file.seek(std::io::SeekFrom::End(0)).ok()?;
    Some(file)
}

/// The folders of requests whose clients were killed at the wrong moment.
fn remove_old_requests(run: &str) {
    let entries = std::fs::read_dir(run).into_iter().flatten().flatten();
    for entry in entries {
        let is_request = entry.file_name().to_str().is_some_and(is_request_id);
        let modified = entry.metadata().and_then(|i| i.modified()).ok();
        let age = modified.and_then(|time| SystemTime::now().duration_since(time).ok());
        if is_request && age.is_some_and(|age| age > Duration::from_secs(3600)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn is_request_id(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Daemon {
    fn serve(self) -> Result<()> {
        let run = run_dir()?;
        let Some(lock_file) = only_one()? else {
            return Ok(());
        };
        *lock(&self.log) = open_log();
        remove_old_requests(&run);
        let path = format!("{run}/requests");
        if std::fs::symlink_metadata(&path).is_ok() {
            std::fs::remove_file(&path)?;
        }
        make_pipe(&path)?;
        // Also for writing, so that it does not end with the last client.
        let mut requests = open_pipe(&path, true, true)?;
        let own = requests.metadata()?.ino();
        let is_ours = || std::fs::symlink_metadata(&path).is_ok_and(|i| i.ino() == own);
        let daemon = Arc::new(self);
        let guarding = Arc::downgrade(&daemon);
        std::thread::spawn(move || {
            while let Some(daemon) = guarding.upgrade() {
                daemon.guard();
                drop(daemon);
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let mut last_request = Instant::now();
        let mut pending = Vec::new();
        let mut buffer = [0; 4096];
        let mut stops = false;
        while !stops && is_ours() && last_request.elapsed() < IDLE {
            wait_readable(&requests, 1000);
            while let Ok(count @ 1..) = requests.read(&mut buffer) {
                pending.extend_from_slice(&buffer[..count]);
            }
            while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<_> = pending.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line[..end]).into_owned();
                stops |= line == "stop";
                if is_request_id(&line) {
                    last_request = Instant::now();
                    let daemon = Arc::clone(&daemon);
                    let folder = format!("{run}/{line}");
                    daemon.running.fetch_add(1, Ordering::SeqCst);
                    std::thread::spawn(move || {
                        daemon.handle(&folder);
                        daemon.running.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            }
        }
        if is_ours() {
            let _ = std::fs::remove_file(&path);
        }
        drop((requests, lock_file)); // The next one can start.
        while daemon.running.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Protects the files of Git again, and ends what nobody used for some time.
    fn guard(&self) {
        let environments: Vec<_> = lock(&self.environments).values().cloned().collect();
        let sessions = session_folders();
        for environment in environments {
            // Those in use check it themselves.
            let Ok(mut environment) = environment.try_lock() else {
                continue;
            };
            let used = environment.last_used;
            let is_idle = used.map_or(true, |time| time.elapsed() > KEEP_READY);
            let Some(ready) = &mut environment.ready else {
                continue;
            };
            let folder = &ready.task.workspace;
            let has_session = sessions
                .iter()
                .any(|s| worktree::strip_folder(s, folder).is_some());
            if is_idle && !has_session {
                environment.ready = None;
                continue;
            }
            protect::check(&ready.docker, &ready.container, &mut ready.guard);
        }
    }

    fn write_log(&self, task: &str, started: Instant, code: u8) {
        let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let time = time.unwrap_or_default().as_secs();
        let duration = started.elapsed().as_millis();
        if let Some(file) = lock(&self.log).as_mut() {
            let _ = file.write_all(format!("{time} {task} {duration} ms {code}\n").as_bytes());
        }
    }

    fn handle(&self, folder: &str) {
        let started = Instant::now();
        let Some((mut from_client, to_client, request)) = accept(folder) else {
            return;
        };
        // The client only waits for a short time. If it does not send this, it said that the command
        // did not run.
        let mut size = None;
        loop {
            match read_frame(&mut from_client) {
                Ok(Some((input::GO, _))) => break,
                Ok(Some((input::SIZE, data))) => size = parse_size(&data),
                _ => return,
            }
        }
        let mut call = Call {
            from_client,
            to_client,
            task: "-".into(),
            error: String::new(),
            size,
        };
        let finished = self.execute(&request, &mut call);
        let finished = finished.unwrap_or_else(|(code, message)| {
            call.reply(reply::MESSAGE, message.as_bytes());
            Finished {
                code,
                ..Default::default()
            }
        });
        self.write_log(&call.task, started, finished.code);
        call.reply(reply::FINISHED, finished.to_json().as_bytes());
    }

    fn execute(&self, request: &Request, call: &mut Call) -> Result<Finished, Refusal> {
        if request.version != client::VERSION {
            let text = "Another version of dcforge is still running. Run 'dcforge doctor' in a terminal, or start a new session.";
            return Err(unreachable(text));
        }
        let cwd = std::fs::canonicalize(&request.cwd);
        let cwd = cwd.map_err(|e| unreachable(Error::open(&e, &request.cwd)))?;
        let cwd = cwd.to_string_lossy().into_owned();
        let repo = match repos::enabled(&cwd) {
            Enabled::Yes(repo) => repo,
            Enabled::Broken(text) => return Err(unreachable(text)),
            Enabled::No => {
                let text = format!("{cwd} is not in a repository that uses task environments. The command did not run.");
                return Err((NOT_ENABLED, text));
            }
        };
        let base = configured_folder(&cwd, &repo.root);
        let environment = {
            let mut environments = lock(&self.environments);
            Arc::clone(environments.entry(base.clone()).or_default())
        };
        if request.agent {
            let host = lock(&environment)
                .host_commands(&base, &repo)
                .map_err(failed)?;
            if !matches!(place(&request.command, &host), Place::One(Side::Container)) {
                return Ok(Finished {
                    host: Some(host),
                    ..Default::default()
                });
            }
        }
        let mut is_retry = false;
        loop {
            let started = {
                let mut environment = lock(&environment);
                if is_closed(&call.from_client, 0) {
                    return Err((UNREACHABLE, String::new()));
                }
                environment.start(&base, &repo, &cwd, request, call)?
            };
            match call.run(started)? {
                Some(finished) => return Ok(finished),
                // The container ended, and could have been created again.
                None if !is_retry => {
                    is_retry = true;
                    lock(&environment).ready = None;
                }
                None => return Err(unreachable(&call.error)),
            }
        }
    }
}

/// Opens what the client created, and reads the request.
fn accept(folder: &str) -> Option<(File, File, Request)> {
    let from_client = open_pipe(&format!("{folder}/in"), true, false).ok()?;
    set_blocking(&from_client).ok()?;
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(format!("{folder}/request.json")).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(1 << 26).read_to_string(&mut text).ok()?;
    let request = Request::parse(&text)?;
    let started = Instant::now();
    // The client opens it after it sent the request.
    while started.elapsed() < Duration::from_secs(2) && !is_closed(&from_client, 0) {
        match open_pipe(&format!("{folder}/out"), false, true) {
            Ok(to_client) => {
                set_blocking(&to_client).ok()?;
                return Some((from_client, to_client, request));
            }
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                std::thread::sleep(Duration::from_micros(200));
            }
            Err(_) => return None,
        }
    }
    None
}

fn wait_readable(file: &File, wait_ms: i32) {
    let mut poll = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: One valid entry.
    unsafe { libc::poll(&mut poll, 1, wait_ms) };
}

/// The folders of the sessions of agents.
fn session_folders() -> Vec<String> {
    let folder = run_dir().map(|run| format!("{run}/{}", session::FOLDER));
    let entries = folder.ok().and_then(|f| std::fs::read_dir(f).ok());
    let entries = entries.into_iter().flatten().flatten();
    let folder = |entry: std::fs::DirEntry| {
        let text = std::fs::read_to_string(entry.path()).ok()?;
        let session: Value = serde_json::from_str(&text).ok()?;
        session["cwd"].as_str().map(str::to_owned)
    };
    entries.filter_map(folder).collect()
}

/// The innermost folder with a configuration, else that of the repository. Only looks at names.
pub fn configured_folder(cwd: &str, root: &str) -> String {
    let names = [".devcontainer/devcontainer.json", ".devcontainer.json"];
    let folders = Path::new(cwd).ancestors();
    let mut folders = folders.take_while(|f| f.starts_with(root));
    let has_configuration = |folder: &&Path| names.iter().any(|name| folder.join(name).is_file());
    let folder = folders.find(has_configuration);
    folder.map_or_else(|| root.to_owned(), |f| f.to_string_lossy().into_owned())
}

/// The folder of the repository or worktree.
fn top_level(folder: &str) -> Option<String> {
    let mut folders = Path::new(folder).ancestors();
    let folder = folders.find(|f| f.join(".git").exists())?;
    Some(folder.to_string_lossy().into_owned())
}

/// Docker for the task. Its log is dropped, because it has commands.
pub fn docker(repo: &Repo, task: Option<&Task>) -> Docker {
    Docker {
        path: repo.docker_path.clone().unwrap_or_else(|| "docker".into()),
        args: Vec::new(),
        env: repo.docker_env(),
        cwd: task.map_or_else(|| "/".to_owned(), |t| t.workspace.clone()),
        log: Log::silent(),
        compose_path: "docker-compose".into(),
        compose_env_files: Vec::new(),
        compose_profiles: Vec::new(),
        compose: OnceLock::new(),
        podman: OnceLock::new(),
        task: task.map(|t| t.id.clone()),
    }
}

/// The dev container of the task for the folder, running ones first.
pub fn find_container(base: &str, repo: &Repo) -> Result<Option<(Task, Value)>> {
    let labels = [TASK_LABEL.to_owned(), WORKSPACE_LABEL.to_owned()];
    const ATTEMPTS: u32 = 5;
    let docker = docker(repo, None);
    let mut containers = docker.containers(&labels);
    for _ in 1..ATTEMPTS {
        // Others can remove a container at any time, which then can't be inspected.
        if containers.is_ok() {
            break;
        }
        containers = docker.containers(&labels);
    }
    let containers = containers?;
    let containers = containers.into_iter().filter(is_dev_container);
    let mut found: Vec<_> = containers
        .filter_map(|c| Some((Task::from_labels(&c["Config"]["Labels"])?, c)))
        .collect();
    if found.iter().any(|(task, _)| task.workspace == base) {
        found.retain(|(task, _)| task.workspace == base);
    } else {
        // A folder next to the one with the configuration.
        found.retain(|(task, _)| top_level(&task.workspace).as_ref() == Some(&repo.root));
        let first = found.first().map(|(task, _)| task.workspace.clone());
        if found
            .iter()
            .any(|(task, _)| Some(&task.workspace) != first.as_ref())
        {
            return Ok(None);
        }
    }
    let running = found.iter().position(|(_, c)| is_running(c));
    let index = running.unwrap_or(0);
    Ok((index < found.len()).then(|| found.swap_remove(index)))
}

/// Waits while somebody creates or changes the environment.
fn wait_for_lock(
    base: &str,
    repo: &Repo,
    client: &File,
) -> Result<(TaskLock, Option<(Task, Value)>), Refusal> {
    let wait = std::env::var("DCFORGE_WAIT")
        .ok()
        .and_then(|w| w.parse().ok());
    let wait = Duration::from_secs(wait.unwrap_or(90));
    let started = Instant::now();
    loop {
        let found = find_container(base, repo).map_err(failed)?;
        // Before there is a container, `up` has the lock of the default configuration.
        let id = found.as_ref().map(|(task, _)| task.id.clone());
        let id = id.or_else(|| Some(Task::resolve(base, None).ok()?.id));
        let id = id.ok_or_else(|| (UNREACHABLE, NO_ENVIRONMENT.to_owned()))?;
        if let Some(lock) = TaskLock::try_new(&id).map_err(failed)? {
            // It can have changed before we had the lock.
            return Ok((lock, find_container(base, repo).map_err(failed)?));
        }
        if started.elapsed() > wait {
            return Err((UNREACHABLE, CREATING.into()));
        }
        if is_closed(client, 200) {
            return Err((UNREACHABLE, String::new()));
        }
    }
}

/// A command that was sent to a container.
struct Started {
    child: Child,
    /// Our side of the terminal if it has one.
    terminal: Option<File>,
    mark: String,
    container: String,
    docker: Arc<Docker>,
    pool: Arc<Pool>,
}

impl Environment {
    /// Sends the command. If the container is not running, it is started first.
    fn start(
        &mut self,
        base: &str,
        repo: &Repo,
        cwd: &str,
        request: &Request,
        call: &mut Call,
    ) -> Result<Started, Refusal> {
        if self.ready.as_ref().is_some_and(|ready| ready.repo != *repo) {
            // It could be another Docker.
            self.ready = None;
        }
        for attempt in 0..2 {
            if self.ready.is_none() {
                self.connect(base, repo, call)?;
            }
            self.last_used = Some(Instant::now());
            let identity = self.identity(&repo.root);
            let Some(ready) = &mut self.ready else {
                continue;
            };
            call.task.clone_from(&ready.task.id);
            let warning = protect::check(&ready.docker, &ready.container, &mut ready.guard);
            if let Some(warning) = warning {
                call.reply(reply::MESSAGE, warning.as_bytes());
            }
            let mark = client::random_id().map_err(failed)?;
            let script = pool::script(&mark, cwd, &request.command, &identity);
            let started = if request.tty {
                start_in_terminal(&ready.terminal, &script, call.size)
            } else {
                ready.pool.run(&script).map(|child| (child, None))
            };
            match started {
                Ok((child, terminal)) => {
                    return Ok(Started {
                        child,
                        terminal,
                        mark,
                        container: docker::id(&ready.container).to_owned(),
                        docker: Arc::clone(&ready.docker),
                        pool: Arc::clone(&ready.pool),
                    });
                }
                Err(e) if attempt > 0 => return Err(unreachable(e)),
                // The container was stopped or removed.
                Err(_) => self.ready = None,
            }
        }
        Err(unreachable("The container does not run commands."))
    }

    /// What runs on the host, from when the container was created.
    fn host_commands(&self, base: &str, repo: &Repo) -> Result<Vec<String>> {
        let ready = self.ready.as_ref().filter(|ready| ready.repo == *repo);
        if let Some(ready) = ready {
            return Ok(place::host_commands_of(&ready.container));
        }
        let found = find_container(base, repo)?.map(|(_, container)| container);
        Ok(place::host_commands_of(&found.unwrap_or_default()))
    }

    fn connect(&mut self, base: &str, repo: &Repo, call: &mut Call) -> Result<(), Refusal> {
        let (_lock, found) = wait_for_lock(base, repo, &call.from_client)?;
        let (task, container) = found.ok_or_else(|| (UNREACHABLE, NO_ENVIRONMENT.to_owned()))?;
        workspace::check_schema(&container).map_err(failed)?;
        let docker = Arc::new(docker(repo, Some(&task)));
        let container = if is_running(&container) {
            container
        } else {
            start_existing(&task, &docker).map_err(failed)?
        };
        let options = start::container_options();
        let found = start::found(&task, container.clone());
        let (pool, terminal) = {
            let prepared = exec::prepare(found, &options, &docker).map_err(failed)?;
            let template = |tty: bool| {
                let command = prepared.target.command(&prepared.env, tty, &[]);
                Template::new(&command, &task.workspace)
            };
            (Pool::new(template(false)), template(true))
        };
        self.ready = Some(Ready {
            repo: repo.clone(),
            task,
            container,
            docker,
            pool: Arc::new(pool),
            terminal: Arc::new(terminal),
            guard: None,
        });
        Ok(())
    }

    /// For the environment of a command, as the container has no global configuration of Git.
    fn identity(&mut self, root: &str) -> Vec<(String, String)> {
        let config = worktree::repository(root).map(|(_, common)| format!("{common}/config"));
        let info = config.and_then(|c| std::fs::metadata(c).ok());
        let config = info.map(|i| (i.ino(), i.ctime_nsec() + i.ctime() * 1_000_000_000));
        let is_current = |known: &&Identity| {
            known.config == config && known.time.elapsed() < Duration::from_secs(60)
        };
        if let Some(known) = self.identity.as_ref().filter(is_current) {
            return known.values.clone();
        }
        let get = |name: &str| {
            let mut command = std::process::Command::new("git");
            command
                .args(["-C", root, "config", "--get", name])
                .stdin(Stdio::null());
            let output = command.output().ok().filter(|o| o.status.success())?;
            let value = String::from_utf8(output.stdout).ok()?;
            Some((name.to_owned(), value.strip_suffix('\n')?.to_owned()))
        };
        let values: Vec<_> = ["user.name", "user.email"]
            .into_iter()
            .filter_map(get)
            .collect();
        self.identity = Some(Identity {
            time: Instant::now(),
            config,
            values: values.clone(),
        });
        values
    }
}

fn open_terminal() -> std::io::Result<(File, OwnedFd)> {
    let (mut ours, mut inner) = (0, 0);
    // SAFETY: The descriptors are ours when it succeeds. The others are not necessary.
    unsafe {
        let (name, settings, size) = (
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if libc::openpty(&mut ours, &mut inner, name, settings, size) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(inner, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((File::from_raw_fd(ours), OwnedFd::from_raw_fd(inner)))
    }
}

fn start_in_terminal(
    template: &Template,
    script: &str,
    size: Option<(u16, u16)>,
) -> std::io::Result<(Child, Option<File>)> {
    let (ours, inner) = open_terminal()?;
    if let Some(size) = size {
        resize(&ours, size);
    }
    let mut command = template.command(script);
    command
        .stdin(inner.try_clone()?)
        .stdout(inner.try_clone()?)
        .stderr(inner);
    // SAFETY: Only calls functions that are safe there. Docker's client hears of a new size this way.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    Ok((command.spawn()?, Some(ours)))
}

fn parse_size(data: &[u8]) -> Option<(u16, u16)> {
    let &[a, b, c, d] = data else {
        return None;
    };
    Some((u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])))
}

fn resize(terminal: &File, (rows, columns): (u16, u16)) {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: The terminal is open and the pointer valid.
    unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &size) };
}

/// What happens while a command runs.
enum Event {
    /// Of stdout (0) or stderr (1).
    Piece(usize, Piece),
    End,
    Signal(i32),
    Size(u16, u16),
    /// The client ended.
    Gone,
}

/// The connection to a client.
struct Call {
    from_client: File,
    to_client: File,
    task: String,
    /// Why the container did not run the command.
    error: String,
    /// The rows and columns of the terminal.
    size: Option<(u16, u16)>,
}

impl Call {
    fn reply(&mut self, kind: u8, data: &[u8]) -> bool {
        data.is_empty() || write_frame(&mut self.to_client, kind, data).is_ok()
    }

    /// Waits for the end of the command. `None` if it did not start.
    fn run(&mut self, started: Started) -> Result<Option<Finished>, Refusal> {
        let Started {
            mut child,
            terminal,
            mark,
            container,
            docker,
            pool,
        } = started;
        let (events, received) = sync_channel(16);
        let mut open = 0;
        let mut read = |stream: Option<Box<dyn Read + Send>>, index: usize| {
            if let Some(stream) = stream {
                let (events, marks) = (events.clone(), Marks::new(&mark));
                std::thread::spawn(move || read_output(stream, index, marks, &events));
                open += 1;
            }
        };
        let stdin: Option<Box<dyn Write + Send>> = match &terminal {
            Some(terminal) => {
                let copy = || terminal.try_clone().map_err(failed);
                read(Some(Box::new(copy()?)), 0);
                Some(Box::new(copy()?))
            }
            None => {
                let (out, err) = (child.stdout.take(), child.stderr.take());
                read(out.map(|s| Box::new(s) as Box<dyn Read + Send>), 0);
                read(err.map(|s| Box::new(s) as Box<dyn Read + Send>), 1);
                child
                    .stdin
                    .take()
                    .map(|s| Box::new(s) as Box<dyn Write + Send>)
            }
        };
        let input = self.from_client.try_clone().map_err(failed)?;
        let is_terminal = terminal.is_some();
        // Another container needs the input if this one does not start the command.
        let start_input = Box::new(move || {
            std::thread::spawn(move || read_input(input, stdin, is_terminal, &events));
        });
        pool.fill();
        let running = Running {
            container,
            docker,
            pid: None,
            terminal,
            start_input: Some(start_input),
        };
        self.follow(running, child, &received, open)
    }

    fn follow(
        &mut self,
        mut running: Running,
        mut child: Child,
        events: &Receiver<Event>,
        mut open: usize,
    ) -> Result<Option<Finished>, Refusal> {
        let kinds = [reply::STDOUT, reply::STDERR];
        // What Docker says if it can't start the command.
        let mut before = Vec::new();
        let mut has_started = [false; 2];
        let mut finished = None;
        let mut kill_at: Option<Instant> = None;
        while open > 0 {
            let event = match kill_at {
                None if running.start_input.is_some() => {
                    let event = events.recv_timeout(Duration::from_millis(200));
                    if event.is_err() && is_closed(&self.from_client, 0) {
                        pool::end(child);
                        return Err((UNREACHABLE, String::new()));
                    }
                    if matches!(event, Err(RecvTimeoutError::Timeout)) {
                        continue;
                    }
                    event
                }
                None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(time) => events.recv_timeout(time.saturating_duration_since(Instant::now())),
            };
            match event {
                Ok(Event::Piece(index, Piece::Output(data))) => {
                    if !has_started[index] {
                        before.extend(data);
                    } else if !self.reply(kinds[index], &data) && kill_at.is_none() {
                        running.kill("TERM");
                        kill_at = Some(Instant::now() + GRACE);
                    }
                }
                Ok(Event::Piece(index, Piece::Mark(kind, text))) => match kind {
                    b'>' => {
                        has_started[index] = true;
                        running.pid = running.pid.or_else(|| text.parse().ok());
                        if let Some(start) = running.start_input.take_if(|_| index == 0) {
                            start();
                        }
                    }
                    b'!' => {
                        pool::end(child);
                        let text = "The folder does not exist in the task environment. The command did not run.";
                        return Err((UNREACHABLE, text.into()));
                    }
                    _ => {
                        if let Some((code, cwd)) = text.split_once(':') {
                            finished = Some(Finished {
                                code: code.parse().unwrap_or(UNREACHABLE),
                                cwd: Some(cwd.to_owned()).filter(|c| !c.is_empty()),
                                host: None,
                            });
                        }
                        open -= 1;
                    }
                },
                Ok(Event::End) => open -= 1,
                Ok(Event::Size(rows, columns)) => {
                    if let Some(terminal) = &running.terminal {
                        resize(terminal, (rows, columns));
                    }
                }
                Ok(Event::Signal(signal)) => {
                    let name = match signal {
                        libc::SIGINT => "INT",
                        libc::SIGHUP => "HUP",
                        _ => "TERM",
                    };
                    running.kill(name);
                    if signal != libc::SIGINT {
                        kill_at = kill_at.or(Some(Instant::now() + GRACE));
                    }
                }
                Ok(Event::Gone) => {
                    running.kill("TERM");
                    kill_at = kill_at.or(Some(Instant::now() + GRACE));
                }
                Err(RecvTimeoutError::Timeout) => {
                    running.kill("KILL");
                    // Also those of a container that does not react.
                    let _ = child.kill();
                    kill_at = Some(Instant::now() + Duration::from_secs(3600));
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Some(finished) = finished {
            pool::end(child);
            return Ok(Some(finished));
        }
        let status = child.wait().map_err(failed)?;
        if !has_started[0] {
            // The first time it is only that the container ended.
            let text = String::from_utf8_lossy(&before);
            self.error = format!("The container does not run commands. {}", text.trim());
            return Ok(None);
        }
        let signal = || 128 + status.signal().unwrap_or(0);
        let code = status.code().unwrap_or_else(signal);
        Ok(Some(Finished {
            code: u8::try_from(code).unwrap_or(UNREACHABLE),
            cwd: None,
            host: None,
        }))
    }
}

struct Running {
    container: String,
    docker: Arc<Docker>,
    /// In the container, where it also is the ID of the process group.
    pid: Option<u32>,
    terminal: Option<File>,
    /// Starts to read the input of the client.
    start_input: Option<Box<dyn FnOnce()>>,
}

impl Running {
    /// Sends a signal to all processes of the command.
    fn kill(&self, signal: &str) {
        let Some(pid) = self.pid else {
            return;
        };
        let script = format!("kill -{signal} -{pid}");
        let args = ["exec", "-u", "0", &self.container, "sh", "-c", &script];
        let mut command = self.docker.command();
        command.args(args).stdin(Stdio::null());
        command.stdout(Stdio::null()).stderr(Stdio::null());
        if let Ok(mut child) = command.spawn() {
            std::thread::spawn(move || child.wait());
        }
    }
}

fn read_output(
    mut stream: Box<dyn Read + Send>,
    index: usize,
    mut marks: Marks,
    events: &SyncSender<Event>,
) {
    let mut buffer = vec![0; 1 << 16];
    loop {
        let count = match stream.read(&mut buffer) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => break, // Terminals end with an error.
            Ok(count) => count,
        };
        for piece in marks.push(&buffer[..count]) {
            let is_end = matches!(piece, Piece::Mark(b':' | b'!', _));
            if events.send(Event::Piece(index, piece)).is_err() || is_end {
                return;
            }
        }
    }
    let rest = Piece::Output(marks.rest());
    let _ = events.send(Event::Piece(index, rest));
    let _ = events.send(Event::End);
}

/// Waits until there is room. It stays full if the client ended before that.
fn send_input(
    stdin: &SyncSender<Vec<u8>>,
    mut data: Vec<u8>,
    from_client: &File,
) -> Result<(), TrySendError<()>> {
    loop {
        match stdin.try_send(data) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(_)) => return Err(TrySendError::Disconnected(())),
            Err(TrySendError::Full(_)) if is_closed(from_client, 20) => {
                return Err(TrySendError::Full(()));
            }
            Err(TrySendError::Full(back)) => data = back,
        }
    }
}

/// Passes on the input of the client, and tells when that ends. Also if the command does not read.
fn read_input(
    from_client: File,
    stdin: Option<Box<dyn Write + Send>>,
    is_terminal: bool,
    events: &SyncSender<Event>,
) {
    let (sender, receiver) = sync_channel::<Vec<u8>>(16);
    if let Some(mut stdin) = stdin {
        std::thread::spawn(move || {
            for data in receiver {
                if stdin.write_all(&data).and_then(|()| stdin.flush()).is_err() {
                    return;
                }
            }
        });
    }
    let mut sender = Some(sender);
    let mut from_client = std::io::BufReader::new(from_client);
    while let Ok(Some((kind, data))) = read_frame(&mut from_client) {
        let event = match (kind, &data[..]) {
            (input::DATA, _) => {
                if let Some(stdin) = &sender {
                    match send_input(stdin, data, from_client.get_ref()) {
                        Ok(()) => {}
                        Err(TrySendError::Disconnected(())) => sender = None,
                        Err(TrySendError::Full(())) => break,
                    }
                }
                continue;
            }
            (input::END, _) => {
                if !is_terminal {
                    sender = None;
                }
                continue;
            }
            (input::SIGNAL, [signal]) => Event::Signal(i32::from(*signal)),
            (input::SIZE, data) => match parse_size(data) {
                Some((rows, columns)) => Event::Size(rows, columns),
                None => continue,
            },
            _ => continue,
        };
        if events.send(event).is_err() {
            return;
        }
    }
    let _ = events.send(Event::Gone);
}
