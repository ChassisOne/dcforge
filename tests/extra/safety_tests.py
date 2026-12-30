"""Containers of other workspace folders, and what is left when `up` fails."""

import contextlib
import os
import socket

from run import LABEL

REFUSED = "belongs to the dev container of another folder"


def workspaces(t, compose_folder=""):
    """Two folders with the same name and Docker Compose configuration."""
    folders = [os.path.join(t.folder, parent, f"x-{t.name}") for parent in ["one", "two"]]
    for folder in folders:
        t.compose(app={"stop_grace_period": "1s"})
        config = os.path.join(t.ws, ".devcontainer")
        os.makedirs(os.path.join(folder, ".devcontainer", compose_folder), exist_ok=True)
        os.rename(f"{config}/compose.yml", os.path.join(folder, ".devcontainer", compose_folder, "compose.yml"))
        file = os.path.join(compose_folder, "compose.yml")
        t.write({".devcontainer/devcontainer.json":
                 {"dockerComposeFile": file, "service": "app", "workspaceFolder": "/w"}}, folder)
    return folders


def check_refused(t, one, two):
    up = t.cli("up", ws=one).ok().json
    for command in ["up", "up --remove-existing-container", "stop", "down", "down --volumes"]:
        result = t.cli(command, ws=two)
        assert result.code == 1, (command, result.out)
        assert result.json["outcome"] == "error" and REFUSED in result.json["message"], (command, result.json)
        assert one in result.json["message"], result.json
        assert t.inspect(up["containerId"])["State"]["Status"] == "running", command
    result = t.cli("exec", "true", ws=two)
    assert result.code == 1 and "Dev container not found" in result.err, result.err
    # The owner still can.
    assert t.cli("down", ws=one).ok().json["containerIds"] == [up["containerId"]]
    assert not t.containers()


def test_safety_compose_subfolder_refused(t):
    """Compose files in a folder of any other name than .devcontainer give the project its name."""
    check_refused(t, *workspaces(t, f"dcforge-x-{t.name}-c"))


def test_safety_same_basename_refused(t):
    check_refused(t, *workspaces(t))


def test_safety_symlinked_folder_allowed(t):
    t.compose()
    link = os.path.join(t.folder, "link", os.path.basename(t.ws))
    os.makedirs(os.path.dirname(link))
    os.symlink(t.ws, link)
    container = t.cli("up").ok().json["containerId"]
    assert t.cli("up", ws=link).ok().json["containerId"] == container


def test_safety_shared_project_allowed(t):
    """Folders of a repository can each have a service of the same project."""
    app = {"image": t.base, "command": "sleep 600", "labels": {"dcforge.test": "1"}}
    t.write({f"dcforge-x-{t.name}-c/compose.yml": {"services": {"a": app, "b": app}}})
    ids = []
    for service in ["a", "b"]:
        folder = os.path.join(t.ws, service)
        t.write({".devcontainer/devcontainer.json": {
            "dockerComposeFile": f"../../dcforge-x-{t.name}-c/compose.yml", "service": service,
            "runServices": [service]}}, folder)
        ids.append(t.cli("up", ws=folder).ok().json["containerId"])
    assert ids[0] != ids[1]
    t.cli("exec", "true", ws=os.path.join(t.ws, "b")).ok()


@contextlib.contextmanager
def used_port(t):
    """A port of the host that another container has."""
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    name = f"dcforge-x-{t.name}-blocker"
    try:
        t.docker("run", "-d", "--name", name, "--label", LABEL, "-p", f"127.0.0.1:{port}:80", t.base, "sleep", "600")
        yield port
    finally:
        t.docker("rm", "-f", name, check=False)


def of_project(t, project):
    """How many containers and networks a Docker Compose project has."""
    label = f"label=com.docker.compose.project={project}"
    return [len(t.docker(*kind, "-q", "--filter", label).split()) for kind in [("ps", "-a"), ("network", "ls")]]


def test_safety_failed_up_removes_created_container(t):
    with used_port(t) as port:
        t.image(appPort=[port])
        result = t.cli("up")
        assert result.code == 1 and result.json["outcome"] == "error", result.out
        assert "containerId" not in result.json, result.json
        assert not t.containers()


def test_safety_failed_up_keeps_exited_container(t):
    """Its log can show why it ended."""
    t.write({".devcontainer/Dockerfile": f"FROM {t.base}\nENTRYPOINT [\"false\"]\n"})
    t.image(image=None, build={"dockerfile": "Dockerfile"}, overrideCommand=False)
    result = t.cli("up")
    assert result.code == 1, result.out
    assert [c["State"]["Status"] for c in t.containers()] == ["exited"]


def compose_with_port(t, port):
    db = {"image": t.base, "command": "sleep 600", "ports": [f"127.0.0.1:{port}:80"], "stop_grace_period": "1s",
          "volumes": ["data:/data"], "labels": {"dcforge.test": "1"}}
    t.compose({"db": db}, app={"stop_grace_period": "1s", "depends_on": ["db"]}, top={"volumes": {"data": {}}})


def test_safety_failed_compose_up_removes_project(t):
    with used_port(t) as port:
        compose_with_port(t, port)
        assert t.cli("up").code == 1
        project = f"x-{t.name}_devcontainer"
        assert of_project(t, project) == [0, 0]
        # It could have the data of an earlier container.
        volumes = t.docker("volume", "ls", "-q", "--filter", f"label=com.docker.compose.project={project}").split()
        try:
            assert volumes == [f"{project}_data"]
        finally:
            for volume in volumes:
                t.docker("volume", "rm", volume)


def check_restart(t, removes_container):
    with used_port(t) as port:
        blocker = f"dcforge-x-{t.name}-blocker"
        t.docker("stop", "-t", "0", blocker)
        compose_with_port(t, port)
        up = t.cli("up").ok().json
        t.cli("stop").ok()
        t.docker("start", blocker)
        if removes_container:
            t.docker("rm", "-f", up["containerId"])
        assert t.cli("up").code == 1
        # The failed `up` can have created the dev container again.
        assert of_project(t, up["composeProjectName"]) == [2, 1]


def test_safety_failed_restart_keeps_project(t):
    check_restart(t, False)


def test_safety_failed_recreation_keeps_project(t):
    """The other services were there before."""
    check_restart(t, True)
