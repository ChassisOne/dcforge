"""The scenarios with Docker Compose. See cases.py for how they are described.

The generated Compose files are written to `data` in the workspace folder, so they are compared like
its other files. Every project's name starts with `dcforge-`, and all services have the test label.
"""

import json

from cases import BASE, CASES, ENV, FEATURES, HOOKS, LABEL, UP, USED, case, exec_, inspect

DATA = ["--user-data-folder", "{ws}/data"]
CUP = UP + DATA
CFULL = CUP + ["--include-configuration", "--include-merged-configuration"]
CBUILD = ["build", "--workspace-folder", "{ws}", *DATA]
CREAD = ["read-configuration", "--workspace-folder", "{ws}"]
CMERGED = CREAD + ["--include-merged-configuration"]
HOOK_COMMANDS = {h: f"echo {h} >> hooks.log" for h in HOOKS}
PS = ("docker ps -a --filter label=dcforge.test=1 --filter label=com.docker.compose.project.working_dir=$PWD/.devcontainer"
      " --format '{{.Label \"com.docker.compose.project\"}} {{.Label \"com.docker.compose.service\"}} {{.State}}' | sort > state")
STOP = "docker stop -t 0 {id}"
OTHER = {"image": "alpine:3.20", "command": "sleep 600", "network_mode": "none", "labels": {"dcforge.test": "1"}}


def service(**properties):
    result = {"command": "sleep 600", "network_mode": "none", "volumes": ["..:/w"], "labels": {"dcforge.test": "1"}, **properties}
    if "image" not in result and "build" not in result:
        result["image"] = BASE
    return {k: v for k, v in result.items() if v is not None}


def compose(app=None, services=None, files=None, top=None, **properties):
    """A configuration with the service `app`."""
    result = {"dockerComposeFile": "compose.yml", "service": "app", "workspaceFolder": "/w", **properties}
    content = {**(top or {}), "services": {"app": app or service(), **(services or {})}}
    return {".devcontainer/devcontainer.json": json.dumps({k: v for k, v in result.items() if v is not None}),
            ".devcontainer/compose.yml": json.dumps(content, indent=1), **(files or {})}


def built(text=f"FROM {BASE}\nENV D=1\n", app=None, **properties):
    build = {"context": ".", "labels": {"dcforge.test": "1"}, **(app or {}).pop("build", {})}
    files = {".devcontainer/Dockerfile": text}
    return compose(service(build=build, **(app or {})), files=files, **properties)


# --- images ---

case("compose-image", compose(**HOOK_COMMANDS, remoteEnv={"R": "${containerEnv:IMAGE_VAR}"}),
     CMERGED, CFULL, ENV, CMERGED, CFULL, STOP, CFULL, PS,
     ["run-user-commands", "--workspace-folder", "{ws}"], CUP + ["--remove-existing-container"], PS)
case("compose-image-no-files", compose(**HOOK_COMMANDS), CFULL, "rm -r data; " + STOP, CFULL, ENV,
     STOP, CUP + ["--expect-existing-container"])
case("compose-image-features", {**compose(features=USED), **FEATURES}, CMERGED, CFULL, ENV,
     STOP, CUP, exec_("cat", "/order", "/one", "/two", "/three", "/tmp/entry"))
case("compose-image-features-plain", {**compose(features=USED), **FEATURES}, CFULL + ["--buildkit", "never"], ENV,
     STOP, CUP + ["--buildkit", "never"])
case("compose-image-features-no-files", {**compose(features=USED), **FEATURES}, CUP, "rm -r data; " + STOP, CUP, ENV)
case("compose-image-additional-features", {**compose(), **FEATURES},
     CFULL + ["--additional-features", json.dumps(USED)], ENV)
case("compose-image-user", compose(service(user="other")), CFULL, ENV, CMERGED)
case("compose-image-user-id", compose(service(user="1300:1300"), updateRemoteUserUID=False), CFULL, ENV)
case("compose-image-user-features", {**compose(service(user="other"), features=USED), **FEATURES}, CFULL, ENV)
case("compose-minimal", {
    ".devcontainer/devcontainer.json": '{"dockerComposeFile": "compose.yml", "service": "app"}',
    ".devcontainer/compose.yml": """version: '3.8'

services:
  app:
    image: alpine:3.20
    command: sleep 600
    network_mode: none
    volumes:
      - ..:/w:cached
    labels:
      dcforge.test: "1"
"""}, CREAD, CMERGED, CFULL, ENV)

# --- Dockerfiles ---

ARGS = f"ARG V=none\nFROM {BASE} AS base\nARG V\nENV V=$V\nUSER other\nFROM base AS mid\nENV M=1\nFROM base\nENV LAST=1\n"
for name, options in [("", []), ("-plain", ["--buildkit", "never"])]:
    case(f"compose-build{name}", built(**HOOK_COMMANDS), CMERGED, CFULL + options, ENV, STOP, CFULL + options, CMERGED)
    case(f"compose-build-features{name}", {**built(features=USED), **FEATURES}, CFULL + options, ENV, STOP, CUP + options)
    case(f"compose-build-target{name}", {**built(ARGS, {"build": {"target": "mid", "args": {"V": "a b"}}}, features=USED), **FEATURES},
         CMERGED, CFULL + options, ENV)
case("compose-build-args", built(ARGS, {"build": {"args": ["V=x", "UNSET"]}}), CFULL, ENV)
case("compose-build-named", built(app={"image": "dcforge-test/named"}, containerUser="other"), CFULL, ENV,
     "docker rmi -f dcforge-test/named; true")
case("compose-build-user", built(f"FROM {BASE}\nUSER other\n", {"user": "root"}), CFULL, ENV)
case("compose-build-syntax", built(f"# syntax=docker/dockerfile:1\nFROM {BASE}\n"), CFULL)
case("compose-build-short", {**compose(service(build=".")), ".devcontainer/Dockerfile": f"FROM {BASE}\nENV D=1\n"}, CFULL, ENV)
case("compose-build-context", compose(service(build={"context": "..", "dockerfile": "docker/Dev.Dockerfile"}), files={
    "docker/Dev.Dockerfile": f"FROM {BASE}\nCOPY file /copied\n", "file": "content"}), CFULL, exec_("cat", "/copied"))
case("compose-build-no-cache", built(), CUP + ["--build-no-cache"], CUP + ["--build-no-cache", "--remove-existing-container"])
case("compose-build-cache-from", built(), CUP + ["--cache-from", "dcforge-test/missing"],
     CUP + ["--cache-from", "dcforge-test/a", "--cache-from", "dcforge-test/b", "--remove-existing-container"])
case("compose-image-cache-from", compose(), CUP + ["--cache-from", "dcforge-test/missing"])

# --- the file for creating the container ---

case("compose-options", compose(
    service(environment={"FROM_COMPOSE": "1", "E": "compose"}, cap_add=["NET_ADMIN"]), privileged=False,
    mounts=["type=volume,source=dcforge-compose-options,target=/v1", {"type": "volume", "target": "/v2"},
            "source=${localWorkspaceFolder},target=/bound,type=bind,readonly"],
    containerEnv={"E": "it's \"$x\" ${y} \\ \n2", "N": "${localWorkspaceFolderBasename}"},
    capAdd=["SYS_PTRACE", "SYS_ADMIN"], securityOpt=["seccomp=unconfined"], init=True, containerUser="other"),
     CFULL, ENV, "docker volume ls -q --filter name=dcforge-compose-options > state; true")
case("compose-options-mount", compose(), CFULL + [
    "--mount", "type=bind,source={ws},target=/m1", "--mount", "type=volume,source=dcforge-compose-mount,target=/m2,external=false"],
     "docker volume create --label dcforge.test=1 dcforge-compose-external",
     CUP + ["--remove-existing-container", "--mount", "type=volume,source=dcforge-compose-external,target=/m2,external=true"],
     "docker ps -aq --filter volume=dcforge-compose-external | xargs docker rm -fv; docker volume rm dcforge-compose-external")
case("compose-options-privileged", compose(privileged=True), CFULL)
case("compose-options-gpu", compose(hostRequirements={"gpu": "optional"}), CFULL)
case("compose-options-uid", compose(updateRemoteUserUID=False), CFULL, ENV)
case("compose-options-uid-never", compose(), CFULL + ["--update-remote-user-uid-default", "never"], ENV)
case("compose-options-labels", compose(remoteEnv={"Q": "it's $HOME \"q\""}), CUP + ["--id-label", "compat=it's $x"],
     ["exec", "--id-label", "compat=it's $x", "true"])
case("compose-options-omit", compose(remoteEnv={"Q": "1"}), CFULL + ["--omit-config-remote-env-from-metadata"])
PRINTS = "for a; do echo \"[$$a]\"; done > /w/args; sleep 600"
for name, app, properties in [
    ("command", {"command": ["sh", "-c", PRINTS, "x", "a b", "$$HOME"]}, {}),
    ("command-string", {"command": "sh -c 'echo \"$$0\" > /w/args; sleep 600' \"it's\""}, {}),
    ("entrypoint", {"entrypoint": ["sh", "-c", PRINTS, "x"]}, {}),
    ("entrypoint-both", {"entrypoint": ["sh", "-c", PRINTS, "x"], "command": ["y", "z"]}, {}),
    ("override", {"command": "false"}, {"overrideCommand": True}),
    ("no-override", {"command": "sleep 600"}, {"overrideCommand": False}),
]:
    case(f"compose-start-{name}", compose(service(**app), **properties), CUP, "sleep 0.5", ENV)
case("compose-start-image", built(f'FROM {BASE}\nENTRYPOINT ["sh", "-c", "echo \\"$0 $1\\" > /w/args; sleep 600"]\nCMD ["$x", "it\'s"]\n'),
     CUP, "sleep 0.5", ENV)
case("compose-version", {**compose(), ".devcontainer/compose.yml":
                         "# comment\nversion: \"3.8\" # c\n\nservices:\n  app: " + json.dumps(service()) + "\n"}, CFULL)

# --- projects ---

for name, top, env, files in [
    ("top-level", {"name": "dcforge-compose-custom"}, {}, {}),
    ("variable-in-file", {"name": "dcforge-${NAME_PART}"}, {"NAME_PART": "compose-var"}, {}),
    ("env", {"name": "dcforge-compose-custom2"}, {"COMPOSE_PROJECT_NAME": "Dcforge-Compose Env.1"}, {}),
    ("dot-env", {}, {}, {".env": "X=1\nCOMPOSE_PROJECT_NAME= dcforge-compose-dotenv \n"}),
    ("dot-env-crlf", {}, {}, {".env": "COMPOSE_PROJECT_NAME=dcforge-compose-crlf\r\nX=1\r\n"}),
    ("dot-env-config", {}, {}, {".devcontainer/.env": "COMPOSE_PROJECT_NAME=dcforge-compose-dotenv2\n"}),
]:
    case(f"compose-name-{name}", compose(top=top, files=files), {"args": CUP, "env": env}, PS,
         {"args": CUP, "env": env}, ENV)
case("compose-name-Upper_Case.x", compose(), CUP, PS, CUP)
case("compose-name-outside", {**compose(dockerComposeFile="../dcforge-compose Sub/compose.yml"),
                              "dcforge-compose Sub/compose.yml": json.dumps({"services": {"app": service()}})}, CUP, CUP)
case("compose-name-dot-file", {
    ".devcontainer.json": '{"dockerComposeFile": "compose.yml", "service": "app"}',
    "compose.yml": json.dumps({"services": {"app": service(volumes=[".:/w"])}})}, CUP, CUP, exec_("pwd"))
DEFAULTS = {".devcontainer/devcontainer.json": '{"dockerComposeFile": [], "service": "app", "workspaceFolder": "/w"}',
            "docker-compose.yml": json.dumps({"services": {"app": service(volumes=[".:/w"], environment={"FROM_ENV": "${FROM_ENV:-}"})}})}
case("compose-files-default", DEFAULTS, CREAD, CMERGED, CUP, ENV)
case("compose-files-override", {**DEFAULTS, ".env": "FROM_ENV=1\n", "docker-compose.override.yml": json.dumps(
    {"services": {"app": {"environment": {"O": "1"}}}})}, CMERGED, CUP, ENV, CBUILD)
MORE = {"a.yml": DEFAULTS["docker-compose.yml"], "b.yml": json.dumps({"services": {"app": {"environment": {"B": "1"}}}})}
case("compose-files-dot-env", {**DEFAULTS, **MORE, ".env": "COMPOSE_FILE=a.yml:b.yml\n"}, CUP, ENV)
case("compose-files-env", {**DEFAULTS, **MORE}, {"args": CUP, "env": {"COMPOSE_FILE": "a.yml:b.yml"}}, ENV)
case("compose-files-list", compose(dockerComposeFile=["compose.yml", "../more.yml"], files={
    "more.yml": json.dumps({"services": {"app": {"environment": {"MORE": "1"}}}})}), CREAD, CUP, ENV)

# --- several services ---

SERVICES = {"db": OTHER, "other": OTHER, "profiled": {**OTHER, "profiles": ["p"]}}
case("compose-services", compose(services=SERVICES), CUP, PS, STOP, CUP, PS)
case("compose-services-run", compose(services=SERVICES, runServices=["db"]), CUP, PS, STOP, CUP, CUP + ["--remove-existing-container"], PS)
case("compose-services-run-app", compose(services=SERVICES, runServices=["app", "other"]), CUP, PS)
case("compose-services-run-none", compose(services=SERVICES, runServices=[]), CUP, PS)
case("compose-services-profile", compose(service(profiles=["x"]), services=SERVICES, runServices=["app", "profiled"]), CUP, PS)
case("compose-services-depends", compose(service(depends_on=["db"], network_mode="service:db"),
                                         services=SERVICES, runServices=["app"], shutdownAction="stopCompose"), CFULL, PS)
case("compose-services-network", compose(service(network_mode=None), services={
    "db": {k: v for k, v in OTHER.items() if k != "network_mode"}}), CUP,
     exec_("sh", "-c", "ping -c 1 -W 5 db > /dev/null && echo reached"))
case("compose-services-build", {**built(features=USED, services={"two": {**OTHER, "image": "dcforge-test/two", "build": {
    "context": ".", "dockerfile": "Second", "labels": {"dcforge.test": "1"}}}}), **FEATURES, ".devcontainer/Second": "FROM alpine:3.20\nENV TWO=1\n"},
     CUP, PS, CBUILD, "docker rmi -f dcforge-test/two; true")

# --- build ---

for name, files in [("image", compose()), ("image-features", {**compose(features=USED), **FEATURES}),
                    ("dockerfile", built()), ("dockerfile-features", {**built(features=USED), **FEATURES})]:
    tag = f"dcforge-test/compose-{name}"
    case(f"compose-cmd-build-{name}", files, CBUILD, CBUILD + ["--image-name", f"{tag}:1", "--image-name", f"{tag}:2"],
         inspect(f"{tag}:1", f"{tag}:2"), CBUILD + ["--image-name", f"{tag}:3", "--buildkit", "never", "--no-cache"],
         inspect(f"{tag}:3"), CUP, CBUILD + ["--label", "a=b"])
case("compose-cmd-build-named", built(app={"image": "dcforge-test/build-named"}), CBUILD, inspect("dcforge-test/build-named"))
# `--push` and `--platform` only work in dcforge, see tests/extra.
case("compose-cmd-build-errors", compose(), CBUILD + ["--output", "x"], CBUILD + ["--cache-to", "x"], CBUILD + ["--image-name", "BAD NAME"],
     CBUILD + ["--push", "--output", "x"])

# --- errors ---

case("compose-error-service", compose(service="nope"), CREAD, CMERGED, CUP, CBUILD)
case("compose-error-no-service", compose(service=None), CMERGED, CUP, CBUILD)
case("compose-error-no-file", compose(dockerComposeFile="missing.yml"), CREAD, CMERGED, CUP, CBUILD)
case("compose-error-yaml", {**compose(), ".devcontainer/compose.yml": "a: [\n"}, CMERGED, CUP, CBUILD)
case("compose-error-dockerfile", compose(service(build=".")), CMERGED, CUP, CBUILD)
case("compose-error-image", compose(service(image="localhost:1/dcforge/missing")), CMERGED, CUP, CBUILD)
case("compose-error-build", built(f"FROM {BASE}\nRUN exit 3\n"), CUP, CBUILD)
case("compose-error-start", compose(service(volumes=["/dev/null:/etc/x/y", "/dev/null:/etc/x"], cap_add=["NOPE"])), CUP)
case("compose-error-exits", compose(service(command="false")), CUP)
case("compose-error-expect", compose(), CUP + ["--expect-existing-container"])
case("compose-error-hook", compose(postCreateCommand="exit 4"), CUP)
case("compose-error-lockfile", compose(features={"ghcr.io/devcontainers/feature-starter/hello:1": {}}),
     CUP + ["--frozen-lockfile"], CBUILD + ["--no-lockfile"], CBUILD, CBUILD + ["--frozen-lockfile"])
case("compose-error-no-workspace", compose(),
     ["up", "--config", "{ws}/.devcontainer/devcontainer.json", "--id-label", "compat=1", *DATA],
     ["up", "--override-config", "{ws}/.devcontainer/devcontainer.json", "--id-label", "compat=1", *DATA])

# --- another Docker Compose ---

# Pretends to be another version, or a Docker CLI without the plugin.
PRETEND = """#!/bin/sh
{plugin}
for a; do shift; [ "$a" = version ] && {{ [ "{version}" = none ] && exit 1; echo "{version}"; exit; }}; set -- "$@" "$a"; done
exec docker {command} "$@"
"""
NO_PLUGIN = """[ "$1" = compose ] && { echo "docker: unknown command: docker compose" >&2; exit 1; }"""
OLD = PRETEND.format(plugin='[ "$1" = compose ] || exec docker "$@"', version="{v}", command="")
for name, version, files in [
    ("1.29.2", "1.29.2", built()), ("1.20", "1.20.1", compose()), ("2.7", "v2.7.0", built()),
    ("2.16", "2.16.0", {**built(features=USED), **FEATURES}), ("unknown", "dev", {**compose(features=USED), **FEATURES}),
]:
    case(f"compose-cli-{name}", {**files, "docker.sh": OLD.replace("{v}", version)}, "chmod +x docker.sh",
         CUP + ["--docker-path", "{ws}/docker.sh"], PS)
STANDALONE = {"docker.sh": f"#!/bin/sh\n{NO_PLUGIN}\nexec docker \"$@\"\n",
              "compose.sh": PRETEND.format(plugin="", version="2.40.0", command="compose")}
ALONE = ["--docker-path", "{ws}/docker.sh", "--docker-compose-path", "{ws}/compose.sh"]
case("compose-cli-standalone", {**compose(), **STANDALONE}, "chmod +x docker.sh compose.sh",
     CMERGED + ALONE, CUP + ALONE, CBUILD + ALONE, CUP + ["--docker-compose-path", "{ws}/compose.sh"])
case("compose-cli-missing", {**compose(), **STANDALONE}, "chmod +x docker.sh",
     CMERGED + ALONE[:2] + ["--docker-compose-path", "/nonexistent/docker-compose"],
     CUP + ALONE[:2] + ["--docker-compose-path", "/nonexistent/docker-compose"])
case("compose-cli-docker-arg", compose(), CUP + ["--docker-arg=--log-level", "--docker-arg=error"], CMERGED)

# --- both CLIs with the same container ---

for name, files in [("image", compose(**HOOK_COMMANDS)), ("features", {**built(features=USED), **FEATURES})]:
    case(f"compose-swap-{name}", files, {"args": CUP, "official": True}, CFULL, ENV, CMERGED, STOP, CFULL, ENV)
    case(f"compose-swap-back-{name}", files, CUP, {"args": CFULL, "swap": True}, {"args": ENV, "swap": True},
         STOP, {"args": CFULL, "swap": True})
