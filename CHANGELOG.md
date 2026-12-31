# Changelog

All notable changes are listed here. The format is that of [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `dcforge task`: a separate environment for each workspace folder, for example for the worktrees of coding agents. It has its own ports, volumes, networks, container names and images. The commands are `task up`, `exec`, `shell`, `pause`, `resume`, `rm`, `list`, `gc` and `ports`. See [Task environments](docs/guide.md#task-environments).
- `dcforge integrate claude`, `codex` and `orca`: the shell commands of these coding agents run in the environment of their worktree. `--shared` adds files for a team, `--dry-run` shows the changes, and `--remove` takes them back. `dcforge task run -- claude` does it for one session. See [Coding agents](docs/guide.md#coding-agents).
- `dcforge doctor` looks for what keeps this from working.
- `task up --if-approved` only uses a configuration that you have used in a terminal before. Agents always get this.
- The container of a task also has the workspace at the path of the host.
- A hint for folders that are not shared with Docker's virtual machine on macOS.

### Security

- `up`, `stop` and `down` do not use, stop or remove the containers of a Docker Compose project that belong to another workspace folder. Before, a folder with the same project name could take over or remove them.
- If `up` fails to start a new container or Compose project, it removes what it created. Before, containers and networks were left behind.

## [0.1.1] - 2026-12-27

### Changed

- `install.sh` shows the progress of the download if it runs in a terminal.
- Updated dependencies: clap 4.5.61 and libc 0.2.192.
- The list of crates and their licenses in the `THIRD_PARTY_NOTICES.md` of each release archive is now generated when the release is built. The file in the repository no longer contains it.

## [0.1.0] - 2026-12-26

The first release. It follows version 0.93.0 of the official Dev Containers CLI.

### Added

- All commands of the official CLI: `up`, `build`, `exec`, `set-up`, `run-user-commands`, `read-configuration`, `outdated`, `upgrade`, `features` and `templates`, for configurations with an image, a Dockerfile or Docker Compose, with Features, on Docker and Podman.
- `shell`, `stop`, `down` and `port-forward`.
- Git worktrees work in the container.
- `--build-secret`, `--compose-env-file` and `--compose-profile`, and `build --platform` and `--push` with Docker Compose.
- Completions for bash, zsh and fish.
- Hints after common errors, suggestions for mistyped options, and a warning for syntax errors in `devcontainer.json`.
- Programs for Linux and macOS on x86_64 and arm64, and an install script that checks their checksums.

### Fixed

Compared to the official CLI:

- Podman: files in the workspace of rootless Compose services belong to the right user, `up` does not hang after "Container started", and images that docker-compose built are found.
- Building with Docker Compose works with Buildx 0.37.2 and newer.
- `<Dockerfile>.dockerignore` is used.
- `templates apply` does not damage binary files.

See [Compatibility](docs/compatibility.md#differences) for the full list.

### Security

- Archives of Features and Templates can't write outside of their folder.
- `GITHUB_TOKEN` is only sent to GitHub.
- Secrets and `remoteEnv` are not visible in the list of processes, and generated files are private.

[Unreleased]: https://github.com/ChassisOne/dcforge/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/ChassisOne/dcforge/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/ChassisOne/dcforge/releases/tag/v0.1.0
