//! The commands of `dcforge task`.

use super::{Task, TASK_LABEL, WORKSPACE_LABEL};
use crate::cli::{exit_code, log_error, log_start, print_result, result, up_options};
use crate::docker::Docker;
use crate::error::{Error, Result};
use crate::js::Obj;
use crate::log::Log;
use crate::options::Args;
use crate::{lockfile, oci, paths, up};
use serde_json::{json, Value};
use std::process::ExitCode;

type Entries = Vec<(&'static str, Option<Value>)>;

pub fn run(args: &Args, _positionals: &[String]) -> ExitCode {
    match args.command() {
        "task up" => run_up(args),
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
    options.id_labels = Some(task.id_labels());
    options.update_uid_default = "on".into();
    options.container.default_user_env_probe = "loginInteractiveShell".into();
    // It would become part of the changes of the task.
    options.build.lockfile_mode = lockfile::Mode::ReadOnly;
    options.task = Some(task.clone());
    up::up(&options, docker, oci)
}

fn run_up(args: &Args) -> ExitCode {
    let log = args.log(&Obj::new());
    let outcome = task_from_args(args, &docker(args, None)).and_then(|task| {
        let docker = docker(args, Some(&task));
        log_start(&docker.log, &task.location());
        let _lock = task.lock()?;
        let up = task_up(&task, args, &docker, &args.oci(&docker.log)?)?;
        Ok(up_entries(&task, up))
    });
    print(&log, outcome)
}

fn up_entries(task: &Task, up: up::Success) -> Entries {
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
        ("ports", Some(json!([]))),
    ]
}
