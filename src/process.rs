//! Running child processes and reporting their output and failures like upstream.

use crate::error::{Error, Result};
use crate::log::{Level, Log};
use std::io::{IsTerminal, Read};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;

/// The command line for messages, without line breaks and what follows them.
fn display(cmd: &Command) -> String {
    let args = std::iter::once(cmd.get_program()).chain(cmd.get_args());
    args.map(|a| a.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

fn log_text(cmd: &Command, log: &Log) -> String {
    // Before a part of a secret with several lines is removed.
    let text = log.mask(&display(cmd));
    let first_lines = text.split('\n').next().unwrap_or("");
    format!("Run: {first_lines}")
}

/// Checks the status of a command that has ended.
pub fn check(status: ExitStatus, message: &str, output: String) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    Err(Error {
        message: message.to_owned(),
        code: status.code(),
        signal: status.signal(),
        output,
        ..Default::default()
    })
}

fn spawn_error(cmd: &Command, e: std::io::Error) -> Error {
    let program = cmd.get_program().to_string_lossy();
    match e.kind() {
        std::io::ErrorKind::NotFound => Error::new(format!("spawn {program} ENOENT")),
        _ => Error::new(format!("spawn {program}: {e}")),
    }
}

/// Runs a command and returns its stdout. Stderr is part of the error if it fails.
pub fn capture(cmd: &mut Command, log: &Log) -> Result<String> {
    let text = log_text(cmd, log);
    let started = log.start(&text, Level::Debug);
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| spawn_error(cmd, e))?;
    log.stop(&text, started, Level::Debug);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    check(
        output.status,
        &format!("Command failed: {}", display(cmd)),
        stderr,
    )?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What happens to the output of a command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Print {
    /// Written as it comes, directly to the terminal if there is one.
    Continuous,
    /// Only returned.
    Off,
}

/// Decodes UTF-8 that can be split anywhere between chunks.
#[derive(Default)]
struct Decoder(Vec<u8>);

impl Decoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.0.extend_from_slice(bytes);
        let keep = match std::str::from_utf8(&self.0) {
            Err(e) if e.error_len().is_none() => self.0.len() - e.valid_up_to(),
            _ => 0,
        };
        let rest = self.0.split_off(self.0.len() - keep);
        let text = String::from_utf8_lossy(&self.0).into_owned();
        self.0 = rest;
        text
    }
}

/// Sends the chunks read from a stream until it ends.
pub fn read_chunks(
    mut stream: impl Read + Send + 'static,
    send: impl Fn(String) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut decoder = Decoder::default();
        let mut buffer = [0; 8192];
        while let Ok(n @ 1..) = stream.read(&mut buffer) {
            let text = decoder.push(&buffer[..n]);
            if !text.is_empty() {
                send(text);
            }
        }
        if !decoder.0.is_empty() {
            send(String::from_utf8_lossy(&decoder.0).into_owned());
        }
    })
}

/// Runs a command, merging stdout and stderr, and returns the output unless it went to the terminal.
pub fn stream(cmd: &mut Command, log: &Log, print: Print, message: &str) -> Result<String> {
    let text = log_text(cmd, log);
    let started = log.start(&text, Level::Debug);
    let mut output = String::new();
    let status = if print == Print::Continuous && log.passes_through() {
        // Our stdout only gets the result.
        let stderr = std::io::stderr().as_fd().try_clone_to_owned()?;
        cmd.stdout(stderr)
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| spawn_error(cmd, e))?
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| spawn_error(cmd, e))?;
        let (sender, receiver) = mpsc::channel();
        let sender2 = sender.clone();
        let threads = [
            read_chunks(child.stdout.take().unwrap(), move |t| drop(sender.send(t))),
            read_chunks(child.stderr.take().unwrap(), move |t| drop(sender2.send(t))),
        ];
        let mut pending = String::new();
        for chunk in receiver {
            output.push_str(&chunk);
            if print == Print::Continuous {
                pending.push_str(&chunk);
                // The start of a secret waits for the rest.
                let rest = pending.split_off(pending.len() - log.secret_start(&pending));
                if !pending.is_empty() {
                    log.raw(&pending);
                }
                pending = rest;
            }
        }
        if !pending.is_empty() {
            log.raw(&pending);
        }
        threads.into_iter().for_each(|t| drop(t.join()));
        child.wait()?
    };
    log.stop(&text, started, Level::Debug);
    check(status, message, output.clone()).map_err(|e| Error {
        output_shown: print == Print::Continuous,
        ..e
    })?;
    Ok(output)
}

/// Runs a command without input, showing its output.
pub fn show(cmd: &mut Command, log: &Log) -> Result<()> {
    let message = format!("Command failed: {}", display(cmd));
    stream(cmd.stdin(Stdio::null()), log, Print::Continuous, &message).map(drop)
}

pub fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

/// Replaces our stdin by an empty one, for the programs that we start.
pub fn take_stdin() -> std::io::Result<OwnedFd> {
    let stdin = std::io::stdin().as_fd().try_clone_to_owned()?;
    restore_stdin(std::fs::File::open("/dev/null")?.into())?;
    Ok(stdin)
}

pub fn restore_stdin(stdin: OwnedFd) -> std::io::Result<()> {
    // SAFETY: Both are open, and it only changes what file descriptor 0 refers to.
    if unsafe { libc::dup2(stdin.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

static CHILD: AtomicI32 = AtomicI32::new(0);

/// For a program that we wait for and clean up after. A terminal sends signals of the keyboard to
/// the program too, and the others are forwarded.
pub fn outlive_signals(child: i32) {
    extern "C" fn forward(signal: i32) {
        // SAFETY: Can be used in signal handlers.
        unsafe { libc::kill(CHILD.load(Ordering::SeqCst), signal) };
    }
    extern "C" fn nothing(_: i32) {}
    CHILD.store(child, Ordering::SeqCst);
    let forward = forward as extern "C" fn(i32) as libc::sighandler_t;
    let nothing = nothing as extern "C" fn(i32) as libc::sighandler_t;
    let handlers = [
        (libc::SIGTERM, forward),
        (libc::SIGHUP, forward),
        (libc::SIGINT, nothing),
        (libc::SIGQUIT, nothing),
    ];
    for (signal, handler) in handlers {
        // SAFETY: The handlers only use functions that are safe there.
        unsafe {
            if libc::signal(signal, handler) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN); // For example with nohup.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Format;

    #[test]
    fn decodes_split_characters() {
        let mut d = Decoder::default();
        let bytes = "a␄b".as_bytes();
        assert_eq!(d.push(&bytes[..2]), "a");
        assert_eq!(d.push(&bytes[2..3]), "");
        assert_eq!(d.push(&bytes[3..]), "␄b");
        assert_eq!(d.push(b"\xffx"), "\u{fffd}x");
    }

    #[test]
    fn reports_failures() {
        let log = Log::new(Level::Error, Format::Text, vec![]);
        let mut cmd = Command::new("sh");
        let err = stream(cmd.args(["-c", "echo out; exit 3"]), &log, Print::Off, "m").unwrap_err();
        assert_eq!(
            (err.code, err.output.as_str(), err.message.as_str()),
            (Some(3), "out\n", "m")
        );
        let err = capture(&mut Command::new("/nonexistent-cmd"), &log).unwrap_err();
        assert_eq!(err.message, "spawn /nonexistent-cmd ENOENT");
        let err = capture(Command::new("sh").args(["-c", "kill -9 $$"]), &log).unwrap_err();
        assert_eq!((err.code, err.signal), (None, Some(9)));
    }
}
