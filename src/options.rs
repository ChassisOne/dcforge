//! The options of all commands, the same as in upstream's `devContainersSpecCLI.ts`.

use crate::config::Location;
use crate::docker::Docker;
use crate::error::Error;
use crate::js::{to_js_string, Obj};
use crate::log::{Format, Level, Log};
use crate::oci_auth::{AuthHosts, Environment, Session};
use crate::subst::env_list_to_obj;
use crate::{build, container, hint, jsonc, lifecycle, lockfile, oci, paths, up};
use crate::{NAME, UPSTREAM_VERSION};
use clap::builder::PossibleValuesParser;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command};
use std::sync::OnceLock;

#[derive(Clone, Copy)]
enum Kind {
    Bool(bool),
    Text,
    /// Text with a default.
    Default(&'static str),
    /// Text that can be repeated.
    List,
    /// Like `List`, but the value can start with a dash.
    Raw,
    /// Like `List`, but one option takes all values that follow it.
    Many,
    Number,
    /// One of the values, the default first.
    Choice(&'static [&'static str]),
}
use Kind::*;

type Flag = (&'static str, Kind, &'static str);

const HELP: Flag = ("help", Bool(false), "Show help");
const VERSION: Flag = ("version", Bool(false), "Show version number");
/// Marks commands and options that are not in the help.
const HIDDEN: &str = "";

const GLOBAL_FLAGS: &[Flag] = &[
    ("oci-auth-hardening", Bool(false), "Restrict OCI bearer authentication realms, registry credential forwarding, and token redirects."),
    ("allow-cross-origin-auth-host", Raw, "Allow an OCI registry to use a cross-origin HTTPS authentication host. Format: <registry-host>=<auth-host>. May be repeated."),
];

const DOCKER_FLAGS: &[Flag] = &[
    ("docker-path", Text, "Docker CLI path."),
    (
        "docker-arg",
        Raw,
        "Additional argument for the Docker CLI, before its command. May be repeated.",
    ),
];
const COMPOSE_PATH: Flag = (
    "docker-compose-path",
    Text,
    "Docker Compose CLI path, used if the Docker CLI has no Compose plugin.",
);
const USER_DATA_FOLDER: Flag = (
    "user-data-folder",
    Text,
    "Host path to a directory that is intended to be persisted and share state between sessions.",
);
const WORKSPACE_FOLDER: Flag = ("workspace-folder", Text, "Workspace folder path. The devcontainer.json will be looked up relative to this path. Defaults to the current directory if nothing else identifies the dev container.");
const CONFIG: Flag = ("config", Text, "devcontainer.json path. The default is to use .devcontainer/devcontainer.json or, if that does not exist, .devcontainer.json in the workspace folder.");

const COMPOSE_ENV_FILE: Flag = (
    "compose-env-file",
    List,
    "File with variables for the Docker Compose files, instead of `.env`. May be repeated.",
);
const COMPOSE_PROFILE: Flag = (
    "compose-profile",
    List,
    "Profile of Docker Compose to enable. May be repeated.",
);
const BUILD_SECRET: Flag = ("build-secret", List, "Secret for the build and the install scripts of Features, in the format id=<id>,src=<path>, id=<id>,env=<variable>, or id=<id> for the variable with that name. May be repeated.");

const LOG_LEVEL: Flag = (
    "log-level",
    Choice(&["info", "debug", "trace"]),
    "Log level.",
);
const LOG_FORMAT: Flag = ("log-format", Choice(&["text", "json"]), "Log format.");
const OUTPUT_FORMAT: Flag = ("output-format", Choice(&["text", "json"]), "Output format.");
const TERMINAL_FLAGS: &[Flag] = &[
    (
        "terminal-columns",
        Number,
        "(no effect yet) Number of columns to render the output for.",
    ),
    (
        "terminal-rows",
        Number,
        "(no effect yet) Number of rows to render the output for.",
    ),
];

/// How to find the configuration and the container.
const LOCATION_FLAGS: &[Flag] = &[
    COMPOSE_PATH,
    COMPOSE_ENV_FILE,
    COMPOSE_PROFILE,
    WORKSPACE_FOLDER,
    ("mount-workspace-git-root", Bool(true), "Mount the workspace using its Git root."),
    ("mount-git-worktree-common-dir", Bool(false), "Mount a Git worktree and its common dir where relative paths between them are valid. By default, `up` mounts the common dir where the worktree expects it, unless this is `false`."),
    ("id-label", List, "Id label(s) of the format name=value. These identify the container. If none is given, they are inferred from the --workspace-folder path."),
    CONFIG,
    ("override-config", Text, "devcontainer.json path to override any devcontainer.json in the workspace folder (or built-in configuration). This is required when there is no devcontainer.json otherwise."),
    ("skip-feature-auto-mapping", Bool(false), HIDDEN),
];

const CONTAINER_ID: Flag = ("container-id", Text, "Id of the container.");

/// How to run commands in the container.
const CONTAINER_FLAGS: &[Flag] = &[
    ("container-data-folder", Text, "Container data folder where user data inside the container will be stored."),
    ("container-system-data-folder", Text, "Container system data folder where system data inside the container will be stored."),
    ("default-user-env-probe", Choice(&["loginInteractiveShell", "none", "interactiveShell", "loginShell"]), "Default value for the devcontainer.json's \"userEnvProbe\"."),
    ("remote-env", List, "Remote environment variables of the format name=value. These will be added when executing the user commands."),
];

const LIFECYCLE_FLAGS: &[Flag] = &[
    ("skip-non-blocking-commands", Bool(false), "Stop running user commands after running the command configured with waitFor or the updateContentCommand by default."),
    ("dotfiles-repository", Text, "URL of a dotfiles Git repository (e.g., https://github.com/owner/repository.git)"),
    ("dotfiles-install-command", Text, "The command to run after cloning the dotfiles repository. Defaults to run the first file of `install.sh`, `install`, `bootstrap.sh`, `bootstrap`, `setup.sh` and `setup` found in the dotfiles repository`s root folder."),
    ("dotfiles-target-path", Default("~/dotfiles"), "The path to clone the dotfiles repository to."),
    ("container-session-data-folder", Text, "Folder to cache CLI data, for example userEnvProbe results"),
];
const PREBUILD: Flag = ("prebuild", Bool(false), "Stop after onCreateCommand and updateContentCommand, rerunning updateContentCommand if it has run before.");
const SKIP_POST_CREATE: Flag = ("skip-post-create", Bool(false), "Do not run onCreateCommand, updateContentCommand, postCreateCommand, postStartCommand or postAttachCommand and do not install dotfiles.");
const SKIP_POST_ATTACH: Flag = (
    "skip-post-attach",
    Bool(false),
    "Do not run postAttachCommand.",
);
const SECRETS_FILE: Flag = (
    "secrets-file",
    Text,
    "Path to a json file containing secret environment variables as key-value pairs.",
);
const INCLUDE_CONFIGURATION: Flag = (
    "include-configuration",
    Bool(false),
    "Include configuration in result.",
);
const INCLUDE_MERGED: Flag = (
    "include-merged-configuration",
    Bool(false),
    "Include merged configuration in result.",
);
const ADDITIONAL_FEATURES: Flag = ("additional-features", Text, "Additional features to apply to the dev container (JSON as per \"features\" section in devcontainer.json)");

const LOCKFILE_FLAGS: &[Flag] = &[
    ("experimental-lockfile", Bool(false), HIDDEN),
    ("experimental-frozen-lockfile", Bool(false), HIDDEN),
    (
        "no-lockfile",
        Bool(false),
        "Disable lockfile generation and verification.",
    ),
    (
        "frozen-lockfile",
        Bool(false),
        "Ensure lockfile exists and remains unchanged; fail otherwise.",
    ),
];

const UP_FLAGS: &[Flag] = &[
    BUILD_SECRET,
    ("workspace-mount-consistency", Choice(&["cached", "consistent", "delegated"]), "Workspace mount consistency."),
    ("gpu-availability", Choice(&["detect", "all", "none"]), "Availability of GPUs in case the dev container requires any. `all` expects a GPU to be available."),
    ("update-remote-user-uid-default", Choice(&["on", "never", "off"]), "Default for updating the remote user's UID and GID to the local user's one."),
    ("remove-existing-container", Bool(false), "Removes the dev container if it already exists."),
    ("build-no-cache", Bool(false), "Builds the image with `--no-cache` if the container does not exist."),
    ("expect-existing-container", Bool(false), "Fail if the container does not exist."),
    ("mount", List, "Additional mount point(s). Format: type=<bind|volume>,source=<source>,target=<target>[,external=<true|false>]"),
    ("cache-from", List, "Additional image to use as potential layer cache during image building"),
    ("cache-to", Text, "Additional image to use as potential layer cache during image building"),
    ("buildkit", Choice(&["auto", "never"]), "Control whether BuildKit should be used"),
    ("omit-config-remote-env-from-metadata", Bool(false), HIDDEN),
    ("omit-syntax-directive", Bool(false), HIDDEN),
    SKIP_POST_CREATE,
    PREBUILD,
    SKIP_POST_ATTACH,
    SECRETS_FILE,
    ADDITIONAL_FEATURES,
    INCLUDE_CONFIGURATION,
    INCLUDE_MERGED,
];

const BUILD_FLAGS: &[Flag] = &[
    COMPOSE_PATH,
    COMPOSE_ENV_FILE,
    COMPOSE_PROFILE,
    BUILD_SECRET,
    WORKSPACE_FOLDER,
    CONFIG,
    ("no-cache", Bool(false), "Builds the image with `--no-cache`."),
    ("image-name", List, "Image name."),
    ("cache-from", List, "Additional image to use as potential layer cache"),
    ("cache-to", Text, "A destination of buildx cache"),
    ("buildkit", Choice(&["auto", "never"]), "Control whether BuildKit should be used"),
    ("platform", Text, "Set target platforms."),
    ("push", Bool(false), "Push to a container registry."),
    ("label", List, "Provide key and value configuration that adds metadata to an image"),
    ("output", Text, "Overrides the default behavior to load built images into the local docker registry. Valid options are the same ones provided to the --output option of docker buildx build."),
    ADDITIONAL_FEATURES,
    ("skip-feature-auto-mapping", Bool(false), HIDDEN),
    ("skip-persisting-customizations-from-features", Bool(false), HIDDEN),
    ("omit-syntax-directive", Bool(false), HIDDEN),
];

const READ_CONFIGURATION_FLAGS: &[Flag] = &[
    CONTAINER_ID,
    (
        "include-features-configuration",
        Bool(false),
        "Include features configuration.",
    ),
    INCLUDE_MERGED,
    ADDITIONAL_FEATURES,
];

const RUN_USER_COMMANDS_FLAGS: &[Flag] = &[
    CONTAINER_ID,
    (
        "stop-for-personalization",
        Bool(false),
        "Stop for personalization.",
    ),
    PREBUILD,
    SKIP_POST_ATTACH,
    SECRETS_FILE,
];

const SET_UP_FLAGS: &[Flag] = &[
    CONTAINER_ID,
    CONFIG,
    SKIP_POST_CREATE,
    INCLUDE_CONFIGURATION,
    INCLUDE_MERGED,
];

const UPGRADE_FLAGS: &[Flag] = &[
    WORKSPACE_FOLDER,
    CONFIG,
    COMPOSE_PATH,
    (
        "log-level",
        Choice(&["info", "error", "debug", "trace"]),
        "Log level.",
    ),
    (
        "dry-run",
        Bool(false),
        "Write generated lockfile to standard out instead of to disk.",
    ),
    // Used by Dependabot.
    ("feature", Text, HIDDEN),
    ("target-version", Text, HIDDEN),
];

const RESOLVE_DEPENDENCIES_FLAGS: &[Flag] = &[
    WORKSPACE_FOLDER,
    (
        "log-level",
        Choice(&["error", "info", "debug", "trace"]),
        "Log level.",
    ),
];

const STOP_FLAGS: &[Flag] = &[
    COMPOSE_PATH,
    COMPOSE_ENV_FILE,
    COMPOSE_PROFILE,
    WORKSPACE_FOLDER,
    CONFIG,
    CONTAINER_ID,
    (
        "id-label",
        List,
        "Id label(s) of the format name=value. These identify the containers. If none is given, they are inferred from the --workspace-folder path.",
    ),
];

const INTEGRATE_FLAGS: &[&[Flag]] = &[&[
    (
        "workspace-folder",
        Text,
        "A folder in the repository. By default the current folder.",
    ),
    (
        "docker-path",
        Text,
        "Docker CLI path that the environments of this repository use.",
    ),
    ("dry-run", Bool(false), "Only print the changes."),
    ("shared", Bool(false), "Also write files in the repository, for everybody who works on it. They do nothing for people without dcforge."),
    (
        "remove",
        Bool(false),
        "Undo the changes. If other repositories still use the tool, only for this repository.",
    ),
]];

const TASK_FLAGS: &[Flag] = &[
    COMPOSE_PATH,
    COMPOSE_ENV_FILE,
    COMPOSE_PROFILE,
    WORKSPACE_FOLDER,
    CONFIG,
    (
        "task",
        Text,
        "Task id from 'task list', instead of --workspace-folder.",
    ),
];

const PROJECT_FOLDER: Flag = ("project-folder", Default("."), "Path to folder containing 'src' and 'test' sub-folders. This is likely the git root of the project.");
const REGISTRY: Flag = ("registry", Default("ghcr.io"), "Name of the OCI registry.");

const FEATURES_TEST_FLAGS: &[Flag] = &[
    PROJECT_FOLDER,
    ("features", Many, "Feature(s) to test as space-separated parameters. Omit to run all tests. Cannot be combined with '--global-scenarios-only'."),
    ("filter", Text, "Filter current tests to only run scenarios containing this string. Cannot be combined with '--skip-scenarios'."),
    ("global-scenarios-only", Bool(false), "Run only scenario tests under 'tests/_global'. Cannot be combined with '-f'."),
    ("skip-scenarios", Bool(false), "Skip all 'scenario' style tests. Cannot be combined with '--global-scenarios-only'."),
    ("skip-autogenerated", Bool(false), "Skip all 'autogenerated' style tests (test.sh)."),
    ("skip-duplicated", Bool(false), "Skip all 'duplicate' style tests (duplicate.sh)."),
    ("permit-randomization", Bool(false), "Allow an element of randomness in test cases."),
    ("base-image", Default("ubuntu:focal"), "Base Image. Not used for scenarios."),
    ("remote-user", Text, "Remote user. Not used for scenarios."),
    ("preserve-test-containers", Bool(false), "Do not remove test containers after running tests."),
    ("quiet", Bool(false), "Quiets output"),
    LOG_LEVEL,
];

const PACKAGE_FLAGS: &[Flag] = &[
    (
        "output-folder",
        Default("./output"),
        "Path to output directory. Will create directories as needed.",
    ),
    (
        "force-clean-output-folder",
        Bool(false),
        "Automatically delete previous output directory before packaging",
    ),
    LOG_LEVEL,
];

const PUBLISH_FLAGS: &[Flag] = &[
    REGISTRY,
    (
        "namespace",
        Text,
        "Unique identifier for the collection, for example <owner>/<repo>. Required.",
    ),
    LOG_LEVEL,
];

const GITHUB_FLAGS: &[Flag] = &[
    ("github-owner", Text, "GitHub owner for docs."),
    ("github-repo", Text, "GitHub repo for docs."),
    LOG_LEVEL,
];

const APPLY_FLAGS: &[Flag] = &[
    ("workspace-folder", Text, "Target workspace folder to apply Template. Defaults to the current directory."),
    ("template-id", Text, "Reference to a Template in a supported OCI registry. Required."),
    ("template-args", Default("{}"), "Arguments to replace within the provided Template, provided as JSON"),
    ("features", Default("[]"), "Features to add to the provided Template, provided as JSON."),
    ("tmp-dir", Text, "Accepted for compatibility. No temporary files are needed."),
    ("omit-paths", Default("[]"), "List of paths within the Template to omit applying, provided as JSON. To ignore a directory append '/*'. Eg: '[\".github/*\", \"dir/a/*\", \"file.ts\"]'"),
    LOG_LEVEL,
];

/// The short names of the options of a command.
fn aliases(command: &str) -> &'static [(&'static str, &'static str)] {
    match command {
        "upgrade" => &[("f", "feature"), ("v", "target-version")],
        "features test" => &[
            ("p", "project-folder"),
            ("f", "features"),
            ("i", "base-image"),
            ("u", "remote-user"),
            ("q", "quiet"),
        ],
        "features package" => &[("o", "output-folder"), ("f", "force-clean-output-folder")],
        "features publish" | "templates publish" => &[("r", "registry"), ("n", "namespace")],
        "features generate-docs" | "templates generate-docs" => &[
            ("p", "project-folder"),
            ("r", "registry"),
            ("n", "namespace"),
        ],
        "templates apply" => &[
            ("w", "workspace-folder"),
            ("t", "template-id"),
            ("a", "template-args"),
            ("f", "features"),
        ],
        _ => &[],
    }
}

/// The options without which a command does not work.
fn required(command: &str) -> Option<&'static str> {
    match command {
        "set-up" => Some("container-id"),
        "features publish" | "templates publish" | "features generate-docs" => Some("namespace"),
        "templates apply" => Some("template-id"),
        _ => None,
    }
}

const COMMON: &[Flag] = &[USER_DATA_FOLDER, LOG_LEVEL, LOG_FORMAT];

pub struct CommandInfo {
    pub name: &'static str,
    flags: &'static [&'static [Flag]],
    /// In the usage, and how many are required.
    /// The usage text, and how many are required and allowed.
    positionals: (&'static str, usize, usize),
    pub about: &'static str,
}

const NO_POSITIONALS: (&str, usize, usize) = ("", 0, 0);

const COMMANDS: &[CommandInfo] = &[
    CommandInfo {
        name: "up",
        flags: &[
            DOCKER_FLAGS,
            LOCATION_FLAGS,
            COMMON,
            TERMINAL_FLAGS,
            CONTAINER_FLAGS,
            LIFECYCLE_FLAGS,
            LOCKFILE_FLAGS,
            UP_FLAGS,
        ],
        positionals: NO_POSITIONALS,
        about: "Create and run dev container",
    },
    CommandInfo {
        name: "set-up",
        flags: &[
            DOCKER_FLAGS,
            COMMON,
            TERMINAL_FLAGS,
            CONTAINER_FLAGS,
            LIFECYCLE_FLAGS,
            SET_UP_FLAGS,
        ],
        positionals: NO_POSITIONALS,
        about: "Set up an existing container as a dev container",
    },
    CommandInfo {
        name: "build",
        flags: &[DOCKER_FLAGS, COMMON, LOCKFILE_FLAGS, BUILD_FLAGS],
        positionals: ("[path]", 0, 1),
        about: "Build a dev container image",
    },
    CommandInfo {
        name: "run-user-commands",
        flags: &[
            DOCKER_FLAGS,
            LOCATION_FLAGS,
            COMMON,
            TERMINAL_FLAGS,
            CONTAINER_FLAGS,
            LIFECYCLE_FLAGS,
            RUN_USER_COMMANDS_FLAGS,
        ],
        positionals: NO_POSITIONALS,
        about: "Run user commands",
    },
    CommandInfo {
        name: "read-configuration",
        flags: &[
            DOCKER_FLAGS,
            LOCATION_FLAGS,
            COMMON,
            TERMINAL_FLAGS,
            READ_CONFIGURATION_FLAGS,
        ],
        positionals: NO_POSITIONALS,
        about: "Read configuration",
    },
    CommandInfo {
        name: "outdated",
        flags: &[
            COMMON,
            TERMINAL_FLAGS,
            &[WORKSPACE_FOLDER, CONFIG, OUTPUT_FORMAT],
        ],
        positionals: NO_POSITIONALS,
        about: "Show current and available versions",
    },
    CommandInfo {
        name: "upgrade",
        flags: &[DOCKER_FLAGS, UPGRADE_FLAGS],
        positionals: NO_POSITIONALS,
        about: "Upgrade lockfile",
    },
    CommandInfo {
        name: "features info",
        flags: &[&[LOG_LEVEL, OUTPUT_FORMAT]],
        positionals: ("<mode> <feature>", 2, 2),
        about: "Fetch metadata for a published Feature",
    },
    CommandInfo {
        name: "features resolve-dependencies",
        flags: &[RESOLVE_DEPENDENCIES_FLAGS],
        positionals: NO_POSITIONALS,
        about: "Read and resolve dependency graph from a configuration",
    },
    CommandInfo {
        name: "features test",
        flags: &[FEATURES_TEST_FLAGS],
        positionals: ("[target]", 0, 1),
        about: "Test Features",
    },
    CommandInfo {
        name: "features package",
        flags: &[PACKAGE_FLAGS],
        positionals: ("[target]", 0, 1),
        about: "Package Features: a folder with several, or a single one",
    },
    CommandInfo {
        name: "features publish",
        flags: &[PUBLISH_FLAGS],
        positionals: ("[target]", 0, 1),
        about: "Package and publish Features",
    },
    CommandInfo {
        name: "features generate-docs",
        flags: &[&[PROJECT_FOLDER, REGISTRY], &[PUBLISH_FLAGS[1]], GITHUB_FLAGS],
        positionals: NO_POSITIONALS,
        about: "Generate documentation",
    },
    CommandInfo {
        name: "templates apply",
        flags: &[APPLY_FLAGS],
        positionals: NO_POSITIONALS,
        about: "Apply a Template to the project",
    },
    CommandInfo {
        name: "templates publish",
        flags: &[PUBLISH_FLAGS],
        positionals: ("[target]", 0, 1),
        about: "Package and publish Templates",
    },
    CommandInfo {
        name: "templates metadata",
        flags: &[&[LOG_LEVEL]],
        positionals: ("<templateId>", 1, 1),
        about: "Fetch a published Template's metadata",
    },
    CommandInfo {
        name: "templates generate-docs",
        flags: &[&[PROJECT_FOLDER], GITHUB_FLAGS],
        positionals: NO_POSITIONALS,
        about: "Generate documentation",
    },
    CommandInfo {
        name: "exec",
        flags: &[
            DOCKER_FLAGS,
            LOCATION_FLAGS,
            COMMON,
            TERMINAL_FLAGS,
            CONTAINER_FLAGS,
            &[CONTAINER_ID],
        ],
        positionals: ("<cmd> [args..]", 1, usize::MAX),
        about: "Execute a command on a running dev container",
    },
    CommandInfo {
        name: "shell",
        flags: &[
            DOCKER_FLAGS,
            LOCATION_FLAGS,
            COMMON,
            TERMINAL_FLAGS,
            CONTAINER_FLAGS,
            LIFECYCLE_FLAGS,
            LOCKFILE_FLAGS,
            UP_FLAGS,
        ],
        positionals: ("[cmd] [args..]", 0, usize::MAX),
        about: "Create or start the dev container if necessary, and open a shell or run a command in it",
    },
    CommandInfo {
        name: "stop",
        flags: &[DOCKER_FLAGS, COMMON, STOP_FLAGS],
        positionals: NO_POSITIONALS,
        about: "Stop the dev container, or all containers of its Docker Compose project",
    },
    CommandInfo {
        name: "down",
        flags: &[
            DOCKER_FLAGS,
            COMMON,
            STOP_FLAGS,
            &[("volumes", Bool(false), "Also remove the volumes: anonymous ones, and with Docker Compose the project's named ones.")],
        ],
        positionals: NO_POSITIONALS,
        about: "Stop and remove the dev container, or its Docker Compose project",
    },
    CommandInfo {
        name: "port-forward",
        flags: &[
            DOCKER_FLAGS,
            LOCATION_FLAGS,
            COMMON,
            &[CONTAINER_ID, ("address", List, "Local address to listen on. May be repeated. The default is only this computer, 127.0.0.1 and ::1.")],
        ],
        positionals: ("[[local:][host:]port..]", 0, usize::MAX),
        about: "Forward local ports to the dev container until interrupted, by default its forwardPorts",
    },
    CommandInfo {
        name: "task up",
        flags: &[
            DOCKER_FLAGS,
            TASK_FLAGS,
            COMMON,
            &[(
                "if-approved",
                Bool(false),
                "Only use a configuration that you have used with 'task up' in a terminal before. With another one, only start what is there. Always on for agents.",
            )],
        ],
        positionals: NO_POSITIONALS,
        about: "Create or start the environment of a task: a workspace folder, usually a Git worktree",
    },
    CommandInfo {
        name: "task exec",
        flags: &[DOCKER_FLAGS, TASK_FLAGS, COMMON],
        positionals: ("<cmd> [args..]", 1, usize::MAX),
        about: "Execute a command in the task's dev container, resuming it if necessary",
    },
    CommandInfo {
        name: "task run",
        flags: &[
            DOCKER_FLAGS,
            TASK_FLAGS,
            COMMON,
            &[("inside", Bool(false), "Run the agent itself in the container. Not supported yet.")],
        ],
        positionals: ("<agent> [args..]", 1, usize::MAX),
        about: "Start claude or codex on this computer, with its commands in the task's environment, without 'dcforge integrate'",
    },
    CommandInfo {
        name: "task shell",
        flags: &[DOCKER_FLAGS, TASK_FLAGS, COMMON],
        positionals: ("[cmd] [args..]", 0, usize::MAX),
        about: "Open a shell in the task's dev container, resuming it if necessary",
    },
    CommandInfo {
        name: "task pause",
        flags: &[DOCKER_FLAGS, TASK_FLAGS, COMMON],
        positionals: NO_POSITIONALS,
        about: "Stop the containers of the task",
    },
    CommandInfo {
        name: "task resume",
        flags: &[DOCKER_FLAGS, TASK_FLAGS, COMMON],
        positionals: NO_POSITIONALS,
        about: "Start the containers of the task again",
    },
    CommandInfo {
        name: "task rm",
        flags: &[DOCKER_FLAGS, TASK_FLAGS, COMMON],
        positionals: NO_POSITIONALS,
        about: "Remove the containers, volumes, networks and images of the task, but not its folder",
    },
    CommandInfo {
        name: "task list",
        flags: &[
            DOCKER_FLAGS,
            COMMON,
            &[("json", Bool(false), "Print JSON instead of a table.")],
        ],
        positionals: NO_POSITIONALS,
        about: "List the environments of all tasks",
    },
    CommandInfo {
        name: "task gc",
        flags: &[
            DOCKER_FLAGS,
            COMMON,
            &[
                ("dry-run", Bool(false), "Only print what would be removed."),
                ("stopped-days", Default("7"), "Also remove environments that have been stopped for this many days."),
            ],
        ],
        positionals: NO_POSITIONALS,
        about: "Remove the environments of folders that are gone, and those stopped for long",
    },
    CommandInfo {
        name: "task ports",
        flags: &[DOCKER_FLAGS, TASK_FLAGS, COMMON],
        positionals: NO_POSITIONALS,
        about: "Show where the ports of the task are on this computer",
    },
    // For the programs that dcforge starts, or that agents start for it.
    CommandInfo {
        name: "integrate claude",
        flags: INTEGRATE_FLAGS,
        positionals: NO_POSITIONALS,
        about: "Let Claude Code run its commands in the environments of tasks in this repository",
    },
    CommandInfo {
        name: "integrate codex",
        flags: INTEGRATE_FLAGS,
        positionals: NO_POSITIONALS,
        about: "The same for Codex",
    },
    CommandInfo {
        name: "integrate orca",
        flags: INTEGRATE_FLAGS,
        positionals: NO_POSITIONALS,
        about: "Show what is missing for Claude Code and Codex in Orca, or set it up for a team",
    },
    CommandInfo {
        name: "doctor",
        flags: &[&[
            ("workspace-folder", Text, "The folder to check. By default the current folder."),
            ("docker-path", Text, "Docker CLI path. By default the one that the repository was integrated with."),
            ("json", Bool(false), "Print JSON instead of text."),
        ]],
        positionals: NO_POSITIONALS,
        about: "Look for what keeps task environments from working, without changing anything",
    },
    CommandInfo {
        name: "daemon",
        flags: &[],
        positionals: NO_POSITIONALS,
        about: HIDDEN,
    },
    CommandInfo {
        name: "bridge exec",
        flags: &[&[("cwd-file", Text, "File for the folder at the end.")]],
        positionals: ("<cmd> [args..]", 1, usize::MAX),
        about: HIDDEN,
    },
    CommandInfo {
        name: "bridge claude",
        flags: &[],
        positionals: ("<line>", 1, 1),
        about: HIDDEN,
    },
    CommandInfo {
        name: "hook claude",
        flags: &[&[("shared", Bool(false), "Whether it is the hook of a team.")]],
        positionals: ("<session-start|session-end>", 1, 1),
        about: HIDDEN,
    },
    CommandInfo {
        name: "bridge codex",
        flags: &[],
        positionals: ("<cmd>", 1, 1),
        about: HIDDEN,
    },
    CommandInfo {
        name: "hook codex",
        flags: &[&[("shared", Bool(false), "Whether it is the hook of a team.")]],
        positionals: NO_POSITIONALS,
        about: HIDDEN,
    },
    CommandInfo {
        name: "completion",
        flags: &[],
        positionals: ("<bash|zsh|fish>", 1, 1),
        about: "Print a script that completes commands and options in a shell",
    },
];

pub fn find_command(name: &str) -> Option<&'static CommandInfo> {
    COMMANDS.iter().find(|c| c.name == name)
}

fn arg((name, kind, help): Flag) -> Arg {
    let arg = Arg::new(name).long(name).hide(help == HIDDEN).help(help);
    let arg = match kind {
        Bool(_) => arg.action(ArgAction::Set).num_args(1).require_equals(true),
        Text | Default(_) | Choice(_) => arg.action(ArgAction::Set),
        List | Raw | Many => arg.action(ArgAction::Append).allow_hyphen_values(true),
        Number => arg
            .action(ArgAction::Set)
            .value_parser(clap::value_parser!(f64)),
    };
    let arg = match kind {
        Bool(default) => arg
            .value_parser(PossibleValuesParser::new(["true", "false"]))
            .hide_possible_values(true)
            .default_missing_value("true")
            .default_value(if default { "true" } else { "false" }),
        Default(default) => arg.default_value(default),
        Choice(values) => arg
            .value_parser(PossibleValuesParser::new(values))
            .default_value(values[0]),
        _ => arg,
    };
    // The last one wins, like for the options of other commands.
    if matches!(kind, List | Raw | Many) {
        arg
    } else {
        arg.overrides_with(name)
    }
}

/// Options that are off by default are shown without a value.
fn help_arg(arg: Arg, kind: Option<Kind>) -> Arg {
    match kind {
        Some(Bool(false)) => arg
            .num_args(0)
            .require_equals(false)
            .hide_possible_values(false)
            .default_value(None::<&str>)
            .action(ArgAction::SetTrue),
        Some(Bool(true)) => arg.value_name("true|false"),
        _ => arg,
    }
}

/// All commands with what they do, but not the hidden ones.
pub fn commands() -> impl Iterator<Item = &'static CommandInfo> {
    COMMANDS.iter().filter(|c| c.about != HIDDEN)
}

impl CommandInfo {
    fn flags(&self) -> Vec<Flag> {
        [&self.flags.concat()[..], GLOBAL_FLAGS, &[HELP, VERSION]].concat()
    }

    fn clap(&self) -> Command {
        let positionals = self.positionals.0;
        let usage = format!("{} {} {positionals}", hint::program(), self.name);
        Command::new(self.name)
            .about(self.about)
            .disable_help_flag(true)
            .override_usage(usage.trim_end().to_owned())
            .args(self.flags().into_iter().map(arg))
    }

    pub fn help(&self) -> String {
        let mut help = self.clap().mut_args(|arg| {
            let flags = self.flags();
            let flag = flags.iter().find(|f| f.0 == arg.get_id().as_str());
            help_arg(arg, flag.map(|f| f.1))
        });
        help.render_help().to_string()
    }

    /// The options shown in the help, with their descriptions and values to choose from.
    pub fn options(&self) -> Vec<(&'static str, &'static str, &'static [&'static str])> {
        let choices = |kind| match kind {
            Choice(values) => values,
            _ => &[][..],
        };
        let shown = self.flags().into_iter().filter(|f| f.2 != HIDDEN);
        shown.map(|f| (f.0, f.2, choices(f.1))).collect()
    }
}

/// The help for the whole program, or for the commands starting with a prefix.
pub fn help(prefix: &str) -> String {
    let commands = commands().filter(|c| c.name.starts_with(prefix));
    Command::new(hint::program())
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .after_help(format!(
            "{NAME} {}, compatible with @devcontainers/cli {UPSTREAM_VERSION}",
            env!("CARGO_PKG_VERSION")
        ))
        .args(
            [GLOBAL_FLAGS, &[HELP, VERSION]]
                .concat()
                .into_iter()
                .map(|flag| help_arg(arg(flag), Some(flag.1))),
        )
        .subcommands(commands.map(|c| Command::new(c.name).about(c.about)))
        .render_help()
        .to_string()
}

/// `mountWorkspace` to `mount-workspace`, as yargs accepts both.
fn kebab_case(name: &str) -> String {
    let mut result = String::new();
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            result.push('-');
        }
        result.push(c.to_ascii_lowercase());
    }
    result
}

/// What to run, with options in the form clap expects.
#[derive(Debug, Default, PartialEq)]
pub struct Invocation {
    pub command: Option<String>,
    /// All of the form `--name=value`.
    options: Vec<String>,
    /// The positional arguments, for `exec` everything from the command on.
    pub rest: Vec<String>,
}

impl Invocation {
    pub fn has(&self, option: &str) -> bool {
        self.options.iter().any(|o| o == option)
    }
}

/// What an unknown argument was probably meant to be.
fn similar(unknown: &str, command: Option<&str>) -> Option<String> {
    let name = kebab_case(unknown);
    if let Some(info) = command.and_then(find_command) {
        let options = info.options();
        let closest = hint::closest(&name, options.iter().map(|o| o.0));
        return closest.map(|c| format!("--{c}"));
    }
    let group = command.map(|c| format!("{c} ")).unwrap_or_default();
    let names = commands().filter_map(|c| c.name.strip_prefix(&group));
    hint::closest(&name, names.chain(GROUPS)).map(|c| format!("{group}{c}"))
}

/// The groups of commands.
pub const GROUPS: [&str; 4] = ["features", "templates", "task", "integrate"];

fn is_group(name: &str) -> bool {
    GROUPS.contains(&name) || ["bridge", "hook"].contains(&name)
}

/// Parses like yargs, which upstream uses. The values are validated by clap later.
pub fn parse(args: Vec<String>) -> Result<Invocation, String> {
    let mut result = Invocation::default();
    let mut unknown = Vec::new();
    // Options can come before the command.
    let all: Vec<Flag> = COMMANDS.iter().flat_map(CommandInfo::flags).collect();
    let is_supported = |name: &str| COMMANDS.iter().any(|c| c.name == name);
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        let command = result.command.as_deref();
        let is_exec = matches!(
            command,
            Some("exec" | "shell" | "task exec" | "task run" | "task shell" | "bridge exec")
        );
        if arg == "--" {
            result.rest.extend(args);
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            if is_exec {
                result.rest.push(arg);
                result.rest.extend(args);
                break;
            }
            let name = match command {
                None => arg.clone(),
                Some(group) if is_group(group) => format!("{group} {arg}"),
                Some(_) => {
                    result.rest.push(arg);
                    continue;
                }
            };
            if !is_supported(&name) && !is_group(&name) {
                unknown.push(arg);
                continue;
            }
            result.command = Some(name);
            continue;
        }
        let option = arg.trim_start_matches('-');
        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (option, None),
        };
        let alias = aliases(command.unwrap_or("")).iter().find(|a| a.0 == name);
        let long_name = alias.map_or_else(|| kebab_case(name), |a| a.1.to_owned());
        // Some commands have an option of another kind with the same name.
        let own = command.and_then(find_command).map(CommandInfo::flags);
        let mut flags = own.iter().flatten().chain(&all);
        let flag = flags.find(|f| f.0 == name || f.0 == long_name);
        let is_valid = arg.starts_with("--") || alias.is_some();
        let Some(&(name, kind, _)) = flag.filter(|_| is_valid) else {
            unknown.push(name.to_owned());
            continue;
        };
        if let (None, Many) = (&value, kind) {
            while let Some(value) = args.next_if(|next| !next.starts_with('-')) {
                result.options.push(format!("--{name}={value}"));
            }
            continue;
        }
        let value = match (value, kind) {
            (Some(value), _) => value,
            (None, Bool(_)) => args
                .next_if(|next| next == "true" || next == "false")
                .unwrap_or_else(|| "true".into()),
            (None, Raw) => args
                .next()
                .ok_or_else(|| format!("Not enough arguments following: {name}"))?,
            // An empty value is the same as not having the option.
            (None, _) => args
                .next_if(|next| !next.starts_with('-'))
                .unwrap_or_default(),
        };
        result.options.push(format!("--{name}={value}"));
    }
    if let Some(command) = result.command.as_deref().and_then(find_command) {
        let valid = command.flags();
        for option in &result.options {
            let name = option[2..].split('=').next().unwrap_or("");
            if valid.iter().all(|f| f.0 != name) {
                unknown.push(name.to_owned());
            }
        }
        let allowed = command.positionals.2.min(result.rest.len());
        unknown.extend(result.rest.drain(allowed..));
    }
    if !unknown.is_empty() && !result.has("--help=true") && !result.has("--version=true") {
        let s = if unknown.len() == 1 { "" } else { "s" };
        let mut message = format!("Unknown argument{s}: {}", unknown.join(", "));
        if let Some(similar) = similar(&unknown[0], result.command.as_deref()) {
            message += &format!("\nDid you mean '{similar}'?");
        }
        return Err(message);
    }
    Ok(result)
}

/// Access to the parsed options.
pub struct Args {
    command: &'static str,
    matches: ArgMatches,
}

impl Args {
    /// Validates the options.
    pub fn new(command: &'static CommandInfo, invocation: &Invocation) -> Result<Self, String> {
        // Without a value these are the same as if they were not there.
        let is_set =
            |o: &&String| !matches!(o.as_str(), "--terminal-rows=" | "--terminal-columns=");
        let options = invocation.options.iter().filter(is_set).cloned();
        let options = std::iter::once(command.name.to_owned()).chain(options);
        let matches = command.clap().try_get_matches_from(options).map_err(|e| {
            let text = e.to_string();
            let message = text.split("\n\nFor more information").next();
            message.unwrap_or(&text).to_owned()
        })?;
        let args = Args {
            command: command.name,
            matches,
        };
        let (given, required) = (invocation.rest.len(), command.positionals.1);
        if given < required {
            return Err(format!(
                "Not enough non-option arguments: got {given}, need at least {required}"
            ));
        }
        args.check()?;
        Ok(args)
    }

    pub fn command(&self) -> &'static str {
        self.command
    }

    /// The option's values, none if the command does not have it.
    fn values(&self, name: &str) -> Vec<&String> {
        let values = self.matches.try_get_many::<String>(name).ok().flatten();
        values
            .into_iter()
            .flatten()
            .filter(|v| !v.is_empty())
            .collect()
    }

    /// Whether the option was given, but without a value. Otherwise it counts as not given.
    pub fn is_empty(&self, name: &str) -> bool {
        let values = self.matches.try_get_many::<String>(name).ok().flatten();
        values.is_some_and(|v| v.len() > 0) && self.values(name).is_empty()
    }

    pub fn bool(&self, name: &str) -> bool {
        self.values(name).last().is_some_and(|v| *v == "true")
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.values(name).last().map(|v| v.to_string())
    }

    pub fn list(&self, name: &str) -> Vec<String> {
        self.values(name).into_iter().cloned().collect()
    }

    pub fn path(&self, name: &str) -> Option<String> {
        self.text(name).map(|p| paths::absolute(&p))
    }

    /// Upstream's checks of the options.
    fn check(&self) -> Result<(), String> {
        let mismatch = |name: &str, format: &str| {
            Err(format!(
                "Unmatched argument format: {name} must match {format}"
            ))
        };
        let auth_hosts = self.list("allow-cross-origin-auth-host");
        if !auth_hosts.is_empty() && !self.bool("oci-auth-hardening") {
            return Err("--allow-cross-origin-auth-host requires --oci-auth-hardening.".into());
        }
        AuthHosts::parse(&auth_hosts)?;
        let has_number = |name: &str| matches!(self.matches.try_get_one::<f64>(name), Ok(Some(_)));
        if has_number("terminal-columns") != has_number("terminal-rows") {
            return Err("Missing dependent arguments: terminal-columns <-> terminal-rows".into());
        }
        if let Some(name) = required(self.command).filter(|n| self.text(n).is_none()) {
            return Err(format!("Missing required argument: {name}"));
        }
        for (one, other) in [
            ("global-scenarios-only", "features"),
            ("skip-scenarios", "global-scenarios-only"),
        ] {
            let is_set =
                |name: &str| self.bool(name) || !self.list(name).is_empty() && name == "features";
            if self.command == "features test" && is_set(one) && is_set(other) {
                return Err(format!("Cannot combine --{one} and --{other}"));
            }
        }
        let name_length = |v: &str| v.find('=').unwrap_or(0);
        let has_name_and_value = |l: &String| {
            l.char_indices()
                .any(|(i, c)| c == '=' && i > 0 && i + 1 < l.len())
        };
        if !self.list("id-label").iter().all(has_name_and_value) {
            return mismatch("id-label", "<name>=<value>");
        }
        // An equals sign can be the first character of the name.
        let has_no_name =
            |v: &String| name_length(v) == 0 && !v.get(1..).is_some_and(|rest| rest.contains('='));
        if self.list("remote-env").iter().any(has_no_name) {
            return mismatch("remote-env", "<name>=<value>");
        }
        if self
            .list("mount")
            .iter()
            .any(|m| up::parse_mount_option(m).is_none())
        {
            let format =
                "type=<bind|volume>,source=<source>,target=<target>[,external=<true|false>]";
            return mismatch("mount", format);
        }
        let secrets = self.list("build-secret");
        if !secrets.iter().all(|s| build::Secret::parse(s).is_some()) {
            return mismatch("build-secret", "id=<id>[,src=<path>|,env=<variable>]");
        }
        for other in [
            "frozen-lockfile",
            "experimental-frozen-lockfile",
            "experimental-lockfile",
        ] {
            if self.bool("no-lockfile") && self.bool(other) {
                return Err(format!(
                    "--no-lockfile and --{other} are mutually exclusive."
                ));
            }
        }
        if self.text("feature").is_some() != self.text("target-version").is_some() {
            return Err(
                "The '--target-version' and '--feature' flag must be used together.".into(),
            );
        }
        if let Some(version) = self.text("target-version") {
            let is_number = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
            if !version.split('.').all(is_number) || version.split('.').count() > 3 {
                return Err(format!(
                    "Invalid version '{version}'.  Must be in the form of 'x', 'x.y', or 'x.y.z'"
                ));
            }
        }
        Ok(())
    }

    pub fn id_labels(&self) -> Option<Vec<String>> {
        Some(self.list("id-label")).filter(|l| !l.is_empty())
    }

    /// Whether the option is on the command line, which only matters if it has a default.
    fn is_given(&self, name: &str) -> bool {
        let source = self.matches.try_contains_id(name);
        source.is_ok_and(|exists| exists)
            && self.matches.value_source(name) == Some(ValueSource::CommandLine)
    }

    pub fn location(&self) -> Location {
        const COMMON_DIR: &str = "mount-git-worktree-common-dir";
        let identified = match self.command {
            "up" | "shell" => self.id_labels().is_some() || self.text("override-config").is_some(),
            "set-up" => true,
            _ => self.id_labels().is_some() || self.text("container-id").is_some(),
        };
        let current = || (!identified).then(paths::cwd);
        Location {
            workspace_folder: self.path("workspace-folder").or_else(current),
            config_file: self.path("config"),
            override_config: self.path("override-config"),
            mount_git_root: self.bool("mount-workspace-git-root")
                || matches!(self.command, "outdated" | "upgrade"),
            mount_worktree_common_dir: self.bool(COMMON_DIR),
            mount_worktree_repository: self.bool(COMMON_DIR) || !self.is_given(COMMON_DIR),
            same_path: false,
            consistency: self.text("workspace-mount-consistency"),
        }
    }

    pub fn container_options(&self) -> container::Options {
        container::Options {
            container_data_folder: self.text("container-data-folder"),
            container_system_data_folder: self.text("container-system-data-folder"),
            container_session_data_folder: self.text("container-session-data-folder"),
            default_user_env_probe: self.text("default-user-env-probe").unwrap_or_default(),
            remote_env: env_list_to_obj(self.list("remote-env")),
        }
    }

    pub fn lifecycle_options(&self, secrets: Obj) -> lifecycle::Options {
        lifecycle::Options {
            skip_non_blocking: self.bool("skip-non-blocking-commands"),
            prebuild: self.bool("prebuild"),
            stop_for_personalization: self.bool("stop-for-personalization"),
            skip_post_attach: self.bool("skip-post-attach"),
            dotfiles_repository: self.text("dotfiles-repository"),
            dotfiles_install_command: self.text("dotfiles-install-command"),
            dotfiles_target_path: self
                .text("dotfiles-target-path")
                .unwrap_or_else(|| "~/dotfiles".into()),
            secrets,
        }
    }

    pub fn log(&self, secrets: &Obj) -> Log {
        let level = match self.text("log-level").as_deref() {
            Some("trace") => Level::Trace,
            Some("debug") => Level::Debug,
            Some("error") => Level::Error,
            _ => Level::Info,
        };
        let json = self.text("log-format").as_deref() == Some("json");
        let format = if json { Format::Json } else { Format::Text };
        Log::new(level, format, secrets.values().map(to_js_string).collect())
    }

    pub fn docker(&self, location: &Location, secrets: &Obj) -> Docker {
        Docker {
            path: self.text("docker-path").unwrap_or_else(|| "docker".into()),
            args: self.list("docker-arg"),
            env: Vec::new(),
            cwd: location.workspace_folder.clone().unwrap_or_else(paths::cwd),
            log: self.log(secrets),
            compose_path: self
                .text("docker-compose-path")
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "docker-compose".into()),
            compose_env_files: self
                .list("compose-env-file")
                .iter()
                .map(|f| paths::absolute(f))
                .collect(),
            compose_profiles: self.list("compose-profile"),
            compose: OnceLock::new(),
            podman: OnceLock::new(),
            task: None,
        }
    }

    pub fn oci(&self, log: &Log) -> Result<oci::Client, Error> {
        let session = Session::new(
            log.clone(),
            Environment::from_process(),
            self.bool("oci-auth-hardening"),
            &self.list("allow-cross-origin-auth-host"),
        );
        session.map(oci::Client::new)
    }

    pub fn build_options(&self, no_cache: &str) -> build::Options {
        let text = |name| self.text(name).filter(|t| !t.is_empty());
        build::Options {
            use_buildkit: self.text("buildkit").as_deref() != Some("never"),
            no_cache: self.bool(no_cache),
            cache_from: self.list("cache-from"),
            cache_to: text("cache-to"),
            platform: text("platform"),
            push: self.bool("push"),
            output: text("output"),
            secrets: self
                .list("build-secret")
                .iter()
                .filter_map(|s| build::Secret::parse(s))
                .collect(),
            labels: self.list("label"),
            additional_features: self.additional_features(),
            skip_persisting_customizations: self
                .bool("skip-persisting-customizations-from-features"),
            omit_remote_env_from_metadata: self.bool("omit-config-remote-env-from-metadata"),
            omit_syntax_directive: self.bool("omit-syntax-directive"),
            lockfile_mode: self.lockfile_mode(),
            user_data_folder: text("user-data-folder").map(|p| paths::absolute(&p)),
        }
    }

    pub fn lockfile_mode(&self) -> lockfile::Mode {
        if self.bool("no-lockfile") {
            lockfile::Mode::Ignore
        } else if self.bool("frozen-lockfile") || self.bool("experimental-frozen-lockfile") {
            lockfile::Mode::Frozen
        } else {
            lockfile::Mode::Update
        }
    }

    pub fn additional_features(&self) -> Obj {
        let features = self
            .text("additional-features")
            .and_then(|f| jsonc::parse(&f));
        features
            .and_then(|f| f.as_object().cloned())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Result<Invocation, String> {
        parse(line.split_whitespace().map(str::to_owned).collect())
    }

    fn invocation(command: &str, options: &[&str], rest: &[&str]) -> Invocation {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        Invocation {
            command: Some(command.into()),
            options: list(options),
            rest: list(rest),
        }
    }

    fn try_args(line: &str) -> Result<Args, String> {
        let invocation = parse_line(line)?;
        let command = find_command(invocation.command.as_deref().unwrap()).unwrap();
        Args::new(command, &invocation)
    }

    fn args(line: &str) -> Args {
        try_args(line).unwrap()
    }

    #[test]
    fn clap_definition() {
        help("");
        COMMANDS.iter().for_each(|c| c.clap().debug_assert());
    }

    #[test]
    fn parses_like_yargs() {
        assert_eq!(
            parse_line("up --workspaceFolder . --prebuild --prebuild=false --skip-post-attach true --config"),
            Ok(invocation(
                "up",
                &[
                    "--workspace-folder=.",
                    "--prebuild=true",
                    "--prebuild=false",
                    "--skip-post-attach=true",
                    "--config=",
                ],
                &[],
            ))
        );
        assert_eq!(
            parse_line("--log-level debug up --docker-arg --context=x"),
            Ok(invocation(
                "up",
                &["--log-level=debug", "--docker-arg=--context=x"],
                &[]
            ))
        );
        assert_eq!(
            parse_line("up --bogus x"),
            Err("Unknown arguments: bogus, x".into())
        );
        assert_eq!(
            parse_line("up --container-id x"),
            Err("Unknown argument: container-id".into())
        );
        assert_eq!(parse_line("nope"), Err("Unknown argument: nope".into()));
        assert_eq!(
            parse_line("up --docker-arg"),
            Err("Not enough arguments following: docker-arg".into())
        );
    }

    #[test]
    fn exec_command_is_verbatim() {
        assert_eq!(
            parse_line("exec --remote-env A=b ls --help -- -x"),
            Ok(invocation(
                "exec",
                &["--remote-env=A=b"],
                &["ls", "--help", "--", "-x"]
            ))
        );
        assert_eq!(
            parse_line("exec -- --version"),
            Ok(invocation("exec", &[], &["--version"]))
        );
    }

    #[test]
    fn parses_task_commands() {
        assert_eq!(
            parse_line("task up --workspace-folder /w"),
            Ok(invocation("task up", &["--workspace-folder=/w"], &[]))
        );
        for line in ["task exec -- ls -la", "task exec ls -la"] {
            let expected = invocation("task exec", &[], &["ls", "-la"]);
            assert_eq!(parse_line(line), Ok(expected), "{line}");
        }
        let shell = invocation("task shell", &["--task=1"], &["sh", "--help"]);
        assert_eq!(parse_line("task shell --task 1 sh --help"), Ok(shell));
        assert_eq!(
            parse_line("task gc --dry-run"),
            Ok(invocation("task gc", &["--dry-run=true"], &[]))
        );
        assert_eq!(args("task gc").text("stopped-days").as_deref(), Some("7"));
        assert!(try_args("task exec").is_err());
        assert_eq!(parse_line("task"), Ok(invocation("task", &[], &[])));
        assert!(parse_line("task ip").unwrap_err().contains("Unknown"));
    }

    #[test]
    fn commands_are_hidden() {
        for name in [
            "daemon",
            "bridge exec",
            "bridge claude",
            "hook claude",
            "bridge codex",
            "hook codex",
        ] {
            assert!(find_command(name).is_some(), "{name}");
        }
        let shown = [
            help(""),
            help("bridge"),
            crate::completion::script("bash").unwrap(),
            crate::completion::script("fish").unwrap(),
        ];
        for text in shown {
            for name in ["daemon", "bridge", "hook"] {
                assert!(!text.contains(name), "{name}: {text}");
            }
        }
        let error = parse(vec!["daemo".into()]).unwrap_err();
        assert!(!error.contains("daemon"), "{error}");
        let expected = invocation("bridge exec", &[], &["ls", "--help"]);
        assert_eq!(parse_line("bridge exec ls --help").unwrap(), expected);
    }

    #[test]
    fn parses_groups_and_positionals() {
        let info = "features info --output-format json tags ghcr.io/a/b/c";
        let expected = invocation(
            "features info",
            &["--output-format=json"],
            &["tags", "ghcr.io/a/b/c"],
        );
        assert_eq!(parse_line(info), Ok(expected));
        assert_eq!(parse_line("features"), Ok(invocation("features", &[], &[])));
        let unknown = |line: &str| parse_line(line).unwrap_err();
        assert_eq!(unknown("features bogus"), "Unknown argument: bogus");
        assert_eq!(unknown("features info a b c"), "Unknown argument: c");
        assert_eq!(unknown("up x y"), "Unknown arguments: x, y");
        for (line, similar) in [
            ("up --workspace-foldr x", "--workspace-folder"),
            ("up --logLevl debug", "--log-level"),
            ("sotp", "stop"),
            ("templates aply", "templates apply"),
            ("template apply", "templates"),
        ] {
            let message = unknown(line);
            let expected = format!("Did you mean '{similar}'?");
            assert!(message.ends_with(&expected), "{line}: {message}");
        }
        assert_eq!(unknown("outdated -f x"), "Unknown arguments: f, x");
        assert_eq!(
            parse_line("upgrade -f x -v 1"),
            Ok(invocation(
                "upgrade",
                &["--feature=x", "--target-version=1"],
                &[]
            ))
        );
        assert_eq!(
            try_args("features info tags").err().unwrap(),
            "Not enough non-option arguments: got 1, need at least 2"
        );
    }

    #[test]
    fn checks_formats() {
        let error = |line: &str| try_args(line).err().unwrap_or_default();
        let valid = "up --id-label a=b --remote-env A= --mount type=bind,source=a,target=b";
        assert_eq!(error(valid), "");
        assert!(error("up --id-label a=").contains("id-label must match"));
        assert!(error("exec --remote-env A x").contains("remote-env must"));
        assert!(error("up --mount type=x").contains("mount must match"));
        assert!(error("up --terminal-rows 3").contains("terminal-columns"));
        assert!(error("set-up").contains("container-id"));
        assert!(error("upgrade --feature x").contains("must be used together"));
        assert!(error("upgrade -f x -v 1.a").contains("Invalid version '1.a'"));
        assert_eq!(error("upgrade -f x -v 1.2.3"), "");
        assert!(error("outdated --allow-cross-origin-auth-host a=b").contains("requires"));
        assert!(
            error("outdated --oci-auth-hardening --allow-cross-origin-auth-host a")
                .contains("Invalid cross-origin auth host 'a'")
        );
        assert_eq!(
            error("up --no-lockfile --frozen-lockfile"),
            "--no-lockfile and --frozen-lockfile are mutually exclusive."
        );
    }

    #[test]
    fn default_workspace_folder() {
        let folder = |line: &str| args(line).location().workspace_folder;
        assert_eq!(folder("up"), Some(paths::cwd()));
        assert_eq!(folder("up --override-config x"), None);
        assert_eq!(folder("exec --override-config x ls"), Some(paths::cwd()));
        assert_eq!(folder("exec --container-id x ls"), None);
        assert_eq!(folder("set-up --container-id x"), None);
        let both = "exec --container-id x --workspace-folder /a ls";
        assert_eq!(folder(both).unwrap(), "/a");
    }
}
