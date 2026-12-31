//! `docker exec` processes that wait for a command, because starting one takes most of the time.

use super::protocol::quote;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// How many wait for commands.
const SIZE: usize = 3;

/// Runs `$1` with bash if the container has it. The process stays the same.
const LAUNCH: &str = "command -v bash >/dev/null 2>&1 && exec bash -c \"$1\" bash\neval \"$1\"";

/// Reads the number of lines and then a script, and runs that. What follows is its input, so it
/// must not read ahead like `head` could.
const STUB: &str = r#"read -r n || exit 0
s=
while [ "$n" -gt 0 ]; do
IFS= read -r l || exit 0
s="$s$l
"
n=$((n-1))
done
unset n l
eval "$s""#;

/// The command line for `docker exec`, up to the program in the container.
pub struct Template {
    program: OsString,
    args: Vec<OsString>,
    /// Those without a value are removed.
    env: Vec<(OsString, Option<OsString>)>,
    cwd: String,
}

impl Template {
    pub fn new(command: &Command, cwd: &str) -> Self {
        let env = command.get_envs();
        let env = env.map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)));
        Template {
            program: command.get_program().to_owned(),
            args: command.get_args().map(ToOwned::to_owned).collect(),
            env: env.collect(),
            cwd: cwd.to_owned(),
        }
    }

    /// Runs the script in the container.
    pub fn command(&self, script: &str) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .args(["sh", "-c", LAUNCH, "sh", script]);
        for (name, value) in &self.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command.current_dir(&self.cwd);
        command
    }
}

pub struct Pool {
    template: Template,
    ready: Mutex<VecDeque<Child>>,
}

impl Pool {
    pub fn new(template: Template) -> Self {
        let pool = Pool {
            template,
            ready: Mutex::default(),
        };
        pool.fill();
        pool
    }

    /// Starts new ones for those that were taken.
    pub fn fill(&self) {
        let Ok(mut ready) = self.ready.lock() else {
            return;
        };
        while ready.len() < SIZE {
            let Ok(child) = self.spawn() else {
                return;
            };
            ready.push_back(child);
        }
    }

    fn spawn(&self) -> std::io::Result<Child> {
        let mut command = self.template.command(STUB);
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn()
    }

    /// Starts the script. An error if the container does not run anymore, as those that wait then
    /// end.
    pub fn run(&self, script: &str) -> std::io::Result<Child> {
        let waiting = self.ready.lock().ok().and_then(|mut r| r.pop_front());
        let mut child = match waiting {
            Some(child) => child,
            None => self.spawn()?,
        };
        if child.try_wait()?.is_some() {
            return Err(std::io::ErrorKind::NotConnected.into());
        }
        let script = script.trim_end_matches('\n');
        let text = format!("{}\n{script}\n", script.split('\n').count());
        let written = match &mut child.stdin {
            Some(stdin) => stdin.write_all(text.as_bytes()),
            None => Err(std::io::ErrorKind::NotConnected.into()),
        };
        if let Err(e) = written {
            end(child);
            return Err(e);
        }
        Ok(child)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Ok(ready) = self.ready.get_mut() {
            ready.drain(..).for_each(end);
        }
    }
}

/// Ends the client. The process in the container ends with its input, if it still waits.
pub fn end(mut child: Child) {
    drop(child.stdin.take());
    let _ = child.kill();
    let _ = child.wait();
}

/// The script for a command. It prints marks, see `Marks`: `>` with its process ID when it starts,
/// `:` with the exit code and the folder when it ends, and `!` if the folder does not exist.
pub fn script(mark: &str, cwd: &str, command: &str, identity: &[(String, String)]) -> String {
    let mut text = format!(
        "unset s\nprintf '\\0%s>%s\\0' {mark} $$\nprintf '\\0%s>\\0' {mark} >&2\n\
         cd -- {} 2>/dev/null || {{ printf '\\0%s!\\0' {mark}; exit 125; }}\n",
        quote(cwd)
    );
    if !identity.is_empty() {
        text += "dcforge_n=${GIT_CONFIG_COUNT:-0}\n";
        for (key, value) in identity {
            text += &format!(
                "export \"GIT_CONFIG_KEY_$dcforge_n=\"{} \"GIT_CONFIG_VALUE_$dcforge_n=\"{}\n\
                 dcforge_n=$((dcforge_n+1))\n",
                quote(key),
                quote(value)
            );
        }
        text += "export GIT_CONFIG_COUNT=$dcforge_n\nunset dcforge_n\n";
    }
    text + &format!(
        "{{ :; eval {}; }}\ndcforge_r=$?\nprintf '\\0%s:%s:%s\\0' {mark} $dcforge_r \"$(pwd -P)\"\n\
         printf '\\0%s:\\0' {mark} >&2\nexit $dcforge_r",
        quote(command)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::protocol::{Marks, Piece};

    /// What a command prints, and its marks.
    fn run(shell: &str, command: &str, input: &str) -> (String, Vec<(u8, String)>, i32) {
        let script = script("m1", "/", command, &[("user.name".into(), "a'b".into())]);
        let lines = script.split('\n').count();
        let mut child = Command::new(shell);
        child.args(["-c", STUB]).env("GIT_CONFIG_COUNT", "2");
        child.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = child.stderr(Stdio::null()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{lines}\n{script}\n{input}").as_bytes())
            .unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        let mut marks = Marks::new("m1");
        let (mut text, mut found) = (Vec::new(), Vec::new());
        for piece in marks.push(&output.stdout) {
            match piece {
                Piece::Output(data) => text.extend(data),
                Piece::Mark(kind, value) => found.push((kind, value)),
            }
        }
        text.extend(marks.rest());
        let code = output.status.code().unwrap_or(-1);
        (String::from_utf8(text).unwrap(), found, code)
    }

    #[test]
    fn runs_scripts() {
        for shell in ["sh", "bash"] {
            let command = "echo 'it'\\''s'\ncat <<'X'\n  \\n $HOME\nX\n(exit 4)";
            let (output, marks, code) = run(shell, command, "");
            assert_eq!(output, "it's\n  \\n $HOME\n");
            assert_eq!(marks[0].0, b'>');
            assert_eq!((marks[1].clone(), code), ((b':', "4:/".into()), 4));
            let (output, _, _) = run(shell, "echo $?; cat; cd usr", "one\ntwo");
            assert_eq!(output, "0\none\ntwo");
            let command = "echo $GIT_CONFIG_COUNT $GIT_CONFIG_KEY_2 $GIT_CONFIG_VALUE_2 ${s-x}";
            let (output, marks, _) = run(shell, command, "");
            assert_eq!(output, "3 user.name a'b x\n");
            assert_eq!(marks.len(), 2);
            let (output, marks, code) = run(shell, "cd usr; echo x; exit 9", "");
            assert_eq!((output.as_str(), marks.len(), code), ("x\n", 1, 9));
        }
    }
}
