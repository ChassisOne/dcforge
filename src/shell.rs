//! A shell in the container that commands are sent to, which is much faster than a `docker exec`
//! for each. Ported from upstream's `shellServer.ts`.

use crate::error::{Error, Result};
use crate::log::{Level, Log};
use crate::process::read_chunks;
use std::io::Write;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};

/// Separates the output of the commands.
const EOT: char = '\u{2404}';

pub struct Shell {
    child: Child,
    stdin: ChildStdin,
    stdout: Receiver<String>,
    stderr: Receiver<String>,
    log: Log,
}

fn segments(stream: impl std::io::Read + Send + 'static) -> Receiver<String> {
    let (sender, receiver) = channel();
    let pending = std::cell::RefCell::new(String::new());
    read_chunks(stream, move |chunk| {
        let mut pending = pending.borrow_mut();
        pending.push_str(&chunk);
        while let Some(i) = pending.find(EOT) {
            let rest = pending.split_off(i + EOT.len_utf8());
            pending.truncate(i);
            let _ = sender.send(std::mem::replace(&mut *pending, rest));
        }
    });
    receiver
}

impl Shell {
    /// Starts with a command that runs `/bin/sh`.
    pub fn launch(cmd: &mut Command, log: &Log) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        Ok(Shell {
            stdin: child.stdin.take().unwrap(),
            stdout: segments(child.stdout.take().unwrap()),
            stderr: segments(child.stderr.take().unwrap()),
            child,
            log: log.clone(),
        })
    }

    /// Runs a command and returns its stdout, or an error if it fails.
    pub fn exec(&mut self, cmd: &str) -> Result<String> {
        self.exec_logged(cmd, Level::Trace)
    }

    /// Also logs the output with the given level.
    pub fn exec_logged(&mut self, cmd: &str, level: Level) -> Result<String> {
        let text = format!("Run in container: {}", cmd.split('\n').next().unwrap_or(""));
        let started = self.log.start(&text, level.min(Level::Debug));
        let script = format!("echo -n {EOT}; ( {cmd} ); echo -n {EOT}$?{EOT}; echo -n {EOT} >&2\n");
        let result = self.stdin.write_all(script.as_bytes()).ok().and_then(|()| {
            self.stdout.recv().ok()?;
            Some((
                self.stdout.recv().ok()?,
                self.stdout.recv().ok()?,
                self.stderr.recv().ok()?,
            ))
        });
        let Some((stdout, code, stderr)) = result else {
            let status = self.child.wait()?;
            return Err(Error::new(format!("Shell server terminated ({status})")));
        };
        for text in [&stdout, &stderr] {
            if !text.is_empty() {
                self.log.write(text, level);
            }
        }
        self.log.stop(&text, started, level.min(Level::Debug));
        match code.trim().parse().unwrap_or(0) {
            0 => Ok(stdout),
            code => Err(Error {
                message: format!("Command in container failed: {cmd}"),
                code: Some(code),
                output: stderr,
                ..Default::default()
            }),
        }
    }

    pub fn succeeds(&mut self, cmd: &str) -> bool {
        self.exec(cmd).is_ok()
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // Only ends the client; the shell in the container ends when its stdin is closed.
        let _ = self.stdin.write_all(b"exit\n");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn escape_regex(s: &str) -> String {
    let special = |c| ".*+?^${}()|[]\\".contains(c);
    s.chars()
        .flat_map(|c| special(c).then_some('\\').into_iter().chain([c]))
        .collect()
}

/// A command that prints the user's entry in the user database.
pub fn passwd_command(user: &str) -> String {
    let quoted = user.replace('\\', "\\\\").replace('\'', "\\'");
    let pattern = escape_regex(user).replace('\'', "\\'");
    // The leading space avoids an arithmetic expansion.
    format!(
        " (command -v getent >/dev/null 2>&1 && getent passwd '{quoted}' || \
         grep -E '^{pattern}|^[^:]*:[^:]*:{pattern}:' /etc/passwd || true)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Format;

    #[test]
    fn runs_commands() {
        // `echo -n` is not portable to the `sh` of macOS.
        let log = Log::new(Level::Error, Format::Text, vec![]);
        let mut shell = Shell::launch(&mut Command::new("bash"), &log).unwrap();
        assert_eq!(shell.exec("echo a; echo b").unwrap(), "a\nb\n");
        let err = shell.exec("echo e >&2; exit 4").unwrap_err();
        assert_eq!((err.code, err.output.as_str()), (Some(4), "e\n"));
        assert!(shell.succeeds("cat <<'X'\nx\nX\n"));
        shell.stdin.write_all(b"exit 3\n").unwrap();
        assert!(shell
            .exec("echo a")
            .unwrap_err()
            .message
            .starts_with("Shell server terminated"));
    }

    #[test]
    fn escapes_user_names() {
        assert_eq!(escape_regex("a.b$"), "a\\.b\\$");
    }
}
