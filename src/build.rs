//! Building the image of a dev container, and `devcontainer build`. Ported from upstream's
//! `singleContainer.ts`, `containerFeatures.ts` and `devContainersSpecCLI.ts`.

use crate::config::{build, dockerfile_paths, is_dockerfile_config, Config, Location};
use crate::control_manifest::ensure_no_disallowed_features;
use crate::docker::{self, to_image_name, Docker};
use crate::dockerfile::{ensure_final_stage_name, strip_syntax, Dockerfile, Variables};
use crate::error::{Error, Result};
use crate::feature_layers::{self, Layers, CONTENT_IMAGE};
use crate::features::{self, FeatureSet};
use crate::js::{get_str, str_list, to_js_string, Obj};
use crate::log::Level;
use crate::metadata::Metadata;
use crate::oci::{self, Platform};
use crate::semver::Version;
use crate::{compose, lockfile, paths};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Options {
    pub use_buildkit: bool,
    pub no_cache: bool,
    pub cache_from: Vec<String>,
    pub cache_to: Option<String>,
    pub platform: Option<String>,
    pub push: bool,
    pub output: Option<String>,
    pub secrets: Vec<Secret>,
    pub labels: Vec<String>,
    pub additional_features: Obj,
    pub skip_persisting_customizations: bool,
    pub omit_remote_env_from_metadata: bool,
    pub omit_syntax_directive: bool,
    pub lockfile_mode: lockfile::Mode,
    /// Where to keep files between runs instead of in the cache folder.
    pub user_data_folder: Option<String>,
}

/// A secret for the commands of a build.
#[derive(Clone, Debug, PartialEq)]
pub struct Secret {
    pub id: String,
    pub source: SecretSource,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SecretSource {
    File(String),
    Env(String),
}

impl Secret {
    /// Parses `id=<id>` with `,src=<path>` or `,env=<variable>`. Without, it is the variable with the
    /// name of the ID, also in upper case.
    pub fn parse(text: &str) -> Option<Self> {
        let (id, source) = match text.strip_prefix("id=")?.split_once(',') {
            Some((id, source)) => (id, Some(source.split_once('=')?)),
            None => (&text[3..], None),
        };
        let source = match source {
            Some(("src" | "source", path)) if !path.is_empty() => {
                SecretSource::File(paths::absolute(path))
            }
            Some(("env", name)) if !name.is_empty() => SecretSource::Env(name.to_owned()),
            Some(_) => return None,
            None if std::env::var_os(id).is_some() => SecretSource::Env(id.to_owned()),
            None => SecretSource::Env(id.to_uppercase()),
        };
        let is_valid = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        let id = Some(id).filter(|id| !id.is_empty() && id.chars().all(is_valid))?;
        Some(Secret {
            id: id.to_owned(),
            source,
        })
    }

    /// The value of the option of `docker buildx build`.
    fn option(&self) -> String {
        match &self.source {
            SecretSource::File(path) => format!("id={},src={path}", self.id),
            SecretSource::Env(name) => format!("id={},env={name}", self.id),
        }
    }
}

impl Options {
    pub fn persisted_folder(&self) -> Result<String> {
        let folder = self.user_data_folder.clone();
        folder.map_or_else(paths::create_cache_folder, Ok)
    }
}

/// The image to create the container from.
pub struct Image {
    pub names: Vec<String>,
    pub metadata: Metadata,
    /// The metadata for the container's label if the image does not have it.
    pub label: Option<String>,
    /// From `docker inspect`, unless it is a new image.
    details: Option<Value>,
}

impl Image {
    pub fn details(&self, docker: &Docker) -> Result<Value> {
        let inspect = || docker.inspect_image(&self.names[0], false);
        self.details.clone().map_or_else(inspect, Ok)
    }
}

/// `devcontainer build`. Returns the names of the image, or its name with Docker Compose.
pub fn build_command(
    location: &Location,
    names: &[String],
    options: &Options,
    docker: &Docker,
    oci: &oci::Client,
) -> Result<Value> {
    let config = location.load()?.ok_or_else(|| location.not_found())?.config;
    if options.push && options.output.is_some() {
        return Err(Error::described(
            "--push true cannot be used with --output.",
        ));
    }
    let additional = &options.additional_features;
    ensure_no_disallowed_features(&config.config, additional, None, docker, oci)?;
    if !is_dockerfile_config(&config.config) && config.config.contains_key("dockerComposeFile") {
        let unsupported = [
            (options.output.is_some(), "--output"),
            (options.cache_to.is_some(), "--cache-to"),
        ];
        if let Some((_, flags)) = unsupported.iter().find(|(used, _)| *used) {
            return Err(Error::described(format!("{flags} not supported.")));
        }
        return compose::build(location, &config, names, options, docker, oci);
    }
    let builder = Builder::new(options, docker, oci, &config);
    Ok(builder.build(names, false)?.names.into())
}

/// The name for images built for a workspace folder.
pub fn folder_image_name(docker: &Docker) -> String {
    let cwd = &docker.cwd;
    let hash = Sha256::digest(cwd.as_bytes());
    let hash: Vec<_> = hash.iter().map(|b| format!("{b:02x}")).collect();
    let name = to_image_name(&format!("vsc-{}-{}", paths::basename(cwd), hash.concat()));
    match &docker.task {
        Some(task) => format!("{name}-{task}"),
        None => name,
    }
}

/// What an image is based on.
pub struct Base {
    pub user: String,
    /// The user of the service with Docker Compose.
    pub service_user: Option<String>,
    pub metadata: Metadata,
    dockerfile: Option<Dockerfile>,
    /// Of the image if it is not a Dockerfile.
    details: Option<Value>,
}

/// The Dockerfile parts and options that add Features and metadata to an image.
pub struct Extension {
    pub folder: BuildFolder,
    pub prefix: String,
    pub stages: String,
    pub build_args: Vec<String>,
    /// The build context with the Features, for BuildKit.
    pub build_context: Option<String>,
    security_options: Vec<String>,
    pub features: Vec<FeatureSet>,
}

pub const TARGET_STAGE: &str = "dev_containers_target_stage";

pub struct Builder<'a> {
    options: &'a Options,
    docker: &'a Docker,
    oci: &'a oci::Client,
    config: &'a Config,
    /// The version of buildx if it is used, which might be unknown.
    buildx: Option<Option<Version>>,
}

impl<'a> Builder<'a> {
    pub fn new(
        options: &'a Options,
        docker: &'a Docker,
        oci: &'a oci::Client,
        config: &'a Config,
    ) -> Self {
        let buildx = options.use_buildkit.then(|| docker.buildx_version());
        Builder {
            options,
            docker,
            oci,
            config,
            buildx: buildx.flatten(),
        }
    }

    pub fn uses_buildkit(&self) -> bool {
        self.buildx.is_some()
    }

    /// Passes the Features in an image, not in a build context.
    pub fn without_build_contexts(mut self) -> Self {
        self.buildx = None;
        self
    }

    /// Builds the image with the Features. Without any, an image might be used as it is if its
    /// metadata can be in a label of the container.
    pub fn build(&self, names: &[String], can_label_container: bool) -> Result<Image> {
        if is_dockerfile_config(&self.config.config) {
            self.build_dockerfile(names)
        } else {
            self.extend_image(names, can_label_container)
        }
    }

    pub fn omitted_metadata(&self) -> &'static [&'static str] {
        if self.options.omit_remote_env_from_metadata {
            &["remoteEnv"]
        } else {
            &[]
        }
    }

    pub fn features(&self) -> Result<Option<(Vec<FeatureSet>, BuildFolder)>> {
        let config = features::resolve(
            self.oci,
            &self.config.config,
            self.config.path(),
            &self.docker.cwd,
            &self.options.additional_features,
            self.options.lockfile_mode,
        )?;
        Ok(config.map(|c| (c.sets, BuildFolder(c.folder.into()))))
    }

    pub fn extension(
        &self,
        base: &Base,
        base_name: &str,
        features: Option<(Vec<FeatureSet>, BuildFolder)>,
    ) -> Result<Extension> {
        let dockerfile = base.dockerfile.as_ref();
        let syntax = dockerfile
            .and_then(|d| d.syntax.as_deref())
            .filter(|_| !self.options.omit_syntax_directive);
        let directive = syntax.map_or(String::new(), |s| format!("# syntax={s}"));
        let base_arg = format!("_DEV_CONTAINERS_BASE_IMAGE={base_name}");
        let Some((sets, folder)) = features else {
            let metadata = base.metadata.clone();
            let metadata = metadata.with_config(self.config, self.omitted_metadata());
            let label = metadata.dockerfile_label();
            return Ok(Extension {
                folder: BuildFolder::create()?,
                prefix: format!("{directive}\n    ARG _DEV_CONTAINERS_BASE_IMAGE=scratch\n"),
                stages: format!("\nFROM $_DEV_CONTAINERS_BASE_IMAGE AS {TARGET_STAGE}\n{label}\n"),
                build_args: vec![base_arg],
                build_context: None,
                security_options: Vec::new(),
                features: Vec::new(),
            });
        };

        let version = self.buildx.as_ref().and_then(Option::as_ref);
        let use_build_context = version.is_some_and(|v| v.is_at_least(0, 8));
        let omitted: &[&str] = if self.options.skip_persisting_customizations {
            &["customizations"]
        } else {
            &[]
        };
        let metadata = base.metadata.clone();
        let metadata = metadata
            .with_features(&sets, self.config, omitted)?
            .with_config(self.config, self.omitted_metadata());
        let find_user = |key| metadata.config.iter().rev().find_map(|e| get_str(e, key));
        let container_user = find_user("containerUser")
            .or(base.service_user.as_deref())
            .unwrap_or(&base.user);
        let remote_user = find_user("remoteUser").unwrap_or(container_user);
        // Others can build at the same time.
        let content_image = match &self.docker.task {
            Some(task) => format!("{CONTENT_IMAGE}-{task}"),
            None => CONTENT_IMAGE.to_owned(),
        };
        let layers = Layers {
            content_image: &content_image,
            features: &sets,
            container_user,
            remote_user,
            use_build_context,
            secrets: &self.options.secrets,
            label: &metadata.dockerfile_label(),
            container_env: self
                .config
                .config
                .get("containerEnv")
                .and_then(Value::as_object),
        };

        let supports_contexts = dockerfile.is_some_and(Dockerfile::supports_build_contexts);
        let needs_directive = !self.options.omit_syntax_directive
            && use_build_context
            && !supports_contexts
            && !self
                .docker
                .engine_version()
                .is_some_and(|v| v.is_at_least(23, 0));
        let directive = if needs_directive {
            "# syntax=docker/dockerfile:1.4".to_owned()
        } else {
            directive
        };

        let builtin = format!("_CONTAINER_USER={container_user}\n_REMOTE_USER={remote_user}\n");
        let path = folder.0.join(feature_layers::BUILTIN_ENV);
        paths::write_new(&path, builtin.as_bytes(), 0o644)?;
        for set in &sets {
            let id = get_str(&set.feature, "consecutiveId").unwrap_or("");
            for (name, content) in feature_layers::files(set) {
                let path = folder.0.join(id).join(name);
                paths::write_new(&path, content.as_bytes(), 0o644)?;
            }
        }
        let mut build_context = None;
        let mut security_options = Vec::new();
        let folder_path = folder.0.to_string_lossy();
        if use_build_context {
            let context = format!("dev_containers_feature_content_source={folder_path}");
            build_context = Some(context);
            if self.needs_label_disabled() {
                security_options.push("label=disable".to_owned());
            }
        } else {
            let dockerfile = folder.0.join("Dockerfile.buildContent");
            let content = "\n\tFROM scratch\n\tCOPY . /tmp/build-features/\n\t";
            std::fs::write(&dockerfile, content)?;
            let dockerfile = dockerfile.to_string_lossy();
            let mut args = Args::default();
            args.add(&["build", "-t", &content_image, "-f", &dockerfile]);
            args.add_all("--label", &self.docker.image_labels());
            args.add(&[&folder_path]);
            self.docker.show(&args.0)?;
        }
        Ok(Extension {
            prefix: format!("{directive}\nARG _DEV_CONTAINERS_BASE_IMAGE=scratch\n"),
            stages: layers.dockerfile(),
            build_args: vec![
                base_arg,
                format!("_DEV_CONTAINERS_IMAGE_USER={}", base.user),
                format!("_DEV_CONTAINERS_FEATURE_CONTENT_SOURCE={content_image}"),
            ],
            build_context,
            security_options,
            features: sets,
            folder,
        })
    }

    /// Whether Podman's builds can't read the Features because of SELinux.
    fn needs_label_disabled(&self) -> bool {
        if !cfg!(target_os = "linux") || !self.docker.is_podman() {
            return false;
        }
        let output = std::process::Command::new("getenforce").output();
        let enforce = output.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        enforce.is_ok_and(|mode| mode != "Disabled") && {
            let args = ["info", "-f", "{{.Host.Security.SELinuxEnabled}}"];
            self.docker.capture(&args).is_ok_and(|s| s.trim() == "true")
        }
    }

    pub fn metadata(&self, base: Metadata, features: &[FeatureSet]) -> Result<Metadata> {
        let metadata = base.with_features(features, self.config, &[])?;
        Ok(metadata.with_config(self.config, &[]))
    }

    /// Adds the Features and metadata to an existing image.
    fn extend_image(&self, names: &[String], can_label_container: bool) -> Result<Image> {
        let image = get_str(&self.config.config, "image").ok_or_else(|| {
            Error::described("No image information specified in devcontainer.json.")
        })?;
        let base = self.base_image(image)?;
        let features = self.features()?;
        if features.is_none() && can_label_container {
            let metadata = base.metadata.clone();
            let label = metadata.with_config(self.config, self.omitted_metadata());
            return Ok(Image {
                names: vec![image.to_owned()],
                metadata: self.metadata(base.metadata, &[])?,
                label: Some(label.label_value()),
                details: base.details,
            });
        }
        let extension = self.extension(&base, image, features)?;
        let dockerfile = extension.folder.0.join("Dockerfile.extended");
        std::fs::write(
            &dockerfile,
            format!("{}{}", extension.prefix, extension.stages),
        )?;
        self.check_buildkit_options()?;

        let folder_name = folder_image_name(self.docker);
        let names = if names.is_empty() {
            let name = if image.starts_with(&folder_name) {
                image
            } else {
                &folder_name
            };
            vec![format!("{name}-features")]
        } else {
            names.to_vec()
        };
        let mut args = Args::default();
        self.add_buildkit_options(&mut args)?;
        if self.buildx.is_some() {
            if !self.options.no_cache {
                args.add_all("--cache-from", &self.options.cache_from);
            }
            args.add_all("--build-context", extension.build_context.as_slice());
            args.add_all("--security-opt", &extension.security_options);
        }
        if self.options.no_cache {
            args.add(&["--no-cache"]);
        }
        args.add_all("--build-arg", &extension.build_args);
        args.add(&["--target", TARGET_STAGE]);
        args.add(&["-f", &dockerfile.to_string_lossy()]);
        args.add_all("-t", &names);
        args.add_all("--label", &self.options.labels);
        args.add_all("--label", &self.docker.image_labels());
        let context = format!("{}/empty-folder", paths::create_cache_folder()?);
        std::fs::create_dir_all(&context)?;
        args.add(&[&context]);
        self.docker.show(&args.0)?;
        Ok(Image {
            names,
            metadata: self.metadata(base.metadata, &extension.features)?,
            label: None,
            details: base.details,
        })
    }

    pub fn base_image(&self, name: &str) -> Result<Base> {
        let platform = target_platform(self.options);
        let details = inspect_image(name, &platform, self.docker, self.oci)?;
        Ok(Base {
            user: docker::user(&details).to_owned(),
            service_user: None,
            metadata: Metadata::from_label(&details["Config"], self.config, &self.docker.log)?,
            dockerfile: None,
            details: Some(details),
        })
    }

    fn build_dockerfile(&self, names: &[String]) -> Result<Image> {
        let config = &self.config.config;
        let build = build(config).cloned().unwrap_or_default();
        let (path, context) = dockerfile_paths(config);
        let (mut text, base) = self.read_dockerfile(&path, &build)?;
        let stage = match get_str(&build, "target") {
            Some(target) => target.to_owned(),
            None => {
                let (stage, modified) =
                    ensure_final_stage_name(&text, "dev_container_auto_added_stage_label")?;
                text = modified.unwrap_or(text);
                stage
            }
        };
        // Upstream always extends the Dockerfile to add the metadata label.
        let extension = self.extension(&base, &stage, self.features()?)?;
        let extended = format!(
            "{}{}\n{}",
            extension.prefix,
            strip_syntax(&text),
            extension.stages
        );
        let dockerfile = extension.folder.0.join("Dockerfile-with-features");
        std::fs::write(&dockerfile, extended)?;
        copy_dockerignore(&path, &dockerfile)?;
        self.check_buildkit_options()?;

        let names = if names.is_empty() {
            // Other tasks have the same configuration.
            let image = get_str(config, "image").filter(|_| self.docker.task.is_none());
            let image = image.map(str::to_owned);
            vec![image.unwrap_or_else(|| folder_image_name(self.docker))]
        } else {
            names.to_vec()
        };
        let mut args = Args::default();
        self.add_buildkit_options(&mut args)?;
        args.add(&["-f", &dockerfile.to_string_lossy()]);
        args.add_all("-t", &names);
        args.add(&["--target", TARGET_STAGE]);
        if self.options.no_cache {
            args.add(&["--no-cache"]);
            if self.buildx.is_some() {
                args.add(&["--pull"]);
            }
        } else {
            let configured = match build.get("cacheFrom") {
                Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
                other => str_list(other),
            };
            args.add_all("--cache-from", &self.options.cache_from);
            args.add_all("--cache-from", &configured);
        }
        if let Some(Value::Object(build_args)) = build.get("args") {
            for (key, value) in build_args {
                args.add(&["--build-arg", &format!("{key}={}", to_js_string(value))]);
            }
        }
        args.0.extend(str_list(build.get("options")));
        args.add_all("--build-context", extension.build_context.as_slice());
        args.add_all("--build-arg", &extension.build_args);
        args.add_all("--security-opt", &extension.security_options);
        args.add_all("--label", &self.docker.image_labels());
        args.add(&[&context]);
        self.docker
            .show(&args.0)
            .map_err(|e| describe_failure(e, "An error occurred building the image."))?;
        Ok(Image {
            names,
            metadata: self.metadata(base.metadata, &extension.features)?,
            label: None,
            details: None,
        })
    }

    /// Reads a Dockerfile for a build with `args` and `target`.
    pub fn read_dockerfile(&self, path: &str, build: &Obj) -> Result<(String, Base)> {
        let text = std::fs::read(path).map_err(|e| Error::open(&e, path))?;
        let text = String::from_utf8_lossy(&text).into_owned();
        let dockerfile = Dockerfile::parse(&text);
        let nothing = Obj::new();
        let build_args = build.get("args").and_then(Value::as_object);
        let platform = target_platform(self.options);
        let mut vars = Variables {
            build_args: build_args.unwrap_or(&nothing),
            platform: &platform_args(&platform),
            env: &nothing,
        };
        let target = get_str(build, "target");
        let image = dockerfile.base_image(&vars, target);
        // `scratch` has no metadata and can't be inspected.
        let image = image.filter(|i| !i.is_empty() && i != "scratch");
        let base = image.map(|i| self.base_image(&i)).transpose()?;
        let env = base
            .as_ref()
            .and_then(|b| b.details.as_ref())
            .map(docker::env);
        let env = env.unwrap_or_default();
        vars.env = &env;
        let user = dockerfile.user(&vars, target);
        let (base_user, metadata) = match base {
            Some(base) => (base.user, base.metadata),
            None => ("root".into(), Metadata::default()),
        };
        let base = Base {
            user: user.unwrap_or(base_user),
            service_user: None,
            metadata,
            dockerfile: Some(dockerfile),
            details: None,
        };
        Ok((text, base))
    }

    pub fn check_buildkit_options(&self) -> Result<()> {
        let needs_buildkit = self.options.platform.is_some() || self.options.push;
        if self.buildx.is_none() && needs_buildkit {
            return Err(Error::described(
                "--platform or --push require BuildKit enabled.",
            ));
        }
        if self.buildx.is_none() && !self.options.secrets.is_empty() {
            return Err(Error::described("--build-secret requires BuildKit."));
        }
        Ok(())
    }

    /// Whether the generated Dockerfile has to be in a build context, because Docker Compose does not
    /// allow buildx to read it. https://github.com/devcontainers/cli/issues/1320
    pub fn needs_readable_dockerfile(&self) -> bool {
        let version = self.buildx.as_ref().and_then(Option::as_ref);
        version.is_some_and(|v| Version::parse("0.37.2").is_some_and(|broken| *v >= broken))
    }

    pub fn check_push(&self) -> Result<()> {
        if self.docker.is_podman() {
            return Err(Error::described(
                "--push is not supported with Podman, push the image with 'podman push' instead.",
            ));
        }
        Ok(())
    }

    fn add_buildkit_options(&self, args: &mut Args) -> Result<()> {
        if self.buildx.is_none() {
            args.add(&["build"]);
            return Ok(());
        }
        args.add(&["buildx", "build"]);
        if let Some(platform) = &self.options.platform {
            let text = format!("Setting BuildKit platform(s): {platform}");
            self.docker.log.write(&text, Level::Trace);
            args.add(&["--platform", platform]);
        }
        if self.options.push {
            self.check_push()?;
            args.add(&["--push"]);
        } else if let Some(output) = &self.options.output {
            args.add(&["--output", output]);
        } else {
            args.add(&["--load"]);
        }
        let secrets: Vec<_> = self.options.secrets.iter().map(Secret::option).collect();
        args.add_all("--secret", &secrets);
        let cache_to = self.options.cache_to.as_deref();
        if let Some(cache_to) = cache_to {
            args.add(&["--cache-to", cache_to]);
        }
        let cache_to = cache_to.unwrap_or("").to_lowercase();
        let compact: String = cache_to.split_whitespace().collect();
        if !compact.contains("type=inline") {
            args.add(&["--build-arg", "BUILDKIT_INLINE_CACHE=1"]);
        }
        Ok(())
    }
}

/// BuildKit looks for a `<Dockerfile>.dockerignore` next to the Dockerfile, which is ours.
/// https://github.com/devcontainers/cli/issues/969
pub fn copy_dockerignore(dockerfile: &str, ours: &Path) -> Result<()> {
    let file = format!("{dockerfile}.dockerignore");
    if Path::new(&file).is_file() {
        let copy = format!("{}.dockerignore", ours.display());
        std::fs::copy(&file, copy).map_err(|e| Error::open(&e, &file))?;
    }
    Ok(())
}

/// Describes the error of a failed build.
pub fn describe_failure(e: Error, description: &str) -> Error {
    let denied = [
        "could not resolve image due to policy",
        "source denied by policy",
    ];
    let is_denied = denied.iter().any(|t| e.output.contains(t));
    e.describe(if is_denied {
        "Could not resolve image due to policy."
    } else {
        description
    })
}

#[derive(Default)]
struct Args(Vec<String>);

impl Args {
    fn add(&mut self, args: &[&str]) {
        self.0.extend(args.iter().map(|a| a.to_string()));
    }

    /// Adds an option once for each value.
    fn add_all(&mut self, option: &str, values: &[String]) {
        for value in values {
            self.add(&[option, value]);
        }
    }
}

/// The details of an image, from its registry or by pulling it if it does not exist locally.
pub fn inspect_image(
    name: &str,
    platform: &Platform,
    docker: &Docker,
    oci: &oci::Client,
) -> Result<Value> {
    if let Ok(details) = docker.inspect_image(name, false) {
        return Ok(details);
    }
    oci.image_details(name, platform).or_else(|e| {
        let text = format!("Error fetching image details: {e}");
        docker.log.write(&text, Level::Info);
        docker.inspect_image(name, true)
    })
}

/// The metadata a new container for this configuration would have.
pub fn metadata_without_container(
    docker: &Docker,
    oci: &oci::Client,
    config: &Config,
    features: &[FeatureSet],
) -> Result<Metadata> {
    let options = Options::default();
    let builder = Builder::new(&options, docker, oci, config);
    let base = if is_dockerfile_config(&config.config) {
        let (path, _) = dockerfile_paths(&config.config);
        let build = build(&config.config).cloned().unwrap_or_default();
        builder.read_dockerfile(&path, &build)?.1
    } else if config.config.contains_key("dockerComposeFile") {
        compose::Project::read(docker, config)?.base(&builder)?.0
    } else {
        let image = get_str(&config.config, "image").ok_or_else(|| {
            Error::described("No image information specified in devcontainer.json.")
        })?;
        builder.base_image(image)?
    };
    builder.metadata(base.metadata, features)
}

fn host_platform() -> Platform {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        arch => arch,
    };
    Platform {
        os: os.into(),
        arch: arch.into(),
        variant: None,
    }
}

pub fn target_platform(options: &Options) -> Platform {
    let Some(platform) = &options.platform else {
        return host_platform();
    };
    let mut parts = platform.splitn(3, '/').map(str::to_owned);
    Platform {
        os: parts.next().unwrap_or_default(),
        arch: parts.next().unwrap_or_default(),
        variant: parts.next(),
    }
}

/// https://github.com/moby/buildkit/blob/master/frontend/dockerfile/docs/reference.md#automatic-platform-args-in-the-global-scope
fn platform_args(target: &Platform) -> HashMap<&'static str, String> {
    let host = host_platform();
    let variant = |p: &Platform| p.variant.clone().unwrap_or_default();
    HashMap::from([
        ("BUILDPLATFORM", host.to_string()),
        ("BUILDVARIANT", variant(&host)),
        ("BUILDOS", host.os),
        ("BUILDARCH", host.arch),
        ("TARGETPLATFORM", target.to_string()),
        ("TARGETVARIANT", variant(target)),
        ("TARGETOS", target.os.clone()),
        ("TARGETARCH", target.arch.clone()),
    ])
}

/// A folder for build files that is removed when dropped.
pub struct BuildFolder(pub PathBuf);

impl BuildFolder {
    /// Creates a folder next to those with Features.
    pub fn create() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let parent = Path::new(&paths::create_cache_folder()?).join("container-features");
        std::fs::create_dir_all(&parent)?;
        let name = format!("{}-{}", crate::UPSTREAM_VERSION, paths::unique_name());
        let path = parent.join(name);
        // Fails if somebody else created it.
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(BuildFolder(path))
    }

    /// Does not remove the folder.
    pub fn keep(self) -> PathBuf {
        std::mem::take(&mut std::mem::ManuallyDrop::new(self).0)
    }
}

impl Drop for BuildFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets() {
        let option = |text| Secret::parse(text).map(|s| s.option());
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(option("id=a,src=/b,c"), some("id=a,src=/b,c"));
        assert_eq!(option("id=a,env=B"), some("id=a,env=B"));
        assert_eq!(option("id=PATH"), some("id=PATH,env=PATH"));
        assert_eq!(
            option("id=dcforge_unset"),
            some("id=dcforge_unset,env=DCFORGE_UNSET")
        );
        for invalid in [
            "a",
            "id=",
            "id=a,src=",
            "id=a,b",
            "id=a,type=file",
            "id=a b",
        ] {
            assert_eq!(option(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn platforms() {
        let platform = |p: &str| {
            let options = Options {
                platform: Some(p.into()),
                ..Default::default()
            };
            target_platform(&options)
        };
        let args = platform_args(&platform("linux/arm64/v8"));
        assert_eq!(args["TARGETPLATFORM"], "linux/arm64/v8");
        assert_eq!(
            (&*args["TARGETARCH"], &*args["TARGETVARIANT"]),
            ("arm64", "v8")
        );
        let args = platform_args(&platform("linux/amd64"));
        assert_eq!(args["TARGETPLATFORM"], "linux/amd64");
        assert_eq!(
            (&*args["TARGETARCH"], &*args["TARGETVARIANT"]),
            ("amd64", "")
        );
    }
}
