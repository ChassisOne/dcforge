"""Errors say what is wrong and what to do, on stderr. The JSON on stdout is the official CLI's."""

import os
import signal
import socket
import subprocess
import time

IMAGE = {"image": "alpine:3.20"}


def fails(result, *texts):
    """The command failed without a panic, and stderr has the texts."""
    assert result.code not in (0, 101, 134), vars(result)
    assert "panicked" not in result.err, result.err
    for text in texts:
        assert text in result.err, f"{text!r} is not in {result.err}"


def test_error_no_docker(t):
    t.write({".devcontainer/devcontainer.json": IMAGE})
    nowhere = f"{t.folder}/none"
    for program, name in [("docker", "Docker"), ("podman", "Podman")]:
        up = t.cli("up", "--docker-path", f"{nowhere}/{program}")
        fails(up, f"Hint: {name} was not found")
        assert up.json["message"] == f"spawn {nowhere}/{program} ENOENT", up.out


def test_error_docker_not_running(t):
    if t.podman:
        return
    t.write({".devcontainer/devcontainer.json": IMAGE})
    fails(t.cli("up", env={"DOCKER_HOST": f"unix://{t.folder}/none.sock"}), "Hint: Is Docker running?")


def test_error_socket_permission(t):
    if t.podman or not os.getuid():
        return
    t.write({".devcontainer/devcontainer.json": IMAGE})
    path = f"/tmp/dcforge-x-{os.getpid()}.sock"  # The name of a socket can't be long.
    with socket.socket(socket.AF_UNIX) as server:
        server.bind(path)
        server.listen()
        os.chmod(path, 0)
        try:
            fails(t.cli("up", env={"DOCKER_HOST": f"unix://{path}"}), "'docker' group")
        finally:
            os.unlink(path)


def test_error_configuration(t):
    fails(t.cli("up"), "not found.", "templates apply")
    t.write({".devcontainer/devcontainer.json": '// A comment\n{\n  "image": "alpine:3.20"\n  "x": [1, 2,],\n}'})
    read = t.cli("read-configuration").ok()
    assert "devcontainer.json:4:3: syntax error" in read.err, read.err
    assert read.json["configuration"]["x"] == [1, 2], read.out
    t.write({".devcontainer/devcontainer.json": '{\n  "image": "alpine:3.20", // A comment\n  "unknownProperty": [1, 2,],\n}'})
    assert "syntax error" not in t.cli("read-configuration").ok().err


def test_error_arguments(t):
    fails(t.cli("up", "--remove-existing-contaner"), "Did you mean '--remove-existing-container'?", "up --help")
    fails(t.sh(t.options.ours, "dwon"), "Did you mean 'down'?")


def test_error_offline(t):
    """Nothing listens on the port of the proxy."""
    offline = {"HTTPS_PROXY": "http://127.0.0.1:1", "https_proxy": "http://127.0.0.1:1"}
    t.image(features={"ghcr.io/devcontainers/features/git:1": {}})
    fails(t.cli("up", env=offline), "Request to ghcr.io failed", "Hint: Check the network connection")
    apply = t.sh(t.options.ours, "templates", "apply", "--workspace-folder", t.ws,
                 "--template-id", "ghcr.io/devcontainers/templates/debian", env=offline)
    fails(apply, "Request to ghcr.io failed", "Hint: Check the network connection")


def test_error_feature(t):
    t.image(features={"ghcr.io/devcontainers/features/does-not-exist:1": {}})
    fails(t.cli("up"), "does-not-exist", "Hint: Check the spelling")
    t.image(features={"./missing": {}})
    fails(t.cli("up"), "missing")


def test_error_port_in_use(t):
    """A port that another container publishes."""
    other = t.docker("run", "-d", "--label", "dcforge.test=1", "-v", f"{t.folder}:/x", "-p", "127.0.0.1::80", t.base, "sleep", "600")
    port = t.docker("port", other, "80").split(":")[-1]
    t.image(appPort=[f"127.0.0.1:{port}:80"])
    fails(t.cli("up"), "Hint: Something else uses this port")


def test_error_no_container(t):
    t.image()
    fails(t.cli("exec", "true"), "Dev container not found.", "Hint: Create it with")
    container = t.cli("up").ok().json["containerId"]
    t.docker("stop", "-t", "0", container)
    fails(t.cli("exec", "true"), "Hint: ")
    t.docker("start", container)
    process = subprocess.Popen(t.args("exec", "sleep", "60"), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    time.sleep(2)
    t.docker("rm", "-f", container)
    _, errors = process.communicate(timeout=20)
    assert process.returncode not in (0, 101, 134) and "panicked" not in errors, (process.returncode, errors)


def test_error_interrupted_up(t):
    """Ctrl+C during a lifecycle command ends it, and the next `up` works."""
    t.image(postCreateCommand="echo waiting; sleep 60")
    process = subprocess.Popen(t.args("up"), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
    for line in process.stderr:
        if "waiting" in line and "Run" not in line:
            break
    os.killpg(process.pid, signal.SIGINT)
    started = time.time()
    _, errors = process.communicate(timeout=20)
    assert process.returncode and "panicked" not in errors and time.time() - started < 15, (process.returncode, errors)
    t.image()
    t.cli("up").ok()
    assert t.exec("echo works") == "works"
