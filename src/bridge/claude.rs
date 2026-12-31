//! The commands of Claude Code, which runs everything through the program in
//! `CLAUDE_CODE_SHELL_PREFIX`: the commands of the model, hooks, the status line and MCP servers.

use super::place::{place, Place, Side, AGENT_VARIABLE};
use super::protocol::{quote, Request};
use super::{client, session, UNREACHABLE};
use crate::integrate::repos::{Enabled, Repo};
use crate::{paths, worktree};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::SystemTime;

const TOOL: &str = "claude";
const UNKNOWN: &str = "This version of Claude Code calls the shell in a way that dcforge does not know. The command did not run. Update dcforge.";
const BLOCKED: &str = "Claude Code's sandbox blocks the task environment. The command did not run. Run 'dcforge integrate claude' again.";
/// Before the command, and after it.
const BEFORE: &str = " && eval ";
const NO_INPUT: &str = " < /dev/null";
const AFTER: &str = " && pwd -P >| ";

#[derive(Debug)]
pub enum Call {
    /// A command of the model.
    Bash(Bash),
    /// A hook, the status line or an MCP server.
    Other,
    /// Maybe a command of the model.
    Unknown,
}

#[derive(Debug)]
pub struct Bash {
    pub command: String,
    /// The name of the user's shell.
    pub shell: String,
    /// Where Claude Code expects the new folder, if the command succeeds.
    pub cwd_file: String,
    /// What is before the command, up to and with `eval`.
    head: String,
    no_input: bool,
}

/// Recognizes `source <snapshot> … && eval <word> [< /dev/null] && pwd -P >| <file>`.
pub fn parse(line: &str) -> Call {
    if let Some(bash) = parse_bash(line) {
        return Call::Bash(bash);
    }
    if line.contains("shell-snapshots/") || line.contains("pwd -P >|") {
        return Call::Unknown;
    }
    Call::Other
}

fn parse_bash(line: &str) -> Option<Bash> {
    let (snapshot, _) = word(line.strip_prefix("source ")?)?;
    let shell = shell_name(&snapshot)?;
    // What is before the command can have the same text, but not with all of the end.
    line.match_indices(BEFORE).find_map(|(start, _)| {
        let start = start + BEFORE.len();
        let (command, rest) = word(&line[start..])?;
        let without_input = rest.strip_prefix(NO_INPUT);
        let (cwd_file, rest) = word(without_input.unwrap_or(rest).strip_prefix(AFTER)?)?;
        rest.is_empty().then(|| Bash {
            command,
            shell: shell.to_owned(),
            cwd_file,
            head: line[..start].to_owned(),
            no_input: without_input.is_some(),
        })
    })
}

/// From the name of the file with the user's functions and aliases.
fn shell_name(snapshot: &str) -> Option<&str> {
    let (_, name) = snapshot.rsplit_once("/shell-snapshots/snapshot-")?;
    let (shell, _) = name.split_once('-')?;
    let is_name = !shell.is_empty() && shell.bytes().all(|b| b.is_ascii_alphanumeric());
    is_name.then_some(shell)
}

/// The first word without its quotes, and what is after it. None if the shell would change it.
fn word(text: &str) -> Option<(String, &str)> {
    let mut word = String::new();
    let mut quote = None;
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.push(c),
            (Some(_), '$' | '`') => return None,
            (Some(_), '\\') => match chars.next()?.1 {
                '\n' => {}
                c if "$`\"\\".contains(c) => word.push(c),
                c => word.extend(['\\', c]),
            },
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => quote = Some(c),
            (None, '\\') => word.push(chars.next()?.1),
            (None, c) if c.is_whitespace() => {
                return (at > 0).then(|| (word, &text[at..]));
            }
            (None, c) if "$`;&|<>()*?[]{}~#!=".contains(c) => return None,
            (None, c) => word.push(c),
        }
    }
    (quote.is_none() && !text.is_empty()).then_some((word, ""))
}

fn stay(old: &str, new: &str) -> (String, Option<String>) {
    let text = format!("dcforge: The folder stays {old}. {new} is only in the container.");
    (old.to_owned(), Some(text))
}

/// What Claude Code gets as its new folder.
pub fn next_cwd(old: &str, new: Option<&str>, workspace: &str) -> (String, Option<String>) {
    match new {
        Some(new) if worktree::strip_folder(new, workspace).is_none() => stay(old, new),
        new => (new.unwrap_or(old).to_owned(), None),
    }
}

/// The shell that Claude Code would use without us.
fn original_shell(name: &str, own: Option<String>, users: Option<String>) -> String {
    let is_it =
        |path: &String| !path.is_empty() && (name.is_empty() || paths::basename(path) == name);
    let known = [own, users].into_iter().flatten().find(is_it);
    let default = || {
        let name = if name.is_empty() { "sh" } else { name };
        let path = format!("/bin/{name}");
        if Path::new(&path).exists() {
            path
        } else {
            name.to_owned()
        }
    };
    known.unwrap_or_else(default)
}

fn shell(name: &str) -> String {
    let variable = |name| std::env::var(name).ok();
    original_shell(name, variable("CLAUDE_CODE_SHELL"), variable("SHELL"))
}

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

/// As if we were not there.
fn run_as_before(shell: &str, line: &str) -> ExitCode {
    let e = Command::new(shell).args(["-c", line]).exec();
    refuse(format!("'{shell}' can't be started: {e}"))
}

/// `dcforge bridge claude`.
pub fn run(line: &str) -> ExitCode {
    let call = parse(line);
    if matches!(call, Call::Other) {
        return run_as_before("/bin/sh", line);
    }
    let cwd = paths::cwd();
    let repo = match session::enabled(&cwd, TOOL) {
        Enabled::Yes(repo) => repo,
        Enabled::Broken(text) => return refuse(text),
        Enabled::No => {
            let id = std::env::var("CLAUDE_CODE_SESSION_ID").unwrap_or_default();
            if let Some(workspace) = session::left_workspace(TOOL, &id, &cwd) {
                return refuse(format!("{cwd} is outside of the repository of this session, {workspace}. The command did not run. Go back with 'cd {}'.", quote(&workspace)));
            }
            let name = match &call {
                Call::Bash(bash) => &bash.shell,
                _ => line
                    .split_whitespace()
                    .nth(1)
                    .and_then(shell_name)
                    .unwrap_or(""),
            };
            return run_as_before(&shell(name), line);
        }
    };
    let Call::Bash(bash) = call else {
        return refuse(UNKNOWN);
    };
    let mut runner = Runner { bash, repo, cwd };
    runner.run()
}

struct Runner {
    bash: Bash,
    repo: Repo,
    /// Where the next part runs.
    cwd: String,
}

/// How a part ended, and in which folder.
struct Ended {
    code: u8,
    cwd: Option<String>,
}

impl Runner {
    fn run(&mut self) -> ExitCode {
        if self.bash.no_input {
            if let Ok(null) = std::fs::File::open("/dev/null") {
                // SAFETY: Both are open.
                unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) };
            }
        }
        let command = self.bash.command.clone();
        // Commands of dcforge itself also have to work without an environment.
        if matches!(place(&command, &[]), Place::One(Side::Host)) {
            return self.run_parts(vec![(Side::Host, "", command)]);
        }
        let request = Request {
            agent: true,
            ..self.request(&command)
        };
        let finished = match client::run(&request) {
            Ok(finished) => finished,
            Err(e) => return refuse(explain(&e)),
        };
        let Some(host) = finished.host else {
            return self.finish(finished.code, finished.cwd.as_deref());
        };
        match place(&command, &host) {
            Place::One(side) => self.run_parts(vec![(side, "", command)]),
            Place::Parts(parts) => {
                let parts = parts.into_iter().map(|p| (p.side, p.joint, p.text));
                self.run_parts(parts.collect())
            }
            Place::Refuse(text) => refuse(text),
        }
    }

    fn request(&self, command: &str) -> Request {
        Request {
            version: client::VERSION.into(),
            cwd: self.cwd.clone(),
            command: command.to_owned(),
            tty: false,
            agent: false,
        }
    }

    fn run_parts(&mut self, parts: Vec<(Side, &'static str, String)>) -> ExitCode {
        let mut code = 0;
        let mut new = None;
        for (index, (side, joint, text)) in parts.iter().enumerate() {
            let is_skipped = match *joint {
                "&&" => code != 0,
                "||" => code == 0,
                _ => false,
            };
            if is_skipped {
                continue;
            }
            if let Some(folder) = new.as_deref().filter(|new| !self.has_folder(new)) {
                // It must not run in another folder than the one it is for.
                eprintln!(
                    "dcforge: {folder} is not in the workspace, so the rest did not run: {text}"
                );
                return UNREACHABLE.into();
            }
            self.cwd = new.take().unwrap_or_else(|| self.cwd.clone());
            let ended = match side {
                Side::Host => self.run_on_host(text),
                Side::Container => client::run(&self.request(text))
                    .map(|f| Ended {
                        code: f.code,
                        cwd: f.cwd,
                    })
                    .map_err(|e| explain(&e)),
            };
            match ended {
                Ok(ended) => (code, new) = (ended.code, ended.cwd),
                Err(e) if index == 0 => return refuse(e),
                Err(e) => {
                    eprintln!("dcforge: {e}\nThis is about '{text}'. What is before it did run.");
                    return UNREACHABLE.into();
                }
            }
        }
        self.finish(code, new.as_deref())
    }

    fn has_folder(&self, folder: &str) -> bool {
        worktree::strip_folder(folder, &self.repo.root).is_some() && Path::new(folder).is_dir()
    }

    /// Tells Claude Code the folder.
    fn finish(&self, code: u8, new: Option<&str>) -> ExitCode {
        let file = &self.bash.cwd_file;
        if code != 0 {
            // Like without us.
            let _ = std::fs::remove_file(file);
            return code.into();
        }
        let (cwd, message) = match new {
            // For example in a volume.
            Some(new) if !Path::new(new).is_dir() => stay(&self.cwd, new),
            new => next_cwd(&self.cwd, new, &self.repo.root),
        };
        if let Some(message) = message {
            eprintln!("{message}");
        }
        if let Err(e) = std::fs::write(file, format!("{cwd}\n")) {
            eprintln!("dcforge: Claude Code does not get the new folder: {e}");
        }
        code.into()
    }

    /// In the user's shell with its aliases and variables, like without us.
    fn run_on_host(&self, text: &str) -> std::result::Result<Ended, String> {
        let Bash {
            head,
            cwd_file,
            no_input,
            ..
        } = &self.bash;
        let input = if *no_input { NO_INPUT } else { "" };
        let line = format!(
            "{head}{}{input}; dcforge_code=$?; pwd -P >| {}; exit $dcforge_code",
            quote(text),
            quote(cwd_file)
        );
        let git = GitFiles::new(&self.repo.common_dir);
        let shell = shell(&self.bash.shell);
        let mut command = Command::new(&shell);
        command.args(["-c", &line]).current_dir(&self.cwd);
        let status = command.env(AGENT_VARIABLE, "1").status();
        let status = status.map_err(|e| format!("'{shell}' can't be started: {e}"))?;
        if cfg!(target_os = "macos") && git != GitFiles::new(&self.repo.common_dir) {
            self.wait_for_git();
        }
        let signal = || 128 + status.signal().unwrap_or(0);
        let cwd = std::fs::read_to_string(cwd_file).ok();
        let _ = std::fs::remove_file(cwd_file);
        Ok(Ended {
            code: status.code().unwrap_or_else(signal) as u8,
            cwd: cwd.map(|cwd| cwd.trim_end_matches('\n').to_owned()),
        })
    }

    /// Containers on a Mac see new files of the host a bit later.
    fn wait_for_git(&self) {
        let sum = format!(
            "cat {} {} 2>/dev/null | cksum",
            quote(&format!("{}/config", self.repo.common_dir)),
            quote(&format!("{}/packed-refs", self.repo.common_dir))
        );
        let output = Command::new("/bin/sh").args(["-c", &sum]).output();
        let Ok(sum_here) = output.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()) else {
            return;
        };
        let script = format!(
            "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do [ \"$({sum})\" = {} ] && break; sleep 0.1; done",
            quote(sum_here.trim_end())
        );
        // Without an environment nobody has to see it.
        let _ = client::run(&self.request(&script));
    }
}

fn explain(e: &crate::error::Error) -> String {
    if e.message == client::BLOCKED {
        return BLOCKED.into();
    }
    e.to_string()
}

/// The files of Git that containers have single links to.
#[derive(PartialEq)]
struct GitFiles([Option<(u64, SystemTime)>; 2]);

impl GitFiles {
    fn new(common_dir: &str) -> Self {
        GitFiles(["config", "packed-refs"].map(|name| {
            let info = std::fs::metadata(format!("{common_dir}/{name}")).ok()?;
            Some((info.len(), info.modified().ok()?))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line for a command, as Claude Code quotes it.
    fn line(shell: &str, more: &str, word: &str, cwd_file: &str) -> String {
        format!("source /home/u/.claude/shell-snapshots/snapshot-{shell}-1767-ab12.sh 2>/dev/null || true && {more}eval {word} < /dev/null && pwd -P >| {cwd_file}")
    }

    fn bash(line: &str) -> Bash {
        match parse(line) {
            Call::Bash(bash) => bash,
            other => panic!("{other:?}: {line}"),
        }
    }

    #[test]
    fn parses_calls() {
        const FILE: &str = "/tmp/claude-1a2b-cwd";
        let zsh = "\\builtin setopt NO_EXTENDED_GLOB NO_EQUALS 2>/dev/null || true && ";
        let guard = "{ \\builtin unalias -- 'which'; \\builtin unset -f -- 'which'; } >/dev/null 2>&1 || true && { { \\builtin test -x '/home/u/a b/rm' && PATH=\"/bin:${PATH-}\"; } 2>/dev/null || :; } && ";
        let sandbox = "export TMPDIR=/tmp/claude && ";
        let session = "export A='it is'\nexport B=\"$A && eval 'x' < /dev/null\"\n && ";
        let calls = [
            ("zsh", zsh, "'echo hi && ls'", FILE, "echo hi && ls"),
            ("bash", "", "pwd", FILE, "pwd"),
            (
                "zsh",
                zsh,
                r#"'echo '"'"'a  b'"'"' "$X"'"#,
                FILE,
                "echo 'a  b' \"$X\"",
            ),
            ("bash", "", r"'echo '\''a'\'''", FILE, "echo 'a'"),
            (
                "bash",
                "",
                r#""echo \"a\" 'b' \$X \n""#,
                FILE,
                r#"echo "a" 'b' $X \n"#,
            ),
            ("zsh", guard, "'line 1\nline 2'", FILE, "line 1\nline 2"),
            ("zsh", sandbox, "'ls'", "/tmp/claude/cwd-a3b5", "ls"),
            ("bash", session, "'make x'", FILE, "make x"),
            // The command itself looks like the end of a line.
            (
                "bash",
                "",
                r#"'a && eval '"'"'b'"'"' < /dev/null && pwd -P >| /tmp/c'"#,
                FILE,
                "a && eval 'b' < /dev/null && pwd -P >| /tmp/c",
            ),
        ];
        for (shell, more, word, cwd_file, command) in calls {
            let line = line(shell, more, word, cwd_file);
            let bash = bash(&line);
            assert_eq!(bash.command, command, "{line}");
            assert_eq!((bash.shell.as_str(), bash.no_input), (shell, true));
            assert_eq!(bash.cwd_file, cwd_file);
            assert_eq!(
                format!("{}{word}", bash.head),
                line.split(" < /dev/null && pwd -P >| /tmp/cl")
                    .next()
                    .unwrap()
            );
        }
        let line = line("zsh", "", "'x'", "'/tmp/a b/cwd-1'").replace(" < /dev/null", "");
        let bash = bash(&line);
        assert_eq!(
            (bash.cwd_file.as_str(), bash.no_input),
            ("/tmp/a b/cwd-1", false)
        );
    }

    #[test]
    fn unknown_calls() {
        let good = line("zsh", "", "'ls'", "/tmp/claude-1a2b-cwd");
        let unknown = [
            good.replace("eval ", ""),
            good.replace("pwd -P >|", "pwd >"),
            format!("{good} && true"),
            good.replace("/snapshot-zsh-", "/other-"),
            good.replace("'ls'", "\"$(ls)\""),
            good.replace("'ls'", "ls -l"),
            good.replace("source ", ". "),
            "eval 'ls' && pwd -P >| /tmp/claude-1a2b-cwd".into(),
        ];
        for line in unknown {
            assert!(matches!(parse(&line), Call::Unknown), "{line}");
        }
        for line in ["echo hi", "npx some-mcp --x 'y'", ""] {
            assert!(matches!(parse(line), Call::Other), "{line}");
        }
    }

    #[test]
    fn cwd_stays_in_workspace() {
        let next = |new| next_cwd("/w/a", new, "/w");
        let (cwd, message) = next(Some("/tmp"));
        assert_eq!(cwd, "/w/a");
        assert_eq!(
            message.unwrap(),
            "dcforge: The folder stays /w/a. /tmp is only in the container."
        );
        assert_eq!(next(Some("/w/b")), ("/w/b".into(), None));
        assert_eq!(next(Some("/w")), ("/w".into(), None));
        assert_eq!(next(None), ("/w/a".into(), None));
        assert!(next(Some("/w2")).1.is_some());
    }

    #[test]
    fn finds_shell() {
        let shell = |name, own: Option<&str>, users: Option<&str>| {
            original_shell(name, own.map(str::to_owned), users.map(str::to_owned))
        };
        assert_eq!(shell("bash", Some("/o/bash"), Some("/bin/zsh")), "/o/bash");
        assert_eq!(shell("zsh", Some("/o/bash"), Some("/x/zsh")), "/x/zsh");
        assert_eq!(shell("bash", None, Some("/x/zsh")), "/bin/bash");
        assert_eq!(shell("none", None, Some("/x/zsh")), "none");
        // Without a name it is the one that Claude Code would use.
        assert_eq!(shell("", None, Some("/x/zsh")), "/x/zsh");
        assert_eq!(shell("", None, None), "/bin/sh");
    }
}
