# Testing

```sh
cargo test                                      # Unit tests, seconds, no Docker
tests/smoke.sh target/debug/dcforge             # One small dev container, seconds
```

The other tests need Docker, Python 3 and git. Those that compare need the official CLI, and Node.js 22 for it:

```sh
npm install --prefix /tmp/official @devcontainers/cli@0.93.0
cargo build --release
```

| Test | What it checks |
|---|---|
| `tests/compat/compare.py` | 222 cases with both CLIs: stdout, exit codes, files, containers, images |
| `tests/compat/features.py` | 170 cases about Features without containers: generated files, `docker` commands, lockfiles |
| `tests/compat/authoring.py` | The commands for authors of Features and Templates, with a local registry |
| `tests/corpus/run.py` | 25 real projects and Templates with both CLIs |
| `tests/extra/run.py` | What the official CLI can't do: task environments (`task_tests.py`), the commands of coding agents (`bridge_tests.py`) and their settings (`integrate_tests.py`), ports, worktrees, `stop` and `down`, that projects of other folders are left alone (`safety_tests.py`), Podman fixes, error messages |
| `tests/upstream-suite/run.sh` | The official CLI's own tests, against dcforge |
| `tests/install.sh` | `install.sh`, with archives in a folder |
| `tests/bench.sh` | [Benchmarks](benchmarks.md) |

Everything they create has the label `dcforge.test=1`, belongs to a Compose project called `dcforge-*`, or is an image called `vsc-dcforge-*`, `dcforge-*` or `dcforge-test/*`. It is removed afterwards, except for the build cache, and what upstream's own tests leave. The folders are in `~/dcforge-test/work`, or in `DCFORGE_TEST_DIR`.

## Only dcforge

```sh
tests/extra/run.py --ours target/release/dcforge [name...]
```

Names or their beginnings select tests, for example `task_` or `safety_`. CI runs those of tasks, agents, safety, `stop`, worktrees and ports with Docker, and those of tasks, the daemon and safety with rootless Podman. Tests that don't apply are skipped: some need Docker on Linux, macOS or Podman, and those that build images with Docker Compose need the Buildx plugin. Tests of `task gc` only see their own containers, not your task environments.

Those for coding agents (`channel_`, `bridge_`, `codex_`, `integrate_`, `doctor_` and `task_run_`) don't need Claude Code. They start the same commands as it does. They never use your settings, but folders of their own for `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `DCFORGE_CONFIG_DIR` and `DCFORGE_RUN_DIR`. `codex_real_rules` and `codex_sandbox_channel` use the real `codex` if it is installed, without a login.

## Comparing with the official CLI

```sh
tests/compat/compare.py --upstream /tmp/official/node_modules/.bin/devcontainer --ours target/release/devcontainer [name...]
```

Each case in `cases.py` and `compose_cases.py` has the files of a project and the commands to run. Both CLIs do so in the same folder, one after the other. The script then compares what they printed, the exit codes, the files, those generated for Compose, and the containers with their labels, environment, user, mounts and options. Names or their beginnings select cases, `compose-` those with Docker Compose. Cases that differ run a second time, alone. All of it takes about 15 minutes.

If a difference is intended, add the case to `KNOWN` with the reason, and describe it in [Compatibility](compatibility.md#differences).

With `--docker-path podman` both CLIs use Podman. Cases that only the official CLI can't do are shown as `fixed`. Rootless, it fails for nearly all Compose cases because of [#1300](https://github.com/devcontainers/cli/issues/1300), so `--keep-id` adds `userns_mode: keep-id` to the services for both. In a `quay.io/podman/stable` container, first set `ipcns="shareable"` and `netns="private"` in `containers.conf`: the image shares those of the host, with which rootful Podman can't start containers with `keep-id`.

```sh
tests/compat/features.py --upstream /tmp/official/node_modules/.bin/devcontainer --ours target/release/devcontainer \
    --fixtures path/to/upstream/src/test/container-features/configs
```

This uses public Features on ghcr.io and Azure, archives and local ones, and upstream's test configurations. Docker is replaced by a script, which can also pretend to be an old version.

```sh
tests/compat/authoring.py --upstream /tmp/official/node_modules/.bin/devcontainer --ours target/release/devcontainer \
    --start-registry 18200 --features-test
```

This also checks whether each CLI can use what the other one published. It publishes only to a local `registry:2` container.

## Real projects

```sh
tests/corpus/run.py --upstream /tmp/official/node_modules/.bin/devcontainer --ours target/release/devcontainer [name...]
```

`tests/corpus/cases.json` refers to official Templates, and to public repositories by URL and commit. No code of them is stored here. The images are large: a case can need 10 GB of disk space, and is removed before the next one.

## The official CLI's own tests

`tests/upstream-suite/run.sh` runs them unmodified against dcforge. They need a checkout of [devcontainers/cli](https://github.com/devcontainers/cli) at `v0.93.0` with its dependencies. They install `devcontainers-cli-<version>.tgz` from there, so the script provides one that starts dcforge.

| File | Tests |
|---|---|
| `cli`, `cli.set-up`, `cli.docker-arg`, `dotfiles` | 12, 8, 4, 7 |
| `cli.build` | 33 |
| `cli.up` | 21 |
| `cli.exec`, all four files | 69 |
| `updateUID` | 8: 4 of them need an x86_64 machine, and 4 arm64 |
| `imageMetadata` | 34 |
| `container-features/`: `lockfile`, `lifecycleHooks`, `featuresCLICommands`, `e2e`, `registryCompatibilityOCI` | 33, 6, 19, 14, 4. Another 4 of the last are skipped, as they need logins for registries |
| `container-templates/templatesCLICommands` | 5 |

- The images are the real ones. The files need up to 15 GB of disk space. `SERIAL=1` runs files one after the other, which those with Docker Compose need, and `GREP` selects tests by name.
- A failure before a group of tests counts once.
- Tests that only import TypeScript functions can't test another program and are not counted. Their cases are useful as a source for unit tests.

## Results

Of version 0.1.0, on 2026-12-25:

| Test | Docker, Linux x86_64 | Docker, macOS arm64 |
|---|---|---|
| `compare.py`, 222 cases | 218 same, 4 known differences | 218 same, 4 known differences |
| `features.py`, 170 cases | 166 same, 4 known differences | |
| `authoring.py`, 8 cases | all same | |
| Real projects, 25 cases | all same. 2 projects fail with both CLIs | |
| `tests/extra` | 36 passed, 9 only for Podman | 36 passed, 9 only for Podman |
| Upstream's tests, 277 | 273 passed, 4 only for arm64 | those 4 passed, in a Linux container |

With Podman 6 in a privileged container, on the same Linux machine. "Only dcforge" are cases in which the official CLI fails because of [bugs](compatibility.md#bugs-of-the-official-cli-that-are-fixed-here) that dcforge fixes:

| `compare.py` | Same | Known differences | Only dcforge | Differ |
|---|---|---|---|---|
| Rootful, without Compose, 115 cases | 109 | 6 | | 0 |
| Rootless, without Compose, 115 cases | 109 | 6 | | 0 |
| Rootful, docker-compose, 95 cases | 66 | 1 | 28 | 0 |
| Rootless, docker-compose, 95 cases | 65 | 1 | 29 | 0 |
| Rootful, podman-compose, 95 cases | 91 | 1 | | 3 |
| Rootless, podman-compose, 95 cases | 90 | 1 | 1 | 3 |

The three that differ with podman-compose are `compose-cli-standalone`, `compose-swap-back-image` and `compose-swap-back-features`. dcforge gives the project another name ([#1017](https://github.com/devcontainers/cli/issues/1017)), so the official CLI does not find the containers of dcforge.

`tests/extra` with Podman: 44 passed and 1 skipped with docker-compose, 43 passed and 2 skipped with podman-compose, both rootful and rootless. Upstream's `cli.podman`, `cli.set-up`, `dotfiles`, `lifecycleHooks` and `cli.up`: all 44 passed. Some groups first ran into their time limits while Podman downloaded images, also with the official CLI, and passed when they ran again.
