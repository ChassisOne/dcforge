//! `dcforge integrate claude`: the settings of the user for Claude Code.

use super::edit::{self, Change, File, What};
use crate::bridge::protocol::quote;
use crate::error::{Error, Result};
use serde_json::{json, Value};

const PREFIX: &str = "env.CLAUDE_CODE_SHELL_PREFIX";
const SANDBOX: &str = "sandbox.filesystem.allowWrite[]";

pub struct Claude {
    /// With the settings of the user.
    pub folder: String,
    /// The script that Claude Code starts.
    pub bridge: String,
    pub run_dir: String,
    /// The folders with settings of this project.
    pub projects: Vec<String>,
}

impl Claude {
    pub fn file(&self) -> String {
        format!("{}/settings.json", self.folder)
    }

    /// All files that Claude Code can use for the project, and the user's own first.
    fn files(&self) -> Result<Vec<File>> {
        let names = ["settings.json", "settings.local.json"];
        let projects = self
            .projects
            .iter()
            .flat_map(|folder| names.map(|name| format!("{folder}/.claude/{name}")));
        let files = std::iter::once(self.file()).chain(projects);
        files.map(|file| File::read(&file)).collect()
    }

    /// The settings, with '[]' for an entry of a list.
    fn wanted(&self) -> Result<Vec<(&'static str, Value)>> {
        let files = self.files()?;
        for file in &files {
            let other = file.get(PREFIX).as_str().filter(|p| !p.is_empty());
            if let Some(other) = other.filter(|p| *p != self.bridge) {
                return Err(Error::described(format!(
                    "'{}' already has another CLAUDE_CODE_SHELL_PREFIX, '{other}'. Claude Code can only have one. Remove it first. Nothing was changed.",
                    file.path()
                )));
            }
        }
        let hook = |event: &str, timeout: u64| {
            let command = format!("{} {event}", quote(&self.bridge));
            json!({"hooks": [{"type": "command", "command": command, "timeout": timeout}]})
        };
        let mut wanted = vec![
            (PREFIX, self.bridge.as_str().into()),
            ("hooks.SessionStart[]", hook("session-start", 60)),
            ("hooks.SessionEnd[]", hook("session-end", 5)),
        ];
        let is_on = |file: &File| *file.get("sandbox.enabled") == Value::Bool(true);
        if files.iter().any(is_on) {
            wanted.push((SANDBOX, self.run_dir.as_str().into()));
        }
        Ok(wanted)
    }

    /// The settings for `claude --settings`.
    pub fn for_session(&self) -> Result<Value> {
        let mut settings = json!({});
        for (setting, value) in self.wanted()? {
            let (path, value) = match setting.strip_suffix("[]") {
                Some(path) => (path, json!([value])),
                None => (setting, value),
            };
            let place = path.split('.').fold(&mut settings, |v, name| &mut v[name]);
            *place = value;
        }
        Ok(settings)
    }

    /// What is missing in the settings of the user.
    pub fn changes(&self, backup: &str) -> Result<Vec<Change>> {
        let mut changes = edit::plan(&self.file(), self.wanted()?, backup)?;
        // Another repository may have the sandbox on.
        let is_ours = |c: &Change| {
            c.setting == SANDBOX && matches!(&c.what, What::Remove(v) if *v == self.run_dir)
        };
        changes.retain(|c| !is_ours(c));
        for change in &mut changes {
            change.loosens_sandbox =
                change.setting == SANDBOX && matches!(change.what, What::Add(_));
        }
        Ok(changes)
    }

    /// Whether the user or the project turned off all hooks.
    pub fn has_no_hooks(&self) -> bool {
        let files = self.files().unwrap_or_default();
        files
            .iter()
            .any(|f| *f.get("disableAllHooks") == Value::Bool(true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use serde_json::{json, Value};

    struct Setup {
        folder: BuildFolder,
        claude: Claude,
    }

    impl Setup {
        fn new() -> Self {
            let folder = BuildFolder::create().unwrap();
            let path = |name: &str| folder.0.join(name).to_str().unwrap().to_owned();
            for name in ["user", "repo/.claude", "main/.claude"] {
                std::fs::create_dir_all(path(name)).unwrap();
            }
            let claude = Claude {
                folder: path("user"),
                bridge: "/c d/claude-bridge".into(),
                run_dir: "/tmp/dcforge-7".into(),
                projects: vec![path("repo"), path("main")],
            };
            Setup { folder, claude }
        }

        fn write(&self, name: &str, value: &Value) {
            std::fs::write(self.folder.0.join(name), value.to_string()).unwrap();
        }

        fn user(&self) -> Value {
            let text = std::fs::read_to_string(self.folder.0.join("user/settings.json"));
            serde_json::from_str(&text.unwrap()).unwrap()
        }

        fn backup(&self) -> String {
            let path = self.folder.0.join("backup");
            path.to_str().unwrap().to_owned()
        }

        fn changes(&self) -> Result<Vec<Change>> {
            self.claude.changes(&self.backup())
        }

        fn apply(&self) -> usize {
            let changes = self.changes().unwrap();
            edit::apply(&changes, &self.backup()).unwrap();
            changes.len()
        }
    }

    #[test]
    fn keeps_other_hooks() {
        let setup = Setup::new();
        let other = json!({"matcher": "startup", "hooks": [{"type": "command", "command": "x"}]});
        setup.write("user/settings.json", &json!({"model": "m", "hooks": {"Stop": [other], "SessionStart": [other]}, "env": {"A": "b"}}));
        assert_eq!(setup.apply(), 3);
        let hook = |event: &str, timeout: u64| json!({"hooks": [{"type": "command", "command": format!("'/c d/claude-bridge' {event}"), "timeout": timeout}]});
        let expected = json!({
            "model": "m",
            "hooks": {
                "Stop": [other],
                "SessionStart": [other, hook("session-start", 60)],
                "SessionEnd": [hook("session-end", 5)],
            },
            "env": {"A": "b", "CLAUDE_CODE_SHELL_PREFIX": "/c d/claude-bridge"},
        });
        assert_eq!(setup.user().to_string(), expected.to_string());
        assert_eq!(setup.apply(), 0, "twice changes nothing");
    }

    #[test]
    fn refuses_other_prefix() {
        let other = json!({"env": {"CLAUDE_CODE_SHELL_PREFIX": "/other"}});
        for name in [
            "user/settings.json",
            "repo/.claude/settings.json",
            "repo/.claude/settings.local.json",
        ] {
            let setup = Setup::new();
            setup.write(name, &other);
            let error = setup.changes().unwrap_err().to_string();
            assert!(error.contains("/other") && error.contains(name), "{error}");
        }
    }

    #[test]
    fn keeps_sandbox_for_other_repositories() {
        let setup = Setup::new();
        let on = json!({"sandbox": {"enabled": true}});
        setup.write("repo/.claude/settings.local.json", &on);
        setup.apply();
        // Another repository, with the sandbox off.
        std::fs::remove_file(setup.folder.0.join("repo/.claude/settings.local.json")).unwrap();
        assert_eq!(setup.apply(), 0);
        let allowed = &setup.user()["sandbox"]["filesystem"]["allowWrite"];
        assert_eq!(allowed, &json!(["/tmp/dcforge-7"]));
    }

    #[test]
    fn sandbox_only_if_enabled() {
        let setup = Setup::new();
        let off = json!({"sandbox": {"enabled": false}});
        for name in ["user/settings.json", "repo/.claude/settings.local.json"] {
            setup.write(name, &off);
        }
        setup.apply();
        assert_eq!(setup.user()["sandbox"], off["sandbox"]);
        let on = json!({"sandbox": {"enabled": true}});
        for name in [
            "repo/.claude/settings.local.json",
            "main/.claude/settings.local.json",
            "repo/.claude/settings.json",
            "user/settings.json",
        ] {
            let setup = Setup::new();
            setup.write(name, &on);
            let changes = setup.changes().unwrap();
            let loose: Vec<_> = changes.iter().filter(|c| c.loosens_sandbox).collect();
            assert_eq!(loose.len(), 1, "{name}");
            assert_eq!(loose[0].setting, "sandbox.filesystem.allowWrite[]");
            assert!(matches!(&loose[0].what, What::Add(v) if v == "/tmp/dcforge-7"));
        }
    }
}
