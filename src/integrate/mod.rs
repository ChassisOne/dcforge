//! Connects tools for agents with the environments of tasks.

mod claude;
mod codex;
mod edit;
pub mod repos;
mod sessions;
mod shared;

use crate::bridge::place::{self, AGENT_VARIABLE};
use crate::bridge::{self, protocol::quote};
use crate::cli::{exit_code, fail, log_error, print_result, result};
use crate::config::Location;
use crate::docker::Docker;
use crate::error::Result;
use crate::js::Obj;
use crate::options::Args;
use crate::{error::Error, paths};
use claude::Claude;
use codex::Codex;
use edit::{Change, What};
use repos::{Enabled, State};
use serde_json::{json, Value};
use sessions::Session;
use std::process::ExitCode;

const CODEX_HOOK: &str = include_str!("../../assets/codex-hook.sh");
const MOVED: &str = "Codex remembers which hooks you trust by their position, which changed for some. Start codex and look at them with /hooks.";
const USES_ENVIRONMENT: &str = include_str!("../../assets/usesEnvironment.sh");

/// What a command did, or would do.
struct Outcome {
    changes: Vec<Change>,
    next_steps: Vec<String>,
    /// The files of the dev container configuration, if the user approved it with this.
    approved: Option<Vec<String>>,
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
        remove(tool, &folder, is_dry, args.bool("shared"))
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
                ("approved", outcome.approved.map(Value::from)),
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
            text += &match &*change.setting {
                "" => format!("    {sign} the whole file\n"),
                setting => format!("    {sign} {setting} = {value}\n"),
            };
        }
        text
    };
    let (others, loose) = (list(false), list(true));
    let mut text = match (outcome.changes.is_empty(), is_dry) {
        (true, _) => "Nothing has to be changed.\n".to_owned(),
        _ if others.is_empty() => String::new(),
        (false, true) => format!("It would change:\n{others}"),
        (false, false) => format!("Changed:\n{others}"),
    };
    if !loose.is_empty() {
        text += &format!("\nThis allows more in the sandbox of {}. Commands reach the task environment through this folder:\n{loose}", name(tool));
    }
    if outcome.keeps_settings {
        text += &format!(
            "\nThe settings of the user for {} stay, because other repositories use them.\n",
            name(tool)
        );
    }
    if let Some(names) = &outcome.approved {
        text += "\nAgents can create task environments with the dev container configuration as it is now. You approved it by running this:\n";
        for name in names {
            text += &format!("  {name}\n");
        }
    }
    if !outcome.next_steps.is_empty() {
        text += "\nNext steps:\n";
        for (index, step) in outcome.next_steps.iter().enumerate() {
            text += &format!("  {}. {step}\n", index + 1);
        }
    }
    text.trim_start().to_owned()
}

fn name(tool: &str) -> &'static str {
    match tool {
        "claude" => "Claude Code",
        "codex" => "Codex",
        _ => "Orca",
    }
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// The folder with the settings of the user.
fn settings_folder(variable_name: &str, default: &str) -> Result<String> {
    let home = || Some(format!("{}/{default}", variable("HOME")?));
    let folder = variable(variable_name).or_else(home);
    folder.ok_or_else(|| Error::described("HOME is not set, so there is no folder for settings."))
}

/// A tool with its settings of the user.
enum Tool {
    Claude(Claude),
    Codex(Codex),
    /// It starts the others, and has no settings for this.
    Orca,
}

impl Tool {
    fn new(name: &str, state: Option<&State>) -> Result<Self> {
        let config_dir = bridge::config_dir()?;
        let run_dir = bridge::run_dir()?;
        let main = state.and_then(|s| s.common_dir.strip_suffix("/.git"));
        let mut projects: Vec<_> = state.iter().map(|s| s.root.clone()).collect();
        projects.extend(main.map(str::to_owned));
        projects.dedup();
        Ok(match name {
            "claude" => Tool::Claude(Claude {
                folder: settings_folder("CLAUDE_CONFIG_DIR", ".claude")?,
                bridge: format!("{config_dir}/claude-bridge"),
                run_dir,
                projects,
            }),
            "codex" => Tool::Codex(Codex {
                folder: settings_folder("CODEX_HOME", ".codex")?,
                script: script(CODEX_HOOK, &quote(&program()?), &enabled_list(&config_dir)),
                run_dir,
                program: "codex".into(),
            }),
            _ => Tool::Orca,
        })
    }

    fn file(&self) -> Option<String> {
        match self {
            Tool::Claude(claude) => Some(claude.file()),
            Tool::Codex(codex) => Some(codex.file()),
            Tool::Orca => None,
        }
    }

    fn changes(&self, backup: &str) -> Result<Vec<Change>> {
        match self {
            Tool::Claude(claude) => claude.changes(backup),
            Tool::Codex(codex) => codex.changes(backup),
            Tool::Orca => Ok(Vec::new()),
        }
    }

    fn next_steps(&self, root: &str) -> Vec<String> {
        match self {
            Tool::Claude(claude) if claude.has_no_hooks() => vec!["Hooks are turned off with 'disableAllHooks', so sessions can't start the environment. Turn them on, or run 'dcforge task up' before each session.".to_owned()],
            Tool::Codex(codex) => codex.next_steps(root),
            _ => Vec::new(),
        }
    }
}

/// Whether a tool runs our hooks. With what the user should do otherwise.
pub enum Trust {
    Yes,
    No(String),
    Unknown(String),
}

/// For `dcforge doctor`.
pub struct Health {
    pub problems: Vec<String>,
    pub trust: Trust,
    /// Why the sandbox of the tool blocks commands, if integrating it again helps.
    pub blocked: Option<String>,
    /// The same if the user has to change it.
    pub sandbox_steps: Vec<String>,
}

pub fn health(tool: &str, state: &State) -> Result<Health> {
    let settings = Tool::new(tool, Some(state))?;
    let changes = settings.changes(&backup()?)?;
    let missing = changes.iter().filter(|c| matches!(c.what, What::Add(_)));
    let (loose, missing): (Vec<_>, Vec<_>) = missing.partition(|c| c.loosens_sandbox);
    let text = |c: &&Change| {
        format!(
            "'{}' is missing in '{}', or is from another version.",
            c.setting, c.file
        )
    };
    let mut problems: Vec<_> = missing.iter().map(text).collect();
    let (mut trust, mut sandbox_steps) = (Trust::Yes, Vec::new());
    match &settings {
        Tool::Claude(claude) => {
            problems.extend(script_problem(&claude.bridge));
            if claude.has_no_hooks() {
                problems.push("Hooks are turned off with 'disableAllHooks', so sessions can't start the environment.".into());
            }
        }
        Tool::Codex(codex) => {
            trust = codex.trust(&state.root);
            sandbox_steps = codex.sandbox_steps();
        }
        Tool::Orca => {}
    }
    let blocked = loose.first().map(|c| {
        let run_dir = bridge::run_dir().unwrap_or_default();
        format!("The sandbox of {} is on, but '{}' does not have {run_dir}, so commands can't reach the environment.", name(tool), c.setting)
    });
    Ok(Health {
        problems,
        trust,
        blocked,
        sandbox_steps,
    })
}

/// What an agent of `dcforge task run` needs, if it isn't one we support or can't be used.
pub fn check_session(command: &[String], folder: &str) -> Result<&'static str> {
    let program = command.first().map_or("", String::as_str);
    let tool = match program.rsplit('/').next() {
        Some("claude") => "claude",
        Some("codex") => "codex",
        _ => {
            let text = format!("'dcforge task run' can start 'claude' and 'codex', but not '{program}'. Use 'dcforge task exec' to run a program in the container.");
            return Err(Error::described(text));
        }
    };
    if let Enabled::Broken(text) = repos::enabled(folder) {
        return Err(Error::described(text));
    }
    let state = repos::state(folder)?;
    match Tool::new(tool, Some(&state))? {
        Tool::Claude(_) => {
            let is_settings = |arg: &String| arg == "--settings" || arg.starts_with("--settings=");
            if command.iter().take_while(|a| *a != "--").any(is_settings) {
                return Err(Error::described("'dcforge task run' needs the option --settings of claude itself. Put your settings into '.claude/settings.local.json', or use 'dcforge integrate claude'."));
            }
        }
        Tool::Codex(codex) => {
            let codex = Codex {
                program: program.to_owned(),
                ..codex
            };
            check_codex(&codex, &state.root)?;
        }
        Tool::Orca => {}
    }
    Ok(tool)
}

/// Codex only runs hooks that the user trusts, so they can't be added for one session.
fn check_codex(codex: &Codex, root: &str) -> Result<()> {
    let changes = codex.changes(&backup()?)?;
    if changes.iter().any(|c| matches!(c.what, What::Add(_))) {
        return Err(Error::described("Codex needs the hooks of dcforge in your settings, and that you trust them. That is not possible for only one session. Run 'dcforge integrate codex' in a repository first."));
    }
    match codex.trust(root) {
        Trust::Yes => {}
        Trust::No(step) | Trust::Unknown(step) => {
            let text = format!("Codex would run its commands on this computer. {step}");
            return Err(Error::described(text));
        }
    }
    for step in codex.sandbox_steps() {
        eprintln!("dcforge: {step}");
    }
    Ok(())
}

/// An agent of `dcforge task run`, which uses the environment until this is dropped.
pub struct Agent {
    /// For the options of the agent.
    pub args: Vec<String>,
    _session: Session,
}

pub fn start_session(tool: &'static str, folder: &str, docker: &Docker) -> Result<Agent> {
    let state = repos::state(folder)?;
    let session = repos::start_session(folder, tool, docker)?;
    let mut args = Vec::new();
    if let Tool::Claude(claude) = Tool::new(tool, Some(&state))? {
        write_script(&claude.bridge)?;
        let settings = claude.for_session()?;
        args = vec!["--settings".to_owned(), session.write_settings(&settings)?];
    }
    Ok(Agent {
        args,
        _session: session,
    })
}

/// What is wrong with the script that Claude Code starts.
fn script_problem(path: &str) -> Option<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Some(format!(
            "'{path}' is missing. Without it Claude Code can't run any command."
        ));
    };
    let program = text.lines().find_map(|line| line.strip_prefix("dcforge="));
    let program = program.and_then(|p| p.strip_prefix('\'')?.strip_suffix('\''));
    let program = program.unwrap_or_default().replace("'\\''", "'");
    let is_there = std::path::Path::new(&program).is_file();
    (!is_there).then(|| format!("'{path}' starts '{program}', which does not exist."))
}

/// Whether the user's settings for the tool have our changes, for the hooks of teams.
pub fn has_settings(tool: &str) -> bool {
    let file = Tool::new(tool, None).ok().and_then(|tool| tool.file());
    let backup = backup().ok();
    let added = file
        .zip(backup)
        .map(|(file, backup)| edit::added(&file, &backup));
    added.is_some_and(|added| added.is_ok_and(|a| !a.is_empty()))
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
    let settings = Tool::new(tool, Some(&state))?;
    let backup = backup()?;
    let mut changes = settings.changes(&backup)?;
    if args.bool("shared") {
        changes.extend(shared::changes(tool, &state.root, &backup)?);
    }
    if !is_dry {
        if let Tool::Claude(claude) = &settings {
            write_script(&claude.bridge)?;
        }
        edit::apply(&changes, &backup)?;
    }
    if matches!(settings, Tool::Orca) {
        return Ok(Outcome {
            changes,
            next_steps: orca_steps(&state),
            approved: None,
            keeps_settings: false,
        });
    }
    let moves_hooks = changes.iter().any(|c| matches!(c.what, What::Remove(_)));
    if !matches!(repos::enabled(&state.root), Enabled::Yes(_)) {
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
    if !is_dry {
        next_steps.extend(settings.next_steps(&state.root));
    }
    if moves_hooks && tool == "codex" {
        next_steps.push(MOVED.into());
    }
    let approved = match repos::enabled(&state.root) {
        Enabled::Yes(repo) if !is_dry => bridge::approve(&state.root, &repo),
        _ => None,
    };
    next_steps.extend(approval_step(&state.root, is_dry));
    next_steps.push(format!(
        "Start new sessions of {}. Those that are open don't know about the environment.",
        name(tool)
    ));
    Ok(Outcome {
        changes,
        next_steps,
        approved,
        keeps_settings: false,
    })
}

/// Orca starts Claude Code and Codex, which use their own settings.
fn orca_steps(state: &State) -> Vec<String> {
    let missing = ["claude", "codex"]
        .into_iter()
        .filter(|tool| !state.tools.iter().any(|t| t == tool));
    let step = |tool| {
        format!(
            "Run 'dcforge integrate {tool}' if you use {} in Orca.",
            name(tool)
        )
    };
    missing.map(step).collect()
}

fn approval_step(root: &str, is_dry: bool) -> Option<String> {
    match repos::enabled(root) {
        Enabled::Yes(repo) => bridge::approval_hint(root, &repo),
        _ if is_dry => Some("Run 'dcforge task up' in a terminal if you have not approved the dev container configuration yet.".into()),
        _ => None,
    }
}

fn remove(tool: &str, folder: &str, is_dry: bool, is_shared: bool) -> Result<Outcome> {
    let state = repos::state(folder)?;
    let backup = backup()?;
    let keeps_settings = state.elsewhere.iter().any(|t| t == tool);
    let mut changes = Vec::new();
    let is_only = state.tools.iter().all(|t| t == tool);
    if state.is_marked && is_only && tool != "orca" {
        changes.push(mark(&state, What::Remove));
    }
    let mut own = Vec::new();
    let mut next_steps = Vec::new();
    if let Some(file) = Tool::new(tool, None)?.file().filter(|_| !keeps_settings) {
        own = edit::added(&file, &backup)?;
        if tool == "codex" && !edit::are_last(&own)? {
            next_steps.push(MOVED.to_owned());
        }
    }
    if is_shared {
        own.extend(shared::removal(tool, &state.root, &backup)?);
    }
    if !is_dry {
        // First, so that no command needs what is removed next.
        if tool != "orca" {
            repos::disable(folder, tool)?;
        }
        edit::apply(&own, &backup)?;
    }
    let keeps_settings = keeps_settings && !changes.is_empty();
    changes.extend(own);
    Ok(Outcome {
        changes,
        next_steps,
        approved: None,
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

/// Fills in what the scripts around dcforge need to know. Both values are quoted.
fn script(template: &str, dcforge: &str, enabled: &str) -> String {
    template
        .replace("@USES_ENVIRONMENT@", USES_ENVIRONMENT.trim_end())
        .replace("@DCFORGE@", dcforge)
        .replace("@ENABLED@", enabled)
}

/// The file with the repositories, quoted.
fn enabled_list(config_dir: &str) -> String {
    quote(&format!("{config_dir}/enabled"))
}

/// The program that Claude Code starts. It stays after `--remove` for sessions that are open.
fn write_script(path: &str) -> Result<()> {
    let template = include_str!("../../assets/claude-bridge.sh");
    let text = script(
        template,
        &quote(&program()?),
        &enabled_list(&bridge::config_dir()?),
    );
    let new = format!("{path}.{}", paths::unique_name());
    paths::write_new(new.as_ref(), text.as_bytes(), 0o755)?;
    std::fs::rename(&new, path).map_err(|e| Error::open(&e, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_only_what_there_is() {
        let change = |loosens_sandbox| Change {
            file: "/f".into(),
            setting: "a".into(),
            what: What::Add(1.into()),
            loosens_sandbox,
        };
        let text = |changes| {
            let outcome = Outcome {
                changes,
                next_steps: Vec::new(),
                approved: None,
                keeps_settings: false,
            };
            describe(&outcome, "claude", false)
        };
        assert_eq!(text(vec![change(false)]), "Changed:\n  /f\n    + a = 1\n");
        let loose = text(vec![change(true)]);
        assert!(loose.starts_with("This allows more in the sandbox of Claude Code."));
        assert!(text(Vec::new()).starts_with("Nothing has to be changed."));
    }
}
