# Compatibility

dcforge follows version 0.93.0 of the official [Dev Containers CLI](https://github.com/devcontainers/cli): the same commands, options, JSON on stdout and exit codes. [Testing](testing.md) explains how this is checked.

Both CLIs find and use each other's containers, including those with Features or Docker Compose. With podman-compose, the official CLI only finds those of dcforge if the project name has no `-` or `_`, see #1017 below.

## Commands

| Command | |
|---|---|
| `up`, `build` | supported, for image, Dockerfile and Docker Compose configurations, with Features |
| `exec`, `run-user-commands`, `set-up` | supported |
| `read-configuration` | supported, also `--include-features-configuration` and `--include-merged-configuration` |
| `outdated`, `upgrade` | supported |
| `features info`, `resolve-dependencies`, `test`, `package`, `publish`, `generate-docs` | supported |
| `templates apply`, `metadata`, `publish`, `generate-docs` | supported |
| `shell`, `stop`, `down`, `port-forward`, `completion`, `task`, `integrate`, `doctor` | only in dcforge, see [Additions](#additions) |

## Options

| Options | |
|---|---|
| `--workspace-folder`, `--config`, `--override-config`, `--id-label`, `--container-id` | supported |
| `--docker-path`, `--docker-compose-path`, `--docker-arg`, `--log-level`, `--log-format` | supported |
| `--mount-workspace-git-root`, `--mount-git-worktree-common-dir`, `--workspace-mount-consistency` | supported |
| `--remote-env`, `--default-user-env-probe`, `--container-data-folder`, `--container-system-data-folder`, `--container-session-data-folder`, `--user-data-folder` | supported |
| `--remove-existing-container`, `--expect-existing-container`, `--mount`, `--update-remote-user-uid-default` | supported |
| `--build-no-cache`, `--buildkit`, `--cache-from`, `--cache-to`, `--omit-syntax-directive`, `--omit-config-remote-env-from-metadata` | supported |
| `--skip-post-create`, `--skip-non-blocking-commands`, `--skip-post-attach`, `--prebuild`, `--secrets-file`, `--dotfiles-*` | supported |
| `--include-configuration`, `--include-merged-configuration`, `--additional-features` | supported |
| `--image-name`, `--push`, `--platform`, `--output`, `--label`, `--no-cache`, `--skip-persisting-customizations-from-features` of `build` | supported |
| `--no-lockfile`, `--frozen-lockfile`, `--oci-auth-hardening`, `--allow-cross-origin-auth-host` | supported |
| `--gpu-availability` | partial: implemented, not tested with a GPU |
| `--terminal-columns`, `--terminal-rows`, `--skip-feature-auto-mapping` | accepted, without effect |
| `--build-secret`, `--compose-env-file`, `--compose-profile` | only in dcforge, see [Additions](#additions) |

## devcontainer.json

| Properties | |
|---|---|
| `image`, `build` (`dockerfile`, `context`, `args`, `target`, `cacheFrom`, `options`), `dockerFile`, `context` | supported |
| `dockerComposeFile`, `service`, `runServices` | supported |
| `features`, `overrideFeatureInstallOrder` | supported |
| `workspaceFolder`, `workspaceMount`, `mounts`, `runArgs`, `appPort`, `init`, `privileged`, `capAdd`, `securityOpt`, `overrideCommand` | supported |
| `containerUser`, `remoteUser`, `updateRemoteUserUID`, `containerEnv`, `remoteEnv`, `userEnvProbe` | supported |
| `initializeCommand`, `onCreateCommand`, `updateContentCommand`, `postCreateCommand`, `postStartCommand`, `postAttachCommand`, `waitFor` | supported |
| Variables like `${localEnv:NAME}`, comments, trailing commas, metadata labels of images | supported |
| `forwardPorts`, `portsAttributes` | used by `port-forward`. `up` does not forward ports, as in the official CLI |
| `customizations`, `otherPortsAttributes`, `hostRequirements` and unknown properties | part of the output, without effect. `hostRequirements.gpu` is used by `up` |
| `shutdownAction` | part of the output, without effect, as in the official CLI. Use `stop` or `down` |

## Platforms

| | |
|---|---|
| Linux x86_64 with Docker | supported. All tests run there |
| Linux arm64 with Docker | supported. Tested in a virtual machine on a Mac: the official CLI's tests for arm64, and the same comparisons with the macOS program |
| macOS on Apple silicon | supported. Tested with colima, not with Docker Desktop |
| macOS on Intel | the program is built and starts with Rosetta. Not tested on such a machine |
| Podman on Linux, rootful and rootless | supported, see [Podman](#podman). Tested in a container, not directly on a machine and not with SELinux |
| `podman machine` on macOS | not tested |
| Windows | not supported. The program for Linux in WSL 2 is not tested |

## Additions

These are not in the official CLI. The numbers are those of [its issues](https://github.com/devcontainers/cli/issues). The [guide](guide.md) shows how to use them.

- **`shell [cmd] [args..]`** ([#943](https://github.com/devcontainers/cli/issues/943)) is `up` followed by `exec`, with the user's shell if there is no command. It accepts the options of `up`.
- **`stop`** and **`down`** ([#386](https://github.com/devcontainers/cli/issues/386)) stop, or stop and remove, the container of a workspace folder, or all containers of its Docker Compose project.
- **`port-forward [[local:][host:]port..]`** ([#22](https://github.com/devcontainers/cli/issues/22), [#186](https://github.com/devcontainers/cli/issues/186)) forwards local ports to a running container.
- **`task`** creates a separate environment for each workspace folder, see [Task environments](guide.md#task-environments). With Docker Compose it needs version 2.24.4 or later, and it does not support podman-compose. The other commands work with older versions as before.
- **`integrate`** and **`doctor`** let coding agents use these environments, see [Coding agents](guide.md#coding-agents). Tested with Claude Code 2.1, also in Orca. For Codex 0.177, only the hooks, rules and sandbox were tested, not yet a session with a model. They use hooks and settings that these programs document, except for the file for the Codex app.
- **`completion <bash|zsh|fish>`** prints a script for the shell.
- **Git worktrees** ([#796](https://github.com/devcontainers/cli/issues/796)): `up` also mounts the repository of a linked worktree, so Git works in the container. `--mount-git-worktree-common-dir=false` turns it off, and `--mount-git-worktree-common-dir` does what it does in the official CLI.
- **`build --platform` and `--push` with Docker Compose** ([#404](https://github.com/devcontainers/cli/issues/404)). `--push` needs `--image-name`, unless the service has both `build` and `image`. The official CLI fails with these options.
- **`--build-secret`** for `build` and `up` ([#1077](https://github.com/devcontainers/cli/issues/1077)): `id=<id>,src=<path>`, `id=<id>,env=<variable>` or `id=<id>`. It needs BuildKit, and does not work with Compose on Podman.
- **`--compose-env-file`** ([#483](https://github.com/devcontainers/cli/issues/483)) and **`--compose-profile`** ([#669](https://github.com/devcontainers/cli/issues/669)) are `--env-file` and `--profile` of Docker Compose. podman-compose only uses the last env file.
- **Hints**: after common errors stderr says what to do. A `devcontainer.json` with a syntax error is still used as far as it can be read, like in the official CLI, but there is a warning with the line.

## Podman

`--docker-path podman` works with rootful and rootless Podman, for image, Dockerfile and Docker Compose configurations. A `docker` command that is really Podman is recognized too.

As in the official CLI, containers get `--security-opt label=disable`, and with rootless Podman `--userns=keep-id`, so that the files in the workspace belong to the same user inside and outside. The official CLI only does this without Compose. Here Compose services get it too, unless they set `userns_mode` or a `label` in `security_opt` themselves, or their user is root.

Limits:

- A privileged service in the network of another service (`network_mode: service:db`) doesn't get `keep-id`, because Podman can't start such a container. Its workspace then belongs to root, as with the official CLI.
- No build secrets and no `--push` with Compose.
- `<Dockerfile>.dockerignore` is ignored with docker-compose as the provider.
- `build` can't use options that only Docker Buildx has, as in the official CLI.

## Differences

### Bugs of the official CLI that are fixed here

The numbers are those of [its issues](https://github.com/devcontainers/cli/issues).

- [#1236](https://github.com/devcontainers/cli/issues/1236): `up` with Podman can hang after "Container started", because it starts to listen for events too late. dcforge does not depend on events.
- [#1300](https://github.com/devcontainers/cli/issues/1300): Compose services with Podman get `userns_mode: keep-id` and `label=disable`, see above. With podman-compose this also needs `x-podman: in_pod: false`, which is only added in that case.
- [#1364](https://github.com/devcontainers/cli/issues/1364), [#863](https://github.com/devcontainers/cli/issues/863): the image for updating the user's ID is built from the name that Podman stored the image under, not always from `localhost/<name>`, which does not exist for images that docker-compose built.
- [#1017](https://github.com/devcontainers/cli/issues/1017): with podman-compose the project name keeps its `-` and `_`, like with Docker Compose. Containers that the official CLI created under the other name are still found. The other way around, the official CLI does not find those of dcforge.
- [#1320](https://github.com/devcontainers/cli/issues/1320): with Buildx 0.37.2 and Docker Compose before 5.7, building a configuration with Compose and without Features fails with "additional privileges requested". dcforge tells Compose about the folder of the generated Dockerfile.
- [#969](https://github.com/devcontainers/cli/issues/969): a `<Dockerfile>.dockerignore` next to the Dockerfile is used.
- [#669](https://github.com/devcontainers/cli/issues/669): if the Compose files are not valid with all profiles at the same time, those in `COMPOSE_PROFILES` are used.
- `templates apply` leaves binary files as they are. The official CLI changes bytes that are not UTF-8.
- `features generate-docs` and `templates generate-docs` write `$&` and `$$` in descriptions and notes as they are.
- `features package` and `publish`: the same files always give the same archive and digest. The archive of an invalid Feature is not left behind, and neither are temporary files. If the ID differs from the name of the folder, `publish` fails with a message about that.

### Stricter for security

- Archives of Features and Templates can't write outside of their folder, also not through links, and there are limits for their size. Templates can't write to `.git`.
- A `GITHUB_TOKEN` in the environment is only sent to `github.com` and `api.github.com`.
- Values that a Feature adds to the Dockerfile can't have line breaks, and its ID can't have a path.
- If a registry says another digest than that of the content it sent, the download fails.
- Values of `remoteEnv` and secrets are not visible in the list of processes. Exceptions are variables that would change the `docker` program itself, such as `PATH`, `HOME` and those starting with `DOCKER_`.
- Generated files are in a folder that only you can read.
- `up` does not use a Compose container that was created for another workspace folder, and neither do `stop` and `down`. Folders can have the same Compose project name, for example if they have the same name. The official CLI then uses the container of the other folder. dcforge fails with a message and leaves it alone.
- If `up` fails to create a container or a new Compose project, for example because a port is in use, it removes the containers and networks that it created. Volumes stay.

### Others

- Texts of network and JSON errors differ from those of Node.js.
- A download is tried a second time when its connection breaks.
- Features are downloaded in parallel, so the order of log lines can differ.
- `up` ends its `docker run` client when it is done.
- With `--id-label` and Docker Compose, the `configFilePath` that `up` prints has an `fsPath`, which the official CLI can omit.
- Without any metadata, the merged configuration of the official CLI has `hostRequirements` with `-Infinity`. That of dcforge does not have it.
- An empty `image`, `FROM scratch`, a `remoteUser` that does not exist, and a Compose service that ends immediately lead to other error messages, or work.
- Log lines on stderr and the help have other text. Colors are missing. Generated Compose files are only in the log with `--log-level debug`.
- Parallel lifecycle commands have no stdin.
