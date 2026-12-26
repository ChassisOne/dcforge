# Guide

- [The basics](#the-basics)
- [Commands](#commands)
- [Configurations](#configurations)
- [Lifecycle commands](#lifecycle-commands)
- [Ports](#ports)
- [Git worktrees](#git-worktrees)
- [Podman](#podman)
- [macOS](#macos)
- [Secrets](#secrets)
- [Proxies and certificates](#proxies-and-certificates)
- [Prebuilt images](#prebuilt-images)
- [Writing Features and Templates](#writing-features-and-templates)
- [Shell completions](#shell-completions)
- [Security](#security)
- [If something fails](#if-something-fails)

The examples use `dcforge`. If you installed it as `devcontainer`, that works the same way.

## The basics

A dev container is described by `.devcontainer/devcontainer.json` or `.devcontainer.json` in a project. The [specification](https://containers.dev/implementors/json_reference/) explains all properties. The smallest useful one:

```jsonc
{
  "image": "mcr.microsoft.com/devcontainers/base:ubuntu"
}
```

`dcforge up` creates the container and mounts the project in it. All commands use the current folder, or the one given with `--workspace-folder`. `--config` selects another file, for projects with more than one.

Commands print their result as one line of JSON on stdout, and log to stderr. Scripts can read the result:

```sh
id=$(dcforge up 2> up.log | jq -r .containerId)
```

The exit code is 0 if a command worked. That of `exec` and `shell` is the one of the command in the container.

`dcforge <command> --help` shows all options. `--log-level debug` logs more.

## Commands

| Command | |
|---|---|
| `up` | Creates the container and runs the lifecycle commands, or starts the existing one. `--remove-existing-container` creates it again, which is needed after changes to the configuration |
| `exec <command> [args..]` | Runs a command in the running container, as `remoteUser` and with `remoteEnv` |
| `shell [command] [args..]` | Like `up`, and then opens the user's shell or runs a command |
| `port-forward [port..]` | Forwards local ports to the container until Ctrl+C, see [Ports](#ports) |
| `stop` | Stops the container, with Compose all containers of the project |
| `down` | Stops and removes them. Volumes and images stay, `--volumes` also removes anonymous volumes and the named ones of the Compose project |
| `build` | Builds the image without starting a container, see [Prebuilt images](#prebuilt-images) |
| `read-configuration` | Prints the configuration with all variables replaced. `--include-merged-configuration` adds what the image and Features contribute |
| `run-user-commands` | Runs the lifecycle commands again in an existing container |
| `set-up` | Runs a configuration's lifecycle commands in a container that was not created from it |
| `outdated`, `upgrade` | Show newer versions of the Features, and update the lockfile |
| `features ..`, `templates ..` | See [Writing Features and Templates](#writing-features-and-templates) |

Options must come before the command to run: in `dcforge exec --workspace-folder app ls -l`, the option `-l` belongs to `ls`.

`stop`, `down`, `exec` and `port-forward` find the container by labels with the folder's path. They also work with `--container-id`, and `--id-label name=value` if `up` had the same option.

## Configurations

### Features

[Features](https://containers.dev/features) add tools to any image:

```jsonc
{
  "image": "mcr.microsoft.com/devcontainers/base:debian",
  "features": {
    "ghcr.io/devcontainers/features/node:1": { "version": "22" },
    "ghcr.io/devcontainers/features/docker-in-docker:2": {}
  }
}
```

`up` and `build` write `devcontainer-lock.json` next to the configuration, with the exact version of each Feature. Commit it to get the same versions everywhere. `--frozen-lockfile` fails if it does not match, `--no-lockfile` ignores it.

### Dockerfile

```jsonc
{
  "build": {
    "dockerfile": "Dockerfile",
    "context": "..",
    "args": { "VARIANT": "bookworm" }
  },
  "remoteUser": "vscode"
}
```

If the Dockerfile needs a secret, for example for a private package registry, `--build-secret id=npmrc,src=$HOME/.npmrc` makes it available for `RUN --mount=type=secret,id=npmrc`. It is not stored in the image. Install scripts of Features find it in `/run/secrets/npmrc`.

### Docker Compose

```jsonc
{
  "dockerComposeFile": "compose.yml",
  "service": "app",
  "workspaceFolder": "/workspace"
}
```

```yaml
# .devcontainer/compose.yml
services:
  app:
    image: mcr.microsoft.com/devcontainers/python:3
    volumes: ["..:/workspace"]
    command: sleep infinity
  db:
    image: postgres:17
    environment: { POSTGRES_PASSWORD: postgres }
```

`up` starts all services, or only those in `runServices`. `exec` runs in the one that `service` names. `--compose-env-file` and `--compose-profile` are `--env-file` and `--profile` of Docker Compose.

## Lifecycle commands

`initializeCommand` runs on this computer. In the container `onCreateCommand`, `updateContentCommand` and `postCreateCommand` run once after it was created, `postStartCommand` after each start, and `postAttachCommand` after each `up`. `up` waits for all of them. With `--skip-non-blocking-commands` it only waits for those up to `waitFor`, and does not run the others.

If one fails, `up` fails too, but the container keeps running, so you can look at the problem with `dcforge exec sh`.

`--dotfiles-repository https://github.com/<you>/dotfiles` installs your dotfiles.

## Ports

`forwardPorts` in the configuration does not publish anything by itself. This makes the ports available on this computer until you press Ctrl+C:

```sh
dcforge port-forward                 # Those in forwardPorts
dcforge port-forward 3000            # Port 3000 of the container
dcforge port-forward 8080:3000       # The same, as port 8080 here
dcforge port-forward 5432:db:5432    # Port 5432 of the Compose service db
```

It works with containers that already run, and with servers that only listen on `localhost` in the container. It only listens on this computer, or on `--address`. If a local port is in use, it takes the next free one, unless you gave the local port or `requireLocalPort` is set in `portsAttributes`. The JSON on stdout has the ports in use.

The container needs one of `perl`, `python3`, `node`, `socat`, `nc` or `bash`. Only TCP works. `onAutoForward` has no effect, as new ports are not detected.

To publish ports permanently, use `appPort`, or `ports` in the Compose file.

## Git worktrees

The `.git` of a linked worktree is a file with the path of the main repository, which does not exist in a container. `dcforge up` also mounts the repository's `.git` folder where the worktree expects it, so `git status`, `commit` and `push` work:

```sh
git worktree add ../app-feature feature
cd ../app-feature
dcforge up
dcforge exec git status
```

The repository is not changed. `--mount-git-worktree-common-dir=false` turns this off. Existing containers have to be created again to get the mount. In the container, don't run `git worktree prune`: other worktrees are not mounted there and look deleted.

## Podman

```sh
dcforge up --docker-path podman
```

All commands that use containers need the option. This works with rootful and rootless Podman, for all kinds of configurations. For Compose, `podman compose` starts another program: docker-compose, which needs Podman's API socket, or podman-compose. The variable `PODMAN_COMPOSE_PROVIDER` selects one.

With rootless Podman, files in the workspace belong to you, inside and outside. [Compatibility](compatibility.md#podman) has the details and limits.

## macOS

Docker runs in a virtual machine there, for example of Docker Desktop or colima. Only folders that are shared with it can be mounted, often just your home folder. A project in `/tmp` can fail with "bind source path does not exist".

The `docker` program of some installations has no plugins. Compose configurations need the Compose plugin or `docker-compose`, and `--build-secret`, `--platform` and `--push` need the Buildx plugin.

## Secrets

`--secrets-file secrets.json` makes the values of a JSON object available to the lifecycle commands as environment variables:

```json
{ "NPM_TOKEN": "..." }
```

They are not stored in the container's configuration, and are replaced by `********` in the log. For secrets during the build see [Dockerfile](#dockerfile).

## Proxies and certificates

Downloads of Features and Templates use `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`. Certificates are always checked, first against Mozilla's list, which is part of the program. If your company has its own certificate authority, dcforge also trusts:

- the file in `NODE_EXTRA_CA_CERTS`, the same variable as for the official CLI,
- the file in `SSL_CERT_FILE`, or on Linux without it the certificates of the system.

On macOS the keychain is not read, so export the certificate to a file. These settings are for dcforge only. `docker` has its own for pulling images.

## Prebuilt images

A build in CI saves everybody the time to build the image:

```sh
dcforge build --image-name ghcr.io/me/app-dev:latest --push
```

The image has the configuration as a label. Projects only need `"image": "ghcr.io/me/app-dev:latest"`. `--platform linux/amd64,linux/arm64` builds for both architectures, and `--cache-from` and `--cache-to` work as in Docker Buildx.

## Writing Features and Templates

```sh
dcforge features test .                                              # Runs the tests in test/ in containers
dcforge features package ./src --output-folder ./output              # Creates the archives
dcforge features publish ./src --registry ghcr.io --namespace me/features
dcforge features generate-docs --project-folder ./src --registry ghcr.io --namespace me/features
dcforge templates publish ./src --registry ghcr.io --namespace me/templates
```

The folders are those of the [official starter repository](https://github.com/devcontainers/feature-starter). `publish` needs `docker login`, or the variables `GITHUB_TOKEN` or `DEVCONTAINERS_OCI_AUTH`. It packs all files in the folder of a Feature or Template except `.git`, so check that there are no local files like `.env`.

`features info manifest <id>`, `features info tags <id>` and `features info dependencies <id>` show what a registry has.

## Shell completions

```sh
dcforge completion bash > ~/.local/share/bash-completion/completions/dcforge
echo 'source <(dcforge completion zsh)' >> ~/.zshrc                  # After compinit
dcforge completion fish > ~/.config/fish/completions/dcforge.fish
```

## Security

A dev container is code from the project. Only use configurations that you trust, as you would only run scripts that you trust:

- `initializeCommand` runs on your computer.
- `${localEnv:NAME}` can read any variable of your environment, also in the metadata of images and Features.
- `mounts`, `runArgs` and `privileged` can give the container access to all of your computer.
- Features run as root during the build. All of them can read the secrets of `--build-secret`.

What dcforge does:

- Credentials for registries come from Docker's configuration and its credential helpers, or from `DEVCONTAINERS_OCI_AUTH` and `GITHUB_TOKEN`. They are only sent to the registry they are for, and to the server for tokens that it names. `--oci-auth-hardening` only allows such servers on the same host, or those given with `--allow-cross-origin-auth-host`.
- Secrets are not in the log and not in the list of processes. An exception are values of variables that would change the `docker` program itself, such as `PATH`, `HOME`, `DOCKER_*` and those for proxies: they are visible in the list of processes while a command starts.
- Archives are checked against their digest, can't write outside of their folder, and have a size limit.
- Generated files are in a folder in the temporary folder that only you can read. For Compose, the generated files stay there or in `--user-data-folder`, as later commands need them. They have the environment of the container, but not your secrets.

[SECURITY.md](../SECURITY.md) says how to report a problem.

## If something fails

After common errors, the log has a hint. `--log-level debug` shows all commands that are run.

| Message | |
|---|---|
| `spawn docker ENOENT` | The `docker` program is not installed or not in the `PATH`. For Podman use `--docker-path podman` |
| `Cannot connect to the Docker daemon` | Docker does not run, or `DOCKER_HOST` or `docker context` select another one |
| `permission denied while trying to connect` | Your user may not use Docker, see [Docker's documentation](https://docs.docker.com/engine/install/linux-postinstall/) |
| `Dev container config (...) not found` | There is no `devcontainer.json`. Use another `--workspace-folder` or `--config`, or create one with `templates apply` |
| `Dev container not found` | `up` was not used in this folder, or with another `--config` or `--id-label` |
| `Warning: ...: syntax error` | The file is not valid. The rest of it is used, so settings can be missing |
| Changes in `devcontainer.json` have no effect | Existing containers stay as they are. Use `up --remove-existing-container` |
| Something else | Try the official CLI. If it works there, please report it |
