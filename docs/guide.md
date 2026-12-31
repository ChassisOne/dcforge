# Guide

- [The basics](#the-basics)
- [Commands](#commands)
- [Configurations](#configurations)
- [Lifecycle commands](#lifecycle-commands)
- [Ports](#ports)
- [Git worktrees](#git-worktrees)
- [Task environments](#task-environments)
- [Coding agents](#coding-agents)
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
| `task ..` | A separate environment for each workspace folder, see [Task environments](#task-environments) |
| `integrate ..` | Lets Claude Code, Codex and Orca use these environments, see [Coding agents](#coding-agents) |
| `doctor` | Looks for what keeps them from working. It changes nothing |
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

## Task environments

A task is a workspace folder, usually a Git worktree, with one configuration. `dcforge task` gives each task its own containers, ports, volumes and networks, so several coding agents can work on a repository at the same time. The other commands behave as before. They find containers by their folder, like the official CLI, so in the folder of a task they also find its dev container: `exec` and `up` use it, `stop` stops it, and `down` removes it. Use only the `task` commands in such a folder.

| Command | |
|---|---|
| `task up` | Creates the environment, or starts it again. Two at the same time create only one |
| `task exec -- <cmd> [args..]` | Runs a command in the dev container and returns its exit code. Resumes the environment if it is paused |
| `task shell [-- cmd [args..]]` | The same, with the user's shell if there is no command |
| `task run -- <agent> [args..]` | Starts `claude` or `codex` on this computer, with its commands in the environment, see [Coding agents](#coding-agents) |
| `task pause`, `task resume` | Stops all containers of the task, and starts them again |
| `task ports` | Shows where the ports are on this computer |
| `task list [--json]` | Lists the environments of all tasks |
| `task rm` | Removes the environment, but not the folder |
| `task gc [--dry-run] [--stopped-days <n>]` | Removes environments that are not needed anymore |

The container also has the workspace at the path that it has on the host, so that paths in the output of commands are the same on both sides. `task exec` and agents use it there. That is not possible for a workspace that is itself a system folder such as `/usr` or `/home`.

The commands use the current folder, or `--workspace-folder` and `--config`. `--task <id>` selects a task by its ID from `task list`, also if its folder is gone. `task up` does not have all options of `up`. To build an environment anew, use `task rm` and then `task up`. It reads `devcontainer-lock.json`, but does not write it.

### Output

`task up` and `task resume` print one line of JSON:

```json
{"outcome":"success","taskId":"3f9c0a1b2c3d","name":"app/app-fix-login","containerId":"...","composeProjectName":"app-app-fix-login-3f9c0a1b","workspaceFolder":"/src/app-fix-login","remoteWorkspaceFolder":"/src/app-fix-login","ports":[{"service":"db","containerPort":5432,"protocol":"tcp","hostIp":"127.0.0.1","hostPort":49153}]}
```

- `name` is the name of the repository and that of the folder. `composeProjectName` and `service` only exist with Docker Compose.
- `task ports` has `outcome`, `taskId` and `ports`. `task pause` has `outcome`, `taskId`, `containerIds` and `composeProjectName`.
- `task rm` has `outcome`, `taskId` and `removed` with lists of `containers`, `volumes`, `networks` and `images`.
- `task gc` has `outcome`, `dryRun` and `removed`, a list with `taskId`, `name` and `reason`, which is `worktree-gone` or `stopped`.
- `task list --json` has `tasks`, a list with `taskId`, `name`, `status` (`running`, `paused`, `partial`, `created`, or `incomplete` if there are only volumes or networks, for example after a failed `task up`), `workspaceFolder`, `configFile`, `workspaceExists`, `composeProjectName`, `ports` and `created`.
- After an error, `outcome` is `error`, with `message` and `description`, and the exit code is 1.

### Labels

Which environments there are is only stored in the labels of containers, volumes, networks and images. `dev.dcforge.task` is the ID, and `dev.dcforge.task.repo`, `.workspace`, `.config` and `.schema` say what it belongs to. Images only have the ID. Dev containers also have the usual `devcontainer.*` labels.

### Ports and names

Everything that would be the same for each task gets a value of its own:

| Configuration | In a task |
|---|---|
| `appPort`, `-p` in `runArgs`, `ports` of Compose services | A random port of `127.0.0.1`. It can be another one after `task resume` |
| Compose project name, also from `COMPOSE_PROJECT_NAME`, `.env` or `name:` | `<repository>-<folder>-<id>`. A message says which name is not used |
| `container_name` | Removed. The old name stays as an alias in the networks of the project, and `network_mode`, `pid`, `ipc` and `volumes_from` that refer to it are changed |
| `name:` of Compose volumes and networks | `dcforge-<id>-<name>` |
| `image` of a service with `build` | `<image>-<id>`, also for other services that use this image |
| `--name` in `runArgs` | `<name>-<id>` |
| Named volumes in `mounts`, `workspaceMount` and `runArgs` | `dcforge-<id>-<name>` |

These are left as they are:

- Volumes and networks with `external: true`, `external_links`, and `--network`, `--volumes-from` and `--link` in `runArgs`: they refer to something outside of the project, which tasks share.
- `hostname` and `domainname`, which are only valid in the container, and `links`, which go by the names of services.
- `name:` of `configs` and `secrets`, which only matters for Swarm.
- `network_mode: host`: its ports can't be changed, so two tasks can conflict. There is a warning.
- Fixed IP addresses and subnets in `networks`: a second task can't create the same subnet.
- `-P` in `runArgs`: these ports are random already, but not only on `127.0.0.1`.

### Shared volumes

Volumes for caches can be shared between all tasks:

```jsonc
{
  "mounts": ["source=npm-cache,target=/home/node/.npm,type=volume"],
  "customizations": { "dcforge": { "sharedVolumes": ["npm-cache"] } }
}
```

They keep their name, are created if they don't exist, have no label, and are never removed. For volumes in Compose files, list their `name:`. Without a `name:`, Compose names them after the project, so they can't be shared.

### Git

The container can use the repository of the worktree. So that mistakes and ordinary scripts in it don't change what Git runs on the host, these parts are read-only:

- `hooks`, `config` and `config.worktree`;
- the file `.git` of the worktree, and `commondir` and `gitdir` in its folder in `.git/worktrees`;
- all of `.git/worktrees` except for the folder of this worktree, also for worktrees that are added later;
- `hooks`, `config` and the file `.git` of submodules;
- `HEAD` and `index` of the main worktree, if the task is in another one.

An empty `hooks`, `worktrees` or `logs` is created in `.git` if it is missing. In a linked worktree, the container has a folder with links instead of the repository's `.git`. It is in `.git/worktrees/<name>/dcforge`, and Git removes it with the worktree. Commits, branches and other daily work are possible as usual, with these limits:

- `git branch -m`, `-u` and `--track`, `git config` and `git remote` fail in the container, because the configuration is read-only. So do `git submodule init`, `update` and `sync`, `git gc`, and `git worktree add`, `move` and `prune`. Run them on the host. Automatic garbage collection is off in the container, with the `GIT_CONFIG_*` environment variables.
- husky can't set `core.hooksPath` in the container, so `npm install` there does not install its hooks, and commits run none. Run `npx husky` on the host, in each worktree.
- Commits in the container are not signed, as your key is on the host. To sign them later, use for example `git rebase --force-rebase <base>` there.
- With Docker Compose, only the dev container has these mounts, not other services. If they mount the workspace too, they have none of this protection and can directly change the Git configuration that the host uses for the repository.
- Credentials in the address of a remote (`https://user:token@…`) can be read in the container. Use a credential helper or SSH on the host instead.
- Branches of other tasks, `packed-refs` and objects are shared and writable. The container can also leave files like `config.lock` behind, which Git on the host then complains about.

**Use linked worktrees for tasks.** There the protection of `config` and `hooks` does not depend on what Git on the host does. Some single files are different: `config`, `HEAD` and `index` of a main checkout or submodule, and the file `.git` of a worktree. Git replaces such a file instead of changing it, and the read-only mount goes away with the old one. dcforge notices that and mounts it again while the container runs. That takes about 0.4 seconds on Linux and 1.7 seconds on macOS, after a check at each command, and once a second while a session of an agent is open. Until then the container can write to the file.

For that, dcforge starts a container for a moment, from an image of Debian with a fixed digest. `task up` pulls it once. The container has no network and none of your files, but the rights to change the mounts of the dev container (`SYS_ADMIN`, `SYS_PTRACE` and `SYS_CHROOT`, without AppArmor). If the image can't be pulled, for example offline, and with rootless Podman, whose containers don't permit this, everything else works, and `task up`, `task exec` and commands of agents warn when a file is not protected anymore. `task pause` and then `task resume` protect it again.

- On Linux, files that root creates in the container belong to root on the host too. Git on the host then can't change them. `task up` warns about that: set `remoteUser` to another user. Git older than 2.38 in the container also refuses the worktree as root.

**This protects from mistakes, not from an attack.** A program in the container that is made to attack dcforge can use symbolic links in the Git folder to make ordinary Git commands on the host, such as `git commit` or `git add`, overwrite files outside of the repository. That way it can run commands on the host. This is so in linked worktrees and in the main checkout. A later version will close this gap, and those of other Compose services and of credentials in remotes, with a new way to use Git in the container.

The container can also write new files in the `.git` of a main checkout, for example `.git/commondir`, which dcforge warns about, and new repositories in the worktree, and Git on the host reads their configuration, which can name programs to run. The same is true for everything in the worktree that you run on the host, such as package scripts and hooks that are part of the project. Review the work of an agent that you don't trust before you use Git or anything else in its folder.

### What is removed

`task rm` removes the containers with their anonymous volumes, and the volumes, networks and images that have the label of the task. It goes only by this label, not by the configuration. It does not touch the folder, shared and external volumes and networks, and anything that other tasks or other commands created. It fails if a container that is not the task's is in its Compose project.

`task gc` does the same for all tasks whose folder does not exist anymore, even if they are running, and for those whose containers have all been stopped for at least 7 days, or the number of days given with `--stopped-days`. `--dry-run` only shows them. A folder on a drive that is not mounted counts as existing. It also finds what is left of tasks without containers, but only removes that if the folder is gone.

### Requirements

Docker Compose configurations need Docker Compose 2.24.4 or later, because only these versions can replace parts of the project's files. It can also use Podman's socket. With older versions and with podman-compose, the commands fail with a message about that before they create anything. Building images with Docker Compose 5 also needs the Buildx plugin.

## Coding agents

Claude Code and Codex run on your computer and edit files there. dcforge lets them run their shell commands in the environment of the worktree they work in. Your settings, logins and permission rules stay as they are.

```sh
cd app
dcforge integrate claude        # Once for each repository. Or codex
dcforge doctor                  # Whether everything works
```

`integrate` prints each setting that it changes, and what you have to do next. `--dry-run` only shows it. Then start a new session in a worktree. It creates or starts the environment, tells the agent about it, and `npm test` runs in the container.

To try it for one session without changing settings, use `dcforge task run -- claude`. All arguments after `claude` or `codex` are theirs. For Codex you need `dcforge integrate codex` in some repository first, because Codex only runs hooks that you trust.

**This separates ports, databases, services and tools. It is not a security boundary.** The agent itself runs on your computer, can edit all files that you let it edit, and the commands below run there too. It protects from mistakes and from agents getting in each other's way, not from an attack: a program in the container that is made for it can run commands on the host, see [Git](#git).

### What it changes

| | Your settings | With `--shared`, also in the repository |
|---|---|---|
| `integrate claude` | `~/.claude/settings.json`: `CLAUDE_CODE_SHELL_PREFIX` in `env`, a hook for `SessionStart` and one for `SessionEnd`. If the sandbox of Claude Code is on, also dcforge's folder in `sandbox.filesystem.allowWrite` | A `SessionStart` hook in `.claude/settings.json` |
| `integrate codex` | `~/.codex/hooks.json`: hooks for `SessionStart` and `PreToolUse` | The same in `.codex/hooks.json`, and `.codex/environments/environment.toml` for the Codex app |
| `integrate orca` | Nothing. Orca starts Claude Code and Codex, which use their own settings | `orca.yaml` with scripts that create the environment of a new workspace, and remove it with the workspace |

- The first two also set `dcforge.tasks` in the configuration of the repository, and write a record in `~/.config/dcforge`. A repository needs both, on each computer. The other repositories are not affected, although the settings are for all of them. After you move a repository, run `integrate` again. They are also for each tool: in a repository that is only integrated for Claude Code, commands of Codex run on your computer.
- `--shared` is for teams: commit the files. They do nothing but give a hint to people without dcforge, or who have not run `integrate` themselves.
- `--remove` takes back exactly what was added, also together with `--shared`. The settings of the user stay as long as another repository needs them. The script `claude-bridge` stays in `~/.config/dcforge`, as open sessions still need it.
- If `CLAUDE_CODE_SHELL_PREFIX` has another value already, nothing is changed, as there can only be one.
- `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `DCFORGE_CONFIG_DIR` select other folders.

**Codex:** start `codex` once after `integrate codex`, and trust the two hooks of dcforge with `/hooks`. Until then Codex ignores them, and **its commands run on your computer**. `dcforge doctor` shows that as an error. The hook replaces the command that Codex wants to run. As Codex would check its rules only for the replacement, dcforge checks yours before: what they forbid is refused, and so is what needs your approval, because a hook can't ask for it.

**Sandboxes:** commands reach the environment through files in `/tmp/dcforge-<uid>`. The sandbox of Codex can write there by default. `integrate claude` allows that folder if the sandbox is on, and says so. If you turn it on later, run it again. In a read-only sandbox, commands are refused. **Commands in the container are not in the sandbox of the tool.** They have the network and the files of the container, also if the sandbox would block that on your computer. Commands on your computer stay in it.

### Which commands run on your computer

These need your logins or change the repository's configuration, so they run on the host: `gh`, `git push`, `git fetch`, `git pull`, `git ls-remote`, `git remote`, `git config`, `git worktree`, `git submodule`, `git gc` and `git maintenance`. All others run in the container. The list can be changed:

```jsonc
{
  "customizations": { "dcforge": { "hostCommands": ["...", "npm publish"] } }
}
```

An entry is the beginning of a command, and `...` stands for the list above. A change has an effect when the container is created again.

- `npm test && git push` is split: the first part runs in the container and the second on the host.
- What can't be separated is refused, with a message that the agent understands: a pipe between a command of each side, loops and functions with both, or `bash -c "git push"`.
- `git log | head` and `gh pr list | jq .` run on one side, as such filters work the same on both.
- Of `dcforge`, agents can run `task up`, `task ports`, `task list` and `doctor`. `task rm`, `task gc` and `task pause` could remove or stop the work of other agents, `integrate` changes your settings, and `task run` starts another agent, so these are only for you.
- A session that began in the repository can't run commands in other folders of your computer such as `/tmp`, only in other repositories. If a session began elsewhere, `cd app && npm test` is refused, as it would run on the host. `cd app` has to be a command of its own.
- A command never runs on the host instead because the environment is missing or broken. It fails, and says why.
- `$HOME`, `/tmp`, programs and the user are those of the container. A file that a command writes to `/tmp` is not visible for the tools of the agent, which read files on the host. `/tmp` of commands on the host is another one too. Variables in Claude Code's `CLAUDE_ENV_FILE` are only set for commands on the host.
- A server that an agent starts in the background keeps running in the container. `dcforge task ports` shows the ports of the configuration, others are only reachable in the container.

### Only configurations that you approved

An agent can edit `devcontainer.json`, and `initializeCommand` runs on your computer. So environments that start by themselves only use a configuration that you approved. You do that when you run `dcforge task up`, `task run` or `integrate` in a terminal. It counts for all worktrees of the repository with the same content.

- **What counts:** the configuration, Dockerfiles and Compose files, their values from `.env`, local Features, and the scripts that `initializeCommand` starts, with those that these start. For `npm`, `make` and similar programs, also `package.json`, the lock file or the `Makefile`.
- **If something changed,** an existing environment starts as it is, without `initializeCommand`. No new one is created. The session tells you which files changed. Review them, and run `dcforge task up` in a terminal.
- **What it can't see:** scripts that start other files by a path that they compute, and programs that are installed elsewhere.
- An agent can't approve, and neither can scripts without a terminal, or `!` in Claude Code. `dcforge task up --if-approved` is for your own scripts that should behave like that.

### The daemon

The first command starts `dcforge daemon`, which keeps shells ready in the containers, so that a command takes little longer than on the host. It only runs commands in environments, never on the host, and ends after 12 hours without a command. A new version of dcforge replaces it.

It only accepts commands for folders of integrated repositories. **The folder in a request is what the client says it is.** So a program that can write to `/tmp/dcforge-<uid>` can run commands in all task environments of yours, also of other repositories. That includes the sandboxes of agents. Other users of the computer can't. Such a program would have to do that on purpose, which is not what this protects from.

## Podman

```sh
dcforge up --docker-path podman
```

All commands that use containers need the option. This works with rootful and rootless Podman, for all kinds of configurations. For Compose, `podman compose` starts another program: docker-compose, which needs Podman's API socket, or podman-compose. The variable `PODMAN_COMPOSE_PROVIDER` selects one.

With rootless Podman, files in the workspace belong to you, inside and outside. [Compatibility](compatibility.md#podman) has the details and limits.

## macOS

Docker runs in a virtual machine there, for example of Docker Desktop or colima. Only folders that are shared with it can be mounted, often just your home folder. A project in `/tmp` can fail with "bind source path does not exist". `task up` checks this first for colima, and says which folders are shared.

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
| `You have not approved the dev container configuration` | See [Only configurations that you approved](#only-configurations-that-you-approved) |
| Commands of an agent don't run in the container, or not at all | `dcforge doctor` says what is wrong |
| Changes in `devcontainer.json` have no effect | Existing containers stay as they are. Use `up --remove-existing-container` |
| Something else | Try the official CLI. If it works there, please report it |
