"""`task`: an environment of its own for each workspace folder."""

import contextlib
import json
import os
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time

from run import Skip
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
    assert up["remoteWorkspaceFolder"] == f"/workspaces/{name}" and up["ports"] == [], up
    assert "composeProjectName" not in up, up
    found = labels(t.inspect(up["containerId"]))
    config = f"{real}/.devcontainer/devcontainer.json"
    expected = {TASK: up["taskId"], "devcontainer.local_folder": real, "devcontainer.config_file": config,
                f"{TASK}.schema": "1", f"{TASK}.workspace": real, f"{TASK}.config": config, f"{TASK}.repo": name}
    assert {k: found.get(k) for k in expected} == expected, found
    assert t.cli("task up").ok().json["containerId"] == up["containerId"]
    # Also by its ID, and through a link.
    assert t.cli("task up", "--task", up["taskId"], ws=False).ok().json == up
    link = os.path.join(t.folder, "link")
    os.symlink(t.ws, link)
    assert t.cli("task up", ws=link).ok().json == up
    unknown = t.cli("task up", "--task", "0123456789ab", ws=False)
    assert unknown.code == 1 and unknown.json["outcome"] == "error" and "0123456789ab" in unknown.err, unknown.err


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
    db = sleeper(t, build={"dockerfile_inline": f"FROM {t.base}"}, volumes=["pgdata:/data", "npm:/npm"])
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
    assert f"{project}-db" in images, images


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
        assert worker["Config"]["Image"] == f"{old}-{up.json['taskId'][:8]}:dev", worker["Config"]["Image"]
        assert t.docker("exec", worker["Id"], "cat", "/content") == content
        # Also with the file that was generated for it.
        t.cli("task pause", ws=ws).ok()
        assert t.cli("task resume", ws=ws).ok().json["containerId"] == up.json["containerId"]
    assert t.docker("images", "-q", f"{old}:dev") == ""


def test_task_run_args_name(t):
    name, volume = f"dcforge-x-{t.name}-c", f"dcforge-x-{t.name}-vol"
    folders, ups = up_both(t, lambda: t.image(runArgs=["--name", name, "-v", f"{volume}:/v"]))
    names = [t.inspect(up.json["containerId"])["Name"] for up in ups]
    assert names[0] != names[1] and all(n.startswith(f"/{name}-") for n in names), names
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


def test_task_git_main_checkout(t):
    main = repository(t)
    t.ws = main
    t.image(remoteUser="dev")
    t.cli("task up").ok()
    task_exec(t, main, f"{TASK_GIT} commit -q --allow-empty -m inside && {TASK_GIT} switch -q -c new")
    check_read_only(t, ".git/hooks/x", ".git/config", ".git/worktrees/x")


def test_task_git_submodule_protected(t):
    main = repository(t)
    source = os.path.join(t.folder, "source")
    t.sh("git", "init", "-q", source, check=True)
    t.sh("git", *HOST_GIT, "-C", source, "commit", "-q", "--allow-empty", "-m", "s", check=True)
    t.sh("git", *HOST_GIT, "-c", "protocol.file.allow=always", "-C", t.ws, "submodule", "--quiet", "add", source, "sm", check=True)
    t.sh("git", *HOST_GIT, "-C", t.ws, "commit", "-qm", "submodule", check=True)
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
