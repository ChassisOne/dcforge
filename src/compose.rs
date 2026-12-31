//! Docker Compose configurations, ported from upstream's `dockerCompose.ts`.

use crate::build::{self, Base, Builder, TARGET_STAGE};
use crate::config::{Config, Location};
use crate::control_manifest::{compare_versions, parse_version};
use crate::docker::Docker;
use crate::dockerfile::{ensure_final_stage_name, strip_syntax};
use crate::error::{Error, Result};
use crate::js::{get_str, get_truthy, str_list, stringify, to_js_string, truthy, Obj};
use crate::log::{Level, Log};
use crate::metadata::Metadata;
use crate::{oci, paths, process, shell_quote, worktree, yaml};
use regex::Regex;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROJECT_LABEL: &str = "com.docker.compose.project";
pub const SERVICE_LABEL: &str = "com.docker.compose.service";
pub const FILES_LABEL: &str = "com.docker.compose.project.config_files";
/// The beginning of the names of the generated files.
const BUILD_FILE: &str = "docker-compose.devcontainer.build";
pub const START_FILE: &str = "docker-compose.devcontainer.containerFeatures";

/// The plugin of the Docker CLI, or the standalone program.
#[derive(Debug)]
pub struct ComposeCli {
    version: String,
    path: String,
    args: Vec<String>,
    /// Whether it is podman-compose, whose versions are not those of Docker Compose.
    is_podman_compose: bool,
}

impl ComposeCli {
    /// Unknown versions count as new ones.
    fn is_older_than(&self, version: &[u64]) -> bool {
        parse_version(&self.version).is_some_and(|v| compare_versions(&v, version).is_lt())
    }

    /// Whether files can replace what others have with `!override` and `!reset`.
    fn supports_override_tag(&self) -> bool {
        !self.is_podman_compose && !self.is_older_than(&[2, 24, 4])
    }
}

impl Docker {
    fn compose(&self) -> Result<&ComposeCli> {
        if let Some(cli) = self.compose.get() {
            return Ok(cli);
        }
        let (stdout, path, args) = match self.capture(&["compose", "version", "--short"]) {
            Ok(stdout) => {
                let mut args = self.args.clone();
                args.push("compose".into());
                (stdout, &self.path, args)
            }
            Err(_) => {
                let args = ["version".to_owned(), "--short".into()];
                let mut cmd = self.program(&self.compose_path, &args);
                let stdout = process::capture(&mut cmd, &self.log)?;
                (stdout, &self.compose_path, Vec::new())
            }
        };
        let version = stdout.trim().to_owned();
        let text = format!("Docker Compose version: {version}");
        self.log.write(&text, Level::Info);
        // Asked only if the version could be one of podman-compose.
        let is_podman_compose = parse_version(&version).is_some_and(|v| v[0] < 2) && {
            let mut cmd = self.program(path, &args);
            let output = process::capture(cmd.arg("version"), &self.log);
            output.is_ok_and(|o| o.contains("podman-compose"))
        };
        Ok(self.compose.get_or_init(|| ComposeCli {
            version,
            path: path.clone(),
            args,
            is_podman_compose,
        }))
    }

    fn compose_command(&self, args: &[String]) -> Result<Command> {
        let cli = self.compose()?;
        let mut cmd = self.program(&cli.path, &cli.args);
        cmd.args(args);
        Ok(cmd)
    }

    /// Whether Docker Compose can stop projects by their name.
    pub fn compose_finds_projects(&self) -> Result<bool> {
        let cli = self.compose()?;
        Ok(!cli.is_podman_compose && !cli.is_older_than(&[2, 0, 0]))
    }

    /// Fails if the files for a task would not work.
    pub fn check_compose_for_tasks(&self) -> Result<()> {
        let cli = self.compose()?;
        if cli.supports_override_tag() {
            return Ok(());
        }
        let found = if cli.is_podman_compose {
            "podman-compose"
        } else {
            &cli.version
        };
        Err(Error::described(format!("dcforge task commands need Docker Compose 2.24.4 or later (it can also run against Podman's socket), because they override parts of the Compose file. Found {found}. podman-compose is not supported.")))
    }

    /// Runs a command that must not find the Compose files of the current folder.
    pub fn compose_show_anywhere(&self, args: &[String]) -> Result<()> {
        let mut cmd = self.compose_command(args)?;
        cmd.current_dir("/").env_remove("COMPOSE_FILE");
        process::show(&mut cmd, &self.log)
    }

    /// Runs a command of Docker Compose showing its output.
    pub fn compose_show(&self, args: &[String]) -> Result<()> {
        process::show(&mut self.compose_command(args)?, &self.log)
    }
}

/// The Compose files of a configuration and what is in them.
pub struct Project<'a> {
    docker: &'a Docker,
    config: &'a Config,
    files: Vec<String>,
    env_files: Vec<String>,
    /// The name if it does not come from the configuration.
    given_name: Option<&'a str>,
    /// The output of `docker compose config`.
    resolved: Obj,
}

/// Reads a variable from the configured files, or from the `.env` file if there is one.
fn read_env_files(docker: &Docker, name: &str) -> Result<Option<String>> {
    if docker.compose_env_files.is_empty() {
        return read_env_file(&format!("{}/.env", docker.cwd), name);
    }
    // The last one wins.
    let files = docker.compose_env_files.iter().rev();
    let mut values = files.map(|f| read_env_file(f, name));
    values.find_map(Result::transpose).transpose()
}

fn read_env_file(path: &str, name: &str) -> Result<Option<String>> {
    let content = match std::fs::read(path) {
        Ok(content) => String::from_utf8_lossy(&content).into_owned(),
        Err(_) if !Path::new(path).exists() || Path::new(path).is_dir() => return Ok(None),
        Err(e) => return Err(Error::open(&e, path)),
    };
    let regex = Regex::new(&format!("(?mR)^{name}=(.+)$")).expect("valid pattern");
    let value = regex.captures(&content).map(|c| c[1].trim().to_owned());
    Ok(value.filter(|v| !v.is_empty()))
}

fn compose_files(config: &Config, docker: &Docker) -> Result<Vec<String>> {
    let cwd = &docker.cwd;
    let folder = paths::dirname(config.path().unwrap_or("/"));
    match config.config.get("dockerComposeFile") {
        Some(Value::String(file)) => return Ok(vec![paths::resolve(folder, file)]),
        files @ Some(Value::Array(a)) if !a.is_empty() => {
            let files = str_list(files);
            return Ok(files.iter().map(|f| paths::resolve(folder, f)).collect());
        }
        _ => {}
    }
    let variable = std::env::var("COMPOSE_FILE").ok().filter(|v| !v.is_empty());
    let configured = match variable {
        None => read_env_files(docker, "COMPOSE_FILE")?,
        files => files,
    };
    if let Some(files) = configured {
        return Ok(files.split(':').map(|f| paths::resolve(cwd, f)).collect());
    }
    let mut files = vec![paths::resolve(cwd, "docker-compose.yml")];
    let overrides = paths::resolve(cwd, "docker-compose.override.yml");
    if Path::new(&overrides).is_file() {
        files.push(overrides);
    }
    Ok(files)
}

/// Removes what is not allowed in the name of a project.
fn to_project_name(name: &str, is_new: bool) -> String {
    let valid = |c: &char| match c {
        'a'..='z' | '0'..='9' => true,
        '-' | '_' => is_new,
        _ => false,
    };
    name.to_lowercase().chars().filter(valid).collect()
}

/// The name from the environment, else from the `.env` file, else from the Compose files, where
/// `resolved` is what Compose makes of it, else from the folder of the first file.
fn project_name(
    variables: [Option<String>; 2],
    resolved: Option<&str>,
    files: &[String],
    workspace_root: &str,
    is_new: bool,
) -> String {
    let to_name = |name: &str| to_project_name(name, is_new);
    let mut variables = variables.iter().flatten().map(|v| to_name(v));
    if let Some(name) = variables.find(|n| !n.is_empty()) {
        return name;
    }
    if let Some(name) = resolved {
        // Compose's default is the folder's name, which is usually `.devcontainer`.
        let has_name = |file: &String| {
            let text = std::fs::read(file).unwrap_or_default();
            // Files with custom tags can't be parsed.
            let content = yaml::parse(&String::from_utf8_lossy(&text));
            content.is_ok_and(|c| c.get("name").is_some_and(truthy))
        };
        if name != "devcontainer" || files.iter().any(has_name) {
            return to_name(name);
        }
    }
    let folder = files.first().map_or("/", |f| paths::dirname(f));
    let default_folder = paths::resolve(workspace_root, ".devcontainer");
    let is_default = if cfg!(target_os = "linux") {
        folder == default_folder
    } else {
        folder.to_lowercase() == default_folder.to_lowercase()
    };
    if is_default {
        return to_name(&format!("{}_devcontainer", paths::basename(workspace_root)));
    }
    to_name(paths::basename(folder))
}

/// The project name in a Compose file, which can have tags that the parser does not know.
fn name_in_file(text: &str) -> Option<String> {
    if let Ok(content) = yaml::parse(text) {
        return content["name"].as_str().map(str::to_owned);
    }
    let regex = Regex::new(r#"(?mR)^name:[ \t]+["']?([^"'#\s]+)"#).expect("valid pattern");
    regex.captures(text).map(|c| c[1].to_owned())
}

/// How the image of a service is built.
struct BuildInfo {
    dockerfile: String,
    has_context: bool,
    /// With `target` and `args`.
    build: Obj,
}

fn build_info(service: &Obj, files: &[String]) -> Option<BuildInfo> {
    let build = match get_truthy(service, "build")? {
        Value::String(context) => {
            let entries = [("context".to_owned(), Value::from(context.as_str()))];
            entries.into_iter().collect()
        }
        build => build.as_object().cloned().unwrap_or_default(),
    };
    let get = |key: &str| build.get(key).filter(|v| !v.is_null()).map(to_js_string);
    let default = || files.first().map_or("/", |f| paths::dirname(f)).to_owned();
    let context = get("context").unwrap_or_else(default);
    let dockerfile = get("dockerfile").unwrap_or_else(|| "Dockerfile".into());
    Some(BuildInfo {
        dockerfile: paths::resolve(&paths::absolute(&context), &dockerfile),
        has_context: !context.is_empty(),
        build,
    })
}

impl<'a> Project<'a> {
    pub fn read(docker: &'a Docker, config: &'a Config) -> Result<Self> {
        Self::read_as(docker, config, None)
    }

    /// With the name of the project if it does not come from the configuration.
    pub fn read_as(
        docker: &'a Docker,
        config: &'a Config,
        given_name: Option<&'a str>,
    ) -> Result<Self> {
        let files = compose_files(config, docker)?;
        let env_file = format!("{}/.env", docker.cwd);
        let has_no_files =
            matches!(config.config.get("dockerComposeFile"), Some(Value::Array(a)) if a.is_empty());
        let env_file = Some(env_file).filter(|file| has_no_files && Path::new(file).is_file());
        let env_files = if docker.compose_env_files.is_empty() {
            env_file.into_iter().collect()
        } else {
            docker.compose_env_files.clone()
        };
        let mut project = Project {
            docker,
            config,
            files,
            env_files,
            given_name,
            resolved: Obj::new(),
        };
        project.resolved = project.resolve().map_err(|e| {
            e.describe("An error occurred retrieving the Docker Compose configuration.")
        })?;
        Ok(project)
    }

    fn resolve(&self) -> Result<Obj> {
        let major = parse_version(&self.docker.compose()?.version).map(|v| v[0]);
        let all = major.is_some_and(|m| m >= 2) && self.docker.compose_profiles.is_empty();
        // https://github.com/devcontainers/cli/issues/669
        let has_profiles = || {
            const VARIABLE: &str = "COMPOSE_PROFILES";
            let is_set = std::env::var(VARIABLE).is_ok_and(|v| !v.is_empty());
            is_set || read_env_files(self.docker, VARIABLE).is_ok_and(|v| v.is_some())
        };
        self.resolve_with(if all { &["--profile", "*"] } else { &[] })
            .or_else(|e| {
                // Those that are not used can be invalid together.
                if all && has_profiles() {
                    self.resolve_with(&[])
                } else {
                    Err(e)
                }
            })
    }

    fn resolve_with(&self, profiles: &[&str]) -> Result<Obj> {
        let mut args = self
            .given_name
            .map_or_else(Vec::new, |n| global_args(n, &[]));
        args.extend(self.files());
        args.extend(profiles.iter().map(|p| p.to_string()));
        args.push("config".into());
        let run = |env: &[(&str, &str)]| {
            let mut cmd = self.docker.compose_command(&args)?;
            process::capture(cmd.envs(env.iter().copied()), &self.docker.log)
        };
        let text = run(&[]).or_else(|e| {
            // https://github.com/microsoft/vscode-remote-release/issues/5308
            if !e.output.contains("UnicodeEncodeError") {
                return Err(e);
            }
            run(&[("LANG", "en_US.UTF-8"), ("LC_CTYPE", "en_US.UTF-8")])
        })?;
        self.docker.log.debug(&text);
        Ok(match yaml::parse(&text)? {
            Value::Object(resolved) => resolved,
            _ => Obj::new(),
        })
    }

    /// The output of `docker compose config`.
    pub fn resolved(&self) -> &Obj {
        &self.resolved
    }

    /// Uses other names for the images of services.
    pub fn set_images(&mut self, images: &[(String, String)]) {
        let services = self.resolved.get_mut("services");
        let mut services = services.and_then(Value::as_object_mut);
        for (service, image) in images {
            let service = services.as_mut().and_then(|s| s.get_mut(service));
            if let Some(service) = service.and_then(Value::as_object_mut) {
                service.insert("image".into(), image.as_str().into());
            }
        }
    }

    /// The options for the files and profiles.
    pub fn files(&self) -> Vec<String> {
        let files = self.files.iter().map(|f| ("-f", f));
        let env_files = self.env_files.iter().map(|f| ("--env-file", f));
        let profiles = self.docker.compose_profiles.iter();
        let options = files
            .chain(env_files)
            .chain(profiles.map(|p| ("--profile", p)));
        options
            .flat_map(|(o, f)| [o.to_owned(), f.clone()])
            .collect()
    }

    pub fn name(&self, workspace_root: &str) -> Result<String> {
        if let Some(name) = self.given_name {
            return Ok(name.to_owned());
        }
        // 1.21.0 allowed hyphens and underscores.
        let is_new =
            self.is_podman_compose()? || !self.docker.compose()?.is_older_than(&[1, 21, 0]);
        self.name_for(workspace_root, is_new)
    }

    /// The name that the official CLI uses with podman-compose, if it is another one.
    /// https://github.com/devcontainers/cli/issues/1017
    pub fn official_name(&self, workspace_root: &str) -> Result<Option<String>> {
        if self.given_name.is_some() || !self.is_podman_compose()? {
            return Ok(None);
        }
        let name = self.name_for(workspace_root, false)?;
        Ok(Some(name).filter(|n| self.name(workspace_root).is_ok_and(|new| *n != new)))
    }

    pub fn is_podman_compose(&self) -> Result<bool> {
        Ok(self.docker.compose()?.is_podman_compose)
    }

    fn name_variables(&self) -> Result<[Option<String>; 2]> {
        const VARIABLE: &str = "COMPOSE_PROJECT_NAME";
        Ok([
            std::env::var(VARIABLE).ok(),
            read_env_files(self.docker, VARIABLE)?,
        ])
    }

    /// The name from the configuration when another one is given, and whether it was chosen and
    /// does not only come from a folder.
    pub fn configured_name(&self, workspace_root: &str) -> Result<(String, bool)> {
        let variables = self.name_variables()?;
        let in_file = |file: &String| {
            let text = std::fs::read(file).ok()?;
            name_in_file(&String::from_utf8_lossy(&text))
        };
        let in_files = self.files.iter().rev().find_map(in_file);
        let is_chosen = in_files.is_some() || variables.iter().flatten().any(|v| !v.is_empty());
        let resolved = in_files.as_deref();
        let name = project_name(variables, resolved, &self.files, workspace_root, true);
        Ok((name, is_chosen))
    }

    fn name_for(&self, workspace_root: &str, is_new: bool) -> Result<String> {
        let variables = self.name_variables()?;
        let resolved = get_str(&self.resolved, "name");
        let files = &self.files;
        Ok(project_name(
            variables,
            resolved,
            files,
            workspace_root,
            is_new,
        ))
    }

    pub fn service_name(&self) -> String {
        let name = self.config.config.get("service");
        name.map_or_else(|| "undefined".into(), to_js_string)
    }

    pub fn service(&self) -> Result<&Obj> {
        let name = self.service_name();
        let services = self.resolved.get("services");
        let service = services
            .and_then(|s| s.get(&name))
            .and_then(Value::as_object);
        service.ok_or_else(|| {
            Error::new(format!("Service '{name}' configured in devcontainer.json not found in Docker Compose configuration."))
        })
    }

    /// The labels of the container of the service.
    pub fn labels(&self, project_name: &str) -> [String; 2] {
        let service = self.service_name();
        [
            format!("{PROJECT_LABEL}={project_name}"),
            format!("{SERVICE_LABEL}={service}"),
        ]
    }

    pub fn workspace_folder(&self) -> &str {
        get_str(&self.config.config, "workspaceFolder").unwrap_or("/")
    }

    /// The configured `runServices` including our service, or none for all.
    pub fn services_to_run(&self) -> Vec<String> {
        let mut services = str_list(self.config.config.get("runServices"));
        let name = self.service_name();
        if !services.is_empty() && !services.contains(&name) {
            services.push(name);
        }
        services
    }

    /// The `version` line of the first file, which the generated files have to repeat.
    pub fn version_prefix(&self) -> Result<String> {
        let Some(file) = self.files.first() else {
            return Ok(String::new());
        };
        let content = std::fs::read(file).map_err(|e| Error::open(&e, file))?;
        let regex = Regex::new(r"(?mR)^\s*(version:.*)$").expect("valid pattern");
        let captures = regex
            .captures(&String::from_utf8_lossy(&content))
            .map(|c| c[1].to_owned());
        Ok(captures.map_or(String::new(), |version| format!("{version}\n\n")))
    }

    /// The image of the service.
    pub fn image_name(&self, docker: &Docker, project_name: &str, service: &Obj) -> Result<String> {
        if let Some(image) = get_str(service, "image") {
            return Ok(image.to_owned());
        }
        let is_old = docker.compose()?.is_older_than(&[2, 8, 0]);
        let separator = if is_old { '_' } else { '-' };
        Ok(format!("{project_name}{separator}{}", self.service_name()))
    }

    /// What the service is based on, with its Dockerfile if it has one.
    pub fn base(&self, builder: &Builder) -> Result<(Base, Option<String>)> {
        let service = self.service()?;
        let (text, mut base) = match build_info(service, &self.files) {
            Some(info) => {
                let (text, base) = builder.read_dockerfile(&info.dockerfile, &info.build)?;
                (Some(text), base)
            }
            None => {
                let image = service.get("image");
                let image = image.map_or_else(|| "undefined".into(), to_js_string);
                (None, builder.base_image(&image)?)
            }
        };
        let user = service.get("user").filter(|u| truthy(u));
        base.service_user = user.map(to_js_string);
        Ok((base, text))
    }
}

/// The options before the command.
pub fn global_args(project_name: &str, files: &[String]) -> Vec<String> {
    let mut args = vec!["--project-name".to_owned(), project_name.to_owned()];
    args.extend_from_slice(files);
    args
}

/// The options for the files we generated when the container was created, if they still exist.
pub fn persisted_files(labels: &Obj, log: &Log) -> Option<Vec<String>> {
    let files = get_str(labels, FILES_LABEL).unwrap_or("");
    let text = format!("Container was created with these config files: {files}");
    log.write(&text, Level::Info);
    let find = |prefix: &str| {
        let Some(file) = files.split(',').find(|f| f.contains(prefix)) else {
            log.error(&format!(
                "Expected to find a docker-compose file prefixed with {prefix}, but did not."
            ));
            return None;
        };
        let exists = Path::new(file).is_file();
        if exists {
            let text = format!("Restoring {file} from persisted storage");
            log.write(&text, Level::Info);
        } else {
            log.error(&format!("Expected {file} to exist, but it did not"));
        }
        Some((file, exists))
    };
    let (build, start) = (find(BUILD_FILE), find(START_FILE));
    // There is only a file for the build if it was necessary.
    if build.is_some_and(|(_, exists)| !exists) || !start?.1 {
        return None;
    }
    let files = build.into_iter().chain(start);
    Some(
        files
            .flat_map(|(f, _)| ["-f".to_owned(), f.to_owned()])
            .collect(),
    )
}

/// Saves a generated file and returns its path.
pub fn write_override(folder: &str, prefix: &str, unique: bool, content: &str) -> Result<String> {
    let folder = format!("{folder}/docker-compose");
    std::fs::create_dir_all(&folder)?;
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    let time = time.map_or(0, |t| t.as_millis());
    let suffix = if unique {
        format!("-{}", paths::unique_name())
    } else {
        String::new()
    };
    let file = format!("{folder}/{prefix}-{time}{suffix}.yml");
    paths::write_new(file.as_ref(), content.as_bytes(), 0o600)?;
    Ok(file)
}

/// Builds the images of services, ours with the Features and metadata.
pub struct Build<'a> {
    pub project: &'a Project<'a>,
    pub name: &'a str,
    /// The options for the files.
    pub files: Vec<String>,
    /// None for all.
    pub services: Vec<String>,
    pub can_label_container: bool,
    /// Only generates the files for an existing container.
    pub only_files: bool,
    /// The names of the image to push.
    pub names: &'a [String],
}

pub struct Built {
    pub metadata: Metadata,
    /// The options for all files.
    pub files: Vec<String>,
    /// The name of the image if it is not the service's.
    pub image: Option<String>,
    /// The metadata for the container's label if the image does not have it.
    pub label: Option<String>,
}

impl Build<'_> {
    pub fn run(self, builder: Builder, options: &build::Options, docker: &Docker) -> Result<Built> {
        let project = self.project;
        let uses_buildkit = builder.uses_buildkit();
        builder.check_buildkit_options()?;
        let (base, dockerfile) = project.base(&builder)?;
        let supports_contexts = !docker.compose()?.is_older_than(&[2, 17, 0])
            && parse_version(&docker.compose()?.version).is_some()
            && !docker.is_podman();
        let needs_readable_dockerfile = supports_contexts
            && builder.needs_readable_dockerfile()
            && docker.compose()?.is_older_than(&[5, 7, 0]);
        let builder = if supports_contexts {
            builder
        } else {
            builder.without_build_contexts()
        };
        let features = builder.features()?;
        let (mut image, mut label, mut sets) = (None, None, Vec::new());
        let (mut content, mut secrets) = (String::new(), String::new());
        if features.is_none() && self.can_label_container && dockerfile.is_none() {
            let metadata = base.metadata.clone();
            let metadata = metadata.with_config(project.config, builder.omitted_metadata());
            label = Some(metadata.label_value());
        } else {
            let service = project.service()?;
            let info = build_info(service, &project.files);
            let stage = "dev_container_auto_added_stage_label";
            let target = info.as_ref().and_then(|i| get_str(&i.build, "target"));
            let (stage, dockerfile) = match (dockerfile, target) {
                (Some(text), Some(target)) => (target.to_owned(), text),
                (Some(text), None) => {
                    let (stage, modified) = ensure_final_stage_name(&text, stage)?;
                    (stage, modified.unwrap_or(text))
                }
                (None, _) => {
                    let image = service.get("image").map(to_js_string).unwrap_or_default();
                    (stage.to_owned(), format!("FROM {image} AS {stage}\n"))
                }
            };
            let extension = builder.extension(&base, &stage, features)?;
            sets = extension.features;
            // The generated files refer to the folder, also when the container is started again.
            let folder = extension.folder.keep();
            let path = folder.join("Dockerfile-with-features");
            let dockerfile = strip_syntax(&dockerfile);
            let text = format!("{}{dockerfile}\n{}", extension.prefix, extension.stages);
            std::fs::write(&path, text)?;
            if let Some(info) = &info {
                build::copy_dockerignore(&info.dockerfile, &path)?;
            }

            if options.push {
                builder.check_push()?;
                let own = info.as_ref().and_then(|_| get_str(service, "image"));
                let name = self.names.first().map(String::as_str).or(own);
                let name = name.ok_or_else(|| {
                    Error::described("--push requires --image-name if the service has no name for the image it builds.")
                })?;
                content += &format!("    image: {name}\n");
                image = Some(name.to_owned());
            } else if info.is_none() {
                // Avoids another meaning for the name of an image that was pulled.
                let name = build::folder_image_name(docker);
                content += &format!("    image: {name}\n");
                image = Some(name);
            }
            let platforms: Vec<_> = options.platform.iter().flat_map(|p| p.split(',')).collect();
            if let ([platform], true) = (&*platforms, service.contains_key("platform")) {
                content += &format!("    platform: {platform}\n");
            }
            content += &format!("    build:\n      dockerfile: {}\n", path.to_string_lossy());
            if target.is_some() {
                content += &format!("      target: {TARGET_STAGE}\n");
            }
            if !info.as_ref().is_some_and(|i| i.has_context) {
                let context = format!("{}/empty-folder", options.persisted_folder()?);
                std::fs::create_dir_all(&context)?;
                content += &format!("      context: {context}\n");
            }
            content += "      args:\n";
            if uses_buildkit {
                content += "        - BUILDKIT_INLINE_CACHE=1\n";
            }
            for arg in &extension.build_args {
                content += &format!("        - {arg}\n");
            }
            if let Some(context) = &extension.build_context {
                content += &format!("      additional_contexts:\n        - {context}\n");
            } else if needs_readable_dockerfile {
                let folder = folder.to_string_lossy();
                content += &format!(
                    "      additional_contexts:\n        - dev_containers_dockerfile={folder}\n"
                );
            }
            for label in docker.image_labels() {
                content += &format!("      labels:\n        - {label}\n");
            }
            let mut add_list = |key: &str, values: &[&str]| {
                if !values.is_empty() {
                    // Lists are combined otherwise.
                    let configured = info.as_ref().is_some_and(|i| i.build.contains_key(key));
                    let tag = if configured { " !override" } else { "" };
                    let values: Vec<_> =
                        values.iter().map(|v| format!("        - {v}\n")).collect();
                    content += &format!("      {key}:{tag}\n{}", values.concat());
                }
            };
            add_list("platforms", &platforms);
            if options.push {
                let others: Vec<_> = self.names.iter().skip(1).map(String::as_str).collect();
                add_list("tags", &others);
            }
            if !options.secrets.is_empty() {
                content += "      secrets:\n";
                secrets += "secrets:\n";
            }
            for (i, secret) in options.secrets.iter().enumerate() {
                // The names of secrets in the files can be the same.
                let name = format!("dev_containers_secret_{i}");
                let (key, value) = match &secret.source {
                    build::SecretSource::File(path) => ("file", path),
                    build::SecretSource::Env(name) => ("environment", name),
                };
                content += &format!(
                    "        - source: {name}\n          target: {}\n",
                    secret.id
                );
                secrets += &format!("  {name}:\n    {key}: {}\n", quoted(value));
            }
        }

        let mut files = self.files;
        if !content.is_empty() || !options.cache_from.is_empty() {
            let cache: Vec<_> = options
                .cache_from
                .iter()
                .map(|c| format!("        - {c}\n"))
                .collect();
            let cache = if cache.is_empty() {
                String::new()
            } else {
                format!("      cache_from:\n{}", cache.join("\n"))
            };
            let content = format!(
                "{}services:\n  {}:\n{}\n{cache}\n{secrets}",
                project.version_prefix()?,
                project.service_name(),
                content.trim_end()
            );
            let text = format!("Docker Compose override file for building image:\n{content}");
            docker.log.debug(&text);
            let folder = options.persisted_folder()?;
            let file = write_override(&folder, BUILD_FILE, false, &content)?;
            files.extend(["-f".to_owned(), file]);
        }
        if !self.only_files {
            let mut args = global_args(self.name, &files);
            args.push("build".into());
            if options.no_cache {
                args.push("--no-cache".into());
            }
            if options.push {
                args.push("--push".into());
            }
            args.extend(self.services);
            docker.compose_show(&args).map_err(|e| {
                build::describe_failure(e, "An error occurred building the Docker Compose images.")
            })?;
        }
        Ok(Built {
            metadata: builder.metadata(base.metadata, &sets)?,
            files,
            image,
            label,
        })
    }
}

/// `devcontainer build` for Docker Compose.
pub fn build(
    location: &Location,
    config: &Config,
    names: &[String],
    options: &build::Options,
    docker: &Docker,
    oci: &oci::Client,
) -> Result<Value> {
    let project = Project::read(docker, config)?;
    let name = project.name(location.workspace_root().unwrap_or(&docker.cwd))?;
    let service = project.service()?;
    let build = Build {
        project: &project,
        name: &name,
        files: project.files(),
        services: vec![project.service_name()],
        can_label_container: false,
        only_files: false,
        names,
    };
    let built = build.run(Builder::new(options, docker, oci, config), options, docker)?;
    let image = match built.image {
        Some(image) => image,
        None => project.image_name(docker, &name, service)?,
    };
    if names.is_empty() {
        return Ok(image.into());
    }
    // Pushed images have these names, and might not exist here.
    for name in names.iter().filter(|_| !options.push) {
        docker.capture(&["tag", &image, name])?;
    }
    Ok(names.into())
}

/// What the file for creating the container changes.
pub struct ContainerOverride<'a> {
    pub version: &'a str,
    pub service_name: &'a str,
    pub service: &'a Obj,
    /// The merged configuration.
    pub merged: &'a Obj,
    /// The image if it is another one.
    pub image: Option<String>,
    pub labels: &'a [String],
    /// Additional mounts.
    pub mounts: &'a [Value],
    /// More of them, for the path of the host in a task. Objects are like in Compose files.
    pub same_path: Vec<Value>,
    /// The repository of the Git worktree.
    pub repository: Option<worktree::Mount>,
    /// Mounts over parts of the repository, for a task.
    pub protected: Vec<worktree::Mount>,
    pub use_gpu: bool,
    pub podman: PodmanOptions,
    pub task_volumes: Option<TaskVolumes<'a>>,
}

/// How the volumes of `mounts` are created for a task.
pub struct TaskVolumes<'a> {
    pub labels: Vec<String>,
    /// The names of those that tasks share, which exist already.
    pub shared: &'a [String],
    /// The project's files, which can also have the volumes.
    pub resolved: &'a Obj,
}

impl TaskVolumes<'_> {
    fn settings(&self, name: &str) -> String {
        let configured = self.resolved.get("volumes").and_then(|v| v.get(name));
        if configured.is_some() {
            return String::new();
        }
        if self.shared.iter().any(|s| s == name) {
            return format!("\n    name: {}\n    external: true", quoted(name));
        }
        let labels: Vec<_> = self.labels.iter().map(|l| quoted(l)).collect();
        format!("\n    labels:\n      - {}", labels.join("\n      - "))
    }
}

/// What a container needs with Podman on Linux, like `docker run` for the other configurations.
/// https://github.com/devcontainers/cli/issues/1300
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PodmanOptions {
    pub disable_label: bool,
    pub keep_id: bool,
    /// podman-compose starts the containers in a pod, which can't be combined with `keep-id`.
    pub no_pod: bool,
}

impl PodmanOptions {
    /// Leaves out what the service configures itself.
    pub fn new(project: &Project, service: &Obj, merged: &Obj, user: &str) -> Result<Self> {
        let user = user.split(':').next().unwrap_or("");
        // For root it would not change the IDs, and could keep containers from starting.
        let keep_id = !matches!(user, "root" | "0")
            && get_truthy(service, "userns_mode").is_none()
            && !(is_privileged(service, merged) && uses_network_of_container(service))
            && project.docker.is_rootless_podman();
        let options = str_list(service.get("security_opt"));
        let configures_pod = project
            .resolved
            .get("x-podman")
            .is_some_and(|x| x.get("in_pod").is_some());
        Ok(PodmanOptions {
            disable_label: !options.iter().any(|o| o.starts_with("label")),
            keep_id,
            no_pod: keep_id && project.is_podman_compose()? && !configures_pod,
        })
    }
}

fn is_privileged(service: &Obj, merged: &Obj) -> bool {
    [service, merged]
        .iter()
        .any(|config| get_truthy(config, "privileged").is_some())
}

/// The network then belongs to another user namespace than one with `keep-id`. If the container is
/// also privileged, the OCI runtime is not permitted to mount its `/sys`.
fn uses_network_of_container(service: &Obj) -> bool {
    get_str(service, "network_mode")
        .is_some_and(|mode| mode.starts_with("service:") || mode.starts_with("container:"))
}

/// `$` starts a variable in Compose files.
fn escape_dollar(text: &str) -> String {
    text.replace('$', "$$")
}

fn escape_dollars(value: &Value) -> Value {
    match value {
        Value::String(text) => escape_dollar(text).into(),
        Value::Array(values) => values.iter().map(escape_dollars).collect(),
        Value::Object(fields) => {
            let fields = fields.iter().map(|(k, v)| (k.clone(), escape_dollars(v)));
            Value::Object(fields.collect())
        }
        value => value.clone(),
    }
}

/// Escapes text for single quotes.
pub fn quoted(text: &str) -> String {
    format!("'{}'", escape_dollar(text).replace('\'', "''"))
}

fn command_line(service: &Obj, key: &str) -> Result<Option<Vec<Value>>> {
    match service.get(key) {
        Some(Value::String(line)) => shell_quote::parse(line).map(Some),
        Some(Value::Array(args)) => Ok(Some(args.clone())),
        _ => Ok(None),
    }
}

/// `--mount` options as an object.
fn parse_mount(mount: &Value) -> Obj {
    let Value::String(text) = mount else {
        return mount.as_object().cloned().unwrap_or_default();
    };
    let field = |field: &str| {
        let mut parts = field.split('=');
        let key = match parts.next().unwrap_or("") {
            "src" => "source",
            "dst" | "destination" => "target",
            key => key,
        };
        Some((key.to_owned(), parts.next()?.into()))
    };
    text.split(',').filter_map(field).collect()
}

impl ContainerOverride<'_> {
    /// `inspect` returns the details of the image, which are not always necessary.
    pub fn content(&self, inspect: impl Fn() -> Result<Value>) -> Result<String> {
        let merged = self.merged;
        let overrides = get_truthy(merged, "overrideCommand").is_some();
        let service_entrypoint = command_line(self.service, "entrypoint")?;
        let service_command = command_line(self.service, "command")?;
        let from_image = |key: &str| -> Result<Vec<Value>> {
            let details = inspect()?;
            let args = str_list(details["Config"].get(key));
            Ok(args.iter().map(|a| escape_dollar(a).into()).collect())
        };
        // Those of the service are already escaped.
        let entrypoint = match &service_entrypoint {
            _ if overrides => Vec::new(),
            Some(entrypoint) => entrypoint.clone(),
            None => from_image("Entrypoint")?,
        };
        let command = match &service_command {
            _ if overrides => Some(Vec::new()),
            Some(_) => None,
            // Another entrypoint also replaces the image's command.
            None if service_entrypoint.is_some() => Some(Vec::new()),
            None => Some(from_image("Cmd")?),
        };

        let entrypoints = str_list(merged.get("entrypoints")).join("\\n\n");
        let mut arguments = String::new();
        for argument in &entrypoint {
            arguments += &format!(", {}", stringify(argument));
        }
        let mut text = format!("{}services:\n  '{}':", self.version, self.service_name);
        if let Some(image) = &self.image {
            text += &format!("\n    image: {image}");
        }
        text += &format!(
            r#"
    entrypoint: ["/bin/sh", "-c", "echo Container started\n
trap \"exit 0\" 15\n
{entrypoints}\n
exec \"$$@\"\n
while sleep 1 & wait $$!; do :; done", "-"{arguments}]"#
        );
        if let Some(command) = command {
            text += &format!("\n    command: {}", stringify(&command.into()));
        }
        if get_truthy(merged, "init").is_some() {
            text += "\n    init: true";
        }
        if let Some(user) = get_truthy(merged, "containerUser") {
            text += &format!("\n    user: {}", to_js_string(user));
        }
        let list = |title: &str, entries: Vec<String>| {
            if entries.is_empty() {
                return String::new();
            }
            format!("\n    {title}:\n      - {}", entries.join("\n      - "))
        };
        let env = merged.get("containerEnv").and_then(Value::as_object);
        let env = env.into_iter().flatten().map(|(key, value)| {
            let value = quoted(&to_js_string(value).replace('\n', "\\n"));
            format!("'{key}={}", &value[1..])
        });
        text += &list("environment", env.collect());
        if get_truthy(merged, "privileged").is_some() {
            text += "\n    privileged: true";
        }
        text += &list("cap_add", str_list(merged.get("capAdd")));
        let mut security_options = str_list(merged.get("securityOpt"));
        if self.podman.disable_label {
            security_options.insert(0, "label=disable".into());
        }
        text += &list("security_opt", security_options);
        if self.podman.keep_id {
            text += "\n    userns_mode: keep-id";
        }
        text += &list("labels", self.labels.iter().map(|l| quoted(l)).collect());
        let mounts = merged.get("mounts").and_then(Value::as_array);
        let mounts = mounts.into_iter().flatten().chain(self.mounts);
        let mounts: Vec<_> = mounts.map(parse_mount).collect();
        let volume = |mount: &Obj| {
            let source = get_truthy(mount, "source").map(to_js_string);
            let target = mount.get("target");
            let target = target.map_or_else(|| "undefined".into(), to_js_string);
            source.map_or(String::new(), |s| format!("{s}:")) + &target
        };
        let same_path = self.same_path.iter().map(|mount| {
            let Some(fields) = mount.as_object() else {
                return volume(&parse_mount(mount));
            };
            let mut fields = fields.clone();
            fields.shift_remove("external");
            stringify(&escape_dollars(&fields.into()))
        });
        let repository = self.repository.iter().chain(&self.protected).map(|m| {
            let read_only = if m.read_only { ":ro" } else { "" };
            quoted(&format!("{}:{}{read_only}", m.source, m.target))
        });
        text += &list(
            "volumes",
            mounts
                .iter()
                .map(volume)
                .chain(same_path)
                .chain(repository)
                .collect(),
        );
        if self.use_gpu {
            text += "
    deploy:
      resources:
        reservations:
          devices:
            - capabilities: [gpu]";
        }
        let is_named =
            |m: &&Obj| get_str(m, "type") == Some("volume") && get_truthy(m, "source").is_some();
        let mut volumes: Vec<_> = mounts.iter().filter(is_named).collect();
        let same_path: Vec<_> = self.same_path.iter().map(parse_mount).collect();
        for mount in same_path.iter().filter(is_named) {
            if !volumes.iter().any(|v| v["source"] == mount["source"]) {
                volumes.push(mount);
            }
        }
        if !volumes.is_empty() {
            text += "\nvolumes:";
        }
        for mount in volumes {
            text += &format!("\n  \n  {}:", to_js_string(&mount["source"]));
            if get_truthy(mount, "external").is_some() {
                text += "\n    external: true";
            } else if let Some(volumes) = &self.task_volumes {
                text += &volumes.settings(&to_js_string(&mount["source"]));
            }
        }
        if self.podman.no_pod {
            text += "\nx-podman:\n  in_pod: false";
        }
        Ok(text + "\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Obj {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn override_tag_versions() {
        let supports = |version: &str, is_podman_compose| {
            let cli = ComposeCli {
                version: version.into(),
                path: String::new(),
                args: Vec::new(),
                is_podman_compose,
            };
            cli.supports_override_tag()
        };
        for version in ["2.24.4", "2.30.0", "v5.4.0", "5.4.0-desktop.1"] {
            assert!(supports(version, false), "{version}");
        }
        assert!(!supports("2.24.3", false) && !supports("2.20.0", false));
        assert!(!supports("5.0.0", true));
    }

    #[test]
    fn project_names() {
        let file = |f: &str| vec![f.to_owned()];
        let name = |variables: [&str; 2], resolved, file: &[String]| {
            let variables = variables.map(|v| Some(v.to_owned()));
            project_name(variables, resolved, file, "/a/My Proj_1-x", true)
        };
        let default = file("/a/My Proj_1-x/.devcontainer/x.yml");
        assert_eq!(name(["A b", "c"], Some("n"), &default), "ab");
        assert_eq!(name(["", "C"], Some("n"), &default), "c");
        assert_eq!(name(["!", ""], Some("n"), &default), "n");
        let folder = "myproj_1-x_devcontainer";
        assert_eq!(name(["", ""], Some("devcontainer"), &default), folder);
        assert_eq!(
            name(["", ""], None, &file("/a/Other Dir/x.yml")),
            "otherdir"
        );
        assert_eq!(to_project_name("My Proj_1-x", false), "myproj1x");
    }

    #[test]
    fn finds_name_in_files() {
        let folder = build::BuildFolder::create().unwrap();
        let write = |name: &str, content: &str| {
            let path = folder.0.join(name);
            std::fs::write(&path, content).unwrap();
            path.to_string_lossy().into_owned()
        };
        let name = |file| project_name([None, None], Some("devcontainer"), &[file], "/a/b", true);
        let merged = "x-common: &common\n  name: devcontainer\n<<: *common\nservices: {}\n";
        assert_eq!(name(write("merge.yml", merged)), "devcontainer");
        let custom = write("custom.yml", "name: devcontainer\nx: !reset []\n");
        assert_ne!(name(custom), "devcontainer");
        assert_ne!(name(write("none.yml", "services: {}\n")), "devcontainer");

        write(
            ".env",
            "A=1\r\nCOMPOSE_FILE= a.yml:b.yml \r\nCOMPOSE_FILE=c\n",
        );
        let folder = folder.0.to_string_lossy();
        let read = |name| read_env_file(&format!("{folder}/.env"), name).unwrap();
        assert_eq!(read("COMPOSE_FILE").as_deref(), Some("a.yml:b.yml"));
        assert_eq!(read("FILE"), None);
        assert_eq!(read_env_file("/nonexistent", "A").unwrap(), None);

        let tagged = "services:\n  name: x\nname: 'a-b' # c\nx: !reset []\n";
        assert_eq!(name_in_file(tagged).as_deref(), Some("a-b"));
        assert_eq!(name_in_file("services: {}\n"), None);
        assert_eq!(name_in_file(r#"{"name": "a"}"#).as_deref(), Some("a"));
    }

    // Cases from upstream's dockerComposeUtils.test.ts.
    #[test]
    fn build_infos() {
        let info = |service: Value| {
            let info = build_info(&obj(service), &["/some/docker-compose.yml".to_owned()]);
            info.map(|i| (i.dockerfile, i.has_context))
        };
        assert_eq!(info(json!({"image": "x"})), None);
        let full = json!({"build": {"context": "/c", "dockerfile": "d", "target": "t"}});
        assert_eq!(info(full), Some(("/c/d".into(), true)));
        assert_eq!(
            info(json!({"build": "/c"})),
            Some(("/c/Dockerfile".into(), true))
        );
        let without_context = json!({"build": {"dockerfile": "d"}});
        assert_eq!(info(without_context), Some(("/some/d".into(), true)));
    }

    #[test]
    fn versions() {
        let older = |version: &str, than: &[u64]| {
            let cli = ComposeCli {
                version: version.into(),
                path: String::new(),
                args: Vec::new(),
                is_podman_compose: false,
            };
            cli.is_older_than(than)
        };
        assert!(older("1.29.2", &[2, 8, 0]));
        assert!(older("'v2.7", &[2, 8, 0]));
        assert!(!older("5.4.0", &[2, 17, 0]) && !older("2.17", &[2, 17, 0]));
        assert!(!older("unknown", &[1, 21, 0]));
    }

    // The result is what the official CLI writes.
    #[test]
    fn override_for_container() {
        let merged = obj(json!({
            "entrypoints": ["/a.sh", "/b.sh"], "init": true, "containerUser": "u",
            "containerEnv": {"A": "x 'y' $z\n"}, "privileged": true, "capAdd": ["C"],
            "securityOpt": ["o=1"],
            "mounts": ["type=volume,src=v,dst=/v", {"type": "bind", "source": "/s", "target": "/t"}]
        }));
        let mounts = [json!({"type": "volume", "source": "w", "target": "/w", "external": true})];
        let content = ContainerOverride {
            version: "version: '3'\n\n",
            service_name: "app",
            service: &obj(json!({"entrypoint": null, "command": null})),
            merged: &merged,
            image: Some("i-uid".into()),
            labels: &["a=it's $1".to_owned()],
            mounts: &mounts,
            same_path: Vec::new(),
            repository: None,
            protected: Vec::new(),
            use_gpu: true,
            podman: PodmanOptions::default(),
            task_volumes: None,
        }
        .content(|| Ok(json!({"Config": {"Entrypoint": ["/e", "$X"], "Cmd": ["c\"d"]}})));
        let expected = r#"version: '3'

services:
  'app':
    image: i-uid
    entrypoint: ["/bin/sh", "-c", "echo Container started\n
trap \"exit 0\" 15\n
/a.sh\n
/b.sh\n
exec \"$$@\"\n
while sleep 1 & wait $$!; do :; done", "-", "/e", "$$X"]
    command: ["c\"d"]
    init: true
    user: u
    environment:
      - 'A=x ''y'' $$z\n'
    privileged: true
    cap_add:
      - C
    security_opt:
      - o=1
    labels:
      - 'a=it''s $$1'
    volumes:
      - v:/v
      - /s:/t
      - w:/w
    deploy:
      resources:
        reservations:
          devices:
            - capabilities: [gpu]
volumes:
  
  v:
  
  w:
    external: true
"#;
        assert_eq!(content.unwrap(), expected);
    }

    #[test]
    fn override_of_commands() {
        let commands = |service: Value, overrides: Value| {
            let content = ContainerOverride {
                version: "",
                service_name: "app",
                service: &obj(service),
                merged: &obj(json!({ "overrideCommand": overrides })),
                image: None,
                labels: &[],
                mounts: &[],
                same_path: Vec::new(),
                repository: None,
                protected: Vec::new(),
                use_gpu: false,
                podman: PodmanOptions::default(),
                task_volumes: None,
            }
            .content(|| Ok(json!({"Config": {"Entrypoint": null, "Cmd": ["image"]}})));
            let content = content.unwrap();
            content.split_once(r#"done", "-""#).unwrap().1.to_owned()
        };
        let service = json!({"entrypoint": ["e"], "command": ["c"]});
        assert_eq!(commands(service.clone(), json!(null)), ", \"e\"]\n");
        assert_eq!(commands(service, json!(true)), "]\n    command: []\n");
        let entrypoint = json!({"entrypoint": "e 'f g'"});
        assert_eq!(
            commands(entrypoint, json!(false)),
            ", \"e\", \"f g\"]\n    command: []\n"
        );
        assert_eq!(commands(json!({"command": "c d"}), json!(false)), "]\n");
        assert_eq!(
            commands(json!({}), json!(null)),
            "]\n    command: [\"image\"]\n"
        );
    }
}
