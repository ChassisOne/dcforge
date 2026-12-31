//! `dcforge integrate codex`: the hooks of the user for Codex, and those of a team.

use super::edit::{self, Change};
use super::Trust;
use crate::bridge::protocol::quote;
use crate::error::Result;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const TRUST: &str = "Start codex and trust the two hooks of dcforge with /hooks. Until then Codex runs commands on this computer.";

pub struct Codex {
    /// With the settings of the user.
    pub folder: String,
    /// What the hooks run.
    pub script: String,
    pub run_dir: String,
    /// To ask Codex what it trusts.
    pub program: String,
}

/// The hooks with this command. They have to be the last ones, because Codex remembers what the user
/// trusts by the position.
pub fn hooks(command: &str) -> Vec<(&'static str, Value)> {
    let hook = json!({"type": "command", "command": command, "timeout": 60});
    vec![
        ("hooks.SessionStart[]", json!({"hooks": [hook]})),
        (
            "hooks.PreToolUse[]",
            json!({"matcher": "Bash", "hooks": [hook]}),
        ),
    ]
}

/// The command for a hook. Codex uses the shell of the user, which can be any.
pub fn command(script: &str) -> String {
    format!("/bin/sh -c {}", quote(script))
}

impl Codex {
    pub fn file(&self) -> String {
        format!("{}/hooks.json", self.folder)
    }

    fn command(&self) -> String {
        command(&self.script)
    }

    pub fn changes(&self, backup: &str) -> Result<Vec<Change>> {
        edit::plan(&self.file(), hooks(&self.command()), backup)
    }

    /// Whether Codex runs our hooks. None if it does not say that.
    pub fn is_trusted(&self, cwd: &str) -> Option<bool> {
        let answer = self.ask("hooks/list", json!({"cwds": [cwd]}))?;
        let folders = answer["data"].as_array()?;
        let hooks = folders.iter().filter_map(|f| f["hooks"].as_array());
        let command = self.command();
        let ours = hooks.flatten().filter(|h| h["command"] == command.as_str());
        let is_trusted = |h: &&Value| h["trustStatus"] == "trusted" && h["enabled"] != false;
        Some(ours.filter(is_trusted).count() >= 2)
    }

    /// One request to the server of Codex.
    fn ask(&self, method: &str, params: Value) -> Option<Value> {
        let mut command = Command::new(&self.program);
        command.arg("app-server").env("CODEX_HOME", &self.folder);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.stderr(Stdio::null()).spawn().ok()?;
        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let client = json!({"name": "dcforge", "version": env!("CARGO_PKG_VERSION")});
        let requests = [
            json!({"id": 1, "method": "initialize", "params": {"clientInfo": client}}),
            json!({"method": "initialized"}),
            json!({"id": 2, "method": method, "params": params}),
        ];
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let lines = BufReader::new(stdout).lines().map_while(|line| line.ok());
            let answers = lines.filter_map(|line| serde_json::from_str::<Value>(&line).ok());
            for answer in answers.filter(|a| a["id"] == 2) {
                let _ = sender.send(answer["result"].clone());
            }
        });
        let sent = requests.iter().all(|r| writeln!(stdin, "{r}").is_ok());
        let answer = sent.then(|| receiver.recv_timeout(Duration::from_secs(10)));
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        answer?.ok()
    }

    pub fn trust(&self, cwd: &str) -> Trust {
        match self.is_trusted(cwd) {
            Some(true) => Trust::Yes,
            Some(false) => Trust::No(TRUST.to_owned()),
            None => Trust::Unknown(format!("It is not known whether Codex trusts the hooks, because '{} app-server' does not say it. {TRUST}", self.program)),
        }
    }

    /// What only the user can do.
    pub fn next_steps(&self, cwd: &str) -> Vec<String> {
        let trust = match self.trust(cwd) {
            Trust::Yes => None,
            Trust::No(step) | Trust::Unknown(step) => Some(step),
        };
        trust.into_iter().chain(self.sandbox_steps()).collect()
    }

    /// What keeps commands in the sandbox from reaching the environment.
    pub fn sandbox_steps(&self) -> Vec<String> {
        let mut steps = Vec::new();
        let file = format!("{}/config.toml", self.folder);
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let has = |name: &str, value: &str| {
            text.lines()
                .filter_map(|line| line.split_once('='))
                .any(|(n, v)| {
                    let v = v.split('#').next().unwrap_or_default();
                    n.trim() == name && v.trim().trim_matches('"') == value
                })
        };
        // Only 'writable_roots' has paths in quotes that are the folder itself.
        let is_added = text
            .lines()
            .map(|line| line.split('#').next().unwrap_or_default())
            .any(|line| {
                ['"', '\'']
                    .iter()
                    .any(|q| line.contains(&format!("{q}{}{q}", self.run_dir)))
            });
        let is_in_tmp = self.run_dir.starts_with("/tmp/") && !has("exclude_slash_tmp", "true");
        if !is_in_tmp && !is_added {
            steps.push(format!("Add '{}' to 'writable_roots' in the section 'sandbox_workspace_write' of '{file}'. Else the sandbox of Codex blocks the task environment.", self.run_dir));
        }
        if has("sandbox_mode", "read-only") {
            steps.push(format!("The sandbox of Codex is read-only in '{file}'. Commands can't reach the task environment with it."));
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use crate::integrate::edit;
    use serde_json::json;

    struct Setup {
        folder: BuildFolder,
        codex: Codex,
    }

    impl Setup {
        fn new() -> Self {
            let folder = BuildFolder::create().unwrap();
            let path = |name: &str| folder.0.join(name).to_str().unwrap().to_owned();
            let codex = Codex {
                folder: path("home"),
                script: "echo 'x'".into(),
                run_dir: "/tmp/dcforge-7".into(),
                program: path("codex"),
            };
            std::fs::create_dir(path("home")).unwrap();
            Setup { folder, codex }
        }

        fn path(&self, name: &str) -> String {
            self.folder.0.join(name).to_str().unwrap().to_owned()
        }

        fn apply(&self) -> usize {
            let changes = self.codex.changes(&self.path("backup")).unwrap();
            edit::apply(&changes, &self.path("backup")).unwrap();
            changes.len()
        }

        fn hooks(&self) -> Value {
            let text = std::fs::read_to_string(self.path("home/hooks.json")).unwrap();
            serde_json::from_str::<Value>(&text).unwrap()["hooks"].clone()
        }

        /// A `codex` whose server gives these states to the hooks with our command.
        fn with_states(&self, states: &[&str]) {
            let hook =
                |(command, state): (&str, &str)| json!({"command": command, "trustStatus": state});
            let ours = states.iter().map(|s| hook((&self.codex.command(), s)));
            let hooks: Vec<_> = ours.chain([hook(("other", "untrusted"))]).collect();
            let answer = json!({"id": 2, "result": {"data": [{"cwd": "/", "hooks": hooks}]}});
            let script = format!("#!/bin/sh\nread -r a; echo '{{\"id\":1,\"result\":{{}}}}'\nread -r b; read -r c\ncase $c in *hooks/list*) ;; *) exit 1 ;; esac\necho '{{\"method\":\"x\"}}'\ncat <<'END'\n{answer}\nEND\ncat >/dev/null\n");
            crate::paths::write_new(self.codex.program.as_ref(), script.as_bytes(), 0o755).unwrap();
        }
    }

    /// Codex remembers what the user trusts by the position.
    #[test]
    fn appends_after_other_hooks() {
        let setup = Setup::new();
        let other = json!({"matcher": "x", "hooks": [{"type": "command", "command": "other"}]});
        let text = json!({"hooks": {"PreToolUse": [other, other], "Stop": [other]}}).to_string();
        std::fs::write(setup.path("home/hooks.json"), &text).unwrap();
        assert_eq!(setup.apply(), 2);
        let hooks = setup.hooks();
        assert_eq!(hooks["PreToolUse"][0], other);
        assert_eq!(hooks["PreToolUse"][1], other);
        let ours = &hooks["PreToolUse"][2];
        assert_eq!(ours["matcher"], "Bash");
        assert_eq!(ours["hooks"][0]["command"], r"/bin/sh -c 'echo '\''x'\'''");
        assert_eq!(hooks["SessionStart"].as_array().unwrap().len(), 1);
        assert_eq!(setup.apply(), 0, "twice changes nothing");
        // Another version of dcforge has another script.
        let mut setup = setup;
        setup.codex.script = "echo y".into();
        assert_eq!(setup.apply(), 4);
        let hooks = setup.hooks();
        assert_eq!(hooks["PreToolUse"].as_array().unwrap().len(), 3);
        assert_eq!(
            hooks["PreToolUse"][2]["hooks"][0]["command"],
            "/bin/sh -c 'echo y'"
        );
        let own = edit::added(&setup.path("home/hooks.json"), &setup.path("backup")).unwrap();
        edit::apply(&own, &setup.path("backup")).unwrap();
        assert_eq!(
            std::fs::read_to_string(setup.path("home/hooks.json")).unwrap(),
            text
        );
    }

    #[test]
    fn reports_untrusted() {
        let setup = Setup::new();
        setup.apply();
        for states in [
            &["trusted", "untrusted"][..],
            &["modified", "trusted"],
            &["trusted"],
            &[],
        ] {
            setup.with_states(states);
            assert_eq!(setup.codex.is_trusted("/"), Some(false), "{states:?}");
            assert_eq!(setup.codex.next_steps("/")[0], "Start codex and trust the two hooks of dcforge with /hooks. Until then Codex runs commands on this computer.");
        }
        setup.with_states(&["trusted", "trusted"]);
        assert_eq!(setup.codex.is_trusted("/"), Some(true));
        assert!(setup.codex.next_steps("/").is_empty());
        std::fs::remove_file(&setup.codex.program).unwrap();
        assert_eq!(setup.codex.is_trusted("/"), None);
        assert!(setup.codex.next_steps("/")[0].contains("/hooks"));
    }

    #[test]
    fn explains_sandbox_settings() {
        let setup = Setup::new();
        setup.with_states(&["trusted", "trusted"]);
        let steps = |text: &str| {
            std::fs::write(setup.path("home/config.toml"), text).unwrap();
            setup.codex.next_steps("/").join("\n")
        };
        assert_eq!(
            steps("[sandbox_workspace_write]\n# exclude_slash_tmp = true\n"),
            ""
        );
        let added = "exclude_slash_tmp = true\nwritable_roots = [\n  \"/tmp/dcforge-7\", # x\n]\n";
        assert!(steps(added).is_empty());
        let step = steps("[sandbox_workspace_write]\nexclude_slash_tmp = true\n");
        assert!(
            step.contains("writable_roots") && step.contains("/tmp/dcforge-7"),
            "{step}"
        );
        assert!(steps("sandbox_mode = \"read-only\"\n").contains("read-only"));
    }
}
