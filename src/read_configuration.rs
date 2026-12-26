//! `devcontainer read-configuration`.

use crate::build::metadata_without_container;
use crate::cli::Found;
use crate::docker::{self, Docker};
use crate::error::Result;
use crate::js::Obj;
use crate::metadata::{self, Metadata};
use crate::{features, lockfile, oci};
use serde_json::Value;

pub struct Options {
    pub include_features: bool,
    pub include_merged: bool,
    pub additional_features: Obj,
}

pub struct Output {
    pub configuration: Obj,
    pub workspace: Option<Value>,
    pub features_configuration: Option<Value>,
    pub merged_configuration: Option<Obj>,
}

pub fn read_configuration(
    found: Found,
    options: &Options,
    docker: &Docker,
    oci: &oci::Client,
) -> Result<Output> {
    let Found {
        mut config,
        workspace,
        container,
        id_labels,
    } = found;
    if let Some(container) = &container {
        config.update(|c| {
            c.id_labels = Some(id_labels.clone());
            c.container_env = Some(docker::env(container));
        })?;
    }
    let needs_features =
        options.include_features || (options.include_merged && container.is_none());
    let features = if needs_features {
        features::resolve(
            oci,
            &config.config,
            config.path(),
            &docker.cwd,
            &options.additional_features,
            // It is only used and updated when building.
            lockfile::Mode::Ignore,
        )?
    } else {
        None
    };
    let sets = features.as_ref().map_or(&[][..], |f| &f.sets);
    let merged_configuration = if options.include_merged {
        let metadata = match &container {
            Some(container) => {
                let mut m = Metadata::from_container(
                    container,
                    &config,
                    sets,
                    Some(&id_labels),
                    &docker.log,
                )?;
                m.config = m
                    .config
                    .iter()
                    .map(|entry| config.context.apply_obj(entry))
                    .collect::<Result<_>>()?;
                m
            }
            None => metadata_without_container(docker, oci, &config, sets)?,
        };
        Some(metadata::merge(&config.config, &metadata.config))
    } else {
        None
    };
    Ok(Output {
        configuration: config.config,
        workspace: workspace.map(|w| w.to_json()),
        features_configuration: features.map(|f| f.to_json()),
        merged_configuration,
    })
}
