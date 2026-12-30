//! `devcontainer stop` and `devcontainer down`, which upstream does not have.
//! https://github.com/devcontainers/cli/issues/386

use crate::compose::{self, Project};
use crate::config::Location;
use crate::docker::{self, Docker, CONFIG_FILE_LABEL, HOST_FOLDER_LABEL};
use crate::error::{Error, Result};
use crate::js::get_str;
use crate::log::{Level, Log};
use serde_json::Value;

pub struct Options<'a> {
    pub location: &'a Location,
    pub container_id: Option<String>,
    pub id_labels: Option<Vec<String>>,
    /// Also removes the containers.
    pub remove: bool,
    /// Also removes volumes, the only place where data of the user can be lost.
    pub remove_volumes: bool,
}

/// What was stopped or removed. Nothing if there was nothing to do.
#[derive(Debug, Default)]
pub struct Stopped {
    pub container_ids: Vec<String>,
    pub compose_projects: Vec<String>,
}

fn label<'a>(container: &'a Value, name: &str) -> Option<&'a str> {
    let labels = container["Config"]["Labels"].as_object()?;
    get_str(labels, name).filter(|v| !v.is_empty())
}

/// The dev containers, with other means than `up` if there is no configuration anymore.
fn find(options: &Options, docker: &Docker) -> Result<Vec<Value>> {
    if let Some(id) = &options.container_id {
        return Ok(vec![docker.inspect_container(id)?]);
    }
    if let Some(labels) = &options.id_labels {
        return docker.containers(labels);
    }
    let root = options.location.workspace_root();
    let root = root.ok_or_else(|| Error::new("A workspace folder is required."))?;
    let mut containers = docker.containers(&[format!("{HOST_FOLDER_LABEL}={root}")])?;
    // A folder can have a container for each of its configurations.
    if let Some(config) = options.location.config_path() {
        containers.retain(|c| label(c, CONFIG_FILE_LABEL).map_or(true, |l| l == config));
    }
    Ok(containers)
}

/// The project of the configuration, if its other containers are left.
fn find_project(options: &Options, docker: &Docker) -> Result<Option<String>> {
    if options.container_id.is_some() || options.id_labels.is_some() {
        return Ok(None);
    }
    let Some(root) = options.location.workspace_root() else {
        return Ok(None);
    };
    let Some(loaded) = options.location.load()? else {
        return Ok(None);
    };
    if !loaded.config.config.contains_key("dockerComposeFile") {
        return Ok(None);
    }
    let name = Project::read(docker, &loaded.config)?.name(root)?;
    // The user could have started one of the same name without a dev container.
    let containers = docker.containers(&[format!("{}={name}", compose::PROJECT_LABEL)])?;
    let is_ours = |c: &Value| {
        let files = label(c, compose::FILES_LABEL).unwrap_or("");
        files.contains(compose::START_FILE)
    };
    let dev = containers.iter().filter(|c| is_ours(c));
    let others: Vec<_> = dev.map(|c| docker::owner_mismatch(c, root, None)).collect();
    // Nothing would look like there is no such project.
    if let (Some(Some(other)), true) = (others.first(), others.iter().all(Option::is_some)) {
        return Err(docker::owner_error(&name, other));
    }
    Ok((!others.is_empty()).then_some(name))
}

pub fn stop(options: &Options, docker: &Docker) -> Result<Stopped> {
    let mut stopped = Stopped::default();
    for container in find(options, docker)? {
        match label(&container, compose::PROJECT_LABEL) {
            Some(project) => {
                if !stopped.compose_projects.iter().any(|p| p == project) {
                    stopped.compose_projects.push(project.to_owned());
                }
            }
            None => {
                let id = docker::id(&container).to_owned();
                stop_container(&id, options, docker)?;
                stopped.container_ids.push(id);
            }
        }
    }
    if stopped.container_ids.is_empty() && stopped.compose_projects.is_empty() {
        stopped
            .compose_projects
            .extend(find_project(options, docker)?);
    }
    for project in &stopped.compose_projects {
        let labels = [format!("{}={project}", compose::PROJECT_LABEL)];
        let containers = docker.containers(&labels)?;
        let ids: Vec<_> = containers
            .iter()
            .map(|c| docker::id(c).to_owned())
            .collect();
        stop_project(
            project,
            &ids,
            options.remove,
            options.remove_volumes,
            docker,
        )?;
        stopped.container_ids.extend(ids);
    }
    if stopped.container_ids.is_empty() {
        docker.log.write("Dev container not found.", Level::Info);
    }
    Ok(stopped)
}

fn step<T>(log: &Log, text: &str, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let started = log.start(text, Level::Info);
    let result = run()?;
    log.stop(text, started, Level::Info);
    Ok(result)
}

fn stop_container(id: &str, options: &Options, docker: &Docker) -> Result<()> {
    step(&docker.log, "Stopping container", || {
        docker.capture(&["stop", id])
    })?;
    if !options.remove {
        return Ok(());
    }
    step(&docker.log, "Removing container", || {
        let volumes: &[&str] = if options.remove_volumes { &["-v"] } else { &[] };
        docker.capture(&[&["rm"], volumes, &[id]].concat())
    })?;
    Ok(())
}

/// Removes the containers and networks of a project, and leaves its volumes.
pub fn remove_project(name: &str, docker: &Docker) -> Result<()> {
    let containers = docker.containers(&[format!("{}={name}", compose::PROJECT_LABEL)])?;
    let ids: Vec<_> = containers
        .iter()
        .map(|c| docker::id(c).to_owned())
        .collect();
    stop_project(name, &ids, true, false, docker)
}

/// Stops or removes all containers of a project, also with other profiles.
fn stop_project(
    name: &str,
    ids: &[String],
    remove: bool,
    remove_volumes: bool,
    docker: &Docker,
) -> Result<()> {
    if docker.compose_finds_projects()? {
        // Without the files, which could have changed or be gone.
        let mut args = compose::global_args(name, &[]);
        args.push(if remove { "down" } else { "stop" }.into());
        if remove && remove_volumes {
            args.push("--volumes".into());
        }
        return docker.compose_show_anywhere(&args);
    }
    let with_ids = |args: &[&str]| -> Vec<String> {
        let args = args.iter().map(|a| a.to_string());
        args.chain(ids.iter().cloned()).collect()
    };
    if !ids.is_empty() {
        step(&docker.log, "Stopping containers", || {
            docker.capture(&with_ids(&["stop"]))
        })?;
    }
    if !remove {
        return Ok(());
    }
    step(&docker.log, "Removing containers and networks", || {
        if !ids.is_empty() {
            let volumes: &[&str] = if remove_volumes { &["-v"] } else { &[] };
            docker.capture(&with_ids(&[&["rm", "-f"], volumes].concat()))?;
        }
        if docker.is_podman() {
            // podman-compose starts the containers in a pod. Not removed if others are in there.
            let _ = docker.capture(&["pod", "rm", &format!("pod_{name}")]);
        }
        remove_labelled("network", name, docker)?;
        if remove_volumes {
            remove_labelled("volume", name, docker)?;
        }
        Ok(())
    })
}

/// Removes the networks or volumes of a project.
fn remove_labelled(kind: &str, project: &str, docker: &Docker) -> Result<()> {
    let filter = format!("label={}={project}", compose::PROJECT_LABEL);
    let names = docker.capture(&[kind, "ls", "-q", "--filter", &filter])?;
    for name in names.lines().filter(|n| !n.is_empty()) {
        docker.capture(&[kind, "rm", name])?;
    }
    Ok(())
}
