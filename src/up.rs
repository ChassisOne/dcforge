//! `devcontainer up` for single containers, ported from upstream's `singleContainer.ts`,
//! `containerFeatures.ts` and `configContainer.ts`.

use crate::bridge::place;
use crate::build::{self, BuildFolder, Builder};
use crate::config::{is_dockerfile_config, Config, Location, WorkspaceConfig};
use crate::container::{self, Container};
use crate::control_manifest::ensure_no_disallowed_features;
use crate::docker::{self, Docker};
use crate::error::{Error, Result};
use crate::js::{get_str, get_truthy, str_list, to_js_string, truthy, Obj};
use crate::log::{Level, Log};
use crate::metadata::{self, Metadata};
use crate::process::read_chunks;
use crate::subst::Context;
use crate::task::{self, approval::Guard, Task};
use crate::{compose, lifecycle, oci, paths, stop, worktree};
use serde_json::{json, Value};
use std::cell::OnceCell;
use std::process::{Child, Stdio};
use std::sync::mpsc::channel;

#[derive(Debug, Default)]
pub struct Options {
    pub location: Location,
    pub id_labels: Option<Vec<String>>,
    pub gpu_availability: String,
    pub update_uid_default: String,
    pub remove_existing: bool,
    pub expect_existing: bool,
    /// Additional `--mount` values.
    pub mounts: Vec<Value>,
    pub skip_post_create: bool,
    pub build: build::Options,
    pub container: container::Options,
    pub lifecycle: lifecycle::Options,
    /// The task if the environment is that of one.
    pub task: Option<Task>,
    /// Stops if somebody changes the configuration of the task in the meantime.
    pub guard: Option<Guard>,
}

#[derive(Default)]
pub struct Success {
    pub container_id: String,
    pub compose_project: Option<String>,
    pub remote_user: String,
    pub remote_workspace_folder: Option<String>,
    pub configuration: Obj,
    pub merged_configuration: Obj,
}

pub fn up(options: &Options, docker: &Docker, oci: &oci::Client) -> Result<Success> {
    let location = &options.location;
    if let Some(file) = &location.config_file {
        if !matches!(
            paths::basename(file),
            "devcontainer.json" | ".devcontainer.json"
        ) {
            return Err(Error::new(format!(
                "Filename must be devcontainer.json or .devcontainer.json ({file})."
            )));
        }
    }
    let loaded = location.load()?.ok_or_else(|| location.not_found())?;
    let mut config = loaded.config;

    let (mut existing, id_labels) = docker.find_container_and_labels(
        None,
        options.id_labels.as_deref(),
        location.workspace_root(),
        location.config_path().as_deref(),
        options.remove_existing,
    )?;
    config.update(|c| c.id_labels = Some(id_labels.clone()))?;

    let additional = &options.build.additional_features;
    ensure_no_disallowed_features(&config.config, additional, Some(&id_labels), docker, oci)?;
    if let Some(guard) = &options.guard {
        guard.check(docker)?;
    }
    if lifecycle::run_initialize_command(&config.config, &docker.cwd, &docker.log)? {
        if let Some(guard) = &options.guard {
            guard.check_after_command(docker)?;
        }
        existing = docker.find_container(&id_labels)?; // The command could have changed it.
    }

    let is_single = is_dockerfile_config(&config.config) || config.config.contains_key("image");
    let is_compose = !is_single && config.config.contains_key("dockerComposeFile");
    if !is_single && !is_compose {
        let uri = config_uri(&config.config);
        return Err(Error::described(format!(
            "Dev container config ({uri}) is missing one of \"image\", \"dockerFile\" or \"dockerComposeFile\" properties."
        )));
    }

    let root = location.workspace_root();
    if is_compose && root.is_none() {
        return Err(Error::described(
            "A Dev Container using Docker Compose requires a workspace folder.",
        ));
    }

    let mut up = Up {
        options,
        docker,
        oci,
        config: &config,
        workspace: &loaded.workspace,
        id_labels: &id_labels,
        shared_volumes: match options.task {
            Some(_) => task::volumes::shared_volumes(&config.config, &docker.log),
            None => Vec::new(),
        },
        container: None,
        run_client: None,
    };
    let result = match root.filter(|_| is_compose) {
        Some(root) => up.open_compose(root),
        None => up.open(existing),
    };
    result.map_err(|mut e| {
        e.description
            .get_or_insert_with(|| "An error occurred setting up the container.".to_owned());
        e.container_id = up.container.as_ref().map(|c| docker::id(c).to_owned());
        e
    })
}

/// The URI as upstream shows it, percent-encoded.
fn config_uri(config: &Obj) -> String {
    let uri = config.get("configFilePath").and_then(Value::as_object);
    let get = |key| uri.and_then(|u| get_str(u, key)).unwrap_or("");
    let mut result = match get("scheme") {
        "file" => "file://".to_owned(),
        scheme => format!("{scheme}:"),
    };
    for b in get("path").bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            result.push(b.into());
        } else {
            result.push_str(&format!("%{b:02X}"));
        }
    }
    result
}

struct Up<'a> {
    options: &'a Options,
    docker: &'a Docker,
    oci: &'a oci::Client,
    config: &'a Config,
    workspace: &'a WorkspaceConfig,
    id_labels: &'a [String],
    /// The names of volumes that tasks share.
    shared_volumes: Vec<String>,
    /// The container once it exists.
    container: Option<Value>,
    run_client: Option<RunClient>,
}

/// The parts of the configuration that `docker run` gets, which are not in the metadata.
struct RunOptions {
    args: Vec<String>,
    mount: Option<Value>,
}

impl Up<'_> {
    fn log(&self) -> &Log {
        &self.docker.log
    }

    fn open(&mut self, existing: Option<Value>) -> Result<Success> {
        self.container = existing;
        if self.options.expect_existing && self.container.is_none() {
            return Err(Error::described("The expected container does not exist."));
        }
        if self.options.remove_existing {
            if let Some(container) = self.container.take() {
                self.log().debug("Removing Existing Container");
                self.docker.remove_container(docker::id(&container))?;
            }
        }
        let metadata = match &self.container {
            Some(container) => {
                let metadata = Metadata::from_container(
                    container,
                    self.config,
                    &[],
                    Some(self.id_labels),
                    self.log(),
                )?;
                if container["State"]["Status"] != "running" {
                    let started = self.log().start(STARTING_CONTAINER, Level::Info);
                    self.docker.show(&["start", docker::id(container)])?;
                    self.log().stop(STARTING_CONTAINER, started, Level::Info);
                    self.container = self.docker.find_container(self.id_labels)?;
                }
                metadata
            }
            None => self.create()?,
        };
        self.connect(&metadata, self.workspace.folder_str())
    }

    /// Finds or starts the container of the service with Docker Compose.
    fn open_compose(&mut self, workspace_root: &str) -> Result<Success> {
        let task = self.options.task.as_ref();
        if task.is_some() {
            self.docker.check_compose_for_tasks()?;
        }
        let task_project = task.map(Task::compose_project);
        let mut project =
            compose::Project::read_as(self.docker, self.config, task_project.as_deref())?;
        let mut name = project.name(workspace_root)?;
        let mut labels = project.labels(&name);
        self.container = self.docker.find_container(&labels)?;
        if self.container.is_none() {
            if let Some(official) = project.official_name(workspace_root)? {
                let official_labels = project.labels(&official);
                self.container = self.docker.find_container(&official_labels)?;
                if self.container.is_some() {
                    (name, labels) = (official, official_labels);
                }
            }
        }
        if task.is_some() && self.container.is_none() {
            let (old, is_chosen) = project.configured_name(workspace_root)?;
            let text = format!("Task mode uses the Compose project name '{name}' instead of '{old}', so that tasks do not share one.");
            let level = if is_chosen {
                Level::Warning
            } else {
                Level::Info
            };
            self.log().write(&text, level);
        }
        let of_project = [format!("{}={name}", compose::PROJECT_LABEL)];
        let is_new = self.container.is_none() && self.docker.containers(&of_project)?.is_empty();
        // Other folders can have the same project name.
        let id_labels = self.options.id_labels.as_deref();
        let container = self.container.as_ref();
        let other = container.and_then(|c| docker::owner_mismatch(c, workspace_root, id_labels));
        if let Some(other) = other {
            self.container = None;
            return Err(docker::owner_error(&name, &other));
        }
        if self.options.expect_existing && self.container.is_none() {
            return Err(Error::described("The expected container does not exist."));
        }
        if self.options.remove_existing {
            if let Some(container) = &self.container {
                const TEXT: &str = "Removing existing container.";
                let started = self.log().start(TEXT, Level::Info);
                self.docker.remove_container(docker::id(container))?;
                self.log().stop(TEXT, started, Level::Info);
                self.container = None;
            }
        }
        let is_running = |c: &Value| c["State"]["Status"] == "running";
        if !self.container.as_ref().is_some_and(is_running) {
            self.start_service(&mut project, &name, is_new)?;
            self.container = self.docker.find_container(&labels)?;
        }
        let container = self.container.as_ref();
        let container = container.ok_or_else(|| Error::new("Dev container not found."))?;
        let id_labels = Some(self.id_labels);
        let metadata =
            Metadata::from_container(container, self.config, &[], id_labels, self.log())?;
        let success = self.connect(&metadata, Some(project.workspace_folder()))?;
        Ok(Success {
            compose_project: Some(name),
            ..success
        })
    }

    /// Starts the services. If that fails and there was nothing of the project before, nothing is
    /// left of it but volumes, which can be older.
    fn start_service(
        &self,
        project: &mut compose::Project,
        name: &str,
        is_new: bool,
    ) -> Result<()> {
        // Before the generated files, which build and start what this one names.
        let task_files = self.task_files(project)?;
        let service = project.service().map_err(|e| {
            let description = e.message.clone();
            e.describe(description)
        })?;
        let mut files = project.files();
        files.extend(task_files);
        let restored = self.container.as_ref().and_then(|c| {
            let labels = c["Config"]["Labels"].as_object()?;
            compose::persisted_files(labels, self.log())
        });
        match restored {
            Some(restored) => files.extend(restored),
            None => files = self.compose_overrides(project, name, service, files)?,
        }
        let mut args = compose::global_args(name, &files);
        args.extend(["up", "-d"].map(str::to_owned));
        if self.container.is_some() || self.options.expect_existing {
            args.push("--no-recreate".into());
        }
        args.extend(project.services_to_run());
        self.check_guard()?;
        self.docker.compose_show(&args).map_err(|e| {
            if is_new {
                if let Err(e) = stop::remove_project(name, self.docker) {
                    self.log().error(&format!("Failed to clean up: {e}"));
                }
            }
            const DENIED: &str =
                "Cannot create container for service app: authorization denied by plugin";
            let description = if e.output.contains(DENIED) {
                e.output.clone()
            } else {
                "An error occurred starting Docker Compose up.".into()
            };
            e.describe(description)
        })
    }

    /// The options for the file with what is different in a task.
    fn task_files(&self, project: &mut compose::Project) -> Result<Vec<String>> {
        let Some(task) = &self.options.task else {
            return Ok(Vec::new());
        };
        let version = project.version_prefix()?;
        let options = task::compose::Options {
            task,
            dev_service: &project.service_name(),
            rewrite_ports: true,
            shared: &self.shared_volumes,
        };
        let made = task::compose::task_override(project.resolved(), &version, &options);
        project.set_images(&made.images);
        task::volumes::ensure_shared_volumes(self.docker, &made.shared_volumes)?;
        for warning in &made.warnings {
            self.log().write(warning, Level::Warning);
        }
        let text = format!(
            "Docker Compose override file for the task:\n{}",
            made.content
        );
        self.log().debug(&text);
        let folder = self.options.build.persisted_folder()?;
        let prefix = format!("{}-{}", task::compose::FILE_PREFIX, task.id);
        let file = compose::write_override(&folder, &prefix, true, &made.content)?;
        Ok(vec!["-f".to_owned(), file])
    }

    /// Builds the images unless the container exists. Returns the options for the override files.
    fn compose_overrides(
        &self,
        project: &compose::Project,
        name: &str,
        service: &Obj,
        files: Vec<String>,
    ) -> Result<Vec<String>> {
        let build = compose::Build {
            project,
            name,
            files,
            services: project.services_to_run(),
            can_label_container: true,
            only_files: self.container.is_some(),
            names: &[],
        };
        let builder = Builder::new(&self.options.build, self.docker, self.oci, self.config);
        let built = build.run(builder, &self.options.build, self.docker)?;
        let mut merged = metadata::merge(&self.config.config, &built.metadata.config);
        let image = match built.image {
            Some(image) => image,
            None => project.image_name(self.docker, name, service)?,
        };
        let platform = build::target_platform(&self.options.build);
        let details = OnceCell::new();
        let inspect = || -> Result<&Value> {
            if details.get().is_none() {
                let value = build::inspect_image(&image, &platform, self.docker, self.oci)?;
                let _ = details.set(value);
            }
            Ok(details.get().expect("was set"))
        };
        let updated = if self.container.is_none() && self.updates_user_id(&merged) {
            let user = service.get("user").filter(|u| truthy(u)).map(to_js_string);
            self.update_user_id(&merged, &image, inspect()?, user.as_deref())?
        } else {
            image.clone()
        };
        let mut labels = self.id_labels.to_vec();
        labels.extend(self.task_labels());
        if let Some(label) = &built.label {
            labels.push(format!("{}={label}", metadata::LABEL));
        }
        let use_gpu = self.use_gpu();
        let podman = if cfg!(target_os = "linux") && self.docker.is_podman() {
            let service_user = service.get("user").filter(|u| truthy(u)).map(to_js_string);
            let user = match get_str(&merged, "remoteUser")
                .map(str::to_owned)
                .or(service_user)
            {
                Some(user) => user,
                None => docker::user(inspect()?).to_owned(),
            };
            compose::PodmanOptions::new(project, service, &merged, &user)?
        } else {
            compose::PodmanOptions::default()
        };
        let mut protected = Vec::new();
        let mut repository = None;
        let same_path = self.service_same_path(project, service, &merged)?;
        if let Some(root) = self.worktree_root() {
            let added = worktree::configured(&merged, &self.options.mounts);
            let mounts = worktree::service_mounts(service, added.chain(&same_path));
            repository = worktree::common_dir_mount(root, &mounts, self.log());
            if self.options.task.is_some() {
                (repository, protected) = protect(root, mounts, repository)?;
            }
        }
        if self.options.task.is_some() {
            add_git_env(&mut merged, service.get("environment"));
        }
        let content = compose::ContainerOverride {
            version: &project.version_prefix()?,
            service_name: &project.service_name(),
            service,
            merged: &merged,
            image: Some(updated).filter(|u| *u != image),
            labels: &labels,
            mounts: &self.options.mounts,
            same_path,
            repository,
            protected,
            use_gpu,
            podman,
            task_volumes: self.options.task.as_ref().map(|task| compose::TaskVolumes {
                labels: task.labels(),
                shared: &self.shared_volumes,
                resolved: project.resolved(),
            }),
        }
        .content(|| inspect().cloned())?;
        if self.options.task.is_some() {
            let mounts = merged.get("mounts").and_then(Value::as_array);
            let mut names = task::volumes::volume_names(mounts.map_or(&[], Vec::as_slice));
            names.retain(|n| self.shared_volumes.contains(n));
            task::volumes::ensure_shared_volumes(self.docker, &names)?;
        }
        let text = format!("Docker Compose override file for creating container:\n{content}");
        self.log().debug(&text);
        let folder = self.options.build.persisted_folder()?;
        let file = compose::write_override(&folder, compose::START_FILE, true, &content)?;
        let mut args = built.files;
        args.extend(["-f".to_owned(), file]);
        Ok(args)
    }

    /// What to add to the service of a task for the path of the host.
    fn service_same_path(
        &self,
        project: &compose::Project,
        service: &Obj,
        merged: &Obj,
    ) -> Result<Vec<Value>> {
        let Some(task) = &self.options.task else {
            return Ok(Vec::new());
        };
        let root = self.mounted_root(task);
        let mut volumes = task::workspace::service_volumes(service);
        let configured = worktree::configured(merged, &self.options.mounts);
        volumes.extend(configured.cloned());
        let mut added = Vec::new();
        // podman-compose does not replace what the service has at the same place.
        if !project.is_podman_compose()? {
            added = task::workspace::name_anonymous_volumes(&root, &task.workspace, &volumes);
            volumes.extend(added.iter().cloned());
        }
        let same_path = task::workspace::same_path_mounts(&root, &task.workspace, &volumes);
        added.extend(same_path);
        Ok(added)
    }

    fn mounted_root(&self, task: &Task) -> String {
        let root = self.options.location.mounted_root();
        root.unwrap_or_else(|| task.workspace.clone())
    }

    /// Connects to the running container and runs the lifecycle commands.
    fn connect(&self, metadata: &Metadata, workspace_folder: Option<&str>) -> Result<Success> {
        let Some(details) = &self.container else {
            return Err(Error::new("Dev container not found."));
        };

        let merged = metadata::merge(&self.config.config, &metadata.config);
        let mut container = Container::connect(
            self.docker,
            &self.options.container,
            details,
            workspace_folder,
            get_str(&merged, "remoteUser"),
        )?;
        container.patch_system()?;
        self.warn_about_root(&container);
        let context = Context {
            container_env: Some(container.env.clone()),
            ..self.config.context.clone()
        };
        let merged_configuration = context.apply_obj(&merged)?;
        if !self.options.skip_post_create {
            lifecycle::run_hooks(
                &mut container,
                metadata,
                &merged_configuration,
                &self.options.lifecycle,
            )?;
        }
        Ok(Success {
            container_id: docker::id(details).to_owned(),
            compose_project: None,
            remote_user: container.user.clone(),
            remote_workspace_folder: container.workspace_folder.clone(),
            configuration: context.apply_obj(&self.config.config)?,
            merged_configuration,
        })
    }

    /// Files that root creates in the repository are a problem where the host does not map them.
    fn warn_about_root(&self, container: &Container) {
        // SAFETY: The function has no preconditions and can't fail.
        let is_host_root = || unsafe { libc::getuid() } == 0;
        let applies = cfg!(target_os = "linux") && self.options.task.is_some() && container.is_root;
        if !applies || is_host_root() || self.docker.is_rootless_podman() {
            return;
        }
        let root = self.options.location.workspace_root();
        if let Some((_, folder)) = root.and_then(worktree::repository) {
            let text = format!("Git in the container runs as root, so it can leave files in {folder} that Git on the host can't change. Set remoteUser to a user that is not root.");
            self.log().write(&text, Level::Warning);
        }
    }

    /// Builds the image if necessary and starts a new container.
    fn create(&mut self) -> Result<Metadata> {
        let builder = Builder::new(&self.options.build, self.docker, self.oci, self.config);
        let image = builder.build(&[], true)?;
        let details = image.details(self.docker)?;
        let mut merged = metadata::merge(&self.config.config, &image.metadata.config);
        let own = self.own_run_options(&mut merged)?;
        let name = if self.updates_user_id(&merged) {
            let user = self.container_user(&merged);
            self.update_user_id(&merged, &image.names[0], &details, user.as_deref())?
        } else {
            image.names[0].clone()
        };
        let args = self.run_args(&merged, &own, &name, &details, image.label.as_deref())?;
        self.check_guard()?;
        let result = RunClient::start(self.docker, &args);
        // `docker run` can also fail after creating the container.
        self.container = self.docker.find_container(self.id_labels)?;
        if result.is_err() {
            self.remove_if_created();
        }
        self.run_client = Some(result?);
        Ok(image.metadata)
    }

    fn check_guard(&self) -> Result<()> {
        let guard = self.options.guard.as_ref();
        guard.map_or(Ok(()), |guard| guard.check(self.docker))
    }

    /// Removes the container if it never started, for example because a port is in use. One that
    /// ended is left for its log.
    fn remove_if_created(&mut self) {
        let is_created = |c: &&Value| c["State"]["Status"] == "created";
        let Some(container) = self.container.as_ref().filter(is_created) else {
            return;
        };
        // Not `-f`, it could have been started in the meantime.
        match self.docker.capture(&["rm", "-v", docker::id(container)]) {
            Ok(_) => self.container = None,
            Err(e) => self.log().error(&format!("Failed to clean up: {e}")),
        }
    }

    /// Whether the remote user should have our UID and GID, so it can write to bind mounts. Only
    /// necessary on Linux, other platforms map the file ownership.
    fn updates_user_id(&self, merged: &Obj) -> bool {
        let default = &self.options.update_uid_default;
        let update = match merged.get("updateRemoteUserUID") {
            Some(Value::Bool(update)) => *update,
            _ => default == "on",
        };
        cfg!(target_os = "linux") && default != "never" && update
    }

    /// Builds an image where the remote user has our UID and GID, if necessary.
    fn update_user_id(
        &self,
        merged: &Obj,
        name: &str,
        details: &Value,
        run_user: Option<&str>,
    ) -> Result<String> {
        let image_user = docker::user(details);
        let remote_user = get_str(merged, "remoteUser")
            .or(run_user)
            .unwrap_or(image_user);
        if remote_user == "root" || remote_user.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(name.to_owned());
        }
        let folder_image = build::folder_image_name(self.docker);
        let base = if name.starts_with(&folder_image) {
            name.to_owned()
        } else {
            folder_image
        };
        let fixed_name = format!("{base}-uid");

        let folder = BuildFolder::create()?;
        let dockerfile = folder.0.join("updateUID.Dockerfile");
        std::fs::write(&dockerfile, include_str!("../assets/updateUID.Dockerfile"))?;
        let empty = folder.0.join("empty-folder");
        std::fs::create_dir(&empty)?;
        let platform: Vec<_> = ["Os", "Architecture", "Variant"]
            .iter()
            .filter_map(|k| details[k].as_str().filter(|s| !s.is_empty()))
            .collect();
        let base_image = if self.docker.is_podman() {
            podman_image_name(name, details)
        } else {
            name.to_owned()
        };
        // SAFETY: These functions have no preconditions and can't fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let mut args = vec![
            "build".to_owned(),
            "-f".into(),
            dockerfile.to_string_lossy().into(),
        ];
        args.extend(["-t".into(), fixed_name.clone()]);
        if !platform.is_empty() {
            args.extend(["--platform".into(), platform.join("/")]);
        }
        for arg in [
            format!("BASE_IMAGE={base_image}"),
            format!("REMOTE_USER={remote_user}"),
            format!("NEW_UID={uid}"),
            format!("NEW_GID={gid}"),
            format!("IMAGE_USER={image_user}"),
        ] {
            args.extend(["--build-arg".into(), arg]);
        }
        for label in self.docker.image_labels() {
            args.extend(["--label".into(), label]);
        }
        args.push(empty.to_string_lossy().into());
        self.docker.capture(&args)?;
        Ok(fixed_name)
    }

    /// The user the container will run as, if it is not the image's.
    fn container_user(&self, merged: &Obj) -> Option<String> {
        find_user_arg(&str_list(self.config.config.get("runArgs")))
            .or_else(|| get_str(merged, "containerUser").map(str::to_owned))
    }

    /// The `runArgs` and the workspace mount. For a task, also gives it its own volumes and ports.
    fn own_run_options(&self, merged: &mut Obj) -> Result<RunOptions> {
        let args = str_list(self.config.config.get("runArgs"));
        let mount = self.workspace.mount.clone();
        let Some(task) = &self.options.task else {
            return Ok(RunOptions { args, mount });
        };
        let (prefix, shared) = (task.volume_prefix(), &self.shared_volumes);
        let args = task::ports::rewrite_run_args(&args);
        let args = task::names::rewrite_run_args(&args, task, shared);
        for warning in &args.warnings {
            self.log().write(warning, Level::Warning);
        }
        let mounts = merged.get("mounts").and_then(Value::as_array);
        let mut mounts = mounts.cloned().unwrap_or_default();
        let all = mount.iter().chain(&mounts).chain(&self.options.mounts);
        let all: Vec<_> = all.cloned().collect();
        let root = self.mounted_root(task);
        let same_path = task::workspace::same_path_mounts(&root, &task.workspace, &all);
        mounts.extend(same_path);
        mounts = task::volumes::prefix_mounts(&mounts, &prefix, shared);
        let mount = task::volumes::prefix_mounts(mount.as_slice(), &prefix, shared);
        let names = task::volumes::volume_names(&[&*mounts, &*mount].concat());
        let (shared, own): (Vec<_>, Vec<_>) = names.into_iter().partition(|n| shared.contains(n));
        let labels = task.labels();
        task::volumes::ensure_volumes(self.docker, &own, &labels, None)?;
        let driver = args.driver.as_deref();
        task::volumes::ensure_volumes(self.docker, &args.volumes, &labels, driver)?;
        let shared = [shared, args.shared].concat();
        task::volumes::ensure_shared_volumes(self.docker, &shared)?;
        if !mounts.is_empty() {
            merged.insert("mounts".into(), mounts.into());
        }
        add_git_env(merged, None);
        Ok(RunOptions {
            args: args.args,
            mount: mount.into_iter().next(),
        })
    }

    fn run_args(
        &self,
        merged: &Obj,
        own: &RunOptions,
        image: &str,
        details: &Value,
        metadata: Option<&str>,
    ) -> Result<Vec<String>> {
        let config = &self.config.config;
        let run_args = &own.args;
        let mut args = Vec::new();
        let mut add = |values: &[&str]| args.extend(values.iter().map(|v| v.to_string()));
        add(&["run", "--sig-proxy=false", "-a", "STDOUT", "-a", "STDERR"]);
        let ports = match config.get("appPort") {
            Some(Value::Array(ports)) => ports.clone(),
            Some(port @ (Value::Number(_) | Value::String(_))) => vec![port.clone()],
            _ => Vec::new(),
        };
        if self.options.task.is_some() {
            for port in task::ports::rewrite_app_ports(config.get("appPort")) {
                add(&["-p", &port]);
            }
        }
        for port in ports.iter().filter(|_| self.options.task.is_none()) {
            let text = to_js_string(port);
            add(&[
                "-p",
                &if port.is_number() {
                    format!("127.0.0.1:{text}:{text}")
                } else {
                    text
                },
            ]);
        }
        if let Some(mount) = own.mount.as_ref().filter(|m| truthy(m)) {
            add(&["--mount", &to_js_string(mount)]);
        }
        if let Some(mount) = &self.workspace.additional_mount {
            add(&["--mount", mount]);
        }
        for mount in merged
            .get("mounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            add(&["--mount", &mount_arg(mount)]);
        }
        for mount in &self.options.mounts {
            add(&["--mount", &mount_arg(mount)]);
        }
        if let Some(root) = self.worktree_root() {
            let workspace = self.workspace;
            let additional = workspace.additional_mount.clone().map(Value::from);
            let mounts = own.mount.iter().chain(&additional);
            let mounts = mounts.chain(worktree::configured(merged, &self.options.mounts));
            let mounts = worktree::single_mounts(mounts, run_args);
            let mut repository = worktree::common_dir_mount(root, &mounts, self.log());
            let mut protected = Vec::new();
            if self.options.task.is_some() {
                (repository, protected) = protect(root, mounts, repository)?;
            }
            for mount in repository.iter().chain(&protected) {
                add(&["--mount", &mount.arg()]);
            }
        }
        for label in self.id_labels.iter().chain(&self.task_labels()) {
            add(&["-l", label]);
        }
        for (key, value) in merged
            .get("containerEnv")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            add(&["-e", &format!("{key}={}", to_js_string(value))]);
        }
        if let Some(user) = get_str(merged, "containerUser") {
            add(&["-u", user]);
        }
        if cfg!(target_os = "linux") && self.docker.is_podman() {
            add(&["--security-opt", "label=disable"]);
            let has_id_map = run_args.iter().any(|a| {
                ["--uidmap", "--gidmap"]
                    .iter()
                    .any(|f| a == f || a.starts_with(&format!("{f}=")))
            });
            let run_user = find_user_arg(run_args);
            let user = get_str(merged, "remoteUser")
                .or(run_user.as_deref())
                .unwrap_or_else(|| docker::user(details));
            if !has_id_map && !matches!(user, "root" | "0") {
                add(&["--userns=keep-id"]);
            }
        }
        // `runArgs` can override the options above, and the options below override `runArgs`.
        for arg in run_args {
            add(&[arg]);
        }
        if self.use_gpu() {
            add(&["--gpus", "all"]);
        }
        if get_truthy(merged, "init").is_some() {
            add(&["--init"]);
        }
        if get_truthy(merged, "privileged").is_some() {
            add(&["--privileged"]);
        }
        for cap in str_list(merged.get("capAdd")) {
            add(&["--cap-add", &cap]);
        }
        for option in str_list(merged.get("securityOpt")) {
            add(&["--security-opt", &option]);
        }
        add(&["--entrypoint", "/bin/sh"]);
        if let Some(metadata) = metadata {
            add(&["-l", &format!("{}={metadata}", metadata::LABEL)]);
        }
        add(&[image, "-c"]);
        let entrypoints = str_list(merged.get("entrypoints")).join("\n");
        // `wait $!` allows for the `trap` to run (synchronous `sleep` would not).
        add(&[
            &format!(
                "{CONTAINER_STARTED_COMMAND}\ntrap \"exit 0\" 15\n{entrypoints}\nexec \"$@\"\n\
                 while sleep 1 & wait $!; do :; done"
            ),
            "-",
        ]);
        if merged.get("overrideCommand") == Some(&Value::Bool(false)) {
            for part in ["Entrypoint", "Cmd"] {
                for arg in str_list(details["Config"].get(part)) {
                    add(&[&arg]);
                }
            }
        }
        Ok(args)
    }

    /// The labels of a task's dev container besides those that identify it.
    fn task_labels(&self) -> Vec<String> {
        let Some(task) = &self.options.task else {
            return Vec::new();
        };
        let commands = json!(place::host_commands(&self.config.config));
        let mut labels = task.extra_labels();
        labels.push(format!("{}={commands}", place::HOST_COMMANDS_LABEL));
        labels
    }

    /// The workspace folder if the repository of a Git worktree should be mounted.
    fn worktree_root(&self) -> Option<&str> {
        let location = &self.options.location;
        let root = location.workspace_root();
        root.filter(|_| location.mount_worktree_repository)
    }

    fn use_gpu(&self) -> bool {
        let requirement = self
            .config
            .config
            .get("hostRequirements")
            .and_then(|r| r.get("gpu"));
        let Some(requirement) = requirement.filter(|r| truthy(r)) else {
            return false;
        };
        let available = match self.options.gpu_availability.as_str() {
            "all" => true,
            "none" => false,
            _ => self.docker.has_nvidia_runtime(),
        };
        if !available && requirement != "optional" {
            let text =
                "No GPU support found yet a GPU was required - consider marking it as \"optional\"";
            self.log().write(text, Level::Warning);
        }
        available
    }
}

/// The mounts that protect the repository, and its own mount unless they have something else there.
fn protect(
    root: &str,
    mounts: Vec<worktree::Mount>,
    repository: Option<worktree::Mount>,
) -> Result<(Option<worktree::Mount>, Vec<worktree::Mount>)> {
    let protected = worktree::protected_mounts(root, &mounts)?;
    let is_replaced = |r: &worktree::Mount| protected.iter().any(|p| p.target == r.target);
    Ok((repository.filter(|r| !is_replaced(r)), protected))
}

/// Adds settings for Git in a task after those of the configuration, or of the service.
fn add_git_env(merged: &mut Obj, service_env: Option<&Value>) {
    let env = merged.entry("containerEnv").or_insert_with(|| json!({}));
    let Some(env) = env.as_object_mut() else {
        return;
    };
    const COUNT: &str = "GIT_CONFIG_COUNT";
    let base = match service_env.and_then(|e| e.get(COUNT)) {
        Some(count) if !env.contains_key(COUNT) => json!({ COUNT: count }),
        _ => env.clone().into(),
    };
    let base = base.as_object().cloned().unwrap_or_default();
    for (key, value) in worktree::git_env(&base) {
        env.insert(key, value.into());
    }
}

/// The name with the registry that Podman stored the image under. Podman's own builds use
/// `localhost/`, those of Docker Compose `docker.io/library/`. A name without a registry could make
/// it pull another image. https://github.com/devcontainers/cli/issues/1364
fn podman_image_name(name: &str, details: &Value) -> String {
    if has_registry(name) {
        return name.to_owned();
    }
    let last = name.rsplit('/').next().unwrap_or(name);
    let tagged = if last.contains([':', '@']) {
        name.to_owned()
    } else {
        format!("{name}:latest")
    };
    let tags = str_list(details.get("RepoTags"));
    let find = |registry: &str| tags.iter().find(|t| **t == format!("{registry}{tagged}"));
    let stored = ["localhost/", "docker.io/library/", "docker.io/"]
        .iter()
        .find_map(|registry| find(registry))
        .or_else(|| tags.iter().find(|t| t.ends_with(&format!("/{tagged}"))));
    stored.map_or_else(|| name.to_owned(), Clone::clone)
}

fn has_registry(image: &str) -> bool {
    image.starts_with("localhost/")
        || image
            .split_once('/')
            .is_some_and(|(registry, _)| registry.contains('.'))
}

fn find_user_arg(run_args: &[String]) -> Option<String> {
    run_args.iter().enumerate().rev().find_map(|(i, arg)| {
        if arg == "-u" || arg == "--user" {
            return run_args.get(i + 1).cloned();
        }
        let value = arg
            .strip_prefix("-u=")
            .or_else(|| arg.strip_prefix("--user="));
        value.map(str::to_owned)
    })
}

/// The value for `--mount`.
fn mount_arg(mount: &Value) -> String {
    let Value::Object(o) = mount else {
        return to_js_string(mount);
    };
    let get = |key: &str| o.get(key).map_or_else(|| "undefined".into(), to_js_string);
    let source = match get_truthy(o, "source") {
        Some(source) => format!("src={},", to_js_string(source)),
        None => String::new(),
    };
    format!("type={},{source}dst={}", get("type"), get("target"))
}

/// Parses `--mount type=<bind|volume>,source=<source>,target=<target>[,external=<true|false>]`.
pub fn parse_mount_option(mount: &str) -> Option<Value> {
    let mut fields = mount.split(',');
    let mut field = |name: &str| {
        let value = fields.next()?.strip_prefix(name)?.strip_prefix('=')?;
        (!value.is_empty()).then(|| value.to_owned())
    };
    let kind = field("type").filter(|t| t == "bind" || t == "volume")?;
    let (source, target) = (field("source")?, field("target")?);
    let external = match fields.next() {
        None | Some("external=false") => false,
        Some("external=true") => true,
        _ => return None,
    };
    let mount = json!({"type": kind, "source": source, "target": target, "external": external});
    fields.next().is_none().then_some(mount)
}

const STARTING_CONTAINER: &str = "Starting container";
const CONTAINER_STARTED: &str = "Container started";
const CONTAINER_STARTED_COMMAND: &str = "echo Container started";

/// The attached `docker run`. The container keeps running when it is ended.
struct RunClient(Child);

impl RunClient {
    /// Waits until the container has started.
    fn start(docker: &Docker, args: &[String]) -> Result<Self> {
        let mut cmd = docker.command();
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = docker.log.start(STARTING_CONTAINER, Level::Info);
        let line: Vec<_> = docker.args.iter().chain(args).map(String::as_str).collect();
        let line = format!("{} {}", docker.path, line.join(" "));
        docker.log.start(
            &format!("Run: {}", line.split('\n').next().unwrap_or("")),
            Level::Info,
        );
        let mut client = RunClient(cmd.spawn()?);

        let (sender, receiver) = channel();
        let sender2 = sender.clone();
        read_chunks(client.0.stdout.take().unwrap(), move |t| {
            drop(sender.send((true, t)))
        });
        read_chunks(client.0.stderr.take().unwrap(), move |t| {
            drop(sender2.send((false, t)))
        });
        let mut stdout = String::new();
        let mut output = String::new();
        // The entrypoint prints this first. The channel is closed when the client has ended.
        for (is_stdout, chunk) in receiver {
            docker.log.raw(&chunk);
            output.push_str(&chunk);
            if is_stdout {
                stdout.push_str(&chunk);
                if stdout.contains(CONTAINER_STARTED) {
                    docker.log.stop(STARTING_CONTAINER, started, Level::Info);
                    return Ok(client);
                }
            }
        }
        let status = client.0.wait()?;
        let denied = "docker: Error response from daemon: authorization denied by plugin";
        crate::process::check(status, &format!("Command failed: {line}"), output).map_err(
            |mut e| {
                e.output_shown = true;
                if e.output.contains(denied) {
                    let output = e.output.clone();
                    return e.describe(output);
                }
                e
            },
        )?;
        Ok(client)
    }
}

impl Drop for RunClient {
    fn drop(&mut self) {
        // SIGKILL is not forwarded to the container.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Reads the `--secrets-file`.
pub fn read_secrets(file: &str) -> Result<Obj> {
    let fail = |e: String| Error::new(e).describe("Failed to read/parse secrets");
    let content = std::fs::read(file).map_err(|e| fail(Error::open(&e, file).message))?;
    match crate::jsonc::parse_with_errors(&String::from_utf8_lossy(&content)) {
        (Some(Value::Object(secrets)), 0) => Ok(secrets),
        _ => Err(fail("Invalid json data".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts() {
        assert_eq!(
            mount_arg(&json!({"type": "volume", "source": "a", "target": "/b"})),
            "type=volume,src=a,dst=/b"
        );
        assert_eq!(
            mount_arg(&json!({"type": "volume", "target": "/b"})),
            "type=volume,dst=/b"
        );
        assert_eq!(mount_arg(&json!("source=x")), "source=x");
        assert_eq!(
            parse_mount_option("type=bind,source=/a,target=/b,external=true")
                .map(|m| mount_arg(&m))
                .as_deref(),
            Some("type=bind,src=/a,dst=/b")
        );
        for invalid in [
            "type=tmpfs,source=/a,target=/b",
            "type=bind,source=/a",
            "type=bind,source=/a,target=/b,x",
        ] {
            assert_eq!(parse_mount_option(invalid), None);
        }
    }

    #[test]
    fn user_args() {
        let find =
            |args: &[&str]| find_user_arg(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(find(&["-u", "a", "--user=b"]).as_deref(), Some("b"));
        assert_eq!(find(&["--user", "a", "-x"]).as_deref(), Some("a"));
        assert_eq!(find(&["-x"]), None);
    }

    #[test]
    fn config_uris() {
        let config = json!({"configFilePath": {"path": "/a b/é.json", "scheme": "file"}});
        assert_eq!(
            config_uri(config.as_object().unwrap()),
            "file:///a%20b/%C3%A9.json"
        );
    }

    #[test]
    fn podman_image_names() {
        let name = |name, tags: &[&str]| podman_image_name(name, &json!({ "RepoTags": tags }));
        let (own, compose) = ("localhost/a-app:latest", "docker.io/library/a-app:latest");
        assert_eq!(name("a-app", &[own]), own);
        assert_eq!(name("a-app", &[compose]), compose);
        assert_eq!(name("a-app", &[compose, own]), own);
        assert_eq!(name("a/b:1", &["quay.io/a/b:1"]), "quay.io/a/b:1");
        // From a registry, or with another tag.
        assert_eq!(name("alpine:3.20", &[]), "alpine:3.20");
        assert_eq!(name("a-app:2", &[own]), "a-app:2");
        assert_eq!(name("ghcr.io/a/b", &[own]), "ghcr.io/a/b");
    }

    #[test]
    fn registries() {
        assert!(has_registry("ghcr.io/a/b"));
        assert!(!has_registry("vsc-a.b"));
        assert!(!has_registry("library/a.b"));
    }
}
