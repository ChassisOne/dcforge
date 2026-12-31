# dcforge

[English](README.md) | [简体中文](README.zh-CN.md)

用 Rust 编写的 [Dev Containers](https://containers.dev) 命令行工具，启动很快。它读取同样的 `devcontainer.json`，命令、选项和 JSON 输出都与官方的 [Dev Containers CLI](https://github.com/devcontainers/cli) 相同，整个程序只有一个约 5 MB 的文件，不需要 Node.js。

```console
$ dcforge up --workspace-folder .
{"outcome":"success","containerId":"c707ab7128312e...","remoteUser":"vscode","remoteWorkspaceFolder":"/workspaces/app", ...}
$ dcforge exec --workspace-folder . cargo test
```

dcforge 是一个独立项目，并非由微软或 Dev Containers 项目开发，也未获得它们的认可或支持。

## 为什么用它

- **启动快。**在一台 Linux 服务器上，`--version` 不到 1 毫秒（官方 153 毫秒），`read-configuration` 48 毫秒（官方 251 毫秒），对已运行的容器执行 `up` 119 毫秒（官方 536 毫秒）。构建镜像和创建容器的时间取决于 Docker。测试方法和机器配置见[性能测试](docs/benchmarks.md)。
- **只有一个文件。**不需要 Node.js，也没有其他依赖包，适合放进 CI 镜像或服务器。Linux 版本是静态链接的，新旧发行版和 Alpine 都能运行。
- **兼容性可以验证。**测试会用相同的输入运行两个程序，比较输出、容器、镜像和文件。使用 Docker 时，222 个用例中有 218 个结果相同，另外 4 个是[已知差异](docs/compatibility.md#differences)。官方 CLI 自己的测试中有 277 个也通过，25 个真实项目和模板的行为相同。
- **支持 Podman**，包括 rootful 和 rootless 模式，也支持 Compose。
- **更多日常命令：**`shell`、`stop`、`down` 和 `port-forward`。在容器里使用 Git worktree 也不需要额外选项。

## 安装

dcforge 需要 `docker` 命令行程序或 [Podman](docs/guide.md#podman)。使用 Docker Compose 的配置还需要 Compose 插件。

**安装发布版**，支持 x86_64 和 arm64 上的 Linux 和 macOS：

```sh
curl -fsSLO https://github.com/ChassisOne/dcforge/releases/latest/download/install.sh
sh install.sh
```

脚本会下载程序，核对 SHA-256 校验和，然后放到 `~/.local/bin`，不会使用 `sudo`。用 `--to <目录>` 可以指定其他目录。也可以从[发布页](https://github.com/ChassisOne/dcforge/releases)下载压缩包，与 `SHA256SUMS` 核对后，把 `dcforge` 复制到 `PATH` 中的目录。

**从源码安装**，需要 Rust 1.81 或更新版本以及 C 编译器：

```sh
cargo install --locked --git https://github.com/ChassisOne/dcforge --bin dcforge
```

### 用 `devcontainer` 这个名字

调用 `devcontainer` 的脚本和工具也可以改用 dcforge。`sh install.sh --with-devcontainer` 会用这个名字添加一个链接。脚本不会覆盖已有的其他 `devcontainer`；如果 `PATH` 中已经有一个，会给出提示。

为了能替代官方 CLI，`--version` 显示的是 dcforge 所对应的官方版本 0.93.0。dcforge 自己的版本在 `dcforge --help` 的最后一行。

## 快速开始

如果项目还没有开发容器，先在项目目录中用[模板](https://containers.dev/templates)创建一个：

```sh
dcforge templates apply --template-id ghcr.io/devcontainers/templates/javascript-node
```

然后：

```sh
dcforge up                      # 创建容器，或重新启动已有的容器
dcforge exec node --version     # 在容器里运行命令
dcforge shell                   # 与 up 相同，然后打开 shell
dcforge port-forward 3000       # 在本机访问容器的 3000 端口
dcforge stop                    # 停止容器
dcforge down                    # 删除容器，项目文件会保留
```

这些命令默认使用当前目录，也可以用 `--workspace-folder` 指定。结果以 JSON 输出到 stdout，日志输出到 stderr。[使用指南](docs/guide.md)（英文）介绍了更多内容：配置、Features、Compose、Podman、端口、worktree、密钥和命令补全。

## 给 coding agent 用的任务环境

`dcforge task` 为每个目录（通常是每个任务一个 Git worktree）创建一份独立的环境。多个环境可以同时运行，端口、数据库和容器名互不冲突：

```sh
cd ../app-fix-login             # 仓库的一个 worktree
dcforge task up                 # 创建或启动这个目录的环境
dcforge task exec -- npm test   # 在环境里运行命令，已暂停时会自动恢复
dcforge task ports              # 查看端口在本机的位置
dcforge task pause              # 停止容器
dcforge task rm                 # 删除容器、卷、网络和镜像，不删目录
dcforge task list               # 列出所有目录的环境
dcforge task gc                 # 清理目录已删除的环境，以及停了一周的环境
```

- **端口**：配置里的端口会发布到 `127.0.0.1` 的随机端口，用 `task ports` 查看。
- **卷**：每个任务有自己的卷。想让所有任务共享的缓存，写进 `customizations.dcforge.sharedVolumes`。
- **写死的名字**：`container_name`、卷和网络的 `name:`、`runArgs` 里的 `--name` 会换成每个任务自己的名字。服务之间仍然可以用原来的 `container_name` 互相访问。
- 仓库 `.git` 里的 hooks 和配置在容器里是只读的。`git submodule init`、`update`、`sync`，`git gc`，以及 `git worktree add`、`prune`、`move` 请在主机上运行。

Claude Code 和 Codex 可以自动使用这些环境，由 Orca 启动时也一样。agent 仍然在本机运行，它的 shell 命令在所在 worktree 的容器里执行：

```sh
dcforge integrate claude        # 每个仓库运行一次，也可以是 codex 或 orca
dcforge doctor                  # 检查是否一切正常
dcforge task run -- claude      # 或者只用于这一次会话，不改设置
```

- `integrate` 会列出它改的每一项设置，`--remove` 可以撤销。`--shared` 会在仓库里加入给团队用的文件。
- `gh`、`git push` 等需要你的登录信息的命令在本机执行。
- Codex 需要你信任一次 hook。在那之前，它的命令在本机执行。
- 环境只会用你认可过的配置自动启动：在终端里亲自运行 `dcforge task up` 或 `integrate`，就表示认可。

它隔离的是端口、数据库、服务和工具链，**不是安全边界**，挡不住恶意的 agent：容器里专门针对 dcforge 的程序，能[借 Git 在主机上运行命令](docs/guide.md#git)。在主机上运行 agent 改过的内容之前，请先审查。

Docker Compose 配置需要 Docker Compose 2.24.4 或更高版本，也可以接 Podman 的 socket；不支持 podman-compose。其他命令没有这个要求。详细说明见使用指南（英文）中的[任务环境](docs/guide.md#task-environments)和 [coding agent](docs/guide.md#coding-agents)。

## 兼容性

参照的是官方 CLI 0.93.0。

| | |
|---|---|
| 命令 `up`、`build`、`exec`、`set-up`、`run-user-commands`、`read-configuration`、`outdated`、`upgrade`，以及全部 `features` 和 `templates` 命令 | 支持 |
| 基于镜像、Dockerfile 或 Docker Compose 的配置，以及来自 OCI 仓库、压缩包和本地目录的 Features | 支持 |
| 生命周期命令、变量、`mounts`、`forwardPorts`、镜像元数据、锁文件、dotfiles、密钥 | 支持 |
| Linux x86_64 上的 Docker | 支持，所有测试都在这里运行 |
| macOS 和 arm64 上的 Docker | 支持，已在 Apple 芯片的 Mac 上使用 colima 测试，未测试 Docker Desktop |
| Linux 上的 Podman | 支持，区别见 [Podman](docs/compatibility.md#podman) |
| `--gpu-availability` | 部分支持：已实现，但没有用 GPU 测试过 |
| `hostRequirements` | 部分支持：会出现在输出中，但不强制检查，与官方 CLI 相同 |
| Windows | 不支持。Linux 版本在 WSL 2 中应该可以运行，但没有测试过 |

[兼容性文档](docs/compatibility.md)（英文）列出了所有选项和属性、这里修复的官方 CLI 的问题，以及所有已知差异。

## 常见问题

**它会替代 VS Code 里的 CLI 吗？**不会。Dev Containers 扩展自带一份官方 CLI，也没有改用其他 CLI 的设置。你可以在终端里同时使用 dcforge。

**可以在同一个项目里同时使用两者吗？**可以。两者用相同的标签查找容器，所以一方可以使用另一方创建的容器。已知的唯一例外是使用 podman-compose 且项目名包含 `-` 或 `_` 的情况。

**能与 Dev Containers 的 GitHub Action 或其他工具配合吗？**运行 `devcontainer` 并读取其 JSON 的工具应该可以，因为测试比较的正是这些内容。但还没有测试过任何这类集成。

**会用到我的镜像仓库登录信息吗？**会，使用 `docker login` 保存的登录信息，包括凭据助手，而且只会发送给对应的仓库。见[安全](docs/guide.md#security)。

**有些功能在官方 CLI 里正常，在这里不正常。**这是 bug，请附上配置[提交报告](https://github.com/ChassisOne/dcforge/issues/new/choose)。

## 参与贡献

最有帮助的是附带简单配置的问题报告。[CONTRIBUTING.md](CONTRIBUTING.md) 说明如何构建和测试，[架构文档](docs/architecture.md)说明代码结构（均为英文）。安全问题请见 [SECURITY.md](SECURITY.md)。

## 许可证与致谢

[MIT](LICENSE)。大部分代码移植自 [Dev Containers CLI](https://github.com/devcontainers/cli)，版权归 Microsoft Corporation 所有，同样采用 MIT 许可证。感谢其作者提供了规范、CLI 以及本项目也能运行的测试。程序中所有内容的许可证见每个发布压缩包里的 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

Docker、Podman、Visual Studio Code 等名称是其所有者的商标，这里仅用于说明 dcforge 可以与什么配合使用。
