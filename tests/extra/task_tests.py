"""`task`: an environment of its own for each workspace folder."""

import contextlib
import json
import os
import signal
import subprocess
import sys
import time

from run import Skip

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
