//! `devcontainer run-user-commands` and `devcontainer set-up`.

use crate::cli::Found;
use crate::container::{self, Container};
use crate::docker::{self, Docker};
use crate::error::{Error, Result};
use crate::js::{get_str, Obj};
use crate::lifecycle;
use crate::metadata::{self, Metadata};
use crate::subst::Context;

/// Runs the lifecycle commands that have not run yet. Returns why it stopped.
pub fn run_user_commands(
    found: Found,
    container_options: &container::Options,
    options: &lifecycle::Options,
    docker: &Docker,
) -> Result<&'static str> {
    let Found {
        mut config,
        workspace,
        container,
        id_labels,
    } = found;
    let details = container.ok_or_else(|| Error::new("Dev container not found."))?;
    config.update(|c| {
        c.id_labels = Some(id_labels.clone());
        c.container_env = Some(docker::env(&details));
    })?;
    let metadata = Metadata::from_container(&details, &config, &[], Some(&id_labels), &docker.log)?;
    let merged = metadata::merge(&config.config, &metadata.config);
    let workspace_folder = workspace.as_ref().and_then(|w| w.folder_str());
    let user = get_str(&merged, "remoteUser");
    let mut container =
        Container::connect(docker, container_options, &details, workspace_folder, user)?;
    let context = Context {
        container_env: Some(container.env.clone()),
        ..config.context
    };
    let merged = context.apply_obj(&merged)?;
    lifecycle::run_hooks(&mut container, &metadata, &merged, options)
}

/// Sets up a container that was not created by us. Returns the configurations.
pub fn set_up(
    found: Found,
    container_options: &container::Options,
    options: Option<&lifecycle::Options>,
    docker: &Docker,
) -> Result<(Obj, Obj)> {
    let Found {
        config,
        workspace,
        container,
        ..
    } = found;
    let details = container.ok_or_else(|| Error::new("Dev container not found."))?;
    let metadata = Metadata::from_container(&details, &config, &[], None, &docker.log)?;
    let merged = metadata::merge(&config.config, &metadata.config);
    let workspace_folder = workspace.as_ref().and_then(|w| w.folder_str());
    let user = get_str(&merged, "remoteUser");
    let mut container =
        Container::connect(docker, container_options, &details, workspace_folder, user)?;
    container.patch_system()?;
    let context = Context {
        container_env: Some(container.env.clone()),
        ..config.context
    };
    let merged = context.apply_obj(&merged)?;
    if let Some(options) = options {
        lifecycle::run_hooks(&mut container, &metadata, &merged, options)?;
    }
    Ok((context.apply_obj(&config.config)?, merged))
}
