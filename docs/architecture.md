# Architecture

dcforge is one program. It reads the configuration, generates Dockerfiles and Compose files, runs `docker` or `podman`, and talks to OCI registries itself. There is no library API. Only the commands of coding agents use a [daemon](#commands-of-agents), and all other commands work without it.

The most important rule: **what users can observe is the same as with the official CLI.** That is stdout, exit codes, files, labels, images, and the arguments that containers get. Large parts are therefore ported from its TypeScript code, function by function, and the head of a file says from where. In the code, "upstream" is the official CLI. If something looks strange, it is often what upstream does. Intended differences are in [Compatibility](compatibility.md#differences).

## From a command to a container

1. `cli.rs` is the start. `options.rs` has all commands and options as tables, and parses them like yargs, which upstream uses.
2. `config.rs` finds and reads `devcontainer.json` with `jsonc.rs`, a parser that tolerates the same mistakes as upstream's. `subst.rs` replaces variables.
3. `docker.rs` looks for an existing container by its labels.
4. If there is none, `build.rs` builds the image. With Features, `features.rs` finds and downloads them, `feature_order.rs` sorts them by their dependencies, and `feature_layers.rs` writes the Dockerfile that installs them.
5. `up.rs` creates the container, or `compose.rs` writes an override file and starts the project. `metadata.rs` merges the configuration with the metadata in the labels of the image, and writes that of the new container.
6. `container.rs` finds out the user, the shell and the environment. `shell.rs` keeps a shell open in the container, which is much faster than a `docker exec` for each command. `lifecycle.rs` runs the lifecycle commands and installs dotfiles.
7. `cli.rs` prints the result.

## Commands of agents

A coding agent starts `dcforge bridge` for each command, often in a sandbox without a network and with few writable folders. A `docker exec` would not work there, and takes long. So there is a daemon outside of the sandbox:

1. `integrate/` changes the settings of the tool. Claude Code then starts `bridge/claude.rs` for each command, and Codex `bridge/codex.rs`, first as a hook and then instead of the command.
2. `bridge/place.rs` decides which parts of a command belong on the host and which in the container. It is not a complete parser for shells: what it does not understand runs in the container if it has no command of the host, and is refused otherwise.
3. `bridge/client.rs` creates three named pipes in `/tmp/dcforge-<uid>`, and writes a request to the pipe of the daemon. `bridge/protocol.rs` has the format. If there is no daemon, it starts one, which a sandbox can prevent.
4. `bridge/daemon.rs` checks that the repository is integrated, finds the container by the labels of the task, starts it if it is paused, and gives the command to a shell from `bridge/pool.rs` that already waits in the container. It connects input, output, signals and the exit code.

The daemon never runs anything of a request on the host, does not read configurations in workspaces, and creates no environments. It ends after 12 hours without a request, if it is replaced by another version, or if its folder is gone. Commands that run then finish first.

**What decides something is in `~/.config/dcforge`,** where sandboxes can't write: which repositories are integrated, which configurations are approved, and the sessions of `task run`. In `/tmp/dcforge-<uid>` are only pipes, logs and what sessions are open. A sandbox can change these, but must not get more rights with that.

`task/git_view.rs` and `task/protect.rs` keep mistakes in the container from changing what Git runs on the host. They don't stop an attack, see the [guide](guide.md#git).

## Modules

| | |
|---|---|
| Commands | `up.rs`, `build.rs`, `compose.rs`, `exec.rs`, `user_commands.rs`, `read_configuration.rs`, `stop.rs`, `port_forward.rs`, `templates.rs`, `feature_commands.rs`, `feature_test.rs`, `collection.rs` (package, publish, generate-docs), `completion.rs`, `doctor.rs`, and those of `task` in `task/` |
| Agents | `bridge/` (the daemon, its clients, and what the tools start), `integrate/` (their settings, and which repositories use environments) |
| Configuration | `config.rs`, `subst.rs`, `metadata.rs`, `worktree.rs` |
| Features | `features.rs`, `feature_order.rs`, `feature_layers.rs`, `lockfile.rs`, `control_manifest.rs` |
| Registries | `oci.rs`, `oci_auth.rs` (credentials and tokens), `http.rs` (redirects, proxies, certificates), `archive.rs` |
| Containers | `docker.rs`, `container.rs`, `shell.rs`, `lifecycle.rs`, `process.rs` |
| Formats | `jsonc.rs`, `js.rs` (JSON as JavaScript writes it), `yaml.rs`, `dockerfile.rs`, `semver.rs`, `shell_quote.rs` |
| Messages | `log.rs` (also hides secrets), `error.rs`, `hint.rs` |

`assets/` has the scripts and the Dockerfile that become part of the program.

## Choices

- **No async runtime.** The program mostly waits for `docker`. Downloads run in threads.
- **Few dependencies**, as each one costs size, time to build, and trust. `cargo deny` checks their licenses and advisories.
- **The `docker` program and not its API.** This supports contexts, credential helpers, plugins and Podman in the same way as upstream.
- **`panic = "abort"`.** Errors are values with upstream's message, and a panic is always a bug.
- **Rust 1.81** is the oldest supported version, and CI builds with it. `ureq` and `yaml-rust2` are held at versions that work with it. It can be raised if a dependency needs it, which is no breaking change.
