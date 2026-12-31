# dcforge

[English](README.md) | [简体中文](README.zh-CN.md)

A fast implementation of the [Dev Containers](https://containers.dev) command line, written in Rust. It reads the same `devcontainer.json`, has the same commands, options and JSON output as the official [Dev Containers CLI](https://github.com/devcontainers/cli), and is one program of about 5 MB that needs no Node.js.

```console
$ dcforge up --workspace-folder .
{"outcome":"success","containerId":"c707ab7128312e...","remoteUser":"vscode","remoteWorkspaceFolder":"/workspaces/app", ...}
$ dcforge exec --workspace-folder . cargo test
```

dcforge is an independent project. It is not made, endorsed or supported by Microsoft or the Dev Containers project.

## Why

- **Starts fast.** On a Linux server, `--version` takes under 1 ms (official: 153 ms), `read-configuration` 48 ms (251 ms), and `up` for a running container 119 ms (536 ms). Building images and creating containers takes as long as Docker needs. See [Benchmarks](docs/benchmarks.md) for the method and the machine.
- **One file.** No Node.js and no packages, which helps in CI images and on servers. The programs for Linux are static and run on old and new distributions, and on Alpine.
- **A replacement you can check.** The tests run both programs with the same input and compare output, containers, images and files. With Docker, 218 of 222 cases give the same result, and the other 4 are [known differences](docs/compatibility.md#differences). 277 of the official CLI's own tests pass too, and 25 real projects and Templates behave the same.
- **Podman works**, rootful and rootless, also with Compose.
- **More commands for daily use:** `shell`, `stop`, `down` and `port-forward`. Git worktrees work in the container without an option.

## Install

dcforge needs the `docker` command line program or [Podman](docs/guide.md#podman). For Docker Compose configurations it also needs the Compose plugin.

**From a release**, for Linux and macOS on x86_64 and arm64:

```sh
curl -fsSLO https://github.com/ChassisOne/dcforge/releases/latest/download/install.sh
sh install.sh
```

The script downloads the program, checks its SHA-256 checksum, and puts it in `~/.local/bin`. It does not use `sudo`. `--to <folder>` selects another folder. You can also download an archive from the [releases](https://github.com/ChassisOne/dcforge/releases), compare it with `SHA256SUMS`, and copy `dcforge` to a folder in your `PATH`.

**From source**, with Rust 1.81 or newer and a C compiler:

```sh
cargo install --locked --git https://github.com/ChassisOne/dcforge --bin dcforge
```

### As `devcontainer`

Scripts and tools that call `devcontainer` can use dcforge too. `sh install.sh --with-devcontainer` adds a link with that name. The script never overwrites another `devcontainer`, and says so if your `PATH` already has one.

As a replacement, `--version` prints the version of the official CLI that dcforge follows, 0.93.0. The version of dcforge is at the end of `dcforge --help`.

## Quick start

In the folder of a project without a dev container, create one from a [Template](https://containers.dev/templates):

```sh
dcforge templates apply --template-id ghcr.io/devcontainers/templates/javascript-node
```

Then:

```sh
dcforge up                      # Creates the container, or starts it again
dcforge exec node --version     # Runs a command in it
dcforge shell                   # Like up, and then opens a shell
dcforge port-forward 3000       # Makes port 3000 of the container available on this computer
dcforge stop                    # Stops the container
dcforge down                    # Removes it. The files of the project stay
```

All of them use the current folder, or the one given with `--workspace-folder`. The result is JSON on stdout, and the log is on stderr. The [guide](docs/guide.md) has more: configurations, Features, Compose, Podman, ports, worktrees, secrets and shell completions.

## Task environments for coding agents

`dcforge task` gives every folder its own environment, usually a Git worktree for each task of a coding agent. Several of them run at the same time without sharing ports, databases or container names:

```sh
cd ../app-fix-login             # A worktree of the repository
dcforge task up                 # Creates or starts the environment of this folder
dcforge task exec -- npm test   # Runs a command in it. Resumes it if it is paused
dcforge task ports              # Where its ports are on this computer
dcforge task pause              # Stops its containers
dcforge task rm                 # Removes its containers, volumes, networks and images, not the folder
dcforge task list               # The environments of all folders
dcforge task gc                 # Removes those of deleted folders, and those stopped for a week
```

- **Ports** of the configuration are published on random ports of `127.0.0.1`. `task ports` shows them.
- **Volumes** belong to one task. Caches that all tasks should share are listed in `customizations.dcforge.sharedVolumes`.
- **Fixed names** (`container_name`, `name:` of volumes and networks, `--name` in `runArgs`) are replaced by one for each task. Services still find each other by the old `container_name`.
- Hooks and the configuration in the repository's `.git` are read-only in the container. Run `git submodule init`, `update` and `sync`, `git gc`, and `git worktree add`, `prune` and `move` on the host.

Claude Code and Codex can use these environments by themselves, also when Orca starts them. The agent stays on your computer, and its shell commands run in the container of its worktree:

```sh
dcforge integrate claude        # Once for each repository. Or codex, or orca
dcforge doctor                  # Checks whether everything works
dcforge task run -- claude      # Or only for one session, without changing settings
```

- `integrate` shows each setting that it changes, and `--remove` takes them back. `--shared` adds files for your team to the repository.
- `gh`, `git push` and other commands that need your logins run on your computer.
- Codex asks you once to trust the hooks. Before that, its commands run on your computer.
- Environments only start by themselves with a configuration that you approved, by running `dcforge task up` or `integrate` in a terminal.

This separates ports, databases, services and tools. **It is not a security boundary** against a malicious agent: a program in the container that is made to attack dcforge can [run commands on the host through Git](docs/guide.md#git). Review what an agent changed before you run it on the host.

Docker Compose configurations need Docker Compose 2.24.4 or later, which can also use Podman's socket. podman-compose is not supported. The other commands work with older versions as before. The guide has all details about [task environments](docs/guide.md#task-environments) and [coding agents](docs/guide.md#coding-agents).

## Compatibility

The reference is version 0.93.0 of the official CLI.

| | |
|---|---|
| Commands `up`, `build`, `exec`, `set-up`, `run-user-commands`, `read-configuration`, `outdated`, `upgrade`, and all of `features` and `templates` | supported |
| Configurations with an image, a Dockerfile or Docker Compose, and Features from OCI registries, archives and local folders | supported |
| Lifecycle commands, variables, `mounts`, `forwardPorts`, image metadata, lockfiles, dotfiles, secrets | supported |
| Docker on Linux, x86_64 | supported, all tests run there |
| Docker on macOS, and on arm64 | supported, tested on a Mac with Apple silicon and colima, not with Docker Desktop |
| Podman on Linux | supported, see [Podman](docs/compatibility.md#podman) for what is different |
| `--gpu-availability` | partial: implemented, not tested with a GPU |
| `hostRequirements` | partial: part of the output, but not enforced, as in the official CLI |
| Windows | not supported. In WSL 2 the program for Linux should work, which is not tested |

[Compatibility](docs/compatibility.md) lists every option and property, the bugs of the official CLI that are fixed here, and all known differences.

## Questions

**Does it replace the CLI in VS Code?** No. The Dev Containers extension has its own copy of the official CLI, and no setting to use another one. You can use dcforge in the terminal next to it.

**Can I use both in the same project?** Yes. Both find the container by the same labels, so one can use the container that the other one created. The only known exception is podman-compose with a `-` or `_` in the name of the project.

**Does it work with the Dev Containers GitHub Action or other tools?** Tools that run `devcontainer` and read its JSON should work, as that is what the tests compare. No such integration has been tested.

**Are my registry credentials used?** Yes, those of `docker login`, including credential helpers. They are only sent to their registry. See [Security](docs/guide.md#security).

**Something works with the official CLI and not here.** That is a bug. Please [report it](https://github.com/ChassisOne/dcforge/issues/new/choose) with the configuration.

## Contributing

Bug reports with a small configuration are the best help. [CONTRIBUTING.md](CONTRIBUTING.md) explains how to build and test, and [Architecture](docs/architecture.md) where things are in the code. Security problems: see [SECURITY.md](SECURITY.md).

## License and thanks

[MIT](LICENSE). Large parts are ported from the [Dev Containers CLI](https://github.com/devcontainers/cli), copyright Microsoft Corporation, also under the MIT License. Thanks to its authors for the specification, the CLI, and tests that this project can run too. The [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) in each release archive has the licenses of everything in the program.

Docker, Podman, Visual Studio Code and other names are trademarks of their owners and only used to say what dcforge works with.
