//! `dcforge integrate --shared`: files for a team, which are part of the repository. They have no
//! paths of this computer, and work for people without dcforge.

use super::codex::{command, hooks};
use super::edit::{self, Change, What};
use super::{script, CODEX_HOOK};
use crate::error::{Error, Result};
use serde_json::json;

const MISSING: &str = "dcforge is not installed, so commands run on this computer and not in the task environment of this repository.";
/// For the program that is in the path when a script runs.
const PROGRAM: &str = "\"$(command -v dcforge)\"";
const ENABLED: &str = "\"${DCFORGE_CONFIG_DIR:-$HOME/.config/dcforge}/enabled\"";

/// The script for the hooks of Codex. Without dcforge it only stops commands in repositories that
/// are integrated on this computer.
fn codex_hook() -> String {
    script(CODEX_HOOK, PROGRAM, ENABLED)
        .replace("hook codex", "hook codex --shared")
        .replace(
            "uses_environment || exit 0",
            &format!("uses_environment || {{\n    [ -n \"$dcforge\" ] || echo '{MISSING}' >&2\n    exit 0\n}}"),
        )
}

fn claude_hook() -> String {
    let message = json!({"systemMessage": MISSING});
    format!("command -v dcforge >/dev/null || {{ echo '{message}'; exit 0; }}; dcforge hook claude --shared session-start")
}

/// Creates the environment, but only with a configuration that the user approved.
fn up() -> String {
    format!("if command -v dcforge >/dev/null; then dcforge task up --if-approved; else echo '{MISSING}'; fi")
}

fn rm() -> String {
    format!("if command -v dcforge >/dev/null; then dcforge task rm; else echo '{MISSING}'; fi")
}

fn orca() -> String {
    format!(
        "scripts:\n  setup: |\n    {}\n  archive: |\n    {}\n",
        up(),
        rm()
    )
}

/// The format is not in the documentation of Codex.
fn environment() -> String {
    format!(
        "# For the Codex app. dcforge wrote it, but its format is not documented by Codex.\nversion = 1\nname = \"dcforge\"\n\n[setup]\nscript = '''\n{}\n'''\n\n[cleanup]\nscript = '''\n{}\n'''\n",
        up(),
        rm()
    )
}

/// The files that dcforge writes as a whole.
fn whole(tool: &str, root: &str) -> Option<(String, String)> {
    match tool {
        "codex" => Some((
            format!("{root}/.codex/environments/environment.toml"),
            environment(),
        )),
        "orca" => Some((format!("{root}/orca.yaml"), orca())),
        _ => None,
    }
}

/// The file with settings that others can have too.
fn settings(tool: &str, root: &str) -> Option<String> {
    match tool {
        "claude" => Some(format!("{root}/.claude/settings.json")),
        "codex" => Some(format!("{root}/.codex/hooks.json")),
        _ => None,
    }
}

fn whole_change(file: String, what: What) -> Change {
    Change {
        file,
        setting: String::new(),
        what,
        loosens_sandbox: false,
    }
}

pub fn changes(tool: &str, root: &str, backup: &str) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    if let Some(file) = settings(tool, root) {
        let wanted = if tool == "claude" {
            let hook = json!({"type": "command", "command": claude_hook(), "timeout": 60});
            vec![("hooks.SessionStart[]", json!({"hooks": [hook]}))]
        } else {
            hooks(&command(&codex_hook()))
        };
        changes = edit::plan(&file, wanted, backup)?;
    }
    if let Some((file, text)) = whole(tool, root) {
        match std::fs::read_to_string(&file) {
            Err(_) => changes.push(whole_change(file, What::Add(text.into()))),
            Ok(old) if old == text || tool == "codex" => {}
            Ok(_) => {
                return Err(Error::described(format!("'{file}' already exists. Nothing was changed. Add this to its scripts:\n{text}")));
            }
        }
    }
    Ok(changes)
}

/// Not of files that somebody changed since then.
pub fn removal(tool: &str, root: &str, backup: &str) -> Result<Vec<Change>> {
    let mut changes = match settings(tool, root) {
        Some(file) => edit::added(&file, backup)?,
        None => Vec::new(),
    };
    if let Some((file, text)) = whole(tool, root) {
        if std::fs::read_to_string(&file).is_ok_and(|old| old == text) {
            changes.push(whole_change(file, What::Remove(text.into())));
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::BuildFolder;
    use crate::integrate::edit::{self, What};

    fn texts(tool: &str) -> Vec<(String, String)> {
        let folder = BuildFolder::create().unwrap();
        let root = folder.0.to_str().unwrap();
        let changes = changes(tool, root, &format!("{root}/backup")).unwrap();
        edit::apply(&changes, &format!("{root}/backup")).unwrap();
        let mut files: Vec<String> = changes.iter().map(|c| c.file.clone()).collect();
        files.dedup();
        let read = |file: String| {
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(!text.contains(root), "{text}");
            (file.replace(&format!("{root}/"), ""), text)
        };
        files.into_iter().map(read).collect()
    }

    #[test]
    fn shared_files_have_no_absolute_paths() {
        let names = |tool| texts(tool).into_iter().map(|f| f.0).collect::<Vec<_>>();
        assert_eq!(names("claude"), [".claude/settings.json"]);
        assert_eq!(
            names("codex"),
            [".codex/hooks.json", ".codex/environments/environment.toml"]
        );
        assert_eq!(names("orca"), ["orca.yaml"]);
        for (file, text) in ["claude", "codex", "orca"].into_iter().flat_map(texts) {
            let known = text.replace("/bin/sh", "").replace("/dev/null", "");
            for home in ["/Users/", "/home/", "/opt/", "/usr/"] {
                assert!(!known.contains(home), "{file}: {text}");
            }
            assert!(text.contains("command -v dcforge"), "{file}: {text}");
            assert!(!text.contains("CLAUDE_CODE_SHELL_PREFIX"), "{file}");
        }
    }

    #[test]
    fn shared_scripts_need_approval() {
        let mut count = 0;
        for (file, text) in ["claude", "codex", "orca"].into_iter().flat_map(texts) {
            for (index, _) in text.match_indices("dcforge task up") {
                let rest = &text[index..];
                let is_text = rest.starts_with("dcforge task up'");
                assert!(
                    is_text || rest.starts_with("dcforge task up --if-approved"),
                    "{file}: {rest}"
                );
                count += usize::from(!is_text);
            }
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn orca_yaml_is_not_overwritten() {
        let folder = BuildFolder::create().unwrap();
        let root = folder.0.to_str().unwrap();
        let backup = format!("{root}/backup");
        std::fs::write(format!("{root}/orca.yaml"), "scripts: {}\n").unwrap();
        let error = changes("orca", root, &backup).unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("orca.yaml") && text.contains("dcforge task up --if-approved"),
            "{text}"
        );
        let environment = format!("{root}/.codex/environments/environment.toml");
        std::fs::create_dir_all(format!("{root}/.codex/environments")).unwrap();
        std::fs::write(&environment, "version = 1\n").unwrap();
        let changes = changes("codex", root, &backup).unwrap();
        assert!(changes.iter().all(|c| c.file != environment));
    }

    #[test]
    fn can_be_removed() {
        for tool in ["claude", "codex", "orca"] {
            let folder = BuildFolder::create().unwrap();
            let root = folder.0.to_str().unwrap();
            let backup = format!("{root}/backup");
            let added = changes(tool, root, &backup).unwrap();
            edit::apply(&added, &backup).unwrap();
            assert!(
                changes(tool, root, &backup).unwrap().is_empty(),
                "{tool}: twice"
            );
            let removed = removal(tool, root, &backup).unwrap();
            assert_eq!(removed.len(), added.len());
            assert!(removed.iter().all(|c| matches!(c.what, What::Remove(_))));
            edit::apply(&removed, &backup).unwrap();
            for change in &added {
                assert!(
                    !std::path::Path::new(&change.file).exists(),
                    "{}",
                    change.file
                );
            }
        }
    }
}
