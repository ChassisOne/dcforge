"""The upstream bugs with Podman that dcforge fixes. PODMAN_COMPOSE_PROVIDER selects how `podman compose` works."""

import os

from run import ALPINE, LABEL, Skip

DOCKERFILE = f"FROM {ALPINE}\nRUN adduser -D -u 1234 dev\n"
BUILD = {"image": None, "build": {"context": ".", "labels": {"dcforge.test": "1"}}}


def only_podman(t):
    if not t.podman:
        raise Skip("only for Podman")


def check_mapping(t, container, user="1000:1000"):
    """The remote user can write to the workspace, as the user on the host."""
    host = t.inspect(container)["HostConfig"]
    assert "label=disable" in host["SecurityOpt"], host["SecurityOpt"]
    if os.getuid():
        assert t.exec("id -u; id -g; stat -c %u:%g .; touch written").split() == [*user.split(":"), user]
        assert os.stat(os.path.join(t.ws, "written")).st_uid == os.getuid()
    else:
        t.exec("touch written")


def test_podman_image(t):
    only_podman(t)
    t.image(remoteUser="dev")
    check_mapping(t, t.cli("up").ok().json["containerId"])


def test_podman_short_name(t):
    """An image without a registry in its name, which upstream only looks for in localhost/."""
    only_podman(t)
    t.docker("tag", t.base, "docker.io/library/dcforge-x-podman-short-name:1")
    t.image(image="dcforge-x-podman-short-name:1", remoteUser="dev")
    log = t.cli("up").ok().err
    assert "BASE_IMAGE=localhost/" not in log, log[-2000:]


def test_podman_compose_image(t):
    """https://github.com/devcontainers/cli/issues/1300"""
    only_podman(t)
    t.compose(remoteUser="dev")
    check_mapping(t, t.cli("up").ok().json["containerId"])


def test_podman_compose_build(t):
    """https://github.com/devcontainers/cli/issues/1364 and 863"""
    only_podman(t)
    t.compose(remoteUser="dev")
    t.write({".devcontainer/Dockerfile": DOCKERFILE, ".devcontainer/compose.yml": {"services": {"app": {
        "build": BUILD["build"], "command": "sleep 600", "volumes": ["..:/w"], "labels": {"dcforge.test": "1"}}}}})
    check_mapping(t, t.cli("up").ok().json["containerId"])
    # The container is found and started again.
    first = t.cli("up").ok().json["containerId"]
    t.docker("stop", "-t", "0", first)
    assert t.cli("up").ok().json["containerId"] == first


def test_podman_compose_services(t):
    """With another service, by its name and in the same network namespace."""
    only_podman(t)
    db = {"image": t.base, "command": "sh -c 'while :; do echo hello | nc -l -p 5000; done'", "labels": {"dcforge.test": "1"}}
    t.compose(remoteUser="dev", services={"db": db}, app={"depends_on": ["db"]})
    check_mapping(t, t.cli("up").ok().json["containerId"])
    assert t.exec("for i in 1 2 3 4 5; do nc -w 5 db 5000 && break; sleep 1; done") == "hello"
    t.clean()
    t.compose(remoteUser="dev", services={"db": db}, app={"depends_on": ["db"], "network_mode": "service:db"})
    check_mapping(t, t.cli("up").ok().json["containerId"])
    assert t.exec("for i in 1 2 3 4 5; do nc -w 5 127.0.0.1 5000 && break; sleep 1; done") == "hello"


def test_podman_compose_privileged(t):
    """Privileged in the network of another service, e.g. with the docker-in-docker Feature: `keep-id` can't be used."""
    only_podman(t)
    db = {"image": t.base, "command": "sleep infinity", "labels": {"dcforge.test": "1"}}
    app = {"depends_on": ["db"], "network_mode": "service:db"}
    # For root, updating the UID would make `dev` the root user.
    config = {"remoteUser": "dev", "updateRemoteUserUID": False, "services": {"db": db}}
    t.compose(**config, privileged=True, app=app)
    t.cli("up").ok()
    assert t.exec("whoami") == "dev"
    t.clean()
    t.compose(**config, app={**app, "privileged": True})
    t.cli("up").ok()
    assert t.exec("whoami") == "dev"


def test_podman_compose_own_mapping(t):
    """What the service configures itself is not changed."""
    only_podman(t)
    t.compose(remoteUser="dev", updateRemoteUserUID=False, app={"userns_mode": "host", "security_opt": ["label=type:x"]})
    log = t.cli("up", "--log-level", "debug").err
    override = log[log.index("override file for creating container"):]
    assert "keep-id" not in override and "label=disable" not in override, override


def test_podman_compose_project_name(t):
    """https://github.com/devcontainers/cli/issues/1017: the punctuation stays. Containers that the official CLI
    created with another name are still found."""
    only_podman(t)
    t.compose()
    up = t.cli("up").ok().json
    assert up["composeProjectName"] == "x-podman-compose-project-name_devcontainer", up
    t.docker("rm", "-f", "-t", "0", up["containerId"])
    if "podman-compose" not in t.docker("compose", "version"):
        return
    label, old_name = "com.docker.compose", "xpodmancomposeprojectnamedevcontainer"
    old = t.docker("run", "-d", "--label", LABEL, "--label", f"{label}.project={old_name}", "--label", f"{label}.service=app",
                   "-v", f"{t.ws}:/w", t.base, "sleep", "600")
    up = t.cli("up").ok().json
    assert (up["composeProjectName"], up["containerId"]) == (old_name, old), up


def test_podman_late_events(t):
    """https://github.com/devcontainers/cli/issues/1236: `up` does not depend on `podman events`."""
    only_podman(t)
    t.image()
    t.write({"podman": '#!/bin/sh\n[ "$1" = events ] && sleep 5\nexec podman "$@"\n'}, t.folder)
    os.chmod(os.path.join(t.folder, "podman"), 0o755)
    t.options = type(t.options)(**{**vars(t.options), "docker_path": os.path.join(t.folder, "podman")})
    for _ in range(3):
        assert t.cli("up", "--remove-existing-container", timeout=30).ok().seconds < 20
