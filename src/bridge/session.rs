//! The sessions of agents: the hooks at their start and end, which run outside of sandboxes.

use super::{client, codex, daemon, place, run_dir, run_file};
use crate::error::{Error, Result};
use crate::integrate;
use crate::integrate::repos::{self, Enabled, Repo};
use crate::task::{approval, cli, ports, Task};
use crate::worktree;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// In `run_dir()`, with a file for each session.
pub const FOLDER: &str = "sessions";
/// How long a session waits for its environment before it starts.
const PATIENCE: Duration = Duration::from_secs(10);
/// Of sessions that did not say that they ended.
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The workspace for agents that `dcforge task run` starts. Their commands never run on the host if
/// that process is gone.
pub const WORKSPACE_VARIABLE: &str = "DCFORGE_SESSION_WORKSPACE";

fn session_workspace() -> Option<String> {
    let workspace = std::env::var(WORKSPACE_VARIABLE).ok();
    workspace.filter(|w| !w.is_empty())
}

/// Whether commands of the tool in the folder belong in an environment.
pub fn enabled(cwd: &str, tool: &str) -> Enabled {
    let enabled = match repos::enabled(cwd) {
        Enabled::Yes(repo) if !repo.tools.iter().any(|t| t == tool) => Enabled::No,
        other => other,
    };
    let is_in = |workspace: String| worktree::strip_folder(cwd, &workspace).is_some();
    if matches!(enabled, Enabled::No) && session_workspace().is_some_and(is_in) {
        return Enabled::Broken("The 'dcforge task run' that started this session has ended, so it has no task environment anymore. Start a new session.".into());
    }
    enabled
}

/// The first folder that a command changes to in which its other commands belong in an environment,
/// although it starts in a folder where they don't. They would run on the host.
pub fn entered(command: &str, cwd: &str, tool: &str) -> Option<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut cwd = cwd.to_owned();
    for folder in place::entered_folders(command) {
        let path = match folder.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
            _ => folder.clone(),
        };
        cwd = crate::paths::resolve(&cwd, &path);
        let real = std::fs::canonicalize(&cwd);
        let real = real.map_or_else(|_| cwd.clone(), |p| p.to_string_lossy().into_owned());
        if !matches!(enabled(&real, tool), Enabled::No) {
            return Some(folder);
        }
    }
    None
}

/// The name of the file. None if the ID could lead to another folder.
fn file_name(tool: &str, id: &str) -> Option<String> {
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let is_id = (1..=100).contains(&id.len()) && id.bytes().all(is_plain);
    is_id.then(|| format!("{tool}-{id}.json"))
}

/// The repository of the session, if it began in one with environments and the folder is not in
/// any repository, or in that one although it isn't enabled anymore.
pub fn left_workspace(tool: &str, id: &str, cwd: &str) -> Option<String> {
    let registered = || {
        let path = format!("{}/{FOLDER}/{}", run_dir().ok()?, file_name(tool, id)?);
        let session: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        session["workspace"].as_str().map(str::to_owned)
    };
    let workspace = &registered().or_else(session_workspace)?;
    let is_in_other =
        worktree::repository(cwd).is_some() && worktree::strip_folder(cwd, workspace).is_none();
    (!is_in_other).then(|| workspace.to_owned())
}

fn register(tool: &str, id: &str, cwd: &str, workspace: &str) -> Result<()> {
    let Some(name) = file_name(tool, id) else {
        return Ok(());
    };
    let file = run_file(Some(FOLDER), &name)?;
    file.set_len(0)?;
    serde_json::to_writer(file, &json!({"cwd": cwd, "workspace": workspace}))
        .map_err(|e| Error::described(e.to_string()))?;
    let folder = format!("{}/{FOLDER}", run_dir()?);
    for entry in std::fs::read_dir(folder)?.flatten() {
        let modified = entry.metadata().and_then(|i| i.modified()).ok();
        let age = modified.and_then(|time| SystemTime::now().duration_since(time).ok());
        if age.is_some_and(|age| age > MAX_AGE) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// `dcforge hook <tool>`. What it can't do must not keep a session from starting.
pub fn run_hook(tool: &str, event: &str, is_shared: bool) -> ExitCode {
    let input = read_input().unwrap_or_default();
    match event {
        "session-start" => {
            if let Some(output) = start(tool, &input, is_shared) {
                println!("{output}");
            }
        }
        "session-end" => end(tool, &input),
        _ => {
            eprintln!("dcforge: There is no hook '{event}'.");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn read_input() -> Option<Value> {
    let mut input = String::new();
    let mut stdin = std::io::stdin().take(1 << 26);
    stdin.read_to_string(&mut input).ok()?;
    serde_json::from_str(&input).ok()
}

/// `dcforge hook codex`. If it fails, the script around it keeps the command from running.
pub fn run_codex_hook(is_shared: bool) -> ExitCode {
    let Some(input) = read_input() else {
        eprintln!("dcforge: The input of the hook can't be read.");
        return ExitCode::FAILURE;
    };
    let output = match input["hook_event_name"].as_str() {
        Some("PreToolUse") => codex::before_command(&input),
        Some("SessionStart") => start("codex", &input, is_shared),
        _ => {
            eprintln!("dcforge: This hook is not known.");
            return ExitCode::FAILURE;
        }
    };
    if let Some(output) = output {
        println!("{output}");
    }
    ExitCode::SUCCESS
}

fn end(tool: &str, input: &Value) {
    let name = file_name(tool, input["session_id"].as_str().unwrap_or_default());
    if let (Some(name), Ok(run)) = (name, run_dir()) {
        let _ = std::fs::remove_file(format!("{run}/{FOLDER}/{name}"));
    }
}

/// What the session and its user should know.
#[derive(Default)]
struct Notes {
    model: String,
    user: Option<String>,
}

/// The output of the hook. None if the repository has no environments. The hooks of a team are
/// shared, and only for those that did not integrate the tool on their computer.
fn start(tool: &str, input: &Value, is_shared: bool) -> Option<Value> {
    let cwd = input["cwd"].as_str().map(str::to_owned);
    let cwd = cwd.unwrap_or_else(crate::paths::cwd);
    let cwd = std::fs::canonicalize(&cwd).map_or(cwd, |c| c.to_string_lossy().into_owned());
    let enabled = enabled(&cwd, tool);
    if is_shared {
        let has_settings = integrate::has_settings(tool);
        let is_enabled = !matches!(enabled, Enabled::No);
        if is_enabled && has_settings {
            return None;
        }
        if !is_enabled || tool == "claude" {
            let text = format!("dcforge: This repository has task environments for its team, but they are not used on this computer yet. Run 'dcforge integrate {tool}' once.");
            return Some(json!({"systemMessage": text}));
        }
    }
    let notes = match enabled {
        Enabled::No => return None,
        Enabled::Broken(text) => failure(&text),
        Enabled::Yes(repo) => {
            let id = input["session_id"].as_str().unwrap_or_default();
            let prepared = register(tool, id, &cwd, &repo.root).and_then(|()| prepare(&cwd, &repo));
            prepared.unwrap_or_else(|e| failure(&e.to_string()))
        }
    };
    let mut output = json!({"hookSpecificOutput": {
        "hookEventName": "SessionStart",
        "additionalContext": notes.model,
    }});
    if let Some(text) = notes.user {
        output["systemMessage"] = format!("dcforge: {text}").into();
    }
    Some(output)
}

fn failure(reason: &str) -> Notes {
    Notes {
        model: format!("The shell commands of this session belong in a container, the task environment, but that did not start: {reason}\nCommands fail until the user has solved this. Tell them, and don't work around it."),
        user: Some(format!("The task environment did not start. {reason}")),
    }
}

/// Why `dcforge task up` in the folder needs the user.
pub fn hint(cwd: &str, repo: &Repo) -> Option<String> {
    let base = daemon::configured_folder(cwd, &repo.root);
    let task = Task::resolve(&base, None).ok()?;
    let docker = daemon::docker(repo, Some(&task));
    approval::hint(&task, &approval::fingerprint(&task, &docker))
}

/// Approves the configuration for the folder. None if there is none, or if it can't be known what
/// belongs to it, which `hint` explains.
pub fn approve(cwd: &str, repo: &Repo) -> Option<Vec<String>> {
    let base = daemon::configured_folder(cwd, &repo.root);
    let task = Task::resolve(&base, None).ok()?;
    let docker = daemon::docker(repo, Some(&task));
    approval::approve_now(&task, &docker).ok()
}

/// Starts the environment, and waits for a short time.
fn prepare(cwd: &str, repo: &Repo) -> Result<Notes> {
    client::ensure_daemon()?;
    let base = daemon::configured_folder(cwd, &repo.root);
    let find = || daemon::find_container(&base, repo);
    let (task, has_container) = match find()? {
        Some((task, _)) => (task, true),
        None => (Task::resolve(&base, None)?, false),
    };
    let docker = daemon::docker(repo, Some(&task));
    let hint = approval::hint(&task, &approval::fingerprint(&task, &docker));
    if let Some(hint) = hint.as_ref().filter(|_| !has_container) {
        return Ok(failure(hint));
    }
    let outcome = bring_up(&task, repo, has_container)?;
    let mut notes = match outcome {
        Some(Ok(())) => {
            let (task, container) = find()?.ok_or_else(|| Error::new("Its container is gone."))?;
            let containers = cli::task_containers(&task, &docker)?;
            Notes {
                model: describe(&task, &container, &containers),
                user: None,
            }
        }
        Some(Err(reason)) => failure(&reason),
        None => Notes {
            model: format!(
                "{} It is still being created. The first commands wait for it.",
                describe(&task, &Value::Null, &[])
            ),
            user: Some(
                "The task environment is still being created. The first commands wait for it."
                    .into(),
            ),
        },
    };
    if let Some(hint) = hint {
        notes.model +=
            &format!("\nThe old environment is still in use. {hint} Only the user can do that.");
        let known = notes.user.map(|text| text + " ").unwrap_or_default();
        notes.user = Some(format!(
            "{known}{hint} Until then the old environment stays in use."
        ));
    }
    Ok(notes)
}

/// Runs `dcforge task up`, which goes on when the hook ends. None if it takes longer.
fn bring_up(
    task: &Task,
    repo: &Repo,
    has_container: bool,
) -> Result<Option<std::result::Result<(), String>>> {
    const MAX_LOG: u64 = 1 << 20;
    let mut log = run_file(None, &format!("{}.up.log", task.id))?;
    if log.metadata()?.len() > MAX_LOG {
        log.set_len(0)?;
    }
    let start = log.seek(SeekFrom::End(0))?;
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["task", "up", "--if-approved"]);
    if has_container {
        command.args(["--task", &task.id]);
    } else {
        command.args(["--workspace-folder", &task.workspace]);
    }
    if let Some(path) = &repo.docker_path {
        command.args(["--docker-path", path]);
    }
    for (name, value) in repo.docker_env() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command.current_dir(&task.workspace).stdin(Stdio::null());
    command.stdout(log.try_clone()?).stderr(log.try_clone()?);
    // SAFETY: Only calls a function that is safe there.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > PATIENCE {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if status.success() {
        return Ok(Some(Ok(())));
    }
    let mut text = Vec::new();
    log.seek(SeekFrom::Start(start))?;
    log.take(MAX_LOG).read_to_end(&mut text)?;
    let text = String::from_utf8_lossy(&text);
    let results = text
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str(line).ok());
    let result = results
        .into_iter()
        .find(|v: &Value| v["outcome"] == "error");
    let result = result.unwrap_or_default();
    let get = |name: &str| result[name].as_str().filter(|text| !text.is_empty());
    let reason = match (get("message"), get("description")) {
        (Some(message), Some(description)) if message != description => {
            format!("{message}\n{description}")
        }
        (Some(text), _) | (None, Some(text)) => text.to_owned(),
        (None, None) => "It is not known why.".to_owned(),
    };
    let log = format!("{}/{}.up.log", run_dir()?, task.id);
    Ok(Some(Err(format!("{reason}\nThe log is in {log}."))))
}

/// For the model, which otherwise wonders about the other system.
fn describe(task: &Task, container: &Value, containers: &[Value]) -> String {
    let service = |c: &Value| {
        let service = &c["Config"]["Labels"]["com.docker.compose.service"];
        service.as_str().map(str::to_owned)
    };
    let services: BTreeSet<_> = containers.iter().filter_map(service).collect();
    let services: Vec<_> = services.into_iter().collect();
    let ports: Vec<_> = ports::mappings(containers)
        .iter()
        .map(ToString::to_string)
        .collect();
    let mut text = format!(
        "The shell commands of this session run in a Linux container, the task environment of this worktree, and not on the user's computer.\n\
        - The workspace has the same path in it: {}. Other folders of the user's computer are not there.\n\
        - $HOME, /tmp, the programs and the user are those of the container. Tools that read or edit files work on the user's computer, so they only see the same files in the workspace.\n\
        - These commands run on the user's computer instead: {}. If they can't be separated from other commands, nothing runs, and you have to run them as separate commands.\n",
        task.workspace,
        place::host_commands_of(container).join(", "),
    );
    if services.len() > 1 {
        text += &format!(
            "- These services are reachable by name: {}.\n",
            services.join(", ")
        );
    }
    if !ports.is_empty() {
        text += &format!("- Ports on the user's computer: {}.\n", ports.join(", "));
    }
    text += "- 'dcforge task ports' shows at which ports of the user's computer the services are.\n\
        - If a message says that a command did not run, don't try to run it in another way. Tell the user.";
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_files_stay_in_folder() {
        assert_eq!(file_name("claude", "a-1_B").unwrap(), "claude-a-1_B.json");
        for id in ["", "../x", "a/b", "a.b", &"a".repeat(101)] {
            assert_eq!(file_name("claude", id), None, "{id}");
        }
    }
}
