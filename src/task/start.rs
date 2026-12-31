//! Starts the environment of a task from what Docker knows about it, without its configuration:
//! somebody else can have changed that in the meantime.

use super::{approval, git_view, workspace, Task, TASK_LABEL, WORKSPACE_LABEL};
use crate::cli::Found;
use crate::compose::PROJECT_LABEL;
use crate::config::{Config, WorkspaceConfig};
use crate::container::{self, Container};
use crate::docker::{self, Docker, CONFIG_FILE_LABEL};
use crate::error::{Error, Result};
use crate::js::get_str;
use crate::lifecycle;
use crate::log::Level;
use crate::metadata::{self, Metadata};
use crate::subst::Context;
use serde_json::Value;
use std::time::{Duration, Instant};

/// How long services can take to become healthy.
const HEALTHY: Duration = Duration::from_secs(120);

pub fn is_running(container: &Value) -> bool {
    container["State"]["Status"] == "running"
}

/// Whether it is the dev container of a task, and not another service.
pub fn is_dev_container(container: &Value) -> bool {
    !container["Config"]["Labels"][CONFIG_FILE_LABEL].is_null()
}

/// The container with the configuration that its labels have.
pub fn found(task: &Task, container: Value) -> Found {
    let config = Config {
        context: Context {
            local_workspace_folder: Some(task.workspace.clone()),
            container_workspace_folder: Some(task.workspace.clone()),
            config_file: Some(task.config.clone()),
            id_labels: Some(task.id_labels()),
            container_env: None,
        },
        ..Default::default()
    };
    Found {
        config,
        workspace: Some(WorkspaceConfig {
            folder: Some(task.workspace.clone().into()),
            ..Default::default()
        }),
        container: Some(container),
        id_labels: task.id_labels(),
    }
}

/// The options of `up` for connecting to the container.
pub fn container_options() -> container::Options {
    container::Options {
        default_user_env_probe: "loginInteractiveShell".into(),
        ..Default::default()
    }
}

/// Starts the containers that the task already has. Reads nothing from the workspace. The caller
/// has the lock of the task.
pub fn start_existing(task: &Task, docker: &Docker) -> Result<Value> {
    let labels = [task.id_label(), WORKSPACE_LABEL.to_owned()];
    let mut containers = docker.containers(&labels)?;
    let project = |c: &Value| {
        c["Config"]["Labels"][PROJECT_LABEL]
            .as_str()
            .map(str::to_owned)
    };
    if let Some(project) = containers.iter().find_map(project) {
        containers = docker.containers(&[format!("{PROJECT_LABEL}={project}")])?;
    }
    let is_ours = |c: &Value| {
        let labels = &c["Config"]["Labels"];
        labels[TASK_LABEL] == *task.id && is_dev_container(c)
    };
    let dev = containers.iter().position(is_ours);
    let dev = dev.map(|i| containers.swap_remove(i));
    let dev = dev.ok_or_else(|| Error::described("This task has no environment."))?;
    workspace::check_schema(&dev)?;
    if is_running(&dev) {
        return Ok(dev);
    }
    for container in containers.iter().chain([&dev]).filter(|c| !is_running(c)) {
        if let Some(name) = approval::changed_mount(task, container)? {
            let text = approval::changed_text(&[name]);
            let text = format!("{text} Review it, then run 'dcforge task up' in a terminal.");
            return Err(Error::described(text));
        }
    }
    git_view::update(&task.workspace)?;
    start_services(&containers, docker)?;
    docker.capture(&["start", docker::id(&dev)])?;
    let dev = docker.inspect_container(docker::id(&dev))?;
    run_hooks(task, dev.clone(), docker)?;
    Ok(dev)
}

fn start_services(containers: &[Value], docker: &Docker) -> Result<()> {
    let mut stopped: Vec<_> = containers.iter().filter(|c| !is_running(c)).collect();
    while !stopped.is_empty() {
        // Some need others, for example to use their network.
        let mut failed = Vec::new();
        let mut last_error = None;
        for container in &stopped {
            if let Err(e) = docker.capture(&["start", docker::id(container)]) {
                failed.push(*container);
                last_error = Some(e);
            }
        }
        if let Some(e) = last_error.filter(|_| failed.len() == stopped.len()) {
            return Err(e);
        }
        stopped = failed;
    }
    let started = Instant::now();
    for container in containers {
        let id = docker::id(container);
        let health = |c: &Value| c["State"]["Health"]["Status"].as_str().map(str::to_owned);
        while started.elapsed() < HEALTHY {
            let now = docker.inspect_container(id)?;
            // Nothing more to wait for without a check, or if it has ended.
            if !is_running(&now) || health(&now).map_or(true, |h| h != "starting") {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(())
}

/// The commands for the start, which are in a label of the container.
fn run_hooks(task: &Task, details: Value, docker: &Docker) -> Result<()> {
    let found = found(task, details);
    let details = found.container.unwrap_or_default();
    let labels = Some(&found.id_labels[..]);
    let metadata = Metadata::from_container(&details, &found.config, &[], labels, &docker.log)?;
    let merged = metadata::merge(&found.config.config, &metadata.config);
    let options = container_options();
    let user = get_str(&merged, "remoteUser");
    let workspace = Some(task.workspace.as_str());
    let mut container = Container::connect(docker, &options, &details, workspace, user)?;
    let context = Context {
        container_env: Some(container.env.clone()),
        ..found.config.context
    };
    let merged = context.apply_obj(&merged)?;
    let options = lifecycle::Options::default();
    let result = lifecycle::run_hooks(&mut container, &metadata, &merged, &options);
    if let Err(e) = result {
        // The environment works, as with `task up`, which also leaves the container.
        docker.log.write(&format!("Error: {e}"), Level::Error);
    }
    Ok(())
}
