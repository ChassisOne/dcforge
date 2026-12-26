#!/usr/bin/env python3
"""Compares dcforge with the official Dev Containers CLI.

Runs each case with both CLIs in the same folder, one after the other, and compares stdout, exit
codes, the files in the workspace, and the resulting container and image. Needs Docker.
Everything it creates has the label dcforge.test=1 or an image name starting with vsc-dcforge-,
and is removed at the end.

    compare.py --upstream path/to/devcontainer --ours target/release/devcontainer [case...]

With `--docker-path podman` both CLIs use Podman, and so does everything here that runs `docker`.
"""

import argparse
import concurrent.futures
import difflib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from cases import BASE, BASE_DOCKERFILE, CASES, KNOWN, KNOWN_PODMAN, LABEL
import compose_cases  # pylint: disable=unused-import

ROOT = os.path.abspath(os.environ.get("DCFORGE_TEST_DIR", os.path.expanduser("~/dcforge-test/work")))


# Options for the CLIs to use another Docker CLI.
DOCKER_PATH = []
KEEP_ID = False


def with_keep_id(content):
    """Makes the services of a Compose file use the IDs of the local user, which the official CLI does not do."""
    try:
        value = json.loads(content)
    except ValueError:
        return content
    if not isinstance(value, dict) or not isinstance(value.get("services"), dict):
        return content
    for service in value["services"].values():
        if isinstance(service, dict):
            service.setdefault("userns_mode", "keep-id")
    return json.dumps(value, indent=1)


def sh(*args, **kwargs):
    kwargs.setdefault("timeout", 120)
    return subprocess.run(args, capture_output=True, text=True, **kwargs)


def docker(*args):
    return sh("docker", *args)


def containers(folder):
    """The IDs of the containers created for a case, which mount or are labelled with its folder."""
    ids = docker("ps", "-aq", "--no-trunc", "--filter", f"label={LABEL}").stdout.split()
    if not ids:
        return []
    found = json.loads(docker("inspect", *ids).stdout or "[]")
    pattern = re.compile(re.escape(folder) + r"(?![\w-])")
    found = [c for c in found if pattern.search(json.dumps([c["Config"]["Labels"], c["Mounts"]]))
            or c["Config"]["Labels"].get("compat") and folder.endswith("up-id-label")]

    # Docker Compose creates the containers of services at the same time. The dev container's is last.
    def order(container):
        service = container["Config"]["Labels"].get("com.docker.compose.service", "")
        return service == "app", service
    return sorted(found, key=order)


def clean(name, folder):
    found = containers(folder)
    # The projects of Docker Compose, with their networks and volumes.
    for project in {c["Config"]["Labels"].get("com.docker.compose.project", "") for c in found}:
        if project.startswith("dcforge"):
            docker("compose", "-p", project, "down", "-v", "-t", "0")
    for container in found:
        docker("rm", "-fv", container["Id"])
    project = re.sub("[^-_a-z0-9]", "", f"dcforge-{name.lower()}")
    for kind in ["network", "volume"]:  # When creating the container failed.
        for suffix in ["_devcontainer", ""]:
            label = f"label=com.docker.compose.project={project}{suffix}"
            for left in docker(kind, "ls", "-q", "--filter", label).stdout.split():
                docker(kind, "rm", left)
    built = docker("images", "--format", "{{.Repository}}", f"{project}_devcontainer*").stdout.split()
    if built:
        docker("rmi", "-f", *built)
    images = docker("images", "--format", "{{.Repository}}", f"*vsc-dcforge-{name.lower()}-*").stdout.split()
    # Not those of cases whose names start with this one. Podman's names have a registry.
    pattern = rf"(localhost/|docker\.io/library/)?vsc-dcforge-{name.lower()}-[0-9a-f]{{64}}(-\w+)*"
    images = [i for i in images if re.fullmatch(pattern, i)]
    if images:
        docker("rmi", "-f", *images)
    if os.path.exists(folder):
        # Files can belong to users of the container.
        docker("run", "--rm", "--label", LABEL, "-v", f"{folder}:/x", "alpine:3.20",
               "find", "/x", "-mindepth", "1", "-delete")
        shutil.rmtree(folder)


def container_state(c):
    config, host = c["Config"], c["HostConfig"]
    # Empty if the image was built again and nothing refers to the old one any more.
    image = (json.loads(docker("image", "inspect", c["Image"]).stdout or "[]") or [{"Config": {}}])[0]["Config"]
    labels = dict(config["Labels"])
    labels.pop("com.docker.compose.image", None)  # Its digest includes the time.
    if host["NetworkMode"].startswith("container:"):
        labels.pop("com.docker.compose.config-hash", None)  # Includes the ID.
    config["Env"].sort()  # Docker changes the order.
    if "com.docker.compose.project" in labels or DOCKER_PATH:
        # So do Docker Compose and Podman. The names of anonymous volumes are random.
        host["Binds"] = sorted(host["Binds"] or [], key=lambda b: re.sub(r"^[0-9a-f]{64}:", "<volume>:", b))
    return {
        "running": c["State"]["Status"], "restarts": c["RestartCount"],
        "config": {k: config.get(k) for k in
                   ["User", "Env", "Cmd", "Entrypoint", "Image", "WorkingDir", "Tty", "AttachStdout"]},
        "labels": labels, "hostname": config["Hostname"] if config["Hostname"] == "compat" else "",
        "host": {k: host.get(k) for k in
                 ["Binds", "Mounts", "Init", "Privileged", "CapAdd", "SecurityOpt", "PortBindings",
                  "DeviceRequests", "NetworkMode", "UsernsMode"]},
        "mounts": sorted((json.dumps(m, sort_keys=True) for m in c["Mounts"]),
                         key=lambda m: re.sub("[0-9a-f]{64}", "<volume>", m)),
        "image": {k: image.get(k) for k in ["User", "Env", "Labels", "Entrypoint", "Cmd"]},
        "files": sorted(docker("exec", c["Id"], "sh", "-c",
                         "cat /etc/passwd /etc/group /etc/environment; grep PATH /etc/profile;"
                         " ls -ln /home; ls -A /var/devcontainer ~/.devcontainer"
                         " | grep -v total").stdout.split("\n")),
    }


def files(folder):
    result = {}
    for path, dirs, names in os.walk(folder):
        if ".git" in dirs:
            dirs.remove(".git")
        for name in names:
            file = os.path.join(path, name)
            try:
                with open(file, errors="replace") as f:
                    result[os.path.relpath(file, folder)] = f.read()
            except OSError as e:
                result[os.path.relpath(file, folder)] = str(e)
    return dict(sorted(result.items()))


def normalize(text, ids):
    for i in ids:
        text = text.replace(i, "<id>").replace(i[:12], "<id>")
    # Of `docker run` in error messages.
    text = re.sub(r"[^ \"=]*/container-features/[-.\w]*|[^ \"=]*/dcforge-\d[-.\w]*", "<tmp>", text)
    text = re.sub(r"[^ \"=]*/updateUID\.Dockerfile(-[.\d]+)?", "<tmp>/updateUID.Dockerfile", text)
    text = re.sub(r"(docker-compose\.devcontainer\.\w+)-[-0-9a-f]+\.yml", r"\1-<time>.yml", text)
    text = re.sub(r"\b[0-9a-f]{64}(?=/_data|:/|\\\", \\\"(?:Options|Prop))", "<volume>", text)
    text = re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d( )", r"<time>\1", text)
    return re.sub(r"[A-Z][a-z]{2} +\d+ +\d\d:\d\d", "<time>", text)


def without_podman_fixes(text):
    """Leaves out what dcforge does differently on purpose for Docker Compose with Podman. The tests in
    `tests/extra/podman_tests.py` check it."""
    def plain(match):
        return re.sub("[^a-z0-9]", "", match[0])
    # The project names of the official CLI have no punctuation.
    text = re.sub(r"\bdcforge-[-\w]*_devcontainer", plain, text)
    text = re.sub(r'(?<=["@])dcforge-[-\w]+(?="|\.service)', plain, text)
    text = re.sub(r'(?:\b|(?<=\\n))dcforge[-\w]+(?= [-\w]+ [a-z]+\\n)', plain, text)
    text = re.sub(r'("[\w.]*compose\.config-hash": )"\w+"', r'\1"<hash>"', text)
    # It does not use these options.
    text = re.sub(r'"label=disable",\s*(?=")', "", text)
    text = re.sub(r'"SecurityOpt": \[\s*"label=disable"\s*\]', '"SecurityOpt": []', text)
    text = re.sub(r"\\n    security_opt:\\n      - label=disable(?!\\n      -)", "", text)
    text = re.sub(r"\\n      - label=disable", "", text)
    return re.sub(r"\\n    userns_mode: keep-id", "", text)


def parse(stdout):
    """Makes a compact line of JSON, including the order of its keys, easier to compare."""
    try:
        value = json.loads(stdout)
    except ValueError:
        return stdout
    if not isinstance(value, dict):
        return stdout
    requirements = value.get("mergedConfiguration", {}).get("hostRequirements", {})
    if requirements.get("memory") == "-Infinity":
        # Upstream's `Math.max()` of nothing, when there is no metadata at all.
        del value["mergedConfiguration"]["hostRequirements"]
        return value
    compact = json.dumps(value, separators=(",", ":"), ensure_ascii=False) + "\n"
    return value if compact == stdout else [value, stdout]


USES_DOCKER = ["up", "build", "exec", "read-configuration", "run-user-commands", "set-up"]


def run_case(name, clis, which):
    """Runs the steps and returns what happened as text."""
    folder = os.path.join(ROOT, f"dcforge-{name}")
    clean(name, folder)
    if sys.platform == "darwin":
        time.sleep(2)  # The virtual machine remembers for a moment which files the folder had.
    os.makedirs(folder)
    case_files, steps = CASES[name]
    for path, content in case_files.items():
        os.makedirs(os.path.dirname(os.path.join(folder, path)), exist_ok=True)
        with open(os.path.join(folder, path), "w") as f:
            f.write(with_keep_id(content) if KEEP_ID else content)
    report, ids, seconds, errors, exits = [], [], 0, [], []
    env = {**os.environ, "COMPAT_VAR": "compat value"}
    try:
        for step in steps:
            def fill(s):
                return s.replace("{ws}", folder).replace("{id}", ids[-1] if ids else "none")
            if isinstance(step, str):
                if "{id}" in step and not ids:
                    continue  # An earlier step failed, which the report has.
                subprocess.run(["sh", "-c", fill(step)], cwd=folder, env=env, check=True,
                               capture_output=True, timeout=60)
                ids += [c["Id"] for c in containers(folder) if c["Id"] not in ids]
                continue
            step = step if isinstance(step, dict) else {"args": step}
            cli = clis[which if not step.get("swap") else 1 - which]
            if step.get("official"):
                cli = clis[0]
            args = [fill(a) for a in step["args"]]
            if DOCKER_PATH and args and args[0] in USES_DOCKER and "--docker-path" not in args:
                args[1:1] = DOCKER_PATH
            started = time.time()
            process = subprocess.Popen([cli, *args], text=True, env={**env, **step.get("env", {})}, cwd=folder,
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, start_new_session=True)
            try:
                if "terminate" in step:
                    time.sleep(step["terminate"])
                    process.terminate()
                stdout, stderr = process.communicate(step.get("stdin", ""), timeout=120)
            except BaseException:
                # A CLI that hangs would go on when the case runs again, and run commands in its container.
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                raise
            result = subprocess.CompletedProcess(args, process.returncode, stdout, stderr)
            seconds += time.time() - started
            errors.append(f"$ {' '.join(args)}\n{result.stderr}")
            state = containers(folder)
            ids += [c["Id"] for c in state if c["Id"] not in ids]
            stderr = result.stderr if step.get("stderr") else "(not compared)"
            entry = {"stderr": stderr, "step": step["args"], "exit": result.returncode, "stdout": parse(result.stdout),
                     "containers": [container_state(c) for c in state], "files": files(folder)}
            text = normalize(json.dumps(entry, indent=1, ensure_ascii=False), ids)
            report.append(without_podman_fixes(text) if DOCKER_PATH and name.startswith("compose-") else text)
            exits.append(result.returncode)
    finally:
        clean(name, folder)
    return report, seconds, errors, exits


def compare(name, clis, log):
    try:
        (theirs, their_time, their_errors, their_exits), (ours, our_time, our_errors, our_exits) = (
            run_case(name, clis, 0), run_case(name, clis, 1))
    except Exception as e:  # pylint: disable=broad-except
        output = getattr(e, "stderr", b"") or b""
        return name, f"{type(e).__name__}: {e} {output}", 0, 0, False
    diff = []
    commands = [s["args"] if isinstance(s, dict) else s for s in CASES[name][1] if not isinstance(s, str)]
    for command, a, b in zip(commands, theirs, ours):
        lines = list(difflib.unified_diff(a.split("\n"), b.split("\n"), "upstream", "dcforge",
                                          lineterm="", n=2))
        if lines:
            diff += [f"--- after {command}"] + lines
    if log:
        for who, errors in [("upstream", their_errors), ("dcforge", our_errors)]:
            with open(os.path.join(log, f"{name}.{who}.log"), "w") as f:
                f.write("\n".join(errors))
    pairs = list(zip(their_exits, our_exits))
    fixed = any(a and not b for a, b in pairs) and not any(b and not a for a, b in pairs)
    return name, "\n".join(diff), their_time, our_time, fixed


def main():
    global KEEP_ID  # pylint: disable=global-statement
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--upstream", required=True)
    parser.add_argument("--ours", required=True)
    parser.add_argument("--jobs", type=int, default=6)
    parser.add_argument("--docker-path", help="another Docker CLI for both, for example podman")
    parser.add_argument("--keep-id", action="store_true", help="add this option to all Compose services, for rootless Podman")
    parser.add_argument("--log", help="folder for the stderr output of both CLIs")
    parser.add_argument("cases", nargs="*", help="names or prefixes, default all")
    options = parser.parse_args()
    names = [n for n in CASES if not options.cases or n.startswith(tuple(options.cases))]
    clis = [os.path.abspath(options.upstream), os.path.abspath(options.ours)]
    KEEP_ID = options.keep_id
    if options.docker_path:
        DOCKER_PATH.extend(["--docker-path", options.docker_path])
        shims = tempfile.mkdtemp(prefix="dcforge-shim-")
        with open(os.path.join(shims, "docker"), "w") as f:
            f.write(f'#!/bin/sh\nexec {options.docker_path} "$@"\n')
        os.chmod(os.path.join(shims, "docker"), 0o755)
        os.environ["PATH"] = f"{shims}:{os.environ['PATH']}"
    if options.log:
        os.makedirs(options.log, exist_ok=True)

    had_alpine = docker("image", "inspect", "alpine:3.20").returncode == 0
    if not had_alpine:
        docker("pull", "-q", "alpine:3.20")
    built = sh("docker", "build", "-q", "-t", BASE, "-", input=BASE_DOCKERFILE)
    if built.returncode:
        sys.exit(built.stderr)
    failed, fixes, known_names, times = [], [], [], [0, 0]
    known = {**KNOWN, **(KNOWN_PODMAN if options.docker_path else {})}

    def run(names, jobs, last):
        """Returns the cases that differ."""
        again = []
        with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
            for job in concurrent.futures.as_completed([pool.submit(compare, n, clis, options.log) for n in names]):
                name, diff, their_time, our_time, fixed = job.result()
                times[0], times[1] = times[0] + their_time, times[1] + our_time
                result = "same" if not diff else "known" if name in known else "again"
                if result == "again" and last:
                    # With Podman the official CLI fails in some cases that work in ours.
                    result = "fixed" if fixed and options.docker_path else "DIFF"
                    (fixes if result == "fixed" else failed).append(name)
                print(f"{result}  {name}  ({their_time:.1f} s / {our_time:.1f} s)")
                if result == "known":
                    known_names.append(name)
                    print(f"    {known[name]}")
                elif diff:
                    again.append(name)
                    print(diff)
                sys.stdout.flush()
        return again

    try:
        # What differs runs again, alone: Podman's builds fail at times when others remove images, and
        # parallel processes of the official CLI can take the same name for a temporary file.
        run(run(names, options.jobs, False), 1, True)
    finally:
        # The second one is what both CLIs use to pass the Features to the plain builder.
        docker("rmi", "-f", BASE, "dev_container_feature_content_temp")
        # Images that lost their name when they were built again.
        dangling = docker("images", "-q", "--filter", "dangling=true", "--filter", f"label={LABEL}")
        if dangling.stdout:
            docker("rmi", *set(dangling.stdout.split()))
        if not had_alpine:
            docker("rmi", "alpine:3.20")
    same = len(names) - len(failed) - len(fixes) - len(known_names)
    print(f"{same} of {len(names)} cases are the same, {len(known_names)} have known differences,"
          f"{f' {len(fixes)} only work with dcforge,' if fixes else ''}"
          f" {len(failed)} differ. Total time in the CLIs:"
          f" upstream {times[0]:.0f} s, dcforge {times[1]:.0f} s")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
