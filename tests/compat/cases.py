"""The scenarios that compare.py runs with both CLIs.

A case has `files` for its folder and `steps`. A step is a list of CLI arguments, a string to run
with sh (for setting things up), or a dict with the arguments in `args` and one of:
  official  True to always run with the official CLI
  stderr  True to also compare stderr, for output of commands
  stdin   text to pass
  terminate  seconds after which to send SIGTERM
  env     more environment variables
  swap    run with the other CLI, to check that they can use each other's containers
Placeholders: {ws} the workspace folder, {id} the container's ID.
"""

import json

BASE = "dcforge-test/base"
LABEL = "dcforge.test=1"

# A small image with a non-root user, metadata, git and a profile that sets variables.
BASE_DOCKERFILE = r"""
FROM alpine:3.20
RUN apk add --no-cache bash git \
 && adduser -D -u 1234 -s /bin/bash dev && adduser -D -u 1300 other \
 && echo 'export FROM_PROFILE=profile' > /etc/profile.d/test.sh \
 && echo 'export FROM_BASHRC=bashrc' > /home/dev/.bashrc && chown dev:dev /home/dev/.bashrc \
 && git init -q /tmp/d && cd /tmp/d && printf 'echo installed "$DOT" > ~/dotfiles-ran\n' > install.sh \
 && chmod +x install.sh && git add . && git -c user.name=t -c user.email=t commit -qm x \
 && git clone -q --bare /tmp/d /dotfiles.git && rm -r /tmp/d
ENV IMAGE_VAR=image
LABEL dcforge.test=1
LABEL devcontainer.metadata='[{"id":"base-feature","remoteEnv":{"META":"${containerEnv:IMAGE_VAR}"},"init":true},{"remoteUser":"dev","containerEnv":{"META_C":"1"},"postCreateCommand":"echo from-image >> hooks.log"}]'
"""

HOOKS = ["onCreateCommand", "updateContentCommand", "postCreateCommand", "postStartCommand",
         "postAttachCommand"]
UP = ["up", "--workspace-folder", "{ws}"]
FULL = UP + ["--include-configuration", "--include-merged-configuration"]
READ = ["read-configuration", "--workspace-folder", "{ws}"]
MERGED = READ + ["--include-merged-configuration"]


def exec_(*command):
    return ["exec", "--workspace-folder", "{ws}", *command]


def config(image=BASE, **properties):
    result = {"image": image} if image else {}
    result.update(properties)
    result["runArgs"] = result.get("runArgs", []) + ["--label", LABEL]
    return {".devcontainer/devcontainer.json": json.dumps(result)}


def dockerfile(text, **build):
    properties = build.pop("properties", {})
    build = {"dockerfile": "Dockerfile", **build}
    build["options"] = build.get("options", []) + ["--label", LABEL]
    return {**config(None, build=build, **properties), ".devcontainer/Dockerfile": text}


ENV = exec_("sh", "-c", "env | grep -v -E '^(HOSTNAME|SHLVL|_)=' | sort; id; pwd")

CASES = {}

# Intended differences.
KNOWN = {
    "read-merged-scratch": "Upstream fails to inspect `FROM scratch`.",
    "error-empty-image": "Upstream pulls an image it has not built when `image` is empty.",
    "up-unknown-user": "Our error message says that the shell in the container ended.",
    "compose-error-exits": "Our error message says that the shell in the container ended.",
}

# Images like `alpine` that are not in `localhost/`.
_SHORT = "Upstream looks for the image in localhost/ only when it builds the image for the user's UID."
KNOWN_PODMAN = {"up-container-user": _SHORT, "up-user-arg": _SHORT, "up-numeric-user": _SHORT}


def case(name, files, *steps):
    assert name not in CASES, name
    CASES[name] = (files, steps)


# --- read-configuration ---

case("read-basic", {".devcontainer/devcontainer.json": """// comment
{
    "name": "x", /* another */
    "image": "alpine:3.20",
    "forwardPorts": [3000, "db:5432",],
    "portsAttributes": {"3000": {"label": "web"}, "10": {}, "a": {}},
    "customizations": {"vscode": {"extensions": ["a.b"]}},
    "number": 1.50, "big": 1e21, "text": "\\u00e9 \\n \u2028 é",
}"""}, READ, ["read-configuration", "--workspaceFolder={ws}"], READ + ["--log-format", "json"])
case("read-dot-file", {".devcontainer.json": '{"image":"alpine:3.20"}'}, READ)
case("read-both-files", {".devcontainer.json": '{"image":"b"}', **config("a")}, READ)
case("read-named", {".devcontainer/one/devcontainer.json": '{"image":"one"}',
                    ".devcontainer/two/devcontainer.json": '{"image":"two"}'},
     READ, READ + ["--config", "{ws}/.devcontainer/two/devcontainer.json"])
case("read-variables", {".devcontainer/devcontainer.json": json.dumps({
    "image": "alpine:3.20", "workspaceFolder": "/w/${localWorkspaceFolderBasename}",
    "workspaceMount": "source=${localWorkspaceFolder},target=/w/x,type=bind",
    "a": "${localWorkspaceFolder} ${containerWorkspaceFolder} ${containerWorkspaceFolderBasename}",
    "b": ["${localEnv:COMPAT_VAR}", "${env:COMPAT_VAR}", "${localEnv:NOPE}", "${localEnv:NOPE:d:e}"],
    "c": {"${localEnv:COMPAT_VAR}": "${containerEnv:PATH}", "d": "${containerEnv:X:y}"},
    "e": "${unknown} ${unknown:x} ${} $x ${localEnv}", "f": "${devcontainerId}"})},
     READ, READ + ["--id-label", "a=b"], READ + ["--id-label", "a=b", "--id-label", "c=d"])
case("read-old-properties", {".devcontainer.json": json.dumps({
    "image": "a", "extensions": ["x.y"], "settings": {"a": 1}, "devPort": 9,
    "customizations": {"vscode": {"extensions": ["z"], "settings": {"b": 2}}}})}, READ)
case("read-override", {".devcontainer.json": '{"image":"a"}', "other.json": '{"image":"o"}'},
     READ + ["--override-config", "{ws}/other.json"],
     ["read-configuration", "--id-label", "a=b", "--override-config", "{ws}/other.json"])
case("read-override-only", {"other.json": '{"image":"o"}'},
     READ + ["--override-config", "{ws}/other.json"])
case("read-git-root", {"sub/dir/.devcontainer.json": '{"image":"a"}'}, "git init -q .",
     ["read-configuration", "--workspace-folder", "{ws}/sub/dir"],
     ["read-configuration", "--workspace-folder", "{ws}/sub/dir", "--mount-workspace-git-root", "false"])
case("read-worktree", {"repo/.devcontainer.json": '{"image":"a"}'},
     "cd repo && git init -q . && git add . && git -c user.name=t -c user.email=t commit -qm x"
     " && git worktree add -q ../tree && printf 'gitdir: ../repo/.git/worktrees/tree\\n' > ../tree/.git",
     ["read-configuration", "--workspace-folder", "{ws}/tree"],
     ["read-configuration", "--workspace-folder", "{ws}/tree", "--mount-git-worktree-common-dir"])
case("read-comma-folder", {"a,b/.devcontainer.json": '{"image":"a"}'},
     ["read-configuration", "--workspace-folder", "{ws}/a,b"])
case("read-compose", {".devcontainer.json": '{"dockerComposeFile":"c.yml","service":"a"}',
                      "c.yml": "services: {a: {image: a}}"}, READ)
case("read-features", {".devcontainer.json": '{"image":"a","features":{"ghcr.io/a/b:1":{}}}'}, READ)
case("read-merged-image", config(
    remoteEnv={"B": "2", "META": None}, mounts=["source=a,target=/a,type=volume"],
    postCreateCommand={"x": "a"}, hostRequirements={"cpus": 2, "memory": "4gb"},
    forwardPorts=[1], portsAttributes={"1": {}}, customizations={"vscode": {"settings": {}}},
    otherPortsAttributes={"onAutoForward": "ignore"}, waitFor="onCreateCommand"), MERGED)
case("read-merged-dockerfile", dockerfile(
    f"ARG TAG=3.20\nARG OTHER\nFROM alpine:$TAG AS first\nFROM {BASE} AS second\n"
    "FROM ${OTHER:-second} AS third\n", args={"TAG": "3.20"}), MERGED)
case("read-merged-target", dockerfile(
    f"FROM {BASE} AS one\nFROM alpine:3.20\n", target="one"), MERGED)
case("read-merged-scratch", dockerfile("FROM scratch\nLABEL a=b\n"), MERGED)
for name, files in {
    "missing": {}, "empty": {".devcontainer.json": ""}, "array": {".devcontainer.json": "[]"},
    "broken": {".devcontainer.json": '{"image":"a" "b":1, c, "d":[1,}'},
    "no-image": {".devcontainer.json": '{"name":"n"}'},
    "empty-image": {".devcontainer.json": '{"image":""}'},
    "missing-dockerfile": {".devcontainer.json": '{"build":{"dockerfile":"nope"}}'},
    "bad-dockerfile": {".devcontainer.json": '{"build":{"dockerfile":"D"}}', "D": "RUN x\n"},
}.items():
    case(f"error-{name}", files, READ, MERGED, UP, exec_("true"))
case("error-arguments", {".devcontainer.json": '{"image":"alpine:3.20"}'},
     [], ["nope"], UP + ["--nope"], READ + ["extra"], UP + ["--id-label", "x"],
     UP + ["--remote-env", "x"], UP + ["--mount", "type=x"], UP + ["--log-level", "x"],
     UP + ["--terminal-rows", "3"], UP + ["--no-lockfile", "--frozen-lockfile"],
     READ + ["--container-id", "nope"], exec_("true") + ["x"], READ + ["--docker-path", "/nope"],
     UP + ["--docker-path", "/nope"], UP + ["--config", "{ws}/other.json"], ["--version"],
     UP + ["--expect-existing-container"],
     ["up", "--override-config", "{ws}/nope.json"], ["up", "--id-label", "a=b"], UP + ["--secrets-file", "{ws}/nope.json"],
     READ + ["--allow-cross-origin-auth-host", "a=b"], ["read-configuration", "--id-label", "a=b"])

# --- up ---

case("up-minimal", config("alpine:3.20"), FULL, FULL, MERGED, ENV,
     UP + ["--remove-existing-container"])
case("up-metadata", config(), FULL, ENV, MERGED, "docker stop -t 1 {id}", exec_("true"), UP, ENV)
case("up-swap", config(postStartCommand="echo start >> hooks.log"), FULL, {"args": ENV, "swap": True},
     {"args": MERGED, "swap": True}, "docker stop -t 1 {id}", {"args": FULL, "swap": True}, ENV)
case("up-env", config(
    containerEnv={"C": "c d", "FOLDER": "${containerWorkspaceFolder}", "N": 1, "Q": "it's \"$x\""},
    remoteEnv={"R": "${containerEnv:C}-r", "PATH": "${containerEnv:PATH}:/x", "L": "${localEnv:COMPAT_VAR}",
               "U": "${containerEnv:NOPE}"}), FULL, ENV,
     exec_("--remote-env", "A=1", "--remote-env", "R=x=y", "sh", "-c", "env | sort"))
case("up-remote-user", config(remoteUser="other"), FULL, ENV)
case("up-root-user", config(remoteUser="root"), FULL, ENV)
case("up-container-user", config("alpine:3.20", containerUser="guest"), FULL, ENV)
case("up-user-arg", config("alpine:3.20", runArgs=["--user", "guest"]), FULL, ENV)
case("up-numeric-user", config("alpine:3.20", remoteUser="1000:1000"), FULL, ENV)
case("up-unknown-user", config("alpine:3.20", remoteUser="nope"), UP)
case("up-keep-uid", config(updateRemoteUserUID=False), UP, ENV)
case("up-uid-never", config(), UP + ["--update-remote-user-uid-default", "never"], ENV)
case("up-options", config(
    init=True, privileged=True, capAdd=["SYS_PTRACE"], securityOpt=["seccomp=unconfined"],
    appPort=["127.0.0.1:18081:81"], shutdownAction="none", hostRequirements={"gpu": "optional"},
    runArgs=["--hostname", "compat", "-e", "RUN_ARG=1"],
    mounts=["type=tmpfs,target=/t", {"type": "bind", "source": "${localWorkspaceFolder}/data",
                                     "target": "/data"}]),
     "mkdir data", FULL + ["--mount", "type=bind,source={ws}/data,target=/data2"], ENV)
case("up-workspace", config(workspaceFolder="/src/sub", workspaceMount="source=${localWorkspaceFolder},target=/src,type=bind"),
     "mkdir sub", FULL, ENV)
case("up-workspace-none", config(workspaceFolder="/tmp", workspaceMount=""), FULL, ENV)
SUB = "dcforge-up-git-subfolder"  # So the harness recognizes its image.
case("up-git-subfolder", {f"{SUB}/{k}": v for k, v in config().items()}, "git init -q .",
     ["up", "--workspace-folder", "{ws}/" + SUB],
     ["exec", "--workspace-folder", "{ws}/" + SUB, "sh", "-c", "pwd; ls -A .."])
case("up-no-override-command", config(overrideCommand=False, runArgs=["-t"]), FULL)
case("up-id-label", config(), UP + ["--id-label", "compat=1", "--id-label", "x=y"],
     ["exec", "--id-label", "compat=1", "--id-label", "x=y", "pwd"],
     ["read-configuration", "--id-label", "compat=1", "--include-merged-configuration"],
     ["exec", "--container-id", "{id}", "sh", "-c", "id; pwd; env | grep META"],
     ["read-configuration", "--container-id", "{id}", "--include-merged-configuration"])
case("up-override-config", {"o.json": config()[".devcontainer/devcontainer.json"]},
     FULL + ["--override-config", "{ws}/o.json"], READ + ["--override-config", "{ws}/o.json"])
case("up-pull-failure", config("localhost:1/nope"), UP)
case("up-run-failure", config(runArgs=["--nope"]), UP)
case("up-start-failure", config(runArgs=["--workdir", "relative"]), UP)
# --- lifecycle ---

case("hooks-forms", config(
    initializeCommand="echo init $COMPAT_VAR >> init.log",
    onCreateCommand="echo create; echo create $PWD $(id -un) >> hooks.log",
    updateContentCommand=["sh", "-c", "echo update \"$1\" >> hooks.log", "-", "a  b"],
    postCreateCommand={"one": "sleep 0.2; echo 1 > one.log", "two": ["cp", "/etc/hostname", "two"],
                       "skipped": ""},
    postStartCommand="echo start $FROM_PROFILE $FROM_BASHRC $META '${containerEnv:IMAGE_VAR}' >> hooks.log",
    postAttachCommand="echo attach >> hooks.log"),
     "chmod 777 .", "rm -f two", FULL, UP, "rm two; docker stop -t 1 {id}", UP, UP + ["--skip-post-attach"])
case("hooks-prebuild", config(**{h: f"echo {h} >> hooks.log" for h in HOOKS}), "chmod 777 .",
     UP + ["--prebuild"], UP + ["--prebuild"], UP + ["--skip-non-blocking-commands"], UP)
case("hooks-wait-for", config(waitFor="postCreateCommand", **{h: f"echo {h} >> hooks.log" for h in HOOKS}),
     "chmod 777 .", UP + ["--skip-post-create"], UP + ["--skip-non-blocking-commands"], UP)
case("hooks-failure", config(onCreateCommand="echo a >> hooks.log; exit 3", postCreateCommand="echo b >> hooks.log"),
     "chmod 777 .", UP, UP)
case("hooks-parallel-failure", config(postCreateCommand={"a": "exit 4", "b": "sleep 0.3; echo b >> hooks.log"},
                                      postStartCommand="echo no >> hooks.log"), "chmod 777 .", UP)
case("hooks-interrupted", config(onCreateCommand="exit 130", postStartCommand="echo yes >> hooks.log"),
     "chmod 777 .", UP)
case("hooks-initialize-failure", config(initializeCommand="exit 5"), UP)
case("hooks-secrets", {**config(postCreateCommand="echo $SECRET >> hooks.log; echo out $SECRET"),
                       "secrets.json": '{"SECRET":"s3cr3t"}'}, "chmod 777 .",
     UP + ["--secrets-file", "{ws}/secrets.json"], exec_("sh", "-c", "echo [$SECRET]"))
case("hooks-dotfiles", config("dcforge-test/base", postCreateCommand="ls -A ~ >> hooks.log"), "chmod 777 .",
     UP + ["--dotfiles-repository", "/dotfiles.git", "--remote-env", "DOT=x y"],
     exec_("sh", "-c", "cat ~/dotfiles-ran; ls -A ~ ~/dotfiles"), UP)
case("hooks-dotfiles-command", config(), UP + [
    "--dotfiles-repository", "/dotfiles.git", "--dotfiles-target-path", "~/dots",
    "--dotfiles-install-command", "install.sh"], exec_("sh", "-c", "cat ~/dotfiles-ran; ls -A ~"))

# --- Dockerfile ---

case("build-basic", dockerfile(f"FROM {BASE}\nCOPY f /f\nENV D=1\n"), "echo hi > .devcontainer/f",
     FULL, ENV, exec_("cat", "/f"), UP + ["--remove-existing-container"])
case("build-args", dockerfile(
    f"ARG B={BASE}\nFROM alpine:3.20 AS x\nRUN echo x > /x\nFROM $B as final\nARG V\nCOPY --from=x /x /x\nENV V=$V\nUSER other\n",
    args={"V": "${localEnv:COMPAT_VAR} z"}, context=".."), FULL, ENV)
case("build-target", dockerfile(f"FROM {BASE} AS one\nENV S=1\nFROM one AS two\nENV S=2\n", target="one"), UP, ENV)
case("build-old", {".devcontainer/devcontainer.json": json.dumps(
    {"dockerFile": "../Dockerfile", "context": "..", "runArgs": ["--label", LABEL]}),
    "Dockerfile": f"FROM {BASE}\nLABEL {LABEL}\nCOPY Dockerfile /d\n"}, UP, ENV)
case("build-classic", dockerfile(f"FROM {BASE}\nENV D=1\n"), UP + ["--buildkit", "never"], ENV)
case("build-no-cache", dockerfile("FROM alpine:3.20\nENV D=1\n"), UP + ["--build-no-cache"], ENV)
case("build-syntax", dockerfile("# syntax=docker/dockerfile:1\nFROM alpine:3.20\nRUN <<EOF\necho a > /a\nEOF\n"),
     UP, exec_("cat", "/a"))
case("build-failure", dockerfile("FROM alpine:3.20\nRUN exit 9\n"), UP)
case("build-metadata", dockerfile(f"FROM {BASE}\n", properties={
    "remoteEnv": {"X": "\"q\" $y \\ '"}, "customizations": {"a": {"b": "${localEnv:COMPAT_VAR}"}}}),
     FULL + ["--omit-config-remote-env-from-metadata"], ENV)

# --- exec ---

case("exec", config(), UP, exec_("sh", "-c", "exit 7"),
     {"args": exec_("sh", "-c", "echo out; echo err >&2"), "stderr": True},
     exec_("sh", "-c", "kill -9 $$"), exec_("printf", "[%s]", "a  b", "$HOME", "", "--flag", "1.0"),
     {"args": exec_("cat"), "stdin": "from stdin\n"}, exec_("nope"),
     {"args": exec_("sleep", "20"), "terminate": 4},
     exec_("--default-user-env-probe", "none", "sh", "-c", "env | sort"), exec_("--", "echo", "--"),
     ["exec", "--workspace-folder", "{ws}", "--container-id", "{id}", "pwd"],
     ["exec", "--container-id", "nope", "pwd"], exec_("--bogus", "pwd"))
for probe in ["none", "loginShell", "interactiveShell", "loginInteractiveShell"]:
    case(f"exec-probe-{probe}", config(userEnvProbe=probe), UP, ENV)
case("exec-session-folder", config(), UP + ["--container-session-data-folder", "/tmp/session"],
     exec_("sh", "-c", "ls /tmp/session"), UP + ["--container-session-data-folder", "/tmp/session"])
case("exec-data-folders", config(), UP + ["--container-data-folder", "/tmp/data",
                                          "--container-system-data-folder", "/tmp/system"],
     exec_("sh", "-c", "ls -A /tmp/data /tmp/system ~"))
case("exec-json", config(), UP + ["--log-format", "json"], exec_("true"),
     ["exec", "--workspace-folder", "{ws}", "--log-format", "json", "sh", "-c", "echo x; exit 3"])

# --- run-user-commands ---

RUN = ["run-user-commands", "--workspace-folder", "{ws}"]
ALL_HOOKS = {hook: f"echo {hook} $EXTRA >> hooks.log" for hook in HOOKS}
SKIPPED = UP + ["--skip-post-create"]
NO_ATTACH = UP + ["--skip-post-attach"]

case("run", config(**ALL_HOOKS), "chmod 777 .", SKIPPED, RUN, RUN, "docker restart -t 1 {id}", RUN)
case("run-after-up", config(**ALL_HOOKS), "chmod 777 .", UP, RUN, ENV)
for flag in ["--skip-non-blocking-commands", "--prebuild", "--skip-post-attach",
             "--stop-for-personalization"]:
    case(f"run{flag[1:]}", config(**ALL_HOOKS), "chmod 777 .", SKIPPED, RUN + [flag], RUN + [flag], RUN)
for wait in HOOKS[:4]:
    case(f"run-wait-for-{wait}", config(waitFor=wait, **ALL_HOOKS), "chmod 777 .", SKIPPED,
         RUN + ["--skip-non-blocking-commands"], RUN)
case("run-up-prebuild", config(**ALL_HOOKS), "chmod 777 .", UP + ["--prebuild"], RUN + ["--prebuild"], RUN)
case("run-options", config(**ALL_HOOKS, remoteEnv={"A": "${containerEnv:IMAGE_VAR}"}), "chmod 777 .",
     "echo '{\"SECRET\": \"hidden\"}' > secrets.json",
     {"args": SKIPPED}, RUN + ["--remote-env", "EXTRA=x", "--secrets-file", "{ws}/secrets.json"],
     RUN + ["--remote-env", "bad"], RUN + ["--secrets-file", "{ws}/nope.json"])
case("run-container-id", config(**ALL_HOOKS), "chmod 777 .", SKIPPED,
     ["run-user-commands", "--container-id", "{id}"],
     ["run-user-commands", "--container-id", "{id}", "--config", "{ws}/.devcontainer/devcontainer.json"],
     ["run-user-commands", "--container-id", "nope"])
case("run-dotfiles", config(**ALL_HOOKS), "chmod 777 .", SKIPPED,
     RUN + ["--dotfiles-repository", "file:///dotfiles.git", "--stop-for-personalization"],
     exec_("sh", "-c", "cat ~/dotfiles-ran; ls -d ~/dotfiles"),
     RUN + ["--dotfiles-repository", "file:///dotfiles.git"])
case("run-parallel", config(postCreateCommand={"a": "echo a > a", "b": ["sh", "-c", "echo b > b"]}),
     "chmod 777 .", SKIPPED, RUN)
for hook in ["onCreateCommand", "postStartCommand"]:
    case(f"run-failing-{hook}", config(**{**ALL_HOOKS, hook: "echo failing; exit 3"}), "chmod 777 .",
         SKIPPED, RUN, RUN)
case("run-failing-parallel", config(postCreateCommand={"a": "true", "b": "exit 4"}), "chmod 777 .",
     SKIPPED, RUN)
case("run-user-probe", config(userEnvProbe="none", remoteUser="other", postCreateCommand="id > id; env | grep FROM > env"),
     "chmod 777 .", SKIPPED, RUN, RUN + ["--default-user-env-probe", "loginShell"])
case("run-errors", config(), RUN, ["run-user-commands"], RUN + ["--config", "{ws}/nope.json"],
     ["run-user-commands", "--id-label", "a=b"], RUN + ["--bogus"])

# --- set-up ---

START = (f"docker run -d --label {LABEL} -v $PWD:/w -w /w -e START=1 " + "{more} " + BASE + " sleep 600")
SET_UP = ["set-up", "--container-id", "{id}"]
STATE = "docker exec {id} sh -c 'cat hooks.log ~/hooks.log /home/*/hooks.log; ls -A ~ /home/*' > state 2> /dev/null || true"
SET_UP_CONFIG = {"config.json": json.dumps({
    **{hook: f"echo {hook} $EXTRA $R >> ~/hooks.log" for hook in HOOKS}, "remoteEnv": {"R": "r-${containerEnv:START}"},
    "customizations": {"x": {"y": 1}}})}

case("setup", SET_UP_CONFIG, START.replace("{more}", ""), SET_UP, STATE, SET_UP, STATE)
case("setup-config", SET_UP_CONFIG, START.replace("{more}", ""), SET_UP + ["--config", "{ws}/config.json"], STATE,
     SET_UP + ["--config", "{ws}/config.json"], STATE, "docker restart -t 1 {id}",
     SET_UP + ["--config", "{ws}/config.json"], STATE)
case("setup-include", SET_UP_CONFIG, START.replace("{more}", "-u other"),
     SET_UP + ["--config", "{ws}/config.json", "--include-configuration", "--include-merged-configuration"], STATE)
case("setup-options", SET_UP_CONFIG, START.replace("{more}", ""),
     SET_UP + ["--config", "{ws}/config.json", "--remote-env", "EXTRA=x", "--skip-non-blocking-commands"], STATE,
     SET_UP + ["--config", "{ws}/config.json", "--skip-post-create"], STATE)
case("setup-dotfiles", SET_UP_CONFIG, START.replace("{more}", ""),
     SET_UP + ["--dotfiles-repository", "file:///dotfiles.git", "--dotfiles-target-path", "~/dots"], STATE)
case("setup-no-metadata", SET_UP_CONFIG,
     START.replace("{more}", "").replace(BASE, "alpine:3.20"), SET_UP + ["--config", "{ws}/config.json"], STATE,
     SET_UP + ["--include-merged-configuration"])
case("setup-failing", {"config.json": '{"postCreateCommand": "exit 5"}'}, START.replace("{more}", ""),
     SET_UP + ["--config", "{ws}/config.json"])
case("setup-errors", SET_UP_CONFIG, ["set-up"], ["set-up", "--container-id", "nope"],
     START.replace("{more}", ""), SET_UP + ["--config", "{ws}/nope.json"], SET_UP + ["--bogus"])

# --- Features ---

FEATURE = {
    ".devcontainer/feature/devcontainer-feature.json": json.dumps({
        "id": "feature", "version": "1.0.0", "containerEnv": {"FEATURE": "1"},
        "postCreateCommand": "echo feature >> hooks.log", "postAttachCommand": "echo attach >> hooks.log"}),
    ".devcontainer/feature/install.sh": "echo installed > /installed\n",
}
case("swap-feature", {**config(features={"./feature": {}}), **FEATURE}, "chmod 777 .",
     {"args": UP, "official": True}, ENV, exec_("cat", "/installed"), READ, MERGED, FULL,
     "docker stop -t 1 {id}", UP)


def feature(id_, install="", **properties):
    """The files of a local Feature that writes what it is run with to /<id>."""
    folder = f".devcontainer/{id_}"
    script = f"""#!/bin/sh
set -e
{{ echo "$(id -un) $_REMOTE_USER $_REMOTE_USER_HOME $_CONTAINER_USER $_CONTAINER_USER_HOME"
  env | grep ^OPT | sort; ls; cat /order 2> /dev/null || true; }} > /{id_}
echo {id_} >> /order
{install}
"""
    return {f"{folder}/devcontainer-feature.json": json.dumps({"id": id_, "version": "1.0.0", **properties}),
            f"{folder}/install.sh": script, f"{folder}/data/file": "data\n"}


FEATURES = {
    **feature("one", options={"optA": {"type": "string", "default": "d"}, "optB": {"type": "boolean", "default": True}},
              containerEnv={"ONE": "1", "PATH": "/one:${PATH}"}, entrypoint="/one-entry.sh",
              install="printf '#!/bin/sh\\necho entry >> /tmp/entry\\nexec \"$@\"\\n' > /one-entry.sh; chmod +x /one-entry.sh",
              mounts=[{"type": "tmpfs", "target": "/t1"}], onCreateCommand="echo one-create >> hooks.log",
              customizations={"vscode": {"extensions": ["a.b"]}}),
    **feature("two", dependsOn={"./one": {"optA": "from two"}}, capAdd=["SYS_PTRACE"], init=True,
              securityOpt=["seccomp=unconfined"], postCreateCommand={"x": "echo two-post >> hooks.log"}),
    **feature("three", installsAfter=["./two"], postStartCommand="echo three-start >> hooks.log")}
USED = {"./three": {}, "./two": {}, "./one": {"optA": "it's \"x\"", "optB": False}}
CAT = exec_("sh", "-c", "cat /order /one /two /three /tmp/entry hooks.log; ls -l /one-entry.sh; env | grep ONE; echo $PATH")
STARTER = "ghcr.io/devcontainers/feature-starter"

for name, files, options in [
    ("image", config(features=USED), []), ("image-plain", config(features=USED), ["--buildkit", "never"]),
    ("dockerfile", dockerfile(f"FROM {BASE}\nENV D=1\nUSER other\n", properties={"features": USED}), []),
    ("dockerfile-plain", dockerfile(f"FROM {BASE}\nENV D=1\nUSER other\n", properties={"features": USED}),
     ["--buildkit", "never"]),
    ("target", dockerfile(f"FROM {BASE} AS a\nENV D=1\nFROM a AS b\nENV D=2\n", target="a",
                          properties={"features": USED}), []),
]:
    case(f"features-{name}", {**files, **FEATURES}, "chmod 777 .", FULL + options, CAT, ENV, MERGED,
         "docker stop -t 1 {id}", UP + options, UP + options + ["--remove-existing-container"])
case("features-additional", {**config(features={"./one": {}}), **FEATURES}, "chmod 777 .",
     FULL + ["--additional-features", '{"./two": {}, "./one": {"optA": "more"}}'], CAT,
     READ + ["--include-features-configuration", "--additional-features", '{"./two": {}}'])
case("features-swap", {**config(features=USED), **FEATURES}, "chmod 777 .", FULL, {"args": CAT, "swap": True},
     {"args": FULL, "swap": True}, {"args": MERGED, "swap": True})
case("features-oci", config(features={f"{STARTER}/hello:1": {"greeting": "hey"}, f"{STARTER}/color": "green"}),
     FULL, exec_("sh", "-c", "hello; color"), UP + ["--remove-existing-container", "--experimental-frozen-lockfile"])
case("features-failing", {**config(features={"./bad": {}}), **feature("bad", install="echo oops; exit 3")}, UP,
     UP + ["--buildkit", "never"])
case("features-options", {**config(features=USED), **FEATURES}, "chmod 777 .",
     FULL + ["--omit-config-remote-env-from-metadata", "--skip-feature-auto-mapping"], CAT,
     ["build", "--workspace-folder", "{ws}", "--skip-persisting-customizations-from-features", "--image-name", "dcforge-test/options"],
     "docker image inspect -f '{{json .Config}}' dcforge-test/options > state; docker rmi -f dcforge-test/options", READ)
PREBUILT = "dcforge-features-prebuilt"  # So the harness recognizes its image.
case("features-prebuilt", {**config(features=USED), **FEATURES,
                           f"{PREBUILT}/.devcontainer.json": json.dumps({
                               "image": "localhost/dcforge-prebuilt", "runArgs": ["--label", LABEL], "features": {}})},
     "chmod 777 .", ["build", "--workspace-folder", "{ws}", "--image-name", "localhost/dcforge-prebuilt"],
     ["up", "--workspace-folder", "{ws}/" + PREBUILT, "--include-merged-configuration"],
     ["exec", "--workspace-folder", "{ws}/" + PREBUILT, "sh", "-c", "cat /order; env | grep ONE; cat hooks.log"],
     "docker rm -f {id}; docker rmi -f localhost/dcforge-prebuilt")

# --- build ---

BUILD = ["build", "--workspace-folder", "{ws}"]
INSPECT = ("for i in {images}; do docker image inspect -f '{{json .Config}} {{.Architecture}}' $i; "
           "docker run --rm --label " + LABEL + " --entrypoint cat $i /order; docker rmi -f $i > /dev/null; done > state 2>&1; true")


def inspect(*images):
    return INSPECT.replace("{images}", " ".join(images))


for name, files in [("image", config()), ("image-features", {**config(features=USED), **FEATURES}),
                    ("dockerfile", dockerfile(f"FROM {BASE}\nENV D=1\n")),
                    ("dockerfile-features", {**dockerfile(f"FROM {BASE}\nENV D=1\n", properties={"features": USED}), **FEATURES})]:
    tag = f"dcforge-test/{name}"
    case(f"cmd-build-{name}", files, BUILD, BUILD + ["--buildkit", "never"],
         BUILD + ["--image-name", f"{tag}:1", "--image-name", f"{tag}:2", "--label", "a=b c", "--label", 'q="x"'],
         inspect(f"{tag}:1", f"{tag}:2"), BUILD,
         BUILD + ["--image-name", f"{tag}:1", "--platform", "linux/amd64", "--no-cache"], inspect(f"{tag}:1"), BUILD)
    # Exports go next to the workspace folder, as their content has times.
    out = "{ws}/../" + f"export-{name}"
    case(f"cmd-build-output-{name}", files,
         BUILD + ["--output", f"type=local,dest={out}"], f"ls {out} > state; cat {out}/order >> state; rm -rf {out}", BUILD,
         BUILD + ["--output", f"type=oci,dest={out}.tar"],
         f"tar tf {out}.tar | grep -v sha256 > state; rm -f {out}.tar", BUILD,
         BUILD + ["--cache-to", f"type=local,dest={out}-cache"], f"ls {out}-cache > state; true",
         BUILD + ["--cache-from", f"type=local,src={out}-cache"], f"rm -rf {out}-cache; true",
         BUILD + ["--cache-to", "type=inline", "--image-name", f"{tag}-o"], inspect(f"{tag}-o"), BUILD)


def registry(port):
    return (f"docker run -d --label {LABEL} --label folder=$PWD --tmpfs /var/lib/registry"
            f" -p 127.0.0.1:{port}:5000 registry:2; sleep 1")


for port, name, files in [(18101, "image", config()), (18102, "features", {**config(features=USED), **FEATURES}),
                          (18103, "dockerfile", dockerfile(f"FROM {BASE}\nENV D=1\n"))]:
    image = f"localhost:{port}/dcforge/push"
    case(f"cmd-build-push-{name}", files, registry(port), BUILD + ["--push", "--image-name", f"{image}:1", "--image-name", f"{image}:2"],
         f"curl -s localhost:{port}/v2/dcforge/push/tags/list > tags; docker rmi -f {image}:1 {image}:2; docker pull -q {image}:1",
         inspect(f"{image}:1"), BUILD + ["--push", "--image-name", f"{image}:3", "--platform", "linux/amd64"],
         f"curl -s localhost:{port}/v2/dcforge/push/tags/list > tags; docker rmi -f {image}:3; true", BUILD,
         BUILD + ["--push", "--image-name", f"{image}:4", "--buildkit", "never"],
         BUILD + ["--push"], BUILD + ["--push", "--output", "type=docker"],
         f"docker rmi -f {image}:4; true")
case("cmd-build-errors", {**config(features={"./bad": {}}), **feature("bad", install="exit 3")}, BUILD,
     BUILD + ["--platform", "linux/amd64", "--buildkit", "never"], BUILD + ["--output", "x", "--buildkit", "never"],
     BUILD + ["--cache-to", "x", "--buildkit", "never"], BUILD + ["--platform", "nope"], ["build", "--nope"],
     BUILD + ["--config", "{ws}/nope.json"], BUILD + ["--image-name", "BAD NAME"])

case("swap-compose", {
    ".devcontainer/devcontainer.json": json.dumps({
        "dockerComposeFile": "compose.yml", "service": "app", "workspaceFolder": "/w",
        "remoteEnv": {"R": "1"}}),
    ".devcontainer/compose.yml": json.dumps({"services": {"app": {
        "image": BASE, "command": "sleep 600", "network_mode": "none",
        "labels": {"dcforge.test": "1"}, "volumes": ["..:/w"]}}})},
     {"args": UP, "official": True}, ENV, READ, MERGED)
