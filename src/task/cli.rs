//! The commands of `dcforge task`.

use super::{ports, Task, TASK_LABEL, WORKSPACE_LABEL};
use crate::cli::{
    exec_exit_code, exit_code, log_error, log_start, print_result, result, up_options, Found,
};
use crate::compose::PROJECT_LABEL;
use crate::docker::{self, Docker};
use crate::error::{Error, Result};
use crate::js::Obj;
use crate::log::{Level, Log};
use crate::options::Args;
use crate::{container, exec, lockfile, oci, paths, process, stop, up};
use serde_json::Value;
use std::process::ExitCode;

type Entries = Vec<(&'static str, Option<Value>)>;

pub fn run(args: &Args, positionals: &[String]) -> ExitCode {
    match args.command() {
        "task up" => run_up(args, false),
        "task resume" => run_up(args, true),
        "task ports" => run_ports(args),
        "task pause" => run_pause(args),
        "task exec" | "task shell" => run_exec(args, positionals),
        name => {
            eprintln!("'{name}' does not exist yet.");
            ExitCode::FAILURE
        }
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
    let labels = [format!("{TASK_LABEL}={id}"), WORKSPACE_LABEL.to_owned()];
    let container = docker.find_container(&labels)?;
    let task = container.and_then(|c| Task::from_labels(&c["Config"]["Labels"]));
    task.ok_or_else(|| {
        Error::described(format!(
            "There is no task with the ID '{id}'. 'dcforge task list' shows all."
        ))
    })
}

/// Docker for the folder of the task, or for the current one until the task is known.
fn docker(args: &Args, task: Option<&Task>) -> Docker {
    let location = task.map(Task::location).unwrap_or_default();
    Docker {
        task: task.map(|t| t.id.clone()),
        ..args.docker(&location, &Obj::new())
    }
}

/// `up` for the task. The caller has its lock.
fn task_up(task: &Task, args: &Args, docker: &Docker, oci: &oci::Client) -> Result<up::Success> {
    let mut options = up_options(args, task.location(), Obj::new());
    options.container = container_options(args);
    options.id_labels = Some(task.id_labels());
    options.update_uid_default = "on".into();
    // It would become part of the changes of the task.
    options.build.lockfile_mode = lockfile::Mode::ReadOnly;
    options.task = Some(task.clone());
    up::up(&options, docker, oci)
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
    docker.find_container(&task.id_labels())?.ok_or_else(error)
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
        let up = task_up(&task, args, &docker, &args.oci(&docker.log)?)?;
        let ports = ports(&task, &docker)?;
        Ok(up_entries(&task, up, ports))
    });
    print(&log, outcome)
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

/// The dev container, started if necessary.
fn running(task: &Task, args: &Args, docker: &Docker) -> Result<Value> {
    let is_running = |c: &Value| c["State"]["Status"] == "running";
    let container = dev_container(task, docker)?;
    if is_running(&container) {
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
            task_up(task, args, docker, &args.oci(&docker.log)?)?;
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
fn task_containers(task: &Task, docker: &Docker) -> Result<Vec<Value>> {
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
