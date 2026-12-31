"""`task`: an environment of its own for each workspace folder."""

import contextlib
import json
import os
import pty
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

from run import Result, Skip
from worktree_tests import repository, state

TASK = "dev.dcforge.task"


def folder(t, name):
    """Another workspace folder of the test."""
    path = os.path.join(t.folder, name, os.path.basename(t.ws))
    t.workspaces.append(path)
    return path


def both(t, configure):
    """Two workspace folders with the same configuration, which are written by `configure`."""
    first, second = t.ws, folder(t, "other")
    for t.ws in [second, first]:
        os.makedirs(t.ws, exist_ok=True)
        configure()
    return first, second


def labels(details):
    return details["Config"]["Labels"]


def test_task_up_labels_and_json(t):
    t.image()
    up = t.cli("task up").ok().json
    real = os.path.realpath(t.ws)
    assert up["outcome"] == "success" and len(up["taskId"]) == 12, up
    name = os.path.basename(real)
    assert up["name"] == f"{name}/{name}" and up["workspaceFolder"] == real, up
    assert up["remoteWorkspaceFolder"] == real and up["ports"] == [], up
    assert "composeProjectName" not in up, up
    found = labels(t.inspect(up["containerId"]))
    config = f"{real}/.devcontainer/devcontainer.json"
    expected = {TASK: up["taskId"], "devcontainer.local_folder": real, "devcontainer.config_file": config,
                f"{TASK}.schema": "2", f"{TASK}.workspace": real, f"{TASK}.config": config, f"{TASK}.repo": name}
    assert {k: found.get(k) for k in expected} == expected, found
    assert t.cli("task up").ok().json["containerId"] == up["containerId"]
    # Also by its ID, and through a link.
    assert t.cli("task up", "--task", up["taskId"], ws=False).ok().json == up
    link = os.path.join(t.folder, "link")
    os.symlink(t.ws, link)
    assert t.cli("task up", ws=link).ok().json == up
    unknown = t.cli("task up", "--task", "0123456789ab", ws=False)
    assert unknown.code == 1 and unknown.json["outcome"] == "error" and "0123456789ab" in unknown.err, unknown.err


def test_task_host_commands_label(t):
    """What runs on the host is fixed when the container is created."""
    name = "dev.dcforge.hostCommands"
    for configure in [t.image, t.compose]:
        configure(customizations={"dcforge": {"hostCommands": ["gh", "it's $1"]}})
        up = t.cli("task up").ok().json
        assert json.loads(labels(t.inspect(up["containerId"]))[name]) == ["gh", "it's $1"]
        t.cli("task rm").ok()


def test_task_up_errors(t):
    result = t.cli("task up")
    assert result.code == 1 and "not found" in result.json["message"], result.out
    t.image(image="dcforge-x-none/none:none")
    result = t.cli("task up")
    assert result.code == 1 and result.json["outcome"] == "error", result.out


def check_project_names(t, first, second, shared):
    ups = [t.cli("task up", ws=ws).ok() for ws in [first, second]]
    names = [up.json["composeProjectName"] for up in ups]
    assert names[0] != names[1] and shared not in names, names
    for up in ups:
        assert f"instead of '{shared}'" in up.err, up.err
        details = t.inspect(up.json["containerId"])
        assert details["State"]["Status"] == "running"
        assert labels(details)["com.docker.compose.project"] == up.json["composeProjectName"]
        assert labels(details)[TASK] == up.json["taskId"]


def test_task_up_compose_project_names(t):
    shared = f"dcforge-x-{t.name}-fixed"
    file = f"dcforge-x-{t.name}-c/compose.yml"

    def configure():
        t.compose(top={"name": shared}, dockerComposeFile=file)
        os.makedirs(os.path.dirname(f"{t.ws}/.devcontainer/{file}"), exist_ok=True)
        os.rename(f"{t.ws}/.devcontainer/compose.yml", f"{t.ws}/.devcontainer/{file}")

    check_project_names(t, *both(t, configure), shared)


def test_task_up_env_project_name(t):
    shared = f"dcforge-x-{t.name}-env"

    def configure():
        t.compose()
        t.write({".env": f"COMPOSE_PROJECT_NAME={shared}\n"})

    check_project_names(t, *both(t, configure), shared)


def test_task_up_folder_project_name(t):
    check_project_names(t, *both(t, t.compose), f"x-{t.name}_devcontainer")


def test_task_same_path(t):
    """The container has the workspace at the path of the host, and where the configuration has it."""
    command = "pwd > cwd && echo ${containerWorkspaceFolder} > variable"
    for configure, old in [(t.image, f"/workspaces/{os.path.basename(t.ws)}"), (t.compose, "/w")]:
        configure(postCreateCommand=command)
        t.write({"file": "x"})
        up = t.cli("task up").ok().json
        real = os.path.realpath(t.ws)
        assert up["remoteWorkspaceFolder"] == real, up
        assert t.cli("task exec", "--", "pwd").ok().out == f"{real}\n"
        assert task_exec(t, t.ws, f"cat {old}/file {old}/cwd {old}/variable") == f"x{real}\n{real}"
        t.cli("task rm").ok()


def test_task_same_path_node_modules(t):
    """What is mounted in the workspace is at both paths, also volumes without a name."""
    old = f"/workspaces/{os.path.basename(t.ws)}"
    mounts = [f"source=a,target={old}/a,type=volume", "source=b,target=${containerWorkspaceFolder}/b,type=volume"]
    volumes = ["..:/w", "vol-a:/w/a", "/w/b", {"type": "bind", "source": "..", "target": "/w/c", "read_only": True}]
    for configure, old in [(lambda: t.image(mounts=mounts), old),
                           (lambda: t.compose(app={"volumes": volumes}, top={"volumes": {"vol-a": None}}), "/w")]:
        configure()
        t.cli("task up").ok()
        for name in ["a", "b"]:
            assert task_exec(t, t.ws, f"echo {name} > {old}/{name}/x && cat {name}/x") == name
            assert os.listdir(f"{t.ws}/{name}") == []
        if old == "/w":
            assert t.cli("task exec", "--", "touch", "c/x").code != 0
        t.cli("task rm").ok()


def test_task_same_path_submodule(t):
    submodule_case(t)
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    task_exec(t, t.ws, f"{TASK_GIT} submodule status && {TASK_GIT} -C sm status")


def test_task_old_schema(t):
    t.image()
    up = t.cli("task up").ok().json
    found = labels(t.inspect(up["containerId"]))
    t.docker("rm", "-f", up["containerId"])
    found = {k: v for k, v in found.items() if k.startswith((TASK, "devcontainer.", "dcforge."))}
    found = {**found, f"{TASK}.schema": "1"}
    args = [a for k, v in found.items() for a in ["--label", f"{k}={v}"]]
    old = t.docker("run", "-d", *args, t.base, "sleep", "600")
    for command in [["up"], ["exec", "--", "true"], ["shell", "--", "true"], ["resume"], ["ports"]]:
        result = t.cli(f"task {command[0]}", *command[1:])
        assert result.code == 1 and "Run 'dcforge task rm' and then 'dcforge task up'" in result.err, vars(result)
    assert up["taskId"] in t.cli("task list", ws=False).ok().out
    t.cli("task pause").ok()
    t.cli("task rm").ok()
    assert old not in t.docker("ps", "-aq", "--no-trunc")
    t.cli("task up").ok()


def start(t, *args, **kwargs):
    """A command that runs in the background."""
    return subprocess.Popen(t.args(*args, **kwargs), env=t.env, text=True, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)


def test_task_up_concurrent_single_instance(t):
    t.image()
    results = [process.communicate(timeout=120) for process in [start(t, "task up"), start(t, "task up")]]
    ids = {json.loads(out)["containerId"] for out, _ in results}
    task = json.loads(results[0][0])["taskId"]
    assert ids == set(t.docker("ps", "-aq", "--no-trunc", "--filter", f"label={TASK}={task}").split()), results
    assert len(ids) == 1


def test_task_up_lock_released_after_kill(t):
    t.image(initializeCommand="sh -c 'test -f .slow && sleep 60 || true'")
    t.write({".slow": ""})
    process = start(t, "task up")
    time.sleep(2)
    assert process.poll() is None
    process.kill()
    process.wait()
    os.remove(f"{t.ws}/.slow")
    try:
        t.cli("task up", timeout=60).ok()
    finally:
        with contextlib.suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)  # The command.


def test_task_up_two_configurations(t):
    """One folder can have an environment for each of its configurations, with images of their own."""
    t.write({".devcontainer/Dockerfile": f"FROM {t.base}\nRUN echo one > /which\n",
             ".devcontainer/b/Dockerfile": f"FROM {t.base}\nRUN echo two > /which\n",
             ".devcontainer/b/devcontainer.json": {"build": {"dockerfile": "Dockerfile"}}})
    t.image(image=None, build={"dockerfile": "Dockerfile"})
    other = ["--config", f"{t.ws}/.devcontainer/b/devcontainer.json"]
    processes = [start(t, "task up"), start(t, "task up", *other)]
    ups = [json.loads(process.communicate(timeout=120)[0]) for process in processes]
    for up, which in zip(ups, ["one", "two"]):
        assert t.docker("exec", up["containerId"], "cat", "/which") == which
        image = t.docker("inspect", "--format", "{{.Config.Image}}", up["containerId"])
        found = labels(json.loads(t.docker("image", "inspect", image))[0])
        # Containers inherit these.
        assert found[TASK] == up["taskId"] and f"{TASK}.workspace" not in found, found


def test_task_up_keeps_lockfile(t):
    """The lockfile would be part of the changes of the task."""
    t.write({".devcontainer/f/devcontainer-feature.json": {"id": "f", "version": "1.0.0", "name": "f"},
             ".devcontainer/f/install.sh": "echo yes > /feature\n"})
    t.image(features={"./f": {}})
    up = t.cli("task up").ok().json
    assert t.docker("exec", up["containerId"], "cat", "/feature") == "yes"
    assert sorted(os.listdir(f"{t.ws}/.devcontainer")) == ["devcontainer.json", "f"]


def linux_docker(t):
    if sys.platform != "linux" or t.podman:
        raise Skip("only for Docker on Linux")


def check_uid(t):
    t.cli("task up").ok()
    container = t.containers()[0]["Id"]
    where = json.loads(t.cli("task up").ok().out)["remoteWorkspaceFolder"]
    script = ["exec", "-u", "dev", "-w", where, container, "sh", "-c"]
    t.docker(*script, "touch from_container")
    path = f"{t.ws}/from_container"
    with open(path, "a") as f:
        f.write("host\n")
    assert os.stat(path).st_uid == os.getuid()
    t.write({"from_host": "host\n"})
    t.docker(*script, "echo container >> from_host")
    with open(f"{t.ws}/from_host") as f:
        assert f.read() == "host\ncontainer\n"


def test_task_uid_both_sides(t):
    linux_docker(t)
    t.image(remoteUser="dev")
    check_uid(t)


def test_task_uid_both_sides_compose(t):
    linux_docker(t)
    t.compose(remoteUser="dev")
    check_uid(t)


def status(t, container):
    return t.inspect(container)["State"]["Status"]


def test_task_exec_auto_resume(t):
    t.image()
    up = t.cli("task up").ok().json
    paused = t.cli("task pause").ok().json
    assert paused == {"outcome": "success", "taskId": up["taskId"], "containerIds": [up["containerId"]]}, paused
    assert status(t, up["containerId"]) == "exited"
    result = t.cli("task exec", "--", "sh", "-c", "echo hi").ok()
    assert result.out == "hi\n", result.out
    assert f"Resuming task {up['name']}." in result.err, result.err
    assert status(t, up["containerId"]) == "running"
    result = t.cli("task exec", "--", "sh", "-c", "exit 7")
    assert result.code == 7 and "Resuming" not in result.err, result.err


def test_task_exec_resume_keeps_input(t):
    t.image(postStartCommand="cat > /dev/null")
    t.cli("task up").ok()
    t.cli("task pause").ok()
    assert t.cli("task exec", "--", "cat", stdin="typed").ok().out == "typed"


def test_task_exec_without_environment(t):
    t.image()
    for command in [["task exec", "--", "true"], ["task shell", "--", "true"], ["task resume"]]:
        result = t.cli(*command)
        assert result.code == 1 and "Run 'dcforge task up' first" in result.err, result.err
    # Without anything to pause.
    assert t.cli("task pause").ok().json["containerIds"] == []
    # An environment of the old commands is not the task's.
    old = t.cli("up").ok().json["containerId"]
    assert t.cli("task exec", "--", "true").code == 1
    assert t.cli("task pause").ok().json["containerIds"] == [] and status(t, old) == "running"


def test_task_pause_resume_compose(t):
    t.compose(services={"db": {"image": t.base, "command": "sleep 600", "labels": {"dcforge.test": "1"}}})
    up = t.cli("task up").ok().json

    def running():
        return t.docker("ps", "-q", "--filter", f"label=com.docker.compose.project={up['composeProjectName']}").split()

    assert len(running()) == 2
    started = time.time()
    paused = t.cli("task pause").ok().json
    assert time.time() - started < 6  # `sleep` ignores SIGTERM, and Docker would wait for 10 s.
    assert paused["composeProjectName"] == up["composeProjectName"] and len(paused["containerIds"]) == 2, paused
    assert running() == []
    assert t.cli("task resume").ok().json == up
    assert len(running()) == 2


def test_task_pause_lets_services_end(t):
    command = "trap 'sleep 1; echo ended; exit 0' TERM; while :; do sleep 0.1; done"
    service = {"image": t.base, "command": ["sh", "-c", command], "labels": {"dcforge.test": "1"}}
    # The init process has no handler for signals either, but waits for them.
    t.compose(services={"db": service, "init": {**service, "init": True}})
    up = t.cli("task up").ok().json
    t.cli("task pause").ok()
    for name in ["db", "init"]:
        assert "ended" in t.docker("logs", f"{up['composeProjectName']}-{name}-1"), name


def test_task_pause_only_own(t):
    t.image()
    up = t.cli("task up").ok().json
    # As if it was started from an image of the task, whose label it has then.
    other = t.docker("run", "-d", "--name", f"dcforge-x-{t.name}", "--label", "dcforge.test=1",
                     "--label", f"{TASK}={up['taskId']}", "--label", f"test={t.folder}", t.base, "sleep", "600").strip()
    assert t.cli("task pause").ok().json["containerIds"] == [up["containerId"]]
    assert status(t, other) == "running"


def test_task_shell_command(t):
    t.image()
    up = t.cli("task up").ok().json
    assert t.cli("task shell", "--", "sh", "-c", "echo $PWD").ok().out == up["remoteWorkspaceFolder"] + "\n"
    assert t.cli("task shell", stdin="echo $((40 + 2))\n").ok().out == "42\n"


def test_task_ports_two_worktrees(t):
    def check(configure, expected):
        used = []
        for ws in both(t, configure):
            up = t.cli("task up", ws=ws).ok().json
            ports = t.cli("task ports", ws=ws).ok().json
            assert ports == {"outcome": "success", "taskId": up["taskId"], "ports": up["ports"]}, ports
            found = [(p.get("service"), p["containerPort"], p["protocol"]) for p in up["ports"]]
            assert found == expected and all(p["hostIp"] == "127.0.0.1" for p in up["ports"]), up
            used += [p["hostPort"] for p in up["ports"]]
        assert len(set(used)) == 2 * len(expected), used

    check(lambda: t.image(appPort=[8080], runArgs=["-p", "9000:9000"]), [(None, 8080, "tcp"), (None, 9000, "tcp")])
    db = {"image": t.base, "command": "sleep 600", "ports": ["5432:80"], "labels": {"dcforge.test": "1"}}
    # Another configuration file, so also another task.
    for t.ws in [folder(t, "third"), folder(t, "fourth")]:
        t.compose(services={"db": db})
    first, second = [folder(t, name) for name in ["third", "fourth"]]
    ups = [t.cli("task up", ws=ws).ok().json for ws in [first, second]]
    ports = [up["ports"] for up in ups]
    assert all(len(p) == 1 and p[0]["service"] == "db" and p[0]["containerPort"] == 80 for p in ports), ports
    assert ports[0][0]["hostPort"] != ports[1][0]["hostPort"] and ports[0][0]["hostIp"] == "127.0.0.1", ports
    # The files are restored then, and the ports stay local.
    t.cli("task pause", ws=first).ok()
    again = t.cli("task resume", ws=first).ok().json
    assert again["containerId"] == ups[0]["containerId"] and again["ports"][0]["hostIp"] == "127.0.0.1", again


def test_task_ports_old_up_unchanged(t):
    with contextlib.closing(socket.socket()) as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    t.image(appPort=[port])
    container = t.cli("up").ok().json["containerId"]
    bindings = t.inspect(container)["HostConfig"]["PortBindings"]
    assert bindings == {f"{port}/tcp": [{"HostIp": "127.0.0.1", "HostPort": str(port)}]}, bindings


def test_task_compose_too_old(t):
    t.compose()
    fake = os.path.join(t.folder, "docker")

    def check(version, name, *expected):
        script = f"""#!/bin/sh
if [ "$1" = compose ]; then
  [ "$*" = "compose version --short" ] && echo {version} && exit
  [ "$*" = "compose version" ] && echo "{name} version {version}" && exit
  exit 1
fi
exec {shlex.quote(shutil.which(t.options.docker_path))} "$@"
"""
        t.write({fake: script})
        os.chmod(fake, 0o755)
        result = t.cli("task up", "--docker-path", fake)
        assert result.code == 1 and all(text in result.err for text in expected), result.err
        assert t.docker("ps", "-aq", "--filter", f"label=devcontainer.local_folder={os.path.realpath(t.ws)}") == ""

    check("2.20.0", "Docker Compose", "Docker Compose 2.24.4 or later", "Found 2.20.0")
    check("1.0.6", "podman-compose", "podman-compose is not supported", "Found podman-compose")


def up_both(t, configure):
    """Two tasks with the same configuration: their folders and results."""
    folders = both(t, configure)
    return folders, [t.cli("task up", ws=ws).ok() for ws in folders]


def service_container(t, up, service):
    project = up.json["composeProjectName"]
    filters = ["--filter", f"label=com.docker.compose.project={project}", "--filter", f"label=com.docker.compose.service={service}"]
    return t.inspect(t.docker("ps", "-aq", *filters))


def volumes(t, *filters):
    return set(t.docker("volume", "ls", "--format", "{{.Name}}", *[a for f in filters for a in ["--filter", f]]).split())


def networks(t, *filters):
    return set(t.docker("network", "ls", "--format", "{{.Name}}", *[a for f in filters for a in ["--filter", f]]).split())


def task_exec(t, ws, script):
    return t.cli("task exec", "--", "sh", "-c", script, ws=ws).ok().out.strip()


def sleeper(t, **config):
    return {"image": t.base, "command": "sleep 600", "labels": {"dcforge.test": "1"}, **config}


def needs_compose_build(t):
    """Newer versions of Docker Compose only build images with this plugin."""
    if t.sh(t.options.docker_path, "buildx", "version").code:
        raise Skip("needs Docker's buildx plugin")


def short_image(name):
    """Podman adds the registry to names of local images."""
    return name.removeprefix("localhost/").removeprefix("docker.io/library/")


def test_task_volumes_isolated(t):
    shared = f"dcforge-x-{t.name}-shared"
    (first, second), ups = up_both(t, lambda: t.image(
        mounts=["source=cache,target=/cache,type=volume", f"source={shared},target=/shared,type=volume"],
        customizations={"dcforge": {"sharedVolumes": [shared]}}))
    task_exec(t, first, "echo A > /cache/v; echo A > /shared/v")
    assert task_exec(t, second, "cat /cache/v 2>/dev/null; cat /shared/v; echo B > /shared/w") == "A"
    assert task_exec(t, first, "cat /shared/w") == "B"
    for up in ups:
        task = up.json["taskId"]
        assert volumes(t, f"label={TASK}={task}") == {f"dcforge-{task}-cache"}
    details = json.loads(t.docker("volume", "inspect", shared))[0]
    assert not details["Labels"], details


def test_task_compose_resources_labelled(t):
    needs_compose_build(t)
    shared, plain = f"dcforge-x-{t.name}-shared", f"dcforge-x-{t.name}-plain"
    # Not `dockerfile_inline`: that needs BuildKit, which `podman compose` turns off.
    t.write({".devcontainer/db.Dockerfile": f"FROM {t.base}\n"})
    db = sleeper(t, build={"context": ".", "dockerfile": "db.Dockerfile"}, volumes=["pgdata:/data", "npm:/npm"])
    db.pop("image")
    t.compose(services={"db": db}, top={"volumes": {"pgdata": None, "npm": {"name": shared, "labels": {"a": "b"}}}},
              mounts=["source=extra,target=/extra,type=volume", f"source={plain},target=/plain,type=volume"],
              customizations={"dcforge": {"sharedVolumes": [shared, plain]}})
    up = t.cli("task up").ok()
    task, project = up.json["taskId"], up.json["composeProjectName"]
    for service in ["app", "db"]:
        found = labels(service_container(t, up, service))
        assert found[TASK] == task and found[f"{TASK}.workspace"] == os.path.realpath(t.ws), found
    assert volumes(t, f"label={TASK}={task}") == {f"{project}_pgdata", f"{project}_extra"}
    assert networks(t, f"label={TASK}={task}") == {f"{project}_default"}
    for name in [shared, plain]:
        details = json.loads(t.docker("volume", "inspect", name))[0]
        assert not details["Labels"], details
    images = t.docker("images", "--format", "{{.Repository}}", "--filter", f"label={TASK}={task}").split()
    assert f"{project}-db" in map(short_image, images), images


def address(t, up, service):
    """The IP address of a service in the network of the project."""
    details = service_container(t, up, service)
    (network,) = details["NetworkSettings"]["Networks"].values()
    return network["IPAddress"]


def test_task_fixed_container_name(t):
    old = f"dcforge-x-{t.name}-db"
    folders, ups = up_both(t, lambda: t.compose(services={"db": sleeper(t, container_name=old)}))
    found = [task_exec(t, ws, f"getent hosts {old}").split()[0] for ws in folders]
    assert found == [address(t, up, "db") for up in ups] and found[0] != found[1], found


def test_task_fixed_volume_name(t):
    old = f"dcforge-x-{t.name}-data"

    def configure():
        t.compose(services={"db": sleeper(t, volumes=["data:/data"])}, app={"volumes": ["..:/w", "data:/data"]},
                  top={"volumes": {"data": {"name": old}}})

    (first, second), ups = up_both(t, configure)
    task_exec(t, first, "echo A > /data/v")
    assert task_exec(t, second, "ls /data") == ""
    assert {v for v in volumes(t) if v.endswith(old)} == {f"dcforge-{up.json['taskId']}-{old}" for up in ups}
    t.cli("task rm", ws=first).ok()
    assert {v for v in volumes(t) if v.endswith(old)} == {f"dcforge-{ups[1].json['taskId']}-{old}"}
    assert service_container(t, ups[1], "db")["State"]["Status"] == "running"


def test_task_fixed_network_name(t):
    old = f"dcforge-x-{t.name}-net"
    folders, ups = up_both(t, lambda: t.compose(services={"db": sleeper(t)}, top={"networks": {"default": {"name": old}}}))
    for ws, up in zip(folders, ups):
        assert task_exec(t, ws, "getent hosts db").split()[0] == address(t, up, "db")
    assert {n for n in networks(t) if n.endswith(old)} == {f"dcforge-{up.json['taskId']}-{old}" for up in ups}


def test_task_fixed_image_name(t):
    needs_compose_build(t)
    old = f"dcforge-x-{t.name}-image"

    def configure():
        content = "first" if t.ws.endswith(f"dcforge-x-{t.name}/x-{t.name}") else "second"
        t.write({".devcontainer/Dockerfile": f"FROM {t.base}\nRUN echo {content} > /content\n"})
        app = {"build": ".", "image": f"{old}:dev"}
        t.compose(app=app, services={"worker": sleeper(t, image=f"{old}:dev", pull_policy="never")})

    folders, ups = up_both(t, configure)
    for ws, up, content in zip(folders, ups, ["first", "second"]):
        assert task_exec(t, ws, "cat /content") == content
        worker = service_container(t, up, "worker")
        image = worker["Config"]["Image"]
        assert short_image(image) == f"{old}-{up.json['taskId'][:8]}:dev", image
        assert t.docker("exec", worker["Id"], "cat", "/content") == content
        # Also with the file that was generated for it.
        t.cli("task pause", ws=ws).ok()
        assert t.cli("task resume", ws=ws).ok().json["containerId"] == up.json["containerId"]
    assert t.docker("images", "-q", f"{old}:dev") == ""


def test_task_run_args_name(t):
    name, volume = f"dcforge-x-{t.name}-c", f"dcforge-x-{t.name}-vol"
    folders, ups = up_both(t, lambda: t.image(runArgs=["--name", name, "-v", f"{volume}:/v"]))
    names = [t.inspect(up.json["containerId"])["Name"].removeprefix("/") for up in ups]
    assert names[0] != names[1] and all(n.startswith(f"{name}-") for n in names), names
    for up in ups:
        task = up.json["taskId"]
        assert "instead of" in up.err, up.err
        assert volumes(t, f"label={TASK}={task}") == {f"dcforge-{task}-{volume}"}
    assert volume not in volumes(t)
    # Existing volumes stay as they are.
    assert t.cli("task up", ws=folders[0]).ok().json == ups[0].json


HOST_GIT = ["-c", "user.name=dcforge-test", "-c", "user.email=test@example.invalid", "-c", "safe.directory=*"]
# The containers of some tests run as another user than the owner on the host.
TASK_GIT = "git " + " ".join(f"'{a}'" if "*" in a else a for a in HOST_GIT)


def check_read_only(t, *paths):
    for path in paths:
        script = f"touch {path}" if path.endswith("/x") else f"echo >> {path}"
        result = t.cli("task exec", "--", "sh", "-c", script)
        assert result.code and "Read-only file system" in result.err + result.out, f"{script}: {result.code} {result.err}"


def git_folders(main):
    """The repository's `.git` and the data of the worktree `tree`, which have the same path in the container."""
    common = os.path.realpath(os.path.join(main, ".git"))
    return common, f"{common}/worktrees/tree"


def check_git_protected(t, configure):
    main = repository(t)
    other = os.path.join(t.folder, "other")
    t.sh("git", "-C", main, "worktree", "add", "-q", "-b", "other", other, check=True)
    configure()
    before = state(main)
    t.cli("task up").ok()
    common, own = git_folders(main)
    script = f"{TASK_GIT} status && {TASK_GIT} commit -q --allow-empty -m inside && {TASK_GIT} log -1 && {TASK_GIT} worktree list"
    out = task_exec(t, t.ws, script)
    assert "inside" in out and all(f"[{branch}]" in out for branch in ["side", "other"]), out
    assert "inside" in t.sh("git", *HOST_GIT, "-C", main, "log", "side", "--format=%s", check=True).out
    check_read_only(t, f"{common}/hooks/x", f"{common}/config", ".git", f"{common}/worktrees/other/x",
                    f"{common}/HEAD", f"{common}/index")
    assert task_exec(t, t.ws, "git config gc.auto; git config maintenance.auto") == "0\nfalse"
    check_read_only(t, f"{own}/commondir", f"{own}/gitdir")
    task_exec(t, t.ws, f"touch {own}/dcforge-x-probe && rm {own}/dcforge-x-probe")
    assert state(main) == before
    return common


def test_task_git_protected(t):
    common = check_git_protected(t, lambda: t.image(remoteUser="dev"))
    # Also worktrees that did not exist when the container was created.
    main = os.path.dirname(common)
    t.sh("git", "-C", main, "worktree", "add", "-q", "-b", "late", os.path.join(t.folder, "late"), check=True)
    task_exec(t, t.ws, f"ls {common}/worktrees/late/HEAD")
    check_read_only(t, f"{common}/worktrees/late/x")


def test_task_git_protected_compose(t):
    check_git_protected(t, lambda: t.compose(remoteUser="dev", app={"environment": {
        "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "a.b", "GIT_CONFIG_VALUE_0": "c"}}))
    assert task_exec(t, t.ws, "git config a.b") == "c"


def test_task_git_checked_fast(t):
    """Nothing is mounted again as long as the files stay the same."""
    needs_helper(t)
    repository(t)
    t.image()
    t.cli("task up").ok()
    t.cli("task exec", "true").ok()
    for _ in range(5):
        log = t.cli("task exec", "--log-level", "debug", "true").ok().err
        assert " run --rm" not in log and " inspect " in log, log


def test_task_git_main_checkout(t):
    main = repository(t)
    t.ws = main
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    task_exec(t, main, f"{TASK_GIT} commit -q --allow-empty -m inside && {TASK_GIT} switch -q -c new")
    check_read_only(t, ".git/hooks/x", ".git/config", ".git/worktrees/x")


REPLACED = "Git on this computer replaced"


def check_restored(t, change, *paths, rounds=1):
    """What runs in the container is not interrupted when the host replaces protected files."""
    sleep = task_exec(t, t.ws, "sleep 300 >/dev/null 2>&1 & echo $!")
    for i in range(rounds):
        change(i)
        assert REPLACED not in t.cli("task exec", "--", "true").ok().err
        time.sleep(2)
        check_read_only(t, *paths)
        task_exec(t, t.ws, f"kill -0 {sleep}")


def needs_helper(t):
    """Each container of rootless Podman has mounts that others can't change, so there is only the warning."""
    if t.podman and t.docker("info", "--format", "{{.Host.Security.Rootless}}") == "true":
        raise Skip("rootless Podman can't protect files again")


def test_task_git_restored_in_main(t):
    needs_helper(t)
    main = repository(t)
    t.ws = main
    t.image(remoteUser="dev")
    assert REPLACED not in t.cli("task up").ok().err
    check_restored(t, lambda i: on_host(main, t, "config", "a.b", str(i)), ".git/config", rounds=4)
    assert task_exec(t, main, f"{TASK_GIT} config a.b") == "3"
    # Git removes the folder with the last worktree.
    on_host(main, t, "worktree", "remove", "--force", os.path.join(t.folder, "tree"))
    assert not os.path.exists(f"{main}/.git/worktrees")
    check_restored(t, lambda _: None, ".git/worktrees/x")


def submodule_case(t):
    main = repository(t)
    source = os.path.join(t.folder, "source")
    t.sh("git", "init", "-q", source, check=True)
    on_host(source, t, "commit", "-q", "--allow-empty", "-m", "s")
    on_host(t.ws, t, "-c", "protocol.file.allow=always", "submodule", "--quiet", "add", source, "sm")
    on_host(t.ws, t, "commit", "-qm", "submodule")
    return main


def test_task_git_restored_submodule(t):
    needs_helper(t)
    main = submodule_case(t)
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    _, own = git_folders(main)
    check_restored(t, lambda _: on_host(f"{t.ws}/sm", t, "config", "a.b", "1"), f"{own}/modules/sm/config")


def replace_same(path):
    """Writes the file anew, like Git does."""
    shutil.copy(path, path + ".new")
    os.rename(path + ".new", path)


def test_task_git_restored_pointers(t):
    needs_helper(t)
    main = repository(t)
    on_host(main, t, "config", "extensions.worktreeConfig", "true")
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    _, own = git_folders(main)
    files = [".git", f"{own}/commondir", f"{own}/gitdir", f"{own}/config.worktree"]
    check_restored(t, lambda _: on_host(t.ws, t, "config", "--worktree", "a.b", "1"), *files)

    def replace(_):
        for path in files[:3]:
            replace_same(os.path.join(t.ws, path))

    check_restored(t, replace, *files)


def test_task_git_restore_tampered(t):
    """Neither programs of the container nor those of its image run with more rights."""
    needs_helper(t)
    main = repository(t)
    t.ws = main
    files = {name: f"#!/bin/busybox sh\n/bin/busybox grep CapEff /proc/self/status >> /ran\nexec /bin/busybox {name} \"$@\"\n"
             for name in ["sh", "mount", "nsenter"]}
    t.write({f".devcontainer/fake/{name}": script for name, script in files.items()})
    install = "COPY fake /fake\nRUN chmod 755 /fake/* && touch /ran && chmod 666 /ran && for d in /bin /usr/bin /usr/local/bin; do /bin/busybox mkdir -p $d; /bin/busybox cp -f /fake/* $d/; done"
    t.write({".devcontainer/Dockerfile": f"FROM {t.base}\nLABEL dcforge.test=1\n{install}\n",
             ".devcontainer/devcontainer.json": {"build": {"dockerfile": "Dockerfile"}, "runArgs": ["--label", "dcforge.test=1"]}})
    t.cli("task up").ok()
    check_restored(t, lambda _: on_host(main, t, "config", "a.b", "1"), ".git/config")
    caps = [int(line.split()[1], 16) for line in task_exec(t, main, "cat /ran").splitlines()]
    assert caps and not any(c >> 21 & 1 for c in caps), caps  # CAP_SYS_ADMIN


def test_task_git_restore_impossible(t):
    """Without the image for it, for example offline, everything else works."""
    main = repository(t)
    t.ws = main
    t.image(remoteUser="dev")
    fake = os.path.join(t.folder, "docker")
    docker = shlex.quote(shutil.which(t.options.docker_path))
    t.write({fake: f"#!/bin/sh\ncase \"$*\" in *library/debian@sha256*) exit 1;; esac\nexec {docker} \"$@\"\n"})
    os.chmod(fake, 0o755)
    own = ["--docker-path", fake]
    assert REPLACED not in t.cli("task up", *own).ok().err
    time.sleep(1.1)
    on_host(main, t, "config", "a.b", "1")
    for _ in range(2):
        result = t.cli("task exec", *own, "--", "echo", "ran").ok()
        assert result.out.strip() == "ran" and REPLACED in result.err and "/.git/config" in result.err, result.err
        assert "task pause" in result.err and "task resume" in result.err, result.err
    t.cli("task pause").ok()
    assert REPLACED not in t.cli("task resume").ok().err
    check_read_only(t, ".git/config")


def on_host(main, t, *args):
    return t.sh("git", *HOST_GIT, "-C", main, *args, check=True).out


def git_view_case(t):
    """A repository with a remote and a worktree, and the environment of the worktree."""
    main = repository(t)
    remote = os.path.join(t.folder, "remote.git")
    t.sh("git", "init", "-q", "--bare", remote, check=True)
    on_host(main, t, "remote", "add", "origin", remote)
    on_host(main, t, "push", "-q", "origin", "HEAD:refs/heads/feat")
    on_host(main, t, "fetch", "-q", "origin")
    on_host(main, t, "branch", "packed-old")
    on_host(main, t, "pack-refs", "--all")
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    return main


def test_task_git_view_survives_host(t):
    main = git_view_case(t)
    common, _ = git_folders(main)
    for args in [["config", "a.b", "c"], ["remote", "add", "r2", "/x"], ["push", "-qu", "origin", "HEAD"], ["pack-refs", "--all"],
                 ["gc", "-q"], ["fetch", "-q", "origin"]]:
        on_host(main, t, *args)
        time.sleep(1.2)  # macOS: The virtual machine caches files for a second.
        for script in [f"{TASK_GIT} config core.fsmonitor evil", f"echo x >> {common}/config", f"echo > /tmp/c; mv -f /tmp/c {common}/config",
                       f"touch {common}/hooks/pre-commit", f"echo x > {common}/commondir", f"touch {common}/config.worktree"]:
            result = t.cli("task exec", "--", "sh", "-c", script)
            assert result.code and ("ead-only" in result.err or "busy" in result.err or "could not lock" in result.err), f"{args} {script}: {result.err}"
        with open(f"{common}/config") as f:
            assert task_exec(t, t.ws, f"cat {common}/config") == f.read().strip()
    assert "evil" not in on_host(main, t, "config", "--list")


# What people and agents do every day.
DAILY = """status --porcelain
log --oneline -3
diff --stat
commit -q --allow-empty -m x
commit -q --amend --allow-empty -m y
branch b1
branch -D b1
branch -D packed-old
tag t1
tag -d t1
switch -q -c topic
commit -q --allow-empty -m topic
switch -q side
merge -q --no-ff -m m topic
switch -q -c pick HEAD~1
cherry-pick --allow-empty topic
switch -q -c reb HEAD~1
commit -q --allow-empty -m r
rebase -q topic
switch -q side
stash -q
stash pop -q
reset -q --hard HEAD
commit -q -m change file
revert --no-edit HEAD
pack-refs --all
worktree list
fetch -q origin""".split("\n")


def test_task_git_view_daily(t):
    main = git_view_case(t)
    lines = [f"{TASK_GIT} {line} > /dev/null || {{ echo 'failed: {line}'; exit 1; }}" for line in DAILY[:-1]]
    for name in ["stash -q", "-m change"]:
        lines.insert(next(i for i, line in enumerate(lines) if name in line), "echo changed >> file")
    result = t.cli("task exec", "--", "sh", "-c", "\n".join(lines))
    assert result.code == 0, result.out + result.err
    refs = task_exec(t, t.ws, f"{TASK_GIT} for-each-ref; {TASK_GIT} rev-parse HEAD")
    host = on_host(t.ws, t, "for-each-ref") + on_host(t.ws, t, "rev-parse", "HEAD")
    assert refs == host.strip() and "packed-old" not in refs, f"{refs}\n{host}"
    on_host(main, t, "fsck", "--no-dangling")


def test_task_git_view_remote_branch(t):
    git_view_case(t)
    task_exec(t, t.ws, f"{TASK_GIT} switch -q -c x origin/feat")
    assert on_host(t.ws, t, "branch", "--show-current").strip() == "x"


def test_task_git_view_worktree_remove(t):
    main = git_view_case(t)
    _, own = git_folders(main)
    assert os.path.isdir(f"{own}/dcforge")
    on_host(main, t, "worktree", "remove", "--force", t.ws)
    assert not os.path.exists(own)


def test_task_git_view_merge_from_host(t):
    git_view_case(t)
    for branch in ["one", "two"]:
        on_host(t.ws, t, "switch", "-q", "-c", branch, "side")
        t.write({"file": f"{branch}\n"})
        on_host(t.ws, t, "commit", "-qam", branch)
    assert t.sh("git", *HOST_GIT, "-C", t.ws, "merge", "one").code == 1
    time.sleep(1.2)
    task_exec(t, t.ws, f"echo both > file && {TASK_GIT} commit -qam merged")
    assert len(on_host(t.ws, t, "log", "-1", "--format=%P").split()) == 2


def test_task_git_worktree_config_later(t):
    """The host can turn on `extensions.worktreeConfig` while the environment runs."""
    main = repository(t)
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    on_host(main, t, "config", "extensions.worktreeConfig", "true")
    time.sleep(1.2)
    check_read_only(t, f"{git_folders(main)[1]}/config.worktree")


def test_task_git_prune_in_container(t):
    main = repository(t)
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    _, own = git_folders(main)
    before = sorted(os.listdir(own))
    assert "prunable" not in task_exec(t, t.ws, f"{TASK_GIT} worktree list --porcelain")
    t.cli("task exec", "--", "sh", "-c", f"{TASK_GIT} worktree prune --expire now")
    assert sorted(os.listdir(own)) == before
    assert "side" in task_exec(t, t.ws, f"{TASK_GIT} status")


def test_task_git_submodule_protected(t):
    main = submodule_case(t)
    # The files `.git` of submodules have relative paths, which are only valid at the same place.
    real = os.path.realpath(t.ws)
    t.image(remoteUser="dev", workspaceMount=f"source={real},target={real},type=bind", workspaceFolder=real)
    t.cli("task up").ok()
    _, own = git_folders(main)
    task_exec(t, t.ws, f"{TASK_GIT} submodule status && {TASK_GIT} -C sm commit -q --allow-empty -m y")
    check_read_only(t, f"{own}/modules/sm/hooks/x", f"{own}/modules/sm/config", "sm/.git")


def test_task_git_host_commit_after_container_commit(t):
    linux_docker(t)
    main = repository(t)
    t.image(remoteUser="dev")
    result = t.cli("task up").ok()
    assert "runs as root" not in result.err, result.err
    task_exec(t, t.ws, f"{TASK_GIT} commit -q --allow-empty -m inside")
    t.sh("git", *HOST_GIT, "-C", t.ws, "commit", "-q", "--allow-empty", "-m", "outside", check=True)
    assert t.sh("find", os.path.join(main, ".git"), "!", "-user", str(os.getuid()), check=True).out == ""


def test_task_git_root_warning(t):
    linux_docker(t)
    repository(t)
    t.image(remoteUser="root")
    assert "Git in the container runs as root" in t.cli("task up").ok().err


def test_worktree_old_up_not_protected(t):
    main = repository(t)
    t.image()
    details = t.inspect(t.cli("up").ok().json["containerId"])
    git = [m for m in details["Mounts"] if ".git" in m["Destination"]]
    assert [m["Source"].endswith(os.path.join(main, ".git")) and m["RW"] for m in git] == [True], git
    assert not [e for e in details["Config"]["Env"] if e.startswith("GIT_CONFIG")]


def own_docker(t):
    """Options for commands that would also find the tasks of others. Containers need the label of `case`."""
    path = os.path.join(t.folder, "own-docker")
    docker = shlex.quote(shutil.which(t.options.docker_path))
    own = shlex.quote(os.path.realpath(t.folder) + "/")
    t.write({path: f"""#!/bin/sh
[ "$1" = ps ] && exec {docker} "$@" --filter "label=dcforge.case={t.name}"
case "$1 $2" in "volume ls" | "network ls")
  # Those of the case's folders.
  for name in $({docker} "$@"); do
    case "$({docker} "$1" inspect "$name" --format '{{{{index .Labels "{TASK}.workspace"}}}}')" in {own}*) echo "$name";; esac
  done
  exit;;
esac
exec {docker} "$@"
"""})
    os.chmod(path, 0o755)
    return ["--docker-path", path]


def image_case(t, **config):
    run_args = config.pop("runArgs", [])
    t.image(runArgs=["--label", f"dcforge.case={t.name}", *run_args], **config)


def compose_case(t, db=None, **config):
    case = {"labels": {"dcforge.test": "1", "dcforge.case": t.name}}
    t.compose(services={"db": sleeper(t, **{**case, **(db or {})})}, app=case, **config)


def resources(t, task):
    """The names of everything that has the task's label."""
    found = {("container", n) for n in t.docker("ps", "-aq", "--filter", f"label={TASK}={task}").split()}
    found |= {("volume", v) for v in volumes(t, f"label={TASK}={task}")}
    found |= {("network", n) for n in networks(t, f"label={TASK}={task}")}
    return found | {("image", i) for i in t.docker("images", "-q", "--filter", f"label={TASK}={task}").split()}


def test_task_rm_only_own(t):
    (first, second), ups = up_both(t, lambda: compose_case(t, mounts=["source=cache,target=/cache,type=volume"], remoteUser="dev"))
    task, other = [up.json["taskId"] for up in ups]
    decoy, foreign, image = f"dcforge-{task}-decoy", f"dcforge-x-{t.name}-foreign", f"dcforge-x-{t.name}-own"
    try:
        t.docker("volume", "create", decoy)
        # From an image of the task, whose label it inherits.
        t.docker("build", "-t", f"vsc-x-{task}", "--label", f"{TASK}={task}", "-", stdin=f"FROM {t.base}\nRUN true\n")
        t.docker("build", "-t", image, "-", stdin=f"FROM vsc-x-{task}\nRUN echo > /x\n")
        t.docker("run", "-d", "--name", foreign, "--label", f"test={t.folder}", image, "sleep", "600")
        before = resources(t, other)
        kinds = {kind for kind, _ in resources(t, task)}
        assert {"container", "volume", "network", "image"} <= kinds, kinds
        result = t.cli("task rm", "--log-level", "debug", ws=first).ok()
        assert "--volumes" not in result.err and result.json["taskId"] == task, result.err
        removed = result.json["removed"]
        assert len(removed["containers"]) == 2 and len(removed["networks"]) == 1, removed
        assert removed["volumes"] == [f"{ups[0].json['composeProjectName']}_cache"], removed
        assert f"vsc-x-{task}:latest" in map(short_image, removed["images"]), removed
        assert resources(t, task) == {("container", t.docker("ps", "-aq", "--filter", f"name={foreign}")),
                                      ("image", t.docker("images", "-q", image))}
        assert status(t, foreign) == "running" and decoy in volumes(t)
        assert resources(t, other) == before
        assert t.cli("task exec", "--", "true", ws=second).ok()
        assert os.path.exists(f"{first}/.devcontainer/devcontainer.json")
        # Nothing is left to remove.
        assert t.cli("task rm", ws=first).ok().json["removed"] == {"containers": [], "volumes": [], "networks": [], "images": []}
    finally:
        t.docker("rm", "-f", foreign, check=False)
        t.docker("volume", "rm", decoy, check=False)
        t.docker("rmi", "-f", image, f"vsc-x-{task}", check=False)


def test_task_rm_refuses_foreign_project(t):
    compose_case(t)
    up = t.cli("task up").ok().json
    project = up["composeProjectName"]
    other = t.docker("run", "-d", "--label", "dcforge.test=1", "--label", f"com.docker.compose.project={project}",
                     "--label", f"devcontainer.local_folder={t.folder}/elsewhere", t.base, "sleep", "600")
    result = t.cli("task rm")
    assert result.code == 1 and "elsewhere" in result.err, result.err
    assert status(t, other) == "running" and status(t, up["containerId"]) == "running"


def test_task_list_json(t):
    (first, second), ups = up_both(t, lambda: image_case(t, appPort=[8080]))
    own = own_docker(t)
    shutil.rmtree(second)
    tasks = {task["taskId"]: task for task in t.cli("task list", "--json", *own, ws=False).ok().json["tasks"]}
    assert set(tasks) == {up.json["taskId"] for up in ups}, tasks
    for up, ws, exists in zip(ups, [first, second], [True, False]):
        task = tasks[up.json["taskId"]]
        assert task.pop("created").startswith("20")
        assert task == {"taskId": up.json["taskId"], "name": up.json["name"], "status": "running", "workspaceExists": exists,
                        "configFile": f"{os.path.realpath(ws)}/.devcontainer/devcontainer.json",
                        "workspaceFolder": os.path.realpath(ws), "ports": up.json["ports"]}, task
    table = t.cli("task list", *own, ws=False).ok().out.splitlines()
    assert table[0].split() == ["TASK", "NAME", "STATUS", "PORTS", "WORKSPACE"] and len(table) == 3, table
    assert [line.endswith(" (missing)") for line in sorted(table[1:], key=lambda l: "missing" in l)] == [False, True], table
    port = ups[0].json["ports"][0]["hostPort"]
    assert any(f"8080->127.0.0.1:{port}" in line for line in table), table


def test_task_rm_by_id_after_worktree_deleted(t):
    compose_case(t, mounts=["source=cache,target=/cache,type=volume"])
    task = t.cli("task up").ok().json["taskId"]
    shutil.rmtree(t.ws)
    assert t.cli("task pause", "--task", task, ws=False).ok().json["taskId"] == task
    t.cli("task rm", "--task", task, ws=False).ok()
    assert resources(t, task) == set()
    for unknown in [task, "x"]:
        result = t.cli("task rm", "--task", unknown, ws=False)
        assert result.code == 1 and "There is no task" in result.err, result.err


def test_task_empty_options(t):
    """An empty variable in a script must not remove the environment of the current folder."""
    t.image()
    up = t.cli("task up").ok().json
    for option in ["--task", "--workspace-folder", "--config"]:
        result = t.cli("task rm", option, "", ws=False, cwd=t.ws)
        assert result.code == 1 and f"--{option.strip('-')} is empty" in result.err, result.err
    assert status(t, up["containerId"]) == "running"
    assert t.cli("task rm", ws=False, cwd=t.ws).ok().json["removed"]["containers"] == [up["containerId"]]


def test_task_gc_missing_worktree(t):
    (first, second), ups = up_both(t, lambda: image_case(t, mounts=["source=cache,target=/cache,type=volume"]))
    own = own_docker(t)
    gone, kept = [up.json["taskId"] for up in ups]
    shutil.rmtree(first)
    before = resources(t, gone)
    expected = [{"taskId": gone, "name": ups[0].json["name"], "reason": "worktree-gone"}]
    result = t.cli("task gc", "--dry-run", *own, ws=False).ok().json
    assert result == {"outcome": "success", "dryRun": True, "removed": expected}, result
    assert resources(t, gone) == before
    result = t.cli("task gc", *own, ws=False).ok().json
    assert result == {"outcome": "success", "dryRun": False, "removed": expected}, result
    assert resources(t, gone) == set() and status(t, ups[1].json["containerId"]) == "running"
    t.cli("task pause", ws=second).ok()
    assert t.cli("task gc", *own, ws=False).ok().json["removed"] == []
    invalid = t.cli("task gc", "--stopped-days", "x", *own, ws=False)
    assert invalid.code == 1 and "stopped-days" in invalid.err, invalid.err
    result = t.cli("task gc", "--stopped-days", "0", *own, ws=False).ok().json
    assert [(r["taskId"], r["reason"]) for r in result["removed"]] == [(kept, "stopped")], result
    assert resources(t, kept) == set()


def test_task_without_containers(t):
    """What a failed `task up` left, or `docker rm`, is still known."""
    image_case(t, mounts=["source=cache,target=/cache,type=volume"], runArgs=["--network", "dcforge-x-none"])
    own = own_docker(t)
    assert t.cli("task up").code == 1
    listed = t.cli("task list", "--json", *own, ws=False).ok().json["tasks"]
    assert [(task["status"], task["workspaceFolder"]) for task in listed] == [("incomplete", os.path.realpath(t.ws))], listed
    task = listed[0]["taskId"]
    assert listed[0]["created"].startswith("20") and volumes(t, f"label={TASK}={task}") == {f"dcforge-{task}-cache"}
    assert "incomplete" in t.cli("task list", *own, ws=False).ok().out
    # A folder that exists could still need it.
    assert t.cli("task gc", "--stopped-days", "0", *own, ws=False).ok().json["removed"] == []
    shutil.rmtree(t.ws)
    removed = t.cli("task gc", *own, ws=False).ok().json["removed"]
    assert [(r["taskId"], r["reason"]) for r in removed] == [(task, "worktree-gone")], removed
    assert resources(t, task) == set()


def test_task_shared_compose_volume_survives(t):
    shared = f"dcforge-x-{t.name}-shared"
    (first, second), ups = up_both(t, lambda: compose_case(
        t, db={"volumes": ["cache:/cache"]}, top={"volumes": {"cache": {"name": shared}}},
        customizations={"dcforge": {"sharedVolumes": [shared]}}))
    own = own_docker(t)

    def in_db(up, *command):
        return t.docker("exec", service_container(t, up, "db")["Id"], *command)

    in_db(ups[0], "touch", "/cache/v")
    assert in_db(ups[1], "ls", "/cache") == "v"
    assert not json.loads(t.docker("volume", "inspect", shared))[0]["Labels"]
    t.cli("task rm", ws=first).ok()
    assert shared in volumes(t)
    shutil.rmtree(second)
    removed = t.cli("task gc", *own, ws=False).ok().json["removed"]
    assert [r["taskId"] for r in removed] == [ups[1].json["taskId"]], removed
    assert shared in volumes(t)


def test_task_rm_anonymous_volumes(t):
    compose_case(t, db={"volumes": ["/anon"]})
    up = t.cli("task up").ok()
    (mount,) = service_container(t, up, "db")["Mounts"]
    assert mount["Name"] in volumes(t)
    t.cli("task rm").ok()
    assert mount["Name"] not in volumes(t)


def test_task_unshared_folder_error(t):
    if sys.platform != "darwin":
        raise Skip("only for macOS")
    folder = tempfile.mkdtemp(prefix=f"dcforge-x-{t.name}-", dir="/tmp")
    try:
        probe = t.sh(t.options.docker_path, "run", "--rm", "--label", "dcforge.test=1", "--mount",
                     f"type=bind,source={os.path.realpath(folder)},target=/x", t.base, "true")
        if probe.code == 0:
            raise Skip("/tmp is shared with Docker")
        t.write({".devcontainer/devcontainer.json": {"image": t.base, "runArgs": ["--label", "dcforge.test=1"]}}, folder)
        result = t.cli("task up", ws=folder)
        assert result.code == 1 and "not shared with Docker's virtual machine (" in result.err, result.err
        assert "docker run" not in result.err, result.err
        assert t.docker("ps", "-aq", "--filter", f"label=devcontainer.local_folder={os.path.realpath(folder)}") == ""
        result = t.cli("up", ws=folder)
        assert result.code == 1 and "Hint: " in result.err and "not shared" in result.err, result.err
    finally:
        shutil.rmtree(folder)


def test_task_compose_missing(t):
    t.compose()
    fake = os.path.join(t.folder, "docker")
    docker = shlex.quote(shutil.which(t.options.docker_path))
    t.write({fake: f"#!/bin/sh\n[ \"$1\" = compose ] && exit 1\nexec {docker} \"$@\"\n"})
    os.chmod(fake, 0o755)
    result = t.cli("task up", "--docker-path", fake, "--docker-compose-path", "/none/docker-compose")
    assert result.code == 1 and "Hint: Docker Compose was not found" in result.err, result.err


def in_terminal(t, *args, ws=None, **env):
    """Like `cli`, for a user who runs it in a terminal."""
    ours, inner = pty.openpty()
    try:
        process = subprocess.run(t.args(*args, ws=ws), stdin=inner, capture_output=True, text=True, env={**t.env, **env}, timeout=170)
    finally:
        os.close(ours)
        os.close(inner)
    return Result(process, 0)


CHANGED = "The dev container configuration changed since you last approved it: "


def test_task_approval_initialize(t):
    planted = f"{t.folder}/planted"
    t.image()
    up = in_terminal(t, "task up").ok().json
    t.image(initializeCommand=f"touch {planted}")
    for paused in [False, True]:
        if paused:
            t.cli("task pause").ok()
        result = t.cli("task up", "--if-approved").ok()
        assert CHANGED + ".devcontainer/devcontainer.json. Review it, then run 'dcforge task up' in a terminal." in result.err, result.err
        assert result.json["containerId"] == up["containerId"] and result.json["workspaceFolder"] == up["workspaceFolder"], result.out
        assert result.json["remoteWorkspaceFolder"] == up["remoteWorkspaceFolder"], result.out
        assert not os.path.exists(planted) and status(t, up["containerId"]) == "running"
        assert task_exec(t, t.ws, "echo works") == "works"
    in_terminal(t, "task up").ok()
    os.remove(planted)
    result = t.cli("task up", "--if-approved").ok()
    assert os.path.exists(planted) and "approved" not in result.err, result.err


def test_task_approval_new_worktree(t):
    main, tree = repository(t), t.ws
    t.workspaces.append(main)
    t.ws = main
    t.image()
    in_terminal(t, "task up").ok()
    t.ws = tree
    t.image()
    t.cli("task up", "--if-approved").ok()
    task_exec(t, tree, "true")
    t.cli("task rm").ok()
    secret = os.path.join(t.folder, "secret")
    os.makedirs(secret)
    t.image(mounts=[f"source={secret},target=/secret,type=bind"])
    before = len(t.containers())
    result = t.cli("task up", "--if-approved")
    assert result.code == 1 and result.json["outcome"] == "error", result.out
    assert CHANGED + ".devcontainer/devcontainer.json" in result.err and "No task environment was created." in result.err, result.err
    assert len(t.containers()) == before


def test_task_approval_never(t):
    t.image(initializeCommand=f"touch {t.folder}/planted")
    result = t.cli("task up", "--if-approved")
    assert result.code == 1 and "You have not approved the dev container configuration of this repository yet." in result.err, result.err
    assert not os.path.exists(f"{t.folder}/planted") and t.containers() == []


def test_task_approval_compose_env(t):
    data, other = os.path.join(t.folder, "data"), os.path.join(t.folder, "other")
    os.makedirs(data)
    os.makedirs(other)
    t.compose(app={"volumes": ["..:/w", "${DATA:-" + data + "}:/data"], "environment": {"PASSWORD": "${PASSWORD:-}"}})
    in_terminal(t, "task up").ok()
    t.cli("task rm").ok()
    t.write({".devcontainer/.env": "PASSWORD=one\n"})
    t.cli("task up", "--if-approved").ok()
    t.cli("task rm").ok()
    t.write({".devcontainer/.env": f"DATA={other}\n"})
    result = t.cli("task up", "--if-approved")
    assert result.code == 1 and CHANGED + "the values of variables in the Docker Compose files" in result.err, result.err
    assert t.containers() == []


def test_task_approval_agent(t):
    planted = f"{t.folder}/planted"
    t.image()
    in_terminal(t, "task up").ok()
    t.image(initializeCommand=f"touch {planted}")
    for name in ["CLAUDECODE", "DCFORGE_AGENT", "CODEX_THREAD_ID"]:
        result = in_terminal(t, "task up", **{name: "1"}).ok()
        assert CHANGED in result.err and not os.path.exists(planted), result.err
    # A script of the user works as always, but approves nothing.
    t.cli("task up").ok()
    os.remove(planted)
    result = t.cli("task up", "--if-approved").ok()
    assert CHANGED in result.err and not os.path.exists(planted), result.err


def test_task_approval_exec_paused(t):
    planted = f"{t.folder}/planted"
    t.image()
    in_terminal(t, "task up").ok()
    t.cli("task pause").ok()
    t.image(initializeCommand=f"touch {planted}")
    result = t.cli("task exec", "--", "echo", "works").ok()
    assert result.out == "works\n" and CHANGED in result.err, vars(result)
    t.cli("task pause").ok()
    in_terminal(t, "task resume").ok()
    assert not os.path.exists(planted)
    result = t.cli("task up", "--if-approved").ok()
    assert CHANGED in result.err and not os.path.exists(planted), result.err


def test_task_approval_mount_link(t):
    """Docker follows a link that replaced a mounted folder at the next start."""
    secret = os.path.join(t.folder, "secret")
    t.write({"data/x": "data", f"{secret}/x": "secret"})
    t.image(mounts=["source=${localWorkspaceFolder}/data,target=/data,type=bind"])
    up = in_terminal(t, "task up").ok().json
    t.cli("task pause").ok()
    os.rename(f"{t.ws}/data", f"{t.ws}/old")
    os.symlink(secret, f"{t.ws}/data")
    for command in [["task up", "--if-approved"], ["task exec", "--", "cat", "/data/x"], ["task resume"]]:
        result = t.cli(*command)
        assert result.code == 1 and CHANGED + "the mounted path data" in result.err, vars(result)
        assert status(t, up["containerId"]) == "exited"
    in_terminal(t, "task up").ok()
    assert task_exec(t, t.ws, "cat /data/x") == "secret"


def test_task_agent_cannot_remove(t):
    """The bridge sets the variable for what agents run on the host."""
    t.image()
    up = t.cli("task up").ok().json
    for command, *args in [["task rm"], ["task pause"], ["task gc", "--dry-run"]]:
        result = t.cli(command, *args, ws=False if command == "task gc" else None, env={"DCFORGE_AGENT": "1"})
        assert result.code == 1 and f"Agents can't run 'dcforge {command}'" in result.err, vars(result)
    assert status(t, up["containerId"]) == "running"


def test_task_planted_commondir(t):
    """Git on the host would use the repository that it names."""
    main = git_view_case(t)
    assert "commondir" not in t.cli("task exec", "--", "true").ok().err
    result = t.cli("task exec", "--", "sh", "-c", "echo x > /.dcforge/packed/info/attributes")
    assert result.code and "ead-only" in result.err, result.err
    t.write({f"{main}/.git/commondir": "../x\n"})
    result = t.cli("task exec", "--", "true").ok()
    assert f"{os.path.realpath(main)}/.git/commondir" in result.err and "Remove it" in result.err, result.err
    os.remove(f"{main}/.git/commondir")


def test_task_approval_command_creates_files(t):
    """What the approved command itself creates doesn't need another approval."""
    command = "test -f .devcontainer/.env || echo WHERE=one > .devcontainer/.env; ./write.sh"
    t.compose(app={"volumes": ["..:/w", "data-${WHERE:-none}:/data"]}, top={"volumes": {"data-one": None, "data-none": None}}, initializeCommand=command)
    t.write({"write.sh": "#!/bin/sh\necho x > generated\n"})
    os.chmod(f"{t.ws}/write.sh", 0o755)
    in_terminal(t, "task up").ok()
    result = t.cli("task up", "--if-approved").ok()
    assert "approved" not in result.err, result.err


def test_task_approval_changed_meanwhile(t):
    """An agent can change the files after the check."""
    t.write({".devcontainer/Dockerfile": f"FROM {t.base}\n"})
    script = "#!/bin/sh\nif [ -f slow ]; then sleep 4; fi\n"
    t.image(image=None, build={"dockerfile": "Dockerfile"}, initializeCommand="./slow.sh")
    t.write({"slow.sh": script})
    os.chmod(f"{t.ws}/slow.sh", 0o755)
    in_terminal(t, "task up").ok()
    t.cli("task rm").ok()
    t.write({"slow": ""})
    process = start(t, "task up", "--if-approved")
    time.sleep(2)
    t.write({".devcontainer/Dockerfile": f"FROM {t.base}\nLABEL a=b\n"})
    out, err = process.communicate(timeout=60)
    assert process.returncode == 1 and ".devcontainer/Dockerfile" in err, err
    assert t.containers() == [], out
