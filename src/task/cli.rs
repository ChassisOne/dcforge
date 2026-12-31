//! The commands of `dcforge task`.

use super::approval::{self, Guard};
use super::start::start_existing;
use super::state::{self, TaskState};
use super::{git_view, ports, protect, workspace, Task, TaskLock, TASK_LABEL, WORKSPACE_LABEL};
use crate::bridge::place::{self, AGENT_VARIABLE};
use crate::cli::{
    exec_exit_code, exit_code, fail, log_error, log_start, print_result, result, up_options, Found,
};
use crate::compose::PROJECT_LABEL;
use crate::config::Location;
use crate::docker::{self, Docker};
use crate::error::{Error, Result};
use crate::js::Obj;
use crate::log::{Level, Log};
use crate::options::Args;
use crate::{
    bridge, container, exec, host_share, integrate, lockfile, paths, process, stop, up, worktree,
};
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitCode};
use std::time::SystemTime;

type Entries = Vec<(&'static str, Option<Value>)>;

pub fn run(args: &Args, positionals: &[String]) -> ExitCode {
    // An empty variable in a script must not lead to the current folder.
    for name in ["task", "workspace-folder", "config"] {
        if args.is_empty(name) {
            let text = format!("The value of --{name} is empty.");
            return fail(&args.log(&Obj::new()), &Error::described(text));
        }
    }
    let command = args.command();
    let is_harmful = matches!(command, "task pause" | "task rm" | "task gc" | "task run");
    if is_harmful && std::env::var_os(AGENT_VARIABLE).is_some_and(|v| !v.is_empty()) {
        // Another command of the host can have started it.
        let mut words = vec!["dcforge"];
        words.extend(command.split(' '));
        let text = place::agent_refusal(&words);
        return fail(&args.log(&Obj::new()), &Error::described(text));
    }
    match command {
        "task up" => run_up(args, false),
        "task resume" => run_up(args, true),
        "task ports" => run_ports(args),
        "task pause" => run_pause(args),
        "task exec" | "task shell" => run_exec(args, positionals),
        "task run" => run_agent(args, positionals),
        "task rm" => run_rm(args),
        "task list" => run_list(args),
        _ => run_gc(args),
    }
}

/// Prints the result, with the same entries as those of other commands if it is an error.
fn print(log: &Log, outcome: Result<Entries>) -> ExitCode {
    let success = outcome.is_ok();
    let entries = match outcome {
        Ok(mut entries) => {
            entries.insert(0, ("outcome", Some("success".into())));
            entries
        }
        Err(e) => {
            log_error(log, &e);
            let default = "An error occurred in the environment of the task.";
            let description = e.description.unwrap_or_else(|| default.into());
            vec![
                ("outcome", Some("error".into())),
                ("message", Some(e.message.into())),
                ("description", Some(description.into())),
                ("containerId", e.container_id.map(Value::from)),
            ]
        }
    };
    exit_code(print_result(&result(entries)) && success)
}

/// Finds the task from its ID, or from the workspace folder, by default the current one.
fn task_from_args(args: &Args, docker: &Docker) -> Result<Task> {
    let Some(id) = args.text("task") else {
        let folder = args.path("workspace-folder").unwrap_or_else(paths::cwd);
        return Task::resolve(&folder, args.path("config").as_deref());
    };
    if !state::is_id(&id) {
        return Err(unknown_task(&id));
    }
    let labels = [format!("{TASK_LABEL}={id}"), WORKSPACE_LABEL.to_owned()];
    let container = docker.find_container(&labels)?;
    let task = container.and_then(|c| Task::from_labels(&c["Config"]["Labels"]));
    task.ok_or_else(|| unknown_task(&id))
}

fn unknown_task(id: &str) -> Error {
    Error::described(format!(
        "There is no task with the ID '{id}'. 'dcforge task list' shows all."
    ))
}

/// Docker for the folder of the task, or for the current one until the task is known.
fn docker(args: &Args, task: Option<&Task>) -> Docker {
    let location = task.map(Task::location).unwrap_or_default();
    Docker {
        task: task.map(|t| t.id.clone()),
        ..args.docker(&location, &Obj::new())
    }
}

/// Who wants the environment.
#[derive(PartialEq)]
enum Consent {
    /// Somebody at a terminal, who approves the configuration with that.
    User,
    /// A script of the user, which approves nothing.
    Script,
    /// An agent or a hook, or a user who might not know that the configuration changed.
    OnlyApproved,
}

impl Consent {
    fn of_caller() -> Self {
        if approval::is_agent() {
            Consent::OnlyApproved
        } else if approval::is_user() {
            Consent::User
        } else {
            Consent::Script
        }
    }
}

/// Creates or starts the environment. With a configuration that is not approved, it only starts
/// what is there and returns None. The caller has the lock of the task.
fn bring_up(
    task: &Task,
    args: &Args,
    docker: &Docker,
    consent: &Consent,
) -> Result<Option<up::Success>> {
    let guard = match consent {
        Consent::User => Some(Guard::of_user(task, docker)),
        Consent::Script => None,
        Consent::OnlyApproved => {
            let now = approval::fingerprint(task, docker);
            if let Some(hint) = approval::hint(task, &now) {
                if docker.find_container(&task.id_labels())?.is_none() {
                    let text = format!("{hint} No task environment was created.");
                    return Err(Error::described(text));
                }
                docker.log.write(&hint, Level::Warning);
                start_existing(task, docker)?;
                return Ok(None);
            }
            Some(Guard::of_approved(task, now?))
        }
    };
    task_up(task, args, docker, guard).map(Some)
}

/// `up` for the task.
fn task_up(task: &Task, args: &Args, docker: &Docker, guard: Option<Guard>) -> Result<up::Success> {
    if let Some(container) = docker.find_container(&task.id_labels())? {
        workspace::check_schema(&container)?;
    }
    let location = task.location();
    for path in location.mounted_root().iter().chain([&task.workspace]) {
        workspace::check_path(path)?;
    }
    host_share::check_workspace(&task.workspace, docker)?;
    git_view::update(&task.workspace)?;
    let mut options = up_options(args, location, Obj::new());
    options.container = container_options(args);
    options.id_labels = Some(task.id_labels());
    options.update_uid_default = "on".into();
    // It would become part of the changes of the task.
    options.build.lockfile_mode = lockfile::Mode::ReadOnly;
    options.task = Some(task.clone());
    options.guard = guard;
    up::up(&options, docker, &args.oci(&docker.log)?)
}

/// The defaults of `up` and `exec`.
fn container_options(args: &Args) -> container::Options {
    container::Options {
        default_user_env_probe: "loginInteractiveShell".into(),
        ..args.container_options()
    }
}

/// The dev container, if there was a `task up`.
fn dev_container(task: &Task, docker: &Docker) -> Result<Value> {
    let error = || {
        let text = "No environment for this task yet. Run 'dcforge task up' first.";
        Error::described(text.to_owned())
    };
    let container = docker.find_container(&task.id_labels())?;
    let container = container.ok_or_else(error)?;
    workspace::check_schema(&container)?;
    Ok(container)
}

/// `up` and `resume`, which only differ if there is nothing yet.
fn run_up(args: &Args, must_exist: bool) -> ExitCode {
    let log = args.log(&Obj::new());
    let outcome = task_from_args(args, &docker(args, None)).and_then(|task| {
        let docker = docker(args, Some(&task));
        log_start(&docker.log, &task.location());
        let _lock = task.lock()?;
        if must_exist {
            dev_container(&task, &docker)?;
        }
        let consent = if must_exist || args.bool("if-approved") {
            Consent::OnlyApproved
        } else {
            Consent::of_caller()
        };
        let up = bring_up(&task, args, &docker, &consent)?;
        prepare_protection(&task, &docker);
        let container = dev_container(&task, &docker)?;
        protect::check_task(&docker, &task.id, &container)?;
        let up = up.unwrap_or_else(|| up::Success {
            container_id: docker::id(&container).to_owned(),
            compose_project: label(&container, PROJECT_LABEL).map(str::to_owned),
            remote_workspace_folder: Some(task.workspace.clone()),
            ..Default::default()
        });
        let ports = ports(&task, &docker)?;
        Ok(up_entries(&task, up, ports))
    });
    print(&log, outcome)
}

/// Without the image, for example offline, there is only a warning when it would be necessary.
fn prepare_protection(task: &Task, docker: &Docker) {
    if worktree::repository(&task.workspace).is_none() {
        return;
    }
    if let Err(e) = protect::prepare_helper(docker) {
        let text = format!(
            "The files of Git can't be protected again if Git on this computer replaces them: {e}"
        );
        docker.log.write(&text, Level::Info);
    }
}

/// Where the ports of all containers of the task are.
fn ports(task: &Task, docker: &Docker) -> Result<Value> {
    let containers = task_containers(task, docker)?;
    Ok(ports::to_json(&ports::mappings(&containers)))
}

fn run_ports(args: &Args) -> ExitCode {
    let log = args.log(&Obj::new());
    let outcome = task_from_args(args, &docker(args, None)).and_then(|task| {
        let docker = docker(args, Some(&task));
        dev_container(&task, &docker)?;
        let ports = ports(&task, &docker)?;
        Ok(vec![
            ("taskId", Some(task.id.into())),
            ("ports", Some(ports)),
        ])
    });
    print(&log, outcome)
}

fn up_entries(task: &Task, up: up::Success, ports: Value) -> Entries {
    vec![
        ("taskId", Some(task.id.clone().into())),
        ("name", Some(task.name().into())),
        ("containerId", Some(up.container_id.into())),
        ("composeProjectName", up.compose_project.map(Value::from)),
        ("workspaceFolder", Some(task.workspace.clone().into())),
        (
            "remoteWorkspaceFolder",
            up.remote_workspace_folder.map(Value::from),
        ),
        ("ports", Some(ports)),
    ]
}

fn run_exec(args: &Args, command: &[String]) -> ExitCode {
    let task = match task_from_args(args, &docker(args, None)) {
        Ok(task) => task,
        Err(e) => return exec_exit_code(&args.log(&Obj::new()), Err(e)),
    };
    let docker = docker(args, Some(&task));
    let result = running(&task, args, &docker).and_then(|container| {
        let loaded = task.location().load()?;
        let loaded = loaded.ok_or_else(|| task.location().not_found())?;
        let found = Found {
            config: loaded.config,
            workspace: Some(loaded.workspace),
            container: Some(container),
            id_labels: task.id_labels(),
        };
        exec::exec(found, &container_options(args), &docker, command)
    });
    exec_exit_code(&docker.log, result)
}

/// `dcforge task run`: an agent on this computer that uses the environment.
fn run_agent(args: &Args, command: &[String]) -> ExitCode {
    let log = args.log(&Obj::new());
    match agent(args, command) {
        Ok(code) => code.into(),
        Err(e) => fail(&log, &e),
    }
}

fn agent(args: &Args, command: &[String]) -> Result<u8> {
    if args.bool("inside") {
        return Err(Error::described("--inside is not supported yet. Without it the agent runs on this computer, and its commands in the container."));
    }
    let task = task_from_args(args, &docker(args, None))?;
    let tool = integrate::check_session(command, &task.workspace)?;
    let docker = docker(args, Some(&task));
    log_start(&docker.log, &task.location());
    {
        let _lock = task.lock()?;
        bring_up(&task, args, &docker, &Consent::of_caller())?;
        prepare_protection(&task, &docker);
        protect::check_task(&docker, &task.id, &dev_container(&task, &docker)?)?;
    }
    bridge::ensure_daemon()?;
    let agent = integrate::start_session(tool, &task.workspace, &docker)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd = if cwd.starts_with(&task.workspace) {
        cwd
    } else {
        task.workspace.clone().into()
    };
    let mut process = Command::new(&command[0]);
    process.args(&agent.args).args(&command[1..]);
    process.current_dir(cwd);
    process.env(bridge::WORKSPACE_VARIABLE, &task.workspace);
    let child = process.spawn();
    let mut child =
        child.map_err(|e| Error::described(format!("'{}' can't be started: {e}", command[0])))?;
    process::outlive_signals(child.id() as i32);
    let status = child.wait()?;
    drop(agent);
    let signal = || 128 + status.signal().unwrap_or(0) as u8;
    Ok(status.code().map_or_else(signal, |code| code as u8))
}

/// The dev container, started if necessary.
fn running(task: &Task, args: &Args, docker: &Docker) -> Result<Value> {
    let is_running = |c: &Value| c["State"]["Status"] == "running";
    let container = dev_container(task, docker)?;
    if is_running(&container) {
        protect::check_task(docker, &task.id, &container)?;
        return Ok(container);
    }
    // Lifecycle commands could read the input of the command, unless somebody types it.
    let input = (!process::stdin_is_terminal())
        .then(process::take_stdin)
        .transpose()?;
    let resume = || {
        let _lock = task.lock()?;
        // Another process could have changed it in the meantime.
        if !is_running(&dev_container(task, docker)?) {
            let text = format!("Resuming task {}.", task.name());
            docker.log.write(&text, Level::Info);
            bring_up(task, args, docker, &Consent::OnlyApproved)?;
        }
        dev_container(task, docker)
    };
    let resumed = resume();
    if let Some(input) = input {
        process::restore_stdin(input)?;
    }
    resumed
}

fn run_pause(args: &Args) -> ExitCode {
    let log = args.log(&Obj::new());
    let outcome = task_from_args(args, &docker(args, None)).and_then(|task| {
        let docker = docker(args, Some(&task));
        log_start(&docker.log, &task.location());
        let _lock = task.lock()?;
        let stopped = pause(&task, &docker)?;
        let project = stopped.compose_projects.into_iter().next();
        Ok(vec![
            ("taskId", Some(task.id.into())),
            ("containerIds", Some(stopped.container_ids.into())),
            ("composeProjectName", project.map(Value::from)),
        ])
    });
    print(&log, outcome)
}

/// What all containers of the task have. Those from its images also have its ID, but not the other
/// label.
fn container_labels(task: &Task) -> Vec<String> {
    vec![task.id_label(), WORKSPACE_LABEL.to_owned()]
}

/// The containers of the task with all of its Compose project.
pub fn task_containers(task: &Task, docker: &Docker) -> Result<Vec<Value>> {
    let containers = docker.containers(&container_labels(task))?;
    let project = containers.iter().find_map(|c| label(c, PROJECT_LABEL));
    match project {
        Some(project) => docker.containers(&[format!("{PROJECT_LABEL}={project}")]),
        None => Ok(containers),
    }
}

/// Stops the containers. The caller has the lock of the task.
fn pause(task: &Task, docker: &Docker) -> Result<stop::Stopped> {
    stop_deaf(&task_containers(task, docker)?, docker);
    let options = stop::Options {
        location: &task.location(),
        container_id: None,
        id_labels: Some(container_labels(task)),
        remove: false,
        remove_volumes: false,
    };
    stop::stop(&options, docker)
}

fn run_rm(args: &Args) -> ExitCode {
    let log = args.log(&Obj::new());
    let run = || {
        let docker = docker(args, None);
        // Not only for tasks that have containers.
        let given = args.text("task");
        let id = match &given {
            Some(id) if state::is_id(id) => id.clone(),
            Some(id) => return Err(unknown_task(id)),
            None => task_from_args(args, &docker)?.id,
        };
        log_start(&docker.log, &Location::default());
        let _lock = TaskLock::new(&id)?;
        let removed = state::remove(&docker, &id)?;
        if given.is_some() && removed.is_empty() {
            return Err(unknown_task(&id));
        }
        Ok(vec![
            ("taskId", Some(id.into())),
            ("removed", Some(removed.to_json())),
        ])
    };
    print(&log, run())
}

fn run_list(args: &Args) -> ExitCode {
    let docker = docker(args, None);
    let tasks = match state::list(&docker) {
        Ok(tasks) => tasks,
        Err(e) if args.bool("json") => return print(&docker.log, Err(e)),
        Err(e) => return fail(&docker.log, &e),
    };
    if args.bool("json") {
        let tasks: Vec<_> = tasks.iter().map(task_json).collect();
        return exit_code(print_result(&json!({ "tasks": tasks })));
    }
    let header = ["TASK", "NAME", "STATUS", "PORTS", "WORKSPACE"];
    let mut rows = vec![header.map(str::to_owned).to_vec()];
    for task in &tasks {
        let ports: Vec<_> = ports::mappings(&task.containers)
            .iter()
            .map(ToString::to_string)
            .collect();
        let missing = if task.workspace_exists {
            ""
        } else {
            " (missing)"
        };
        rows.push(vec![
            task.id.clone(),
            task.name.clone(),
            task.status.name().to_owned(),
            if ports.is_empty() {
                "-".into()
            } else {
                ports.join(",")
            },
            format!("{}{missing}", task.workspace),
        ]);
    }
    let written = std::io::stdout().write_all(table(&rows).as_bytes());
    exit_code(written.is_ok())
}

fn task_json(task: &TaskState) -> Value {
    result(vec![
        ("taskId", Some(task.id.as_str().into())),
        ("name", Some(task.name.as_str().into())),
        ("status", Some(task.status.name().into())),
        ("workspaceFolder", Some(task.workspace.as_str().into())),
        ("configFile", Some(task.config.as_str().into())),
        ("workspaceExists", Some(task.workspace_exists.into())),
        (
            "composeProjectName",
            task.compose_project.as_deref().map(Value::from),
        ),
        (
            "ports",
            Some(ports::to_json(&ports::mappings(&task.containers))),
        ),
        ("created", Some(task.created.as_str().into())),
    ])
}

/// Aligns the columns of rows that have the same number of them.
fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.first().map_or(0, Vec::len);
    let length = |row: &Vec<String>, column: usize| row[column].chars().count();
    let width = |column| rows.iter().map(|row| length(row, column)).max();
    let widths: Vec<_> = (0..columns).filter_map(width).collect();
    let mut text = String::new();
    for row in rows {
        let cells = row.iter().zip(&widths);
        let line: Vec<_> = cells.map(|(c, width)| format!("{c:width$}")).collect();
        text += line.join("  ").trim_end();
        text.push('\n');
    }
    text
}

fn run_gc(args: &Args) -> ExitCode {
    let docker = docker(args, None);
    print(&docker.log, gc(args, &docker))
}

/// Removes the environments of tasks that are not needed anymore.
fn gc(args: &Args, docker: &Docker) -> Result<Entries> {
    let days = args.text("stopped-days").unwrap_or_default();
    let days: u64 = days.parse().map_err(|_| {
        Error::described(format!("Not a number of days for --stopped-days: {days}"))
    })?;
    let dry_run = args.bool("dry-run");
    log_start(&docker.log, &Location::default());
    let candidates = |tasks: &[TaskState]| state::gc_candidates(tasks, SystemTime::now(), days);
    let tasks = state::list(docker)?;
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    for (id, reason) in candidates(&tasks) {
        if !dry_run {
            let _lock = TaskLock::new(&id)?;
            // It could have been started or removed while we waited.
            if !candidates(&state::list(docker)?)
                .iter()
                .any(|(i, _)| *i == id)
            {
                continue;
            }
            if let Err(e) = state::remove(docker, &id) {
                log_error(&docker.log, &e);
                failed.push(id);
                continue;
            }
        }
        let name = tasks.iter().find(|t| t.id == id).map(|t| t.name.as_str());
        removed.push(json!({"taskId": id, "name": name, "reason": reason.name()}));
    }
    if !failed.is_empty() {
        let text = format!("Failed to remove the environments {}.", failed.join(", "));
        return Err(Error::described(text));
    }
    Ok(vec![
        ("dryRun", Some(dry_run.into())),
        ("removed", Some(removed.into())),
    ])
}

fn label<'a>(container: &'a Value, name: &str) -> Option<&'a str> {
    container["Config"]["Labels"][name].as_str()
}

/// Ends the containers whose first process ignores that it should end, like `sleep infinity`.
/// Docker would wait for ten seconds and then do the same.
fn stop_deaf(containers: &[Value], docker: &Docker) {
    let is_deaf = |container: &Value| {
        let signal = container["Config"]["StopSignal"].as_str().unwrap_or("");
        if container["State"]["Status"] != "running" || !matches!(signal, "" | "SIGTERM" | "15") {
            return false;
        }
        let read = ["exec", docker::id(container), "cat", "/proc/1/status"];
        docker
            .capture(&read)
            .is_ok_and(|status| ignores_sigterm(&status))
    };
    std::thread::scope(|scope| {
        for container in containers {
            scope.spawn(move || {
                if is_deaf(container) {
                    // If it fails, it is stopped with the others.
                    let _ = docker.capture(&["stop", "-t", "0", docker::id(container)]);
                }
            });
        }
    });
}

/// Whether the first process of a container is known to have no use for SIGTERM, from its
/// `/proc/1/status`. The kernel ignores the signal there if it has no handler. Others than these
/// programs could also wait for it, which can't be seen.
fn ignores_sigterm(status: &str) -> bool {
    let get = |name: &str| status.lines().find_map(|l| l.strip_prefix(name));
    let is_simple = get("Name:").is_some_and(|name| {
        let known = ["sleep", "tail", "cat", "sh", "ash", "dash", "bash"];
        known.contains(&name.trim())
    });
    let caught = get("SigCgt:").and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
    is_simple && caught.is_some_and(|mask| mask >> (libc::SIGTERM - 1) & 1 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_table() {
        let rows = [["ID", "NAME"], ["1", "long name"], ["1234", "b"]];
        let rows: Vec<Vec<String>> = rows.iter().map(|r| r.map(str::to_owned).to_vec()).collect();
        assert_eq!(table(&rows), "ID    NAME\n1     long name\n1234  b\n");
    }

    #[test]
    fn finds_who_ignores_sigterm() {
        let ignores = |name: &str, caught: &str| {
            ignores_sigterm(&format!("Name:\t{name}\nState:\tS\nSigCgt:\t{caught}\n"))
        };
        let (none, term) = ("0000000000000002", "0000000000004000");
        assert!(ignores("sleep", none));
        assert!(!ignores("sh", term));
        assert!(!ignores("docker-init", none));
        assert!(!ignores("sleep", "x"));
        assert!(!ignores_sigterm(""));
    }
}
