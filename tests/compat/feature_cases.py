"""The scenarios that features.py runs with both CLIs.

A case has `files` for the workspace folder, `steps` with the arguments of the CLI, and optionally
`env`. Placeholders: {ws} the workspace folder, {docker} the replacement for the Docker CLI.
"""

F = "ghcr.io/devcontainers/features"
WS = ["--workspace-folder", "{ws}"]
RESOLVE = ["features", "resolve-dependencies", *WS]
READ = ["read-configuration", *WS, "--docker-path", "{docker}", "--include-features-configuration"]
MERGED = READ + ["--include-merged-configuration"]
OUTDATED = [["outdated", *WS, "--output-format", "json"], ["outdated", *WS]]
UPGRADE = [["upgrade", *WS, "--dry-run"], ["upgrade", *WS]]
FIXTURE_STEPS = [RESOLVE, MERGED, *OUTDATED, *UPGRADE]
INSTALL = "#!/bin/sh\necho installed\n"


def config(features, path=".devcontainer/devcontainer.json", **properties):
    return {path: {"image": "debian:bookworm-slim", "features": features, **properties}}


def local(name, **metadata):
    return {
        f".devcontainer/{name}/devcontainer-feature.json":
            {"id": name, "version": "1.0.0", "name": name, **metadata},
        f".devcontainer/{name}/install.sh": INSTALL,
    }


def info(*args):
    return [["features", "info", mode, *args] for mode in ("manifest", "tags", "dependencies", "verbose")]


def lock(id_, **entry):
    return {"features": {id_: entry}}


OLD_GIT_LFS = f"{F}/git-lfs@sha256:24d5802c837b2519b666a8403a9514c7296d769c9607048e9f1e040e7d7e331c"

CASES = {
    "info-text": {"files": config({}), "steps": info(f"{F}/node:1") + info(f"{F}/docker-in-docker")},
    "info-json": {"files": config({}), "steps": info(f"{F}/node:1", "--output-format", "json")},
    "info-dependencies": {"files": config({}), "steps": [
        ["features", "info", "dependencies", "ghcr.io/codspace/dependson/a:2"],
        ["features", "info", "dependencies", "ghcr.io/devcontainers-contrib/features/ruff:1"]]},
    "info-errors": {"files": config({}), "steps": [
        ["features", "info", "tags", id_, *more]
        for id_ in (f"{F}/does-not-exist", "bad id/", f"{F}/node:9.9.9")
        for more in ([], ["--output-format", "json"])] + [
        ["features"], ["features", "info", "bogus", "a"], ["features", "info", "tags"]]},
    "info-percent": {"files": config({}), "steps": [["features", "info", "tags", f"{F}/no%de"]]},
    "info-connection": {"files": config({}), "steps": [["features", "info", "tags", "localhost:1/a/b"]]},
    "oci": {"files": config({f"{F}/node:1": {"version": "20"}, f"{F}/git": "latest", f"{F}/go:1.2": {}}),
            "steps": FIXTURE_STEPS},
    "oci-many": {"files": config({f"{F}/{n}:1": {} for n in (
        "python", "common-utils", "github-cli", "docker-outside-of-docker", "rust", "git-lfs", "aws-cli")}),
        "steps": FIXTURE_STEPS},
    "oci-digest": {"files": config({OLD_GIT_LFS: {}}), "steps": FIXTURE_STEPS},
    "override-order": {"files": config(
        {f"{F}/{n}:1": {} for n in ("node", "git", "common-utils", "go")},
        overrideFeatureInstallOrder=[f"{F}/go", f"{F}/node"]), "steps": [RESOLVE, READ]},
    "override-order-local": {"files": {
        **config({"./a": {}, "./b": {}, "./c": {}}, overrideFeatureInstallOrder=["./c", "./b"]),
        **local("a"), **local("b"), **local("c")}, "steps": [RESOLVE, READ]},
    "legacy-ids": {"files": config({"node": "18", "golang": {}, "common": {}}), "steps": FIXTURE_STEPS},
    "merged-ids": {"files": config({"gradle": {}, "maven": "3", "java": "17", "jupyterlab": {}}),
                   "steps": [READ, RESOLVE]},
    "unknown-legacy-id": {"files": config({"fish": {}}), "steps": FIXTURE_STEPS},
    "missing": {"files": config({f"{F}/does-not-exist:1": {}}), "steps": FIXTURE_STEPS},
    "missing-registry": {"files": config({"localhost:1/a/b:1": {}}), "steps": [RESOLVE, READ]},
    "github-release": {"files": config({"codspace/features/helloworld": {}}), "steps": [RESOLVE, READ]},
    "additional": {"files": config({f"{F}/git:1": "1"}), "steps": [
        MERGED + ["--additional-features", '{"ghcr.io/devcontainers/features/git:1": "2", "./x": {}, "ghcr.io/devcontainers/features/go:1": {"version": "1.22"}}'],
        MERGED + ["--additional-features", '{"ghcr.io/devcontainers/features/git:1": "2", "ghcr.io/devcontainers/features/go:1": {"version": "1.22"}}']]},
    "local": {"files": {
        **config({"./a": {"x": "1"}, "./b": True, f"{F}/git:1": {}}, postCreateCommand="echo config"),
        **local("a", dependsOn={"./c": {"y": "${localEnv:HOME}"}}, mounts=["source=v,target=/v,type=volume"],
                options={"x": {"type": "string", "default": "0"}}, entrypoint="/e", privileged=True),
        **local("b", installsAfter=["./a", F + "/git"], postCreateCommand={"p": "echo ${containerWorkspaceFolder}"},
                customizations={"vscode": {"extensions": ["b"]}}),
        **local("c", capAdd=["SYS_PTRACE"], extensions=["old"], settings={"a": 1})}, "steps": FIXTURE_STEPS},
    "local-hidden-config": {"files": {
        **config({"./.devcontainer/a": {}, f"{F}/git:1": {}}, path=".devcontainer.json"), **local("a")},
        "steps": FIXTURE_STEPS},
    "local-options-order": {"files": {
        **config({"./a": {}, "./b": {}, "./c": {}}),
        **local("a", dependsOn={"./x": {"o": "b", "n": True}}),
        **local("b", dependsOn={"./x": {"o": "a", "n": True}}),
        **local("c", dependsOn={"./x": {"o": "B"}, "./y": False}),
        **local("x"), **local("y", dependsOn={"./x": "1"})}, "steps": [RESOLVE, READ]},
    "local-cycle": {"files": {
        **config({"./a": {}}), **local("a", dependsOn={"./b": {}}), **local("b", dependsOn={"./a": {}})},
        "steps": [RESOLVE, READ]},
    "local-errors": {"files": {**config({"../outside": {}})}, "steps": [RESOLVE, READ]},
    "local-absolute": {"files": {**config({"/outside": {}})}, "steps": [RESOLVE, READ]},
    "local-missing": {"files": {**config({"./nope": {}})}, "steps": [RESOLVE, READ]},
    "tarball-bad-name": {"files": config({"https://example.com/x.tgz": {}}), "steps": [RESOLVE, READ, *OUTDATED]},
    "tarball-missing": {"files": config({"https://github.com/devcontainers/cli/releases/download/v0/devcontainer-feature-x.tgz": {}}),
                        "steps": [RESOLVE, READ]},
    "no-features": {"files": config({}), "steps": FIXTURE_STEPS},
    "no-config": {"files": {"x": ""}, "steps": FIXTURE_STEPS},
    "outdated-locked": {"files": {
        **config({f"{F}/git:1.0": {}, f"{F}/github-cli:1": {}, f"{F}/node": {}, "./a": {}, f"{F}/git-lfs:99": {}}),
        **local("a"),
        ".devcontainer/devcontainer-lock.json": lock(
            f"{F}/github-cli:1", version="1.0.9", resolved="x",
            integrity="sha256:d22f50b70ed75339b4eed1ba9ecde3a1791f90e88d37936517e3bace0bbad671")},
        "steps": [*OUTDATED, RESOLVE, *UPGRADE, *OUTDATED]},
    "lockfile-invalid": {"files": {
        **config({f"{F}/git:1": {}}), ".devcontainer/devcontainer-lock.json": "{}"}, "steps": [*OUTDATED, RESOLVE]},
    "lockfile-wrong-digest": {"files": {
        **config({f"{F}/git:1": {}}), ".devcontainer/devcontainer-lock.json": lock(
            f"{F}/git:1", version="1.0.0", resolved="x", integrity="sha256:" + "0" * 64)},
        "steps": [RESOLVE, READ, ["upgrade", *WS]]},
    "upgrade-pinned": {"files": {
        ".devcontainer/devcontainer.json":
            '// Comment\n{"image": "x", /* here */ "features": {\n\t"' + F + '/git:1.0": {},\n"' + F + '/node:1": {}}}'},
        "steps": [["upgrade", *WS, "-f", f"{F}/git", "-v", "1.1"],
                  ["upgrade", *WS, "--feature", f"{F}/node:3", "--target-version", "1.3.1", "--dry-run"],
                  ["upgrade", *WS, "--feature", f"{F}/other", "--target-version", "1"],
                  ["upgrade", *WS, "--feature", f"{F}/node"]]},
}

# --- build, recording what is passed to Docker ---

BUILD = ["build", *WS, "--docker-path", "{docker}"]
DOCKERFILE = """# syntax=docker/dockerfile:1.4
ARG BASE=debian
FROM $BASE AS one
USER first
FROM one
ENV NAME=second
USER ${NAME}
"""
BUILD_FEATURES = {
    "./a": {"with-dash": "it's \"$HOME\"", "1st": True}, "./b": "2.0", "./old": True,
    f"{F}/git:1": {"version": "os-provided"}}
BUILD_LOCAL = {
    **local("a", options={"x y": {"type": "string", "default": "d"}, "empty": {"type": "boolean"}},
            containerEnv={"A": "a \"quoted\" \\ ${PATH}", "B": "$HOME"}, description="It's a", deprecated=True,
            documentationURL="https://example.com/a", customizations={"vscode": {"extensions": ["a"]}},
            containerUser="me"),
    **local("b", options={"version": {"type": "string", "default": "1"}}, legacyIds=["old-b"], currentId="new-b"),
    **local("old", installsAfter=["./b"], buildArg="OLD"),
}
CONTAINER_ENV = {"P": "/x:${PATH}", "Q": 'a "b" \\'}


def build_case(files, *options, **env):
    return {"files": files, "steps": [BUILD + list(o) for o in (options or [[]])], "env": env}


def dockerfile(features, text=DOCKERFILE, path=".devcontainer/Dockerfile", **properties):
    build = {"dockerfile": "Dockerfile", **properties.pop("build", {})}
    files = config(features, build=build, **properties)
    del files[".devcontainer/devcontainer.json"]["image"]
    return {**files, path: text}


IMAGE = {**config(BUILD_FEATURES, containerEnv=CONTAINER_ENV, remoteEnv={"R": "${localEnv:HOME}"}), **BUILD_LOCAL}
FROM_DOCKERFILE = {**dockerfile(BUILD_FEATURES, containerEnv=CONTAINER_ENV), **BUILD_LOCAL}
OPTIONS = [
    ["--image-name", "one", "--image-name", "two:3"], ["--no-cache"], ["--no-cache", "--buildkit", "never"],
    ["--cache-from", "x", "--cache-from", "type=local,src=y", "--cache-to", "type=inline"],
    ["--cache-to", "type=registry,ref=z", "--label", "a=b", "--label", "c=d e"],
    ["--platform", "linux/arm64/v8", "--output", "type=oci,dest=/x"], ["--push", "--image-name", "localhost:1/x"],
    ["--push", "true", "--output", "x"], ["--buildkit", "never", "--platform", "linux/amd64"],
    ["--buildkit", "never", "--push"], ["--skip-persisting-customizations-from-features"],
    ["--omit-syntax-directive"], ["--log-level", "bogus"], ["--bogus"], ["positional"]]
for name, files in {"image": IMAGE, "dockerfile": FROM_DOCKERFILE, "image-plain": config({}),
                    "dockerfile-plain": dockerfile({})}.items():
    CASES[f"build-{name}"] = build_case(files, [])
    CASES[f"build-{name}-options"] = build_case(files, *OPTIONS)
    CASES[f"build-{name}-no-buildkit"] = build_case(files, ["--buildkit", "never"])
    CASES[f"build-{name}-no-buildx"] = build_case(files, FAKE_DOCKER_BUILDX="no")
    for version in ["0.7.1", "0.8.0"]:
        CASES[f"build-{name}-buildx-{version}"] = build_case(files, FAKE_DOCKER_BUILDX=version)
    for syntax in ["docker/dockerfile:1.3", "docker/dockerfile:1", "other"]:
        text = f"# syntax={syntax}\n" + DOCKERFILE.split("\n", 1)[1]
        if "dockerfile" in name:
            CASES[f"build-{name}-old-engine-{syntax}"] = build_case(
                {**files, ".devcontainer/Dockerfile": text}, FAKE_DOCKER_ENGINE="20.10.1")
    CASES[f"build-{name}-old-engine"] = build_case(files, FAKE_DOCKER_ENGINE="20.10.1")
CASES.update({
    "build-dockerfile-properties": build_case({**dockerfile(
        BUILD_FEATURES, path="Dockerfile", build={
            "dockerfile": "../Dockerfile", "context": "..", "args": {"BASE": "ubuntu", "N": "1"}, "target": "one",
            "cacheFrom": ["c1", "c2"], "options": ["--add-host", "a:1"]}), **BUILD_LOCAL}, [], ["--cache-from", "c0"],
        ["--buildkit", "never"]),
    "build-dockerfile-image-name": build_case(dockerfile({}, image="named")),
    "build-legacy": build_case(config({"node": "18", "golang": {}})),
    "build-tarball": build_case(config({
        "https://github.com/codspace/tgz-features-with-dependson/releases/download/0.0.2/devcontainer-feature-A.tgz": {}})),
    "build-additional": build_case(IMAGE, ["--additional-features", '{"./b": "3", "ghcr.io/devcontainers/features/go:1": {}}']),
    "build-users": build_case(config({"./a": {}}, remoteUser="remote", containerUser="o'c.d") | local("a")),
    "build-lockfile": build_case(
        config({f"{F}/git:1.0": {}, f"{F}/node:1": {}}), ["--frozen-lockfile"], ["--no-lockfile"], [], ["--frozen-lockfile"],
        ["--experimental-frozen-lockfile"], ["--no-lockfile", "--frozen-lockfile"]),
    "build-lockfile-old": build_case({**config({f"{F}/git:1.0": {}, f"{F}/node:1": {}}),
                                      ".devcontainer/devcontainer-lock.json": lock("other", version="1")},
                                     ["--frozen-lockfile"], []),
    "build-lockfile-wrong": build_case({**config({f"{F}/git:1": {}}), ".devcontainer/devcontainer-lock.json": lock(
        f"{F}/git:1", version="1.0.0", resolved="x", integrity="sha256:" + "0" * 64)}),
    "build-lockfile-corrupt": build_case({**config({f"{F}/git:1": {}}), ".devcontainer/devcontainer-lock.json": "x{"}),
    "build-compose": build_case({".devcontainer.json": {"dockerComposeFile": "x.yml", "service": "a"}},
                                ["--output", "x"], ["--cache-to", "x"]),
    "build-errors": build_case({**config({"fish": {}})}, [], ["--config", "{ws}/nope.json"]),
    "build-no-image": build_case({".devcontainer.json": {}}),
    "build-no-dockerfile": build_case({".devcontainer.json": {"build": {"dockerfile": "nope"}}}),
    "build-no-from": build_case(dockerfile({}, text="RUN x")),
    "build-failing": build_case(IMAGE, FAKE_DOCKER_FAIL="1"),
    "build-failing-dockerfile": build_case(FROM_DOCKERFILE, FAKE_DOCKER_FAIL="1"),
})


def compose(app, features, text=DOCKERFILE, **properties):
    """Compose files are YAML, of which JSON is a subset. fake-docker.py shows them unchanged."""
    files = config(features, dockerComposeFile="compose.json", service="app", **properties)
    del files[".devcontainer/devcontainer.json"]["image"]
    return {**files, ".devcontainer/compose.json": {"services": {"app": app, "db": {"image": "mongo"}}},
            ".devcontainer/Dockerfile": text}


COMPOSE = {
    "image": {"image": "debian:bookworm-slim"},
    "image-options": {"image": "debian:bookworm-slim", "user": "u", "entrypoint": ["e", "f"], "command": "c 'd e'"},
    "dockerfile": {"build": {"context": "{ws}/.devcontainer"}},
    "dockerfile-options": {"image": "named", "user": "u", "build": {
        "context": "{ws}/.devcontainer", "dockerfile": "Dockerfile", "target": "one", "args": {"BASE": "ubuntu"},
        "cache_from": ["c0"], "additional_contexts": {"other": "/other"}}},
}
for name, app in COMPOSE.items():
    files = {**compose(app, BUILD_FEATURES, containerEnv=CONTAINER_ENV), **BUILD_LOCAL}
    CASES.update({
        f"build-compose-{name}": build_case(files, [], ["--image-name", "one"]),
        f"build-compose-{name}-no-features": build_case(compose(app, {}), []),
        f"build-compose-{name}-options": build_case(
            files, ["--no-cache", "--buildkit", "never"], ["--cache-from", "x", "--cache-from", "y"], ["--label", "a=b"],
            ["--skip-persisting-customizations-from-features"], ["--omit-syntax-directive"]),
        f"build-compose-{name}-no-buildx": build_case(files, FAKE_DOCKER_BUILDX="no"),
        f"build-compose-{name}-old-engine": build_case(files, FAKE_DOCKER_ENGINE="20.10.1"),
        f"build-compose-{name}-failing": build_case(files, FAKE_DOCKER_FAIL="1"),
        **{f"build-compose-{name}-{v}": build_case(files, FAKE_DOCKER_COMPOSE=v)
           for v in ["1.29.2", "2.16.0", "2.17.0", "v2.40.3-desktop.1"]},
    })
CASES["build-compose-lockfile"] = build_case(
    compose(COMPOSE["image"], {f"{F}/git:1.0": {}}), ["--frozen-lockfile"], ["--no-lockfile"], [], ["--frozen-lockfile"])

KNOWN = {
    "build-lockfile-corrupt": "the texts of JSON errors are those of Node.js; dcforge also names the file",
    "info-percent": "upstream passes the identifier as a format string, which replaces the %d",
    "info-connection": "the texts of network errors are those of Node.js",
    "missing-registry": "the texts of network errors are those of Node.js",
}
