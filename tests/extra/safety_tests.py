"""Containers of other workspace folders, and what is left when `up` fails."""

import os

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
