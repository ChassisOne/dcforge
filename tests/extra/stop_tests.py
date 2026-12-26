"""`stop` and `down`: https://github.com/devcontainers/cli/issues/386"""

import os
import shutil


def volumes(t):
    return set(t.docker("volume", "ls", "-q").split())


def status(t, container):
    return t.inspect(container)["State"]["Status"]


def test_stop_image(t):
    t.image()
    container = t.cli("up").ok().json["containerId"]
    assert t.cli("stop").ok().json == {"outcome": "success", "containerIds": [container]}
    assert status(t, container) == "exited"
    assert t.cli("stop").ok().json["containerIds"] == [container]
    assert t.cli("up").ok().json["containerId"] == container
    assert status(t, container) == "running"
    assert t.cli("down").ok().json["containerIds"] == [container]
    assert not t.containers()
    assert t.cli("down").ok().json == {"outcome": "success", "containerIds": []}


def test_stop_dockerfile_volumes(t):
    """Volumes are only removed with the option, and named ones never."""
    t.write({".devcontainer/Dockerfile": f"FROM {t.base}\nVOLUME /anonymous\n"})
    named = f"dcforge-x-{t.name}"
    t.image(image=None, build={"dockerfile": "Dockerfile"}, mounts=[f"type=volume,source={named},target=/named"])
    try:
        for options, kept in [([], True), (["--volumes"], False)]:
            container = t.cli("up").ok().json["containerId"]
            mounts = t.inspect(container)["Mounts"]
            anonymous = next(m["Name"] for m in mounts if m["Destination"] == "/anonymous")
            t.cli("down", *options).ok()
            assert not t.containers()
            assert named in volumes(t) and (anonymous in volumes(t)) == kept
            if kept:
                t.docker("volume", "rm", anonymous)
    finally:
        t.docker("volume", "rm", named, check=False)


def test_stop_selection(t):
    """Only the container of the configuration, or the one with the ID or label."""
    t.image()
    t.write({".devcontainer/other/devcontainer.json": {"image": t.base, "runArgs": ["--label", "dcforge.test=1"]}})
    other = ["--config", f"{t.ws}/.devcontainer/other/devcontainer.json"]
    first = t.cli("up").ok().json["containerId"]
    second = t.cli("up", *other).ok().json["containerId"]
    assert first != second
    t.cli("stop", *other).ok()
    assert (status(t, first), status(t, second)) == ("running", "exited")
    assert t.cli("stop", "--container-id", first, ws=False).ok().json["containerIds"] == [first]
    label = f"x.test={t.name}"
    third = t.cli("up", "--id-label", label).ok().json["containerId"]
    assert t.cli("down", "--id-label", label, ws=False).ok().json["containerIds"] == [third]
    # Without a configuration, all of the folder.
    shutil.rmtree(f"{t.ws}/.devcontainer")
    assert sorted(t.cli("down").ok().json["containerIds"]) == sorted([first, second])
    assert not t.containers()


def test_stop_errors(t):
    result = t.cli("stop", "--container-id", "dcforge-x-nope", ws=False)
    assert result.code == 1 and result.json["outcome"] == "error"


def project_state(t, project):
    label = f"label=com.docker.compose.project={project}"
    running = t.docker("ps", "-q", "--filter", label).split()
    return [len(running)] + [len(t.docker(*kind, "-q", "--filter", label).split())
                             for kind in [("ps", "-a"), ("network", "ls"), ("volume", "ls")]]


def test_stop_compose(t):
    db = {"image": t.base, "command": "sleep 600", "volumes": ["data:/data"], "labels": {"dcforge.test": "1"}}
    extra = {**db, "profiles": ["extra"], "volumes": []}
    if os.environ.get("PODMAN_COMPOSE_PROVIDER") == "podman-compose":
        del extra["profiles"]  # It can't run them without `--profile`.
    t.compose({"db": db, "extra": extra}, top={"volumes": {"data": {}}}, runServices=["db", "extra"])
    up = t.cli("up").ok().json
    project = up["composeProjectName"]
    count = project_state(t, project)[0]
    assert project_state(t, project) == [count, count, 1, 1] and count >= 2
    stopped = t.cli("stop").ok().json
    assert stopped["composeProjectName"] == project and len(stopped["containerIds"]) == count
    assert project_state(t, project) == [0, count, 1, 1]
    assert t.cli("up").ok().json["containerId"] == up["containerId"]
    # Also when the container is gone, and never the volumes without the option.
    t.docker("rm", "-f", up["containerId"])
    assert t.cli("down").ok().json["composeProjectName"] == project
    assert project_state(t, project) == [0, 0, 0, 1]
    t.cli("up").ok()
    t.cli("down", "--volumes").ok()
    assert project_state(t, project) == [0, 0, 0, 0]
    assert t.cli("down").ok().json == {"outcome": "success", "containerIds": []}


def test_stop_compose_without_files(t):
    t.compose()
    t.cli("up").ok()
    shutil.rmtree(f"{t.ws}/.devcontainer")
    assert len(t.cli("down").ok().json["containerIds"]) == 1
    assert not t.containers()
