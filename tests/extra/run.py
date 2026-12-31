#!/usr/bin/env python3
"""Tests what dcforge does and the official Dev Containers CLI does not. Needs Docker or Podman.

    run.py --ours target/release/devcontainer [--docker-path podman] [--jobs 4] [test...]

Everything it creates has the label dcforge.test=1 or a name with `dcforge-x-`, and is removed.
Tests are functions called test_* in the modules next to this one. They get a `Case`.
"""

import argparse
import concurrent.futures
import contextlib
import glob
import hashlib
import importlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback

ROOT = os.path.realpath(os.environ.get("DCFORGE_TEST_DIR", os.path.expanduser("~/dcforge-test/work")))
LABEL = "dcforge.test=1"
BASE = f"dcforge-test/extra:{os.getpid()}"  # Others can run at the same time.
# The same image as on Docker Hub, but without its limit for pulls.
ALPINE = "public.ecr.aws/docker/library/alpine:3.20"
BASE_DOCKERFILE = f"""
FROM {ALPINE}
RUN apk add --no-cache git && adduser -D -u 1234 dev && git config --system user.name t && git config --system user.email t
LABEL {LABEL}
"""


class Skip(Exception):
    """The test does not apply here."""


class Result:
    def __init__(self, process, seconds):
        self.code, self.out, self.err, self.seconds = process.returncode, process.stdout, process.stderr, seconds

    @property
    def json(self):
        return json.loads(self.out.strip().split("\n")[-1])

    def ok(self):
        assert self.code == 0, f"exit code {self.code}\n{self.out}\n{self.err[-3000:]}"
        return self


class Case:
    """A folder for a test, and what it needs to run the CLI and Docker."""

    def __init__(self, options, name):
        self.options, self.name = options, name.replace("_", "-")
        self.podman = "podman" in self.sh(options.docker_path, "-v").out.lower()
        self.folder = os.path.join(ROOT, f"dcforge-x-{self.name}")
        self.ws = os.path.join(self.folder, f"x-{self.name}")  # Compose projects are named after it.
        self.workspaces = []  # Others that the test uses.
        # Not those of the user.
        self.env = {**os.environ, "DCFORGE_RUN_DIR": os.path.join(self.folder, "run"), "DCFORGE_CONFIG_DIR": os.path.join(self.folder, "config"),
                    "CLAUDE_CONFIG_DIR": os.path.join(self.folder, "claude"), "CODEX_HOME": os.path.join(self.folder, "codex")}
        for name in ["DCFORGE_AGENT", "CLAUDECODE", "CODEX_THREAD_ID", "CODEX_SANDBOX"]:  # An agent can run the tests.
            self.env.pop(name, None)
        self.base = ("localhost/" if self.podman else "") + BASE

    def sh(self, *args, env=None, check=False, timeout=170, stdin="", cwd=None):
        started = time.time()
        process = subprocess.run(args, capture_output=True, text=True, timeout=timeout, input=stdin, cwd=cwd,
                                 env={**getattr(self, "env", os.environ), **(env or {})}, check=False)
        result = Result(process, time.time() - started)
        return result.ok() if check else result

    def docker(self, *args, check=True, **kwargs):
        return self.sh(self.options.docker_path, *args, check=check, **kwargs).out.strip()

    def args(self, command, *args, ws=None):
        """The command line of the CLI for the workspace folder."""
        where = [] if ws is False else ["--workspace-folder", ws or self.ws]
        return [self.options.ours, *command.split(), "--docker-path", self.options.docker_path, *where, *args]

    def cli(self, command, *args, ws=None, **kwargs):
        return self.sh(*self.args(command, *args, ws=ws), **kwargs)

    def exec(self, script, **kwargs):
        return self.cli("exec", "sh", "-c", script, **kwargs).ok().out.strip()

    def write(self, files, folder=None):
        for path, content in files.items():
            path = os.path.join(folder or self.ws, path)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as f:
                f.write(content if isinstance(content, str) else json.dumps(content))

    def image(self, **config):
        """An image configuration."""
        run_args = config.pop("runArgs", [])
        config = {"image": self.base, "runArgs": ["--label", LABEL, *run_args], **config}
        self.write({".devcontainer/devcontainer.json": config})

    def compose(self, services=None, app=None, top=None, **config):
        """A Docker Compose configuration with the service `app`."""
        app = {"image": self.base, "command": "sleep 600", "volumes": ["..:/w"], "labels": {"dcforge.test": "1"}, **(app or {})}
        content = {**(top or {}), "services": {"app": app, **(services or {})}}
        config = {"dockerComposeFile": "compose.yml", "service": "app", "workspaceFolder": "/w", **config}
        self.write({".devcontainer/devcontainer.json": config, ".devcontainer/compose.yml": content})

    def inspect(self, name):
        return json.loads(self.docker("inspect", name))[0]

    def containers(self):
        """All containers that belong to the test's folder."""
        ids = self.docker("ps", "-aq", "--no-trunc", check=False).split()
        found = []
        for container in ids:  # One by one, as others can disappear at any time.
            result = self.sh(self.options.docker_path, "inspect", container)
            found += json.loads(result.out) if result.code == 0 else []
        pattern = re.compile(re.escape(self.folder) + r"(?![\w-])")
        return [c for c in found if pattern.search(json.dumps([c["Config"]["Labels"], c.get("Mounts")]))]

    def stop_daemon(self):
        """It then ends when no command runs anymore."""
        with contextlib.suppress(OSError):  # There is none.
            requests = os.open(os.path.join(self.env["DCFORGE_RUN_DIR"], "requests"), os.O_WRONLY | os.O_NONBLOCK)
            os.write(requests, b"stop\n")
            os.close(requests)

    def clean(self):
        self.stop_daemon()
        containers = self.containers()
        projects = {(c["Config"]["Labels"] or {}).get("com.docker.compose.project") for c in containers}
        if containers:  # At once, as Podman does not remove those that others depend on.
            self.docker("rm", "-fv", *[c["Id"] for c in containers], check=False)
        for project in projects - {None}:
            for kind in ["network", "volume"]:
                listed = self.docker(kind, "ls", "-q", "--filter", f"label=com.docker.compose.project={project}", check=False)
                for name in listed.split():
                    self.docker(kind, "rm", name, check=False)
            self.docker("pod", "rm", "-f", f"pod_{project}", check=False)
        tasks = {(c["Config"]["Labels"] or {}).get("dev.dcforge.task") for c in containers} - {None}
        for task in tasks:
            listed = self.docker("volume", "ls", "-q", "--filter", f"label=dev.dcforge.task={task}", check=False)
            for name in listed.split():
                self.docker("volume", "rm", name, check=False)
        for kind in ["network", "volume"]:
            for name in self.docker(kind, "ls", "--format", "{{.Name}}", check=False).split():
                if name.startswith(f"dcforge-x-{self.name}-"):
                    self.docker(kind, "rm", name, check=False)
        names = self.docker("images", "--format", "{{.Repository}}:{{.Tag}}", check=False).split()
        mine = [n for n in names if self.name_in(n)]
        for task in tasks:
            mine += self.docker("images", "-q", "--filter", f"label=dev.dcforge.task={task}", check=False).split()
        if mine:
            self.docker("rmi", "-f", *mine, check=False)
        if os.path.exists(self.folder):
            if self.podman and os.getuid():
                self.sh("podman", "unshare", "rm", "-rf", self.folder)
            else:
                self.docker("run", "--rm", "--label", LABEL, "-v", f"{self.folder}:/x", self.base,
                            "find", "/x", "-mindepth", "1", "-delete", check=False)
            shutil.rmtree(self.folder, ignore_errors=True)

    def name_in(self, image):
        """Whether an image belongs to this test: its name has the hash of a folder, or the test's name."""
        folders = [self.ws, *self.workspaces] + [os.path.join(self.folder, d) for d in ["tree", "tree/sub", "main", "main/.agents/tree"]]
        hashes = [hashlib.sha256(f.encode()).hexdigest() for f in folders]
        name = rf"(^|/)((dcforge-)?x-{self.name}([_:]|-app)|dcforge-test/ports:{self.name}$)"
        return any(h in image for h in hashes) or re.search(name, image)


def run(options, name, function):
    case = Case(options, name)
    started = time.time()
    try:
        case.clean()
        os.makedirs(case.ws)
        function(case)
        outcome, text = "ok", ""
    except Skip as e:
        outcome, text = "skip", str(e)
    except Exception as e:  # pylint: disable=broad-except
        outcome, text = "FAIL", traceback.format_exc(limit=-3) if isinstance(e, AssertionError) else traceback.format_exc()
    finally:
        case.clean()
    return name, outcome, text, time.time() - started


def main():
    # Shells ignore Ctrl-C in jobs that they start with &, and that is inherited.
    signal.signal(signal.SIGINT, signal.default_int_handler)
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--ours", required=True)
    parser.add_argument("--docker-path", default="docker")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("tests", nargs="*", help="names or prefixes without test_, default all")
    options = parser.parse_args()
    options.ours = os.path.abspath(options.ours)
    here = os.path.dirname(os.path.abspath(__file__))
    tests = {}
    for path in sorted(glob.glob(os.path.join(here, "*_tests.py"))):
        module = importlib.import_module(os.path.basename(path)[:-3])
        tests.update({k[5:]: v for k, v in vars(module).items() if k.startswith("test_")})
    if options.tests:
        tests = {k: v for k, v in tests.items() if k.startswith(tuple(options.tests))}
    with tempfile.TemporaryDirectory() as empty:
        build = subprocess.run([options.docker_path, "build", "-q", "-t", BASE, "-f", "-", empty], input=BASE_DOCKERFILE,
                               capture_output=True, text=True, check=False)
    if build.returncode:
        sys.exit(build.stderr)
    counts, again = {}, []

    def show(name, outcome, text, seconds):
        print(f"{outcome:5} {name} ({seconds:.1f} s){'  ' + text if text else ''}", flush=True)

    try:
        with concurrent.futures.ThreadPoolExecutor(options.jobs) as pool:
            jobs = [pool.submit(run, options, name, function) for name, function in tests.items()]
            for job in concurrent.futures.as_completed(jobs):
                result = job.result()
                show(*result)
                if result[1] == "FAIL" and os.path.basename(options.docker_path) == "podman":
                    again.append(result[0])
                else:
                    counts[result[1]] = counts.get(result[1], 0) + 1
        # Podman's builds fail at times when others run or remove images.
        for name in again:
            print(f"{name} runs again, alone:")
            result = run(options, name, tests[name])
            show(*result)
            counts[result[1]] = counts.get(result[1], 0) + 1
    finally:
        subprocess.run([options.docker_path, "rmi", "-f", BASE], capture_output=True, check=False)
    print(f"{counts.get('ok', 0)} of {len(tests)} passed, {counts.get('skip', 0)} skipped, {counts.get('FAIL', 0)} failed" +
          (f", {len(again)} ran again" if again else ""))
    sys.exit(1 if counts.get("FAIL") else 0)


if __name__ == "__main__":
    # The test modules import this one by its name.
    sys.modules["run"] = sys.modules["__main__"]
    main()
