//! The side of the channel that agents start for each command. It works in their sandboxes.

use super::protocol::{
    input, make_pipe, open_pipe, read_frame, reply, write_frame, Finished, Request,
};
use super::{is_sandbox_error, run_dir, UNREACHABLE};
use crate::error::{Error, Result};
use std::fs::File;
use std::io::{ErrorKind, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The version of the program, for the daemon that is still running after an update.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// How long the daemon can take to open the output.
const PATIENCE: Duration = Duration::from_secs(2);

/// For all agents.
pub const BLOCKED: &str =
    "The sandbox blocks the task environment. The command did not run. Run 'dcforge integrate' again in a terminal.";

fn unreachable(reason: impl std::fmt::Display) -> Error {
    Error::new(format!(
        "The task environment can't be reached: {reason}. The command did not run."
    ))
}

fn io_error(e: &std::io::Error) -> Error {
    if is_sandbox_error(e) {
        return Error::new(BLOCKED);
    }
    unreachable(e)
}

/// The version of the daemon that runs.
fn daemon_version(run: &str) -> Option<String> {
    let text = std::fs::read_to_string(format!("{run}/daemon.lock")).ok()?;
    text.split_whitespace().next().map(str::to_owned)
}

/// The pipe for requests if a daemon reads it.
fn connect(run: &str) -> std::io::Result<Option<File>> {
    match open_pipe(&format!("{run}/requests"), false, true) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) || e.kind() == ErrorKind::NotFound => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Starts the daemon if there is none of this version. Fails in a sandbox.
pub fn ensure_daemon() -> Result<()> {
    let run = run_dir()?;
    if let Some(mut requests) = connect(&run).map_err(|e| io_error(&e))? {
        if daemon_version(&run).as_deref() == Some(VERSION) {
            return Ok(());
        }
        // It finishes what it does.
        let _ = requests.write_all(b"stop\n");
    }
    let program = std::env::current_exe()?;
    let mut command = Command::new(program);
    command.arg("daemon").current_dir("/");
    command.stdin(Stdio::null()).stdout(Stdio::null());
    command.stderr(Stdio::null());
    for (name, _) in std::env::vars_os() {
        // For another repository than those of the requests.
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    // SAFETY: Only calls a function that is safe there.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(unreachable)?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        let is_ready = connect(&run).map_err(|e| io_error(&e))?.is_some();
        if is_ready && daemon_version(&run).as_deref() == Some(VERSION) {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(unreachable(
                    "It is not running, and can't be started from a sandbox",
                ));
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(unreachable("The daemon did not start"))
}

/// The folder of a request, until both sides have opened what is in it.
struct Folder(String);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn random_id() -> std::io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .concat())
}

/// Runs it in the environment of the task that `cwd` is in, with our input and output.
///
/// With an error the command did not run, and nothing was printed.
pub fn run(request: &Request) -> Result<Finished> {
    let run = run_dir()?;
    let mut requests = match connect(&run).map_err(|e| io_error(&e))? {
        Some(requests) => requests,
        None => {
            ensure_daemon()?;
            let requests = connect(&run).map_err(|e| io_error(&e))?;
            requests.ok_or_else(|| unreachable("The daemon ended"))?
        }
    };
    let (to_daemon, from_daemon) = send(&run, &mut requests, request).map_err(|e| io_error(&e))?;
    let from_daemon = from_daemon.ok_or_else(|| unreachable("The daemon does not answer"))?;
    Ok(transfer(request.tty, to_daemon, from_daemon))
}

/// What runs on the host for the environment that the folder is in.
pub fn host_commands(cwd: &str) -> Result<Vec<String>> {
    let request = Request {
        version: VERSION.into(),
        cwd: cwd.to_owned(),
        // It never runs in the container, so the answer is only the list.
        command: "dcforge doctor".into(),
        tty: false,
        agent: true,
    };
    let finished = run(&request)?;
    let error = || unreachable("The daemon did not say what runs on this computer");
    finished.host.ok_or_else(error)
}

/// Sends the request and returns the pipes, without that of the output if nobody writes to it.
fn send(
    run: &str,
    requests: &mut File,
    request: &Request,
) -> std::io::Result<(File, Option<File>)> {
    let id = random_id()?;
    let folder = Folder(format!("{run}/{id}"));
    std::fs::DirBuilder::new().mode(0o700).create(&folder.0)?;
    let path = |name: &str| format!("{}/{name}", folder.0);
    make_pipe(&path("in"))?;
    make_pipe(&path("out"))?;
    std::fs::write(path("request.json"), request.to_json())?;
    // Also for reading, so that it opens before the daemon does. That sees its end when we end.
    let mut to_daemon = open_pipe(&path("in"), true, true)?;
    requests.write_all(format!("{id}\n").as_bytes())?;
    let (sender, receiver) = mpsc::channel();
    let out = path("out");
    std::thread::spawn(move || {
        // Waits until the daemon opens it.
        let _ = sender.send(File::open(out));
    });
    let Ok(from_daemon) = receiver.recv_timeout(PATIENCE) else {
        return Ok((to_daemon, None));
    };
    if let Some(size) = terminal_size().filter(|_| request.tty) {
        write_frame(&mut to_daemon, input::SIZE, &size)?;
    }
    write_frame(&mut to_daemon, input::GO, b"")?;
    Ok((to_daemon, Some(from_daemon?)))
}

/// Where the handler writes the signals.
static SIGNALS: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: i32) {
    let byte = [signal as u8];
    // SAFETY: The function can be used in signal handlers.
    unsafe { libc::write(SIGNALS.load(Ordering::SeqCst), byte.as_ptr().cast(), 1) };
}

/// Forwards signals until it is dropped.
struct Handlers {
    previous: Vec<(i32, libc::sighandler_t)>,
    pipe: [i32; 2],
}

impl Handlers {
    fn install(tty: bool) -> std::io::Result<Self> {
        let mut pipe = [0; 2];
        // SAFETY: There is room for two.
        if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        SIGNALS.store(pipe[1], Ordering::SeqCst);
        let mut signals = vec![libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
        if tty {
            signals.push(libc::SIGWINCH);
        }
        let handler = on_signal as extern "C" fn(i32) as libc::sighandler_t;
        let install = |signal: i32| {
            // SAFETY: The handler only uses functions that are safe there.
            let previous = unsafe { libc::signal(signal, handler) };
            if previous == libc::SIG_IGN && signal == libc::SIGHUP {
                // SAFETY: As before. For example with nohup.
                unsafe { libc::signal(signal, libc::SIG_IGN) };
            }
            (signal, previous)
        };
        Ok(Handlers {
            previous: signals.into_iter().map(install).collect(),
            pipe,
        })
    }

    /// Ends the thread that reads the signals.
    fn stop(&self) {
        // SAFETY: The pipe is open.
        unsafe { libc::write(self.pipe[1], [0u8].as_ptr().cast(), 1) };
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        for (signal, previous) in &self.previous {
            // SAFETY: These are the handlers from before.
            unsafe { libc::signal(*signal, *previous) };
        }
        // SAFETY: Nobody uses them anymore.
        unsafe {
            libc::close(self.pipe[0]);
            libc::close(self.pipe[1]);
        }
    }
}

/// The terminal passes everything on, until it is dropped.
struct RawTerminal(libc::termios);

impl RawTerminal {
    fn new() -> Option<Self> {
        // SAFETY: A terminal's settings are plain data, and the pointers are valid.
        unsafe {
            let mut settings: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut settings) != 0 {
                return None;
            }
            let mut raw = settings;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw);
            Some(RawTerminal(settings))
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // SAFETY: These are the settings from before.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &self.0) };
    }
}

fn terminal_size() -> Option<Vec<u8>> {
    // SAFETY: The size is plain data, and the pointer is valid.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        let failed = libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) != 0;
        (!failed).then_some(size)?
    };
    let numbers = [size.ws_row.to_be_bytes(), size.ws_col.to_be_bytes()];
    Some(numbers.concat())
}

pub fn has_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Passes on everything until the command ends.
fn transfer(tty: bool, to_daemon: File, from_daemon: File) -> Finished {
    let raw = tty.then(RawTerminal::new).flatten();
    let handlers = Handlers::install(tty);
    let signals = handlers.as_ref().map_or(-1, |h| h.pipe[0]);
    let input = std::thread::spawn(move || forward_input(to_daemon, signals));
    let finished = print_output(from_daemon);
    if let Ok(handlers) = &handlers {
        handlers.stop();
        // It has the pipe that tells the daemon that we are there.
        let _ = input.join();
    }
    drop(raw);
    finished
}

fn print_output(from_daemon: File) -> Finished {
    let failed = |code: u8| Finished {
        code,
        ..Default::default()
    };
    let mut from_daemon = std::io::BufReader::new(from_daemon);
    loop {
        let (kind, data) = match read_frame(&mut from_daemon) {
            Ok(Some(frame)) => frame,
            Ok(None) | Err(_) => {
                eprintln!("dcforge: The connection to the task environment ended. It is not known whether the command finished.");
                return failed(UNREACHABLE);
            }
        };
        let written = match kind {
            reply::STDOUT => {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(&data).and_then(|()| stdout.flush())
            }
            reply::STDERR => std::io::stderr().write_all(&data),
            reply::MESSAGE => {
                eprintln!("dcforge: {}", String::from_utf8_lossy(&data));
                Ok(())
            }
            reply::FINISHED => {
                return Finished::parse(&data).unwrap_or_else(|| failed(UNREACHABLE));
            }
            _ => Ok(()),
        };
        if written.is_err() {
            // Nobody wants the output anymore, like for `head`. The daemon ends the command.
            return failed(128 + libc::SIGPIPE as u8);
        }
    }
}

/// Sends our input, the signals and the size of the terminal. Ends with the signal 0.
fn forward_input(mut to_daemon: File, signals: i32) {
    const STDIN: i32 = libc::STDIN_FILENO;
    let mut pending = Vec::new();
    let mut has_input = true;
    let mut give_up: Option<(Instant, u8)> = None;
    loop {
        while !pending.is_empty() {
            match to_daemon.write(&pending) {
                Ok(count) => drop(pending.drain(..count)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break, // It is full.
            }
        }
        if let Some((_, code)) = give_up.filter(|(time, _)| *time < Instant::now()) {
            if !pending.is_empty() {
                // The command does not read, so the daemon only sees that we end.
                std::process::exit(code.into());
            }
        }
        let reads_input = has_input && pending.len() < 1 << 16;
        // SAFETY: The sets are plain data, and the descriptors are open and small.
        let (ready_input, ready_signal) = unsafe {
            let (mut read, mut write): (libc::fd_set, libc::fd_set) = std::mem::zeroed();
            if signals >= 0 {
                libc::FD_SET(signals, &mut read);
            }
            if reads_input {
                libc::FD_SET(STDIN, &mut read);
            }
            let fd = to_daemon.as_raw_fd();
            if !pending.is_empty() {
                libc::FD_SET(fd, &mut write);
            }
            let mut time = libc::timeval {
                tv_sec: 1,
                tv_usec: 0,
            };
            let count = signals.max(fd).max(STDIN) + 1;
            let none = std::ptr::null_mut();
            if libc::select(count, &mut read, &mut write, none, &mut time) < 0 {
                if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                // Our input is closed.
                if has_input {
                    has_input = false;
                    let _ = write_frame(&mut pending, input::END, b"");
                    continue;
                }
                return;
            }
            (
                reads_input && libc::FD_ISSET(STDIN, &read),
                signals >= 0 && libc::FD_ISSET(signals, &read),
            )
        };
        let mut buffer = [0; 16384];
        let mut read = |fd: i32| {
            // SAFETY: The buffer has that size.
            let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            buffer[..usize::try_from(count).unwrap_or(0)].to_vec()
        };
        if ready_signal {
            for signal in read(signals) {
                match i32::from(signal) {
                    0 => return,
                    libc::SIGWINCH => {
                        if let Some(size) = terminal_size() {
                            let _ = write_frame(&mut pending, input::SIZE, &size);
                        }
                    }
                    _ => {
                        let _ = write_frame(&mut pending, input::SIGNAL, &[signal]);
                        give_up = Some((Instant::now() + Duration::from_secs(1), 128 + signal));
                    }
                }
            }
        }
        if ready_input {
            let data = read(STDIN);
            has_input = !data.is_empty();
            let kind = if has_input { input::DATA } else { input::END };
            let _ = write_frame(&mut pending, kind, &data);
        }
    }
}
