"""Options for builds and Docker Compose, and `shell`."""

import http.client
import os
import socket
import sys

from run import LABEL, Skip

FEATURE = '{"id": "f", "version": "1.0.0"}'
COMPOSE = {"dockerComposeFile": "compose.yml", "service": "app", "workspaceFolder": "/w"}


def is_podman_compose():
    return os.environ.get("PODMAN_COMPOSE_PROVIDER") == "podman-compose"


def feature(t, script):
    t.write({".devcontainer/f/devcontainer-feature.json": FEATURE, ".devcontainer/f/install.sh": script})


def run_image(t, name, command):
    return t.docker("run", "--rm", "--label", LABEL, name, "sh", "-c", command)


def build(t, name, *options, **kwargs):
    """Builds an image called like the test."""
    image = f"dcforge-x-{t.name}:{name}"
    assert t.cli("build", "--image-name", image, *options, **kwargs).ok().json["outcome"] == "success"
    return image


def test_build_dockerignore(t):
    """https://github.com/devcontainers/cli/issues/969: the file next to the Dockerfile, not the one of the context."""
    t.write({".dockerignore": "*\n", "a.txt": "a", "b.txt": "b", "docker/dev.Dockerfile": f"FROM {t.base}\nCOPY . /context\n",
             "docker/dev.Dockerfile.dockerignore": "*\n!a.txt\n"})
    dockerfile = {"dockerfile": "../docker/dev.Dockerfile", "context": ".."}
    t.write({".devcontainer/devcontainer.json": {"build": dockerfile}})
    assert run_image(t, build(t, "single"), "ls -A /context") == "a.txt"
    if t.podman and not is_podman_compose():
        return  # docker-compose uses Podman's API, which does not know these files.
    t.write({".devcontainer/devcontainer.json": COMPOSE, ".devcontainer/compose.yml": {
        "services": {"app": {"build": {"context": "..", "dockerfile": "docker/dev.Dockerfile"}, "command": "sleep 600"}}}})
    assert run_image(t, build(t, "compose"), "ls -A /context") == "a.txt"


def test_build_compose_buildx(t):
    """https://github.com/devcontainers/cli/issues/1320: Compose has to allow this Buildx to read our Dockerfile. This only
    tests that it is told to, and that builds still work."""
    if t.podman:
        raise Skip("only for Docker")
    wrapper = os.path.join(t.folder, "docker")
    t.compose()
    for version, expected in [("0.37.1", False), ("0.37.2", True), ("0.40.0", True)]:
        t.write({wrapper: "#!/bin/sh\n[ \"$1 $2\" != 'buildx version' ] || "
                          f"{{ echo github.com/docker/buildx v{version} abc; exit; }}\nexec docker \"$@\"\n"})
        os.chmod(wrapper, 0o755)
        # The last --docker-path is used.
        result = t.cli("build", "--docker-path", wrapper, "--log-level", "debug").ok()
        assert ("- dev_containers_dockerfile=" in result.err) == expected, result.err


def test_build_secret(t):
    """https://github.com/devcontainers/cli/issues/1077, for Features and the Dockerfile."""
    script = "#!/bin/sh\nset -e\ncat /run/secrets/file /run/secrets/other /run/secrets/variable | wc -c > /feature\n"
    feature(t, script)
    run = "RUN --mount=type=secret,id=file grep -q e-secret /run/secrets/file && touch /dockerfile\n"
    t.write({"my secret.txt": "file-secret\n", ".devcontainer/Dockerfile": f"FROM {t.base}\n{run}"})
    options = ["--build-secret", "id=file,src=my secret.txt", "--build-secret", "id=other,env=DCFORGE_OTHER",
               "--build-secret", "id=variable"]
    env = {"DCFORGE_OTHER": "other-secret", "VARIABLE": "$variable's"}
    configs = {"single": {"build": {"dockerfile": "Dockerfile"}}}
    if not t.podman:  # Its builds don't have the secrets of Docker Compose.
        configs["compose"] = COMPOSE
        service = {"build": {"context": "."}, "command": "sleep 600"}
        t.write({".devcontainer/compose.yml": {"services": {"app": service}, "secrets": {"file": {"environment": "HOME"}}}})
    for name, config in configs.items():
        t.write({".devcontainer/devcontainer.json": {**config, "features": {"./f": {}}}})
        image = build(t, name, *options, env=env, cwd=t.ws)
        assert run_image(t, image, "cat /feature; ls /run/secrets /dockerfile 2>/dev/null; true") == "35\n/dockerfile"
        history = t.docker("history", "--no-trunc", image)
        assert "file-secret" not in history and "other-secret" not in history
    result = t.cli("build", "--build-secret", "file")
    assert result.code == 1 and "Unmatched argument format: build-secret" in result.err
    result = t.cli("build", *options, "--buildkit", "never", env=env, cwd=t.ws)
    assert result.code == 1 and "requires BuildKit" in result.json["message"]


def test_build_compose_platform(t):
    """https://github.com/devcontainers/cli/issues/404"""
    if is_podman_compose():
        raise Skip("podman-compose")
    architecture = t.inspect(t.base)["Architecture"]
    for name, service in {"image": {"image": t.base}, "build": {"build": {"context": ".", "platforms": ["linux/s390x"]}},
                          "platform": {"build": {"context": "."}, "platform": "linux/s390x"}}.items():
        t.write({".devcontainer/Dockerfile": f"FROM {t.base}\n", ".devcontainer/devcontainer.json": COMPOSE,
                 ".devcontainer/compose.yml": {"services": {"app": {**service, "command": "sleep 600"}}}})
        image = build(t, name, "--platform", f"linux/{architecture}")
        details = t.inspect(image)
        assert (details["Os"], details["Architecture"]) == ("linux", architecture)


class Registry:
    """A local registry in a container of its own."""

    def __init__(self, t):
        self.t, self.name = t, f"dcforge-test-registry-{os.getpid()}"
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]

    def __enter__(self):
        self.t.docker("run", "-d", "--name", self.name, "--label", LABEL, "-p", f"127.0.0.1:{self.port}:5000", "registry:2")
        self.t.sh("sh", "-c", f"for i in $(seq 50); do curl -sf localhost:{self.port}/v2/ && exit; sleep .2; done; exit 1", check=True)
        return self

    def __exit__(self, *_):
        self.t.docker("rm", "-fv", self.name)

    def platforms(self, repository, tag):
        connection = http.client.HTTPConnection("localhost", self.port)
        connection.request("GET", f"/v2/{repository}/manifests/{tag}", headers={
            "Accept": "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json"})
        index = json_of(connection.getresponse())
        platforms = [m["platform"] for m in index["manifests"]]
        return sorted(p["architecture"] for p in platforms if p["os"] != "unknown")


def json_of(response):
    import json  # pylint: disable=import-outside-toplevel
    text = response.read()
    assert response.status == 200, text
    return json.loads(text)


def test_build_compose_push(t):
    """Several platforms and names. Nothing runs in the build, as the machine might not run arm64."""
    if t.podman:
        t.compose()
        result = t.cli("build", "--push", "--image-name", "localhost:1/a")
        assert result.code == 1 and "--push is not supported with Podman" in result.json["message"]
        return
    with Registry(t) as registry:
        t.write({".devcontainer/Dockerfile": "FROM scratch\nCOPY Dockerfile /\n", ".devcontainer/devcontainer.json": COMPOSE,
                 ".devcontainer/compose.yml": {"services": {"app": {"build": {"context": "."}, "command": "sleep 600"}}}})
        names = [f"localhost:{registry.port}/a/b:{tag}" for tag in ["1", "2"]]
        options = [a for n in names for a in ["--image-name", n]] + ["--platform", "linux/amd64,linux/arm64", "--push"]
        assert t.cli("build", *options).ok().json["imageName"] == names
        assert registry.platforms("a/b", "1") == registry.platforms("a/b", "2") == ["amd64", "arm64"]
        t.docker("rmi", "-f", *names, check=False)
        result = t.cli("build", "--push")
        assert result.code == 1 and "--push requires --image-name" in result.json["message"]


def test_compose_env_file(t):
    """https://github.com/devcontainers/cli/issues/483"""
    t.compose(app={"image": "${IMAGE:?not set}", "environment": {"A": "${A}"}})
    # podman-compose only uses the last file.
    image = f"IMAGE={t.base}\n" if is_podman_compose() else ""
    t.write({".env": "A=wrong\n", "my.env": f"IMAGE={t.base}\nA=1\n", "more.env": f"{image}A=2\nCOMPOSE_PROJECT_NAME=dcforge-x-env-file\n"})
    assert t.cli("up").code == 1
    options = ["--compose-env-file", "my.env", "--compose-env-file", "more.env"]
    up = t.cli("up", *options, cwd=t.ws).ok().json
    assert up["composeProjectName"] == "dcforge-x-env-file"
    environment = t.inspect(up["containerId"])["Config"]["Env"]
    assert "A=2" in environment
    assert t.cli("exec", *options, "true", cwd=t.ws).code == 0
    # Also after a stop.
    t.cli("stop", *options, cwd=t.ws).ok()
    assert t.cli("up", *options, cwd=t.ws).ok().json["containerId"] == up["containerId"]
    assert t.cli("down", *options, cwd=t.ws).ok().json["containerIds"] == [up["containerId"]]


def services(t, project):
    label = f"label=com.docker.compose.project={project}"
    ids = t.docker("ps", "-q", "--filter", label).split()
    return sorted(t.inspect(i)["Config"]["Labels"]["com.docker.compose.service"] for i in ids)


def test_compose_profile(t):
    """https://github.com/devcontainers/cli/issues/669"""
    db = {"image": t.base, "command": "sleep 600", "labels": {"dcforge.test": "1"}}
    t.compose({"one": {**db, "profiles": ["one"]}, "two": {**db, "profiles": ["two"]}})
    project = t.cli("up").ok().json["composeProjectName"]
    assert services(t, project) == ["app"]
    t.cli("down").ok()
    t.cli("up", "--compose-profile", "one").ok()
    assert services(t, project) == ["app", "one"]
    assert len(t.cli("down").ok().json["containerIds"]) == 2 and not t.containers()
    t.cli("up", env={"COMPOSE_PROFILES": "two"}).ok()
    assert services(t, project) == ["app", "two"]
    t.cli("down").ok()
    if t.podman:
        return
    # Profiles that are invalid together.
    t.compose({"one": {**db, "profiles": ["one"], "container_name": "dcforge-x-same"},
               "two": {**db, "profiles": ["two"], "container_name": "dcforge-x-same"}})
    assert t.cli("up").code == 1
    for options, env in [(["--compose-profile", "one"], {}), ([], {"COMPOSE_PROFILES": "one"})]:
        t.cli("up", *options, env=env).ok()
        assert services(t, project) == ["app", "one"]
        assert t.cli("exec", *options, "true", env=env).code == 0
        t.cli("down").ok()


def test_shell(t):
    """https://github.com/devcontainers/cli/issues/943"""
    t.image(remoteUser="dev", updateRemoteUserUID=False, postAttachCommand="echo attached")
    result = t.cli("shell", "sh", "-c", "echo $0; id -un; exit 3", "x")
    assert (result.code, result.out) == (3, "x\ndev\n") and "attached" in result.err, vars(result)
    result = t.cli("shell", stdin="echo $PWD\nexit 4\n", ws=False, cwd=t.ws)
    assert (result.code, result.out) == (4, f"/workspaces/x-{t.name}\n"), vars(result)
    assert len(t.containers()) == 1
    # In a terminal.
    script = ("import os, pty, sys\npid, fd = pty.fork()\nif not pid: os.execvp(sys.argv[1], sys.argv[1:])\n"
              "sent, text = False, b''\nwhile True:\n    try: data = os.read(fd, 1000)\n    except OSError: break\n"
              "    if not data: break\n    text += data\n    if not sent and b'$ ' in text[-20:]:\n"
              "        os.write(fd, b'tty; echo $((40 + 2)); exit 5\\n'); sent = True\n"
              "sys.stdout.write(text.decode()); sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))\n")
    result = t.sh(sys.executable, "-c", script, *t.args("shell"), timeout=60)
    assert result.code == 5 and "/dev/pts/" in result.out and "42" in result.out, result.out
    t.write({".devcontainer/devcontainer.json": {"image": "localhost:1/nope"}})
    t.cli("down").ok()
    result = t.cli("shell", "true")
    assert result.code == 1 and not result.out
