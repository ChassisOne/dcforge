//! Connects tools for agents with the environments of tasks.

mod claude;
mod edit;
pub mod repos;

use crate::bridge::place::{self, AGENT_VARIABLE};
use crate::bridge::{self, protocol::quote};
use crate::cli::{exit_code, fail, log_error, print_result, result};
use crate::config::Location;
use crate::error::Result;
use crate::js::Obj;
use crate::options::Args;
use crate::{error::Error, paths};
use claude::Claude;
use edit::{Change, What};
use repos::{Enabled, State};
use serde_json::{json, Value};
use std::process::ExitCode;

const USES_ENVIRONMENT: &str = include_str!("../../assets/usesEnvironment.sh");

/// What a command did, or would do.
struct Outcome {
    changes: Vec<Change>,
    next_steps: Vec<String>,
    /// Other repositories still need the settings of the user.
    keeps_settings: bool,
}

pub fn run(args: &Args) -> ExitCode {
    let log = args.log(&Obj::new());
    let command = args.command();
    if std::env::var_os(AGENT_VARIABLE).is_some_and(|v| !v.is_empty()) {
        let words: Vec<_> = std::iter::once("dcforge")
            .chain(command.split(' '))
            .collect();
        return fail(&log, &Error::described(place::agent_refusal(&words)));
    }
    let tool = command.trim_start_matches("integrate ");
    let folder = args
        .path("workspace-folder")
        .unwrap_or_else(crate::paths::cwd);
    let is_dry = args.bool("dry-run");
    let outcome = if args.bool("remove") {
        remove(tool, &folder, is_dry)
    } else {
        add(tool, &folder, is_dry, args)
    };
    let (success, entries) = match outcome {
        Ok(outcome) => {
            eprint!("{}", describe(&outcome, tool, is_dry));
            let changes = outcome.changes.iter().map(to_json).collect::<Vec<_>>();
            let entries = vec![
                ("outcome", Some("success".into())),
                ("tool", Some(tool.into())),
                ("dryRun", Some(is_dry.into())),
                ("changes", Some(changes.into())),
                ("nextSteps", Some(outcome.next_steps.into())),
            ];
            (true, entries)
        }
        Err(e) => {
            log_error(&log, &e);
            let description = e.description.clone().unwrap_or_else(|| e.message.clone());
            let entries = vec![
                ("outcome", Some("error".into())),
                ("message", Some(e.message.into())),
                ("description", Some(description.into())),
            ];
            (false, entries)
        }
    };
    exit_code(print_result(&result(entries)) && success)
}

fn to_json(change: &Change) -> Value {
    let (action, value) = match &change.what {
        What::Add(value) => ("add", value),
        What::Remove(value) => ("remove", value),
    };
    json!({
        "file": change.file,
        "setting": change.setting,
        "action": action,
        "value": value,
        "loosensSandbox": change.loosens_sandbox,
    })
}

/// For people.
fn describe(outcome: &Outcome, tool: &str, is_dry: bool) -> String {
    let list = |is_loose: bool| {
        let mut text = String::new();
        let mut file = "";
        let changes = outcome.changes.iter();
        for change in changes.filter(|c| c.loosens_sandbox == is_loose) {
            if change.file != file {
                file = &change.file;
                text += &format!("  {file}\n");
            }
            let (sign, value) = match &change.what {
                What::Add(value) => ('+', value),
                What::Remove(value) => ('-', value),
            };
            text += &format!("    {sign} {} = {value}\n", change.setting);
        }
        text
    };
    let mut text = match (outcome.changes.is_empty(), is_dry) {
        (true, _) => "Nothing has to be changed.\n".to_owned(),
        (false, true) => format!("It would change:\n{}", list(false)),
        (false, false) => format!("Changed:\n{}", list(false)),
    };
    let loose = list(true);
    if !loose.is_empty() {
        text += &format!("\nThis allows more in the sandbox of {}. Commands reach the task environment through this folder:\n{loose}", name(tool));
    }
    if outcome.keeps_settings {
        text += &format!(
            "\nThe settings of the user for {} stay, because other repositories use them.\n",
            name(tool)
        );
    }
    if !outcome.next_steps.is_empty() {
        text += "\nNext steps:\n";
        for (index, step) in outcome.next_steps.iter().enumerate() {
            text += &format!("  {}. {step}\n", index + 1);
        }
    }
    text
}

fn name(tool: &str) -> &'static str {
    match tool {
        "claude" => "Claude Code",
        "codex" => "Codex",
        _ => "Orca",
    }
}

/// The settings of the tool for Claude Code in this repository.
fn claude(state: &State) -> Result<Claude> {
    let variable = |name| std::env::var(name).ok().filter(|v: &String| !v.is_empty());
    let home = || Some(format!("{}/.claude", variable("HOME")?));
    let folder = variable("CLAUDE_CONFIG_DIR").or_else(home);
    let mut projects = vec![state.root.clone()];
    projects.extend(state.common_dir.strip_suffix("/.git").map(str::to_owned));
    projects.dedup();
    Ok(Claude {
        folder: folder.ok_or_else(|| Error::described("HOME is not set."))?,
        bridge: format!("{}/claude-bridge", bridge::config_dir()?),
        run_dir: bridge::run_dir()?,
        projects,
    })
}

fn mark(state: &State, what: impl Fn(Value) -> What) -> Change {
    Change {
        file: format!("{}/config", state.common_dir),
        setting: "dcforge.tasks".into(),
        what: what("true".into()),
        loosens_sandbox: false,
    }
}

fn add(tool: &str, folder: &str, is_dry: bool, args: &Args) -> Result<Outcome> {
    let state = repos::state(folder)?;
    let claude = claude(&state)?;
    let mut changes = claude.changes()?;
    if !is_dry {
        write_script(&claude.bridge)?;
        edit::apply(&changes, &backup()?)?;
    }
    let is_enabled = matches!(repos::enabled(&state.root), Enabled::Yes(_));
    if !is_enabled {
        changes.push(mark(&state, What::Add));
    }
    if !is_dry {
        // Last, as commands need all of it from then on.
        repos::enable(
            folder,
            tool,
            &args.docker(&Location::default(), &Obj::new()),
        )?;
    }
    let mut next_steps = Vec::new();
    if claude.has_no_hooks() {
        next_steps.push("Hooks are turned off with 'disableAllHooks', so sessions can't start the environment. Turn them on, or run 'dcforge task up' before each session.".to_owned());
    }
    next_steps.extend(approval_step(&state.root, is_dry));
    next_steps.push(format!(
        "Start new sessions of {}. Those that are open don't know about the environment.",
        name(tool)
    ));
    Ok(Outcome {
        changes,
        next_steps,
        keeps_settings: false,
    })
}

fn approval_step(root: &str, is_dry: bool) -> Option<String> {
    match repos::enabled(root) {
        Enabled::Yes(repo) => bridge::approval_hint(root, &repo),
        _ if is_dry => Some("Run 'dcforge task up' in a terminal if you have not approved the dev container configuration yet.".into()),
        _ => None,
    }
}

fn remove(tool: &str, folder: &str, is_dry: bool) -> Result<Outcome> {
    let state = repos::state(folder)?;
    let file = claude(&state)?.file();
    let keeps_settings = state.elsewhere.iter().any(|t| t == tool);
    let mut changes = Vec::new();
    if state.is_marked && state.tools.iter().all(|t| t == tool) {
        changes.push(mark(&state, What::Remove));
    }
    if !is_dry {
        // First, so that no command needs what is removed next.
        repos::disable(folder, tool)?;
    }
    if !keeps_settings {
        let own = edit::added(&file, &backup()?)?;
        if !is_dry {
            edit::apply(&own, &backup()?)?;
        }
        changes.extend(own);
    }
    let keeps_settings = keeps_settings && !changes.is_empty();
    Ok(Outcome {
        changes,
        next_steps: Vec::new(),
        keeps_settings,
    })
}

fn backup() -> Result<String> {
    Ok(format!("{}/backup", bridge::config_dir()?))
}

/// The path of this program that stays the same after updates.
fn program() -> Result<String> {
    let own = std::env::current_exe()?;
    let real = std::fs::canonicalize(&own)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(own.file_name().unwrap_or_default()))
        .find(|p| std::fs::canonicalize(p).is_ok_and(|p| p == real));
    Ok(found.unwrap_or(own).to_string_lossy().into_owned())
}

/// Fills in what the scripts around dcforge need to know.
fn script(template: &str, dcforge: &str, config_dir: &str) -> String {
    template
        .replace("@USES_ENVIRONMENT@", USES_ENVIRONMENT.trim_end())
        .replace("@DCFORGE@", &quote(dcforge))
        .replace("@ENABLED@", &quote(&format!("{config_dir}/enabled")))
}

/// The program that Claude Code starts. It stays after `--remove` for sessions that are open.
fn write_script(path: &str) -> Result<()> {
    let template = include_str!("../../assets/claude-bridge.sh");
    let text = script(template, &program()?, &bridge::config_dir()?);
    let new = format!("{path}.{}", paths::unique_name());
    paths::write_new(new.as_ref(), text.as_bytes(), 0o755)?;
    std::fs::rename(&new, path).map_err(|e| Error::open(&e, path))
}
