#!/usr/bin/env python3
"""Compares dcforge with the official Dev Containers CLI for everything about Features that does
not need Docker: resolving them from public registries, their configuration, and lockfiles.

Compares stdout, exit codes, error messages and the files in the workspace. The Docker CLI is
replaced by fake-docker.py, which records what it would have built.

    features.py --upstream path/to/devcontainer --ours target/release/devcontainer
        [--fixtures path/to/upstream/src/test/container-features/configs] [case...]
"""

import argparse
import concurrent.futures
import difflib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

from feature_cases import CASES, KNOWN, FIXTURE_STEPS

HERE = os.path.dirname(os.path.abspath(__file__))


def files(folder):
    result = {}
    for path, _, names in os.walk(folder):
        for name in names:
            file = os.path.join(path, name)
            with open(file, errors="replace") as f:
                result[os.path.relpath(file, folder)] = f.read().split("\n")
    return dict(sorted(result.items()))


def normalize(text):
    text = re.sub(r"[^ \"=]*/tmp-[01]/[^ \"/]*/container-features/[-.\d]+", "<features>", text)
    text = re.sub(r"[^ \"=]*/tmp-[01](/[^ \"/]*)?", "<tmp>", text)
    text = re.sub(r"(docker-compose\.devcontainer\.\w+)-[-0-9a-f]+\.yml", r"\1-<time>.yml", text)
    text = re.sub(r"<(tmp|features)>/(empty-folder|Dockerfile)", r"<build>/\2", text)
    return text


def message(stderr):
    """The first line of the error that ended the command, without upstream's stack trace, or None:
    for some commands upstream only sets the exit code."""
    errors = re.findall(r"^(?:\[[^]]*\] )?(?:\w+ \[)?\w*Error\]?:? (.*)", stderr, re.M)
    return errors[-1] if errors else None


def parse(stdout):
    try:
        value = json.loads(stdout)
        compact = json.dumps(value, separators=(",", ":"), ensure_ascii=False)
        # Otherwise its formatting is compared too.
        return value if compact + "\n" == stdout else stdout.split("\n")
    except ValueError:
        return stdout.split("\n")


def run_case(work, name, case, cli, which):
    folder = os.path.join(work, name, "ws")
    if os.path.exists(folder):
        shutil.rmtree(folder)
    if isinstance(case["files"], str):
        shutil.copytree(case["files"], folder, symlinks=True)
    else:
        for path, content in case["files"].items():
            file = os.path.join(folder, path)
            os.makedirs(os.path.dirname(file), exist_ok=True)
            with open(file, "w") as f:
                content = content if isinstance(content, str) else json.dumps(content, indent=1)
                f.write(content.replace("{ws}", folder))
    temporary = os.path.join(work, name, f"tmp-{which}")
    os.makedirs(temporary, exist_ok=True)
    env = {**os.environ, "TMPDIR": temporary, "FAKE_DOCKER_LOG": os.path.join(folder, "docker.log"),
           "DOCKER_CONFIG": temporary, **case.get("env", {})}
    if which == 0:
        # Remembers compiled code between runs, which is not part of what is measured.
        env["NODE_COMPILE_CACHE"] = os.path.join(work, "node-cache")
    report, seconds = [], 0
    for step in case["steps"]:
        args = [a.replace("{ws}", folder).replace("{docker}", os.path.join(HERE, "fake-docker.py"))
                for a in step]
        started = time.time()
        result = subprocess.run([cli, *args], capture_output=True, text=True, env=env, cwd=folder,
                                timeout=170, stdin=subprocess.DEVNULL)
        seconds += time.time() - started
        entry = {"step": step, "exit": result.returncode, "stdout": parse(result.stdout),
                 "files": files(folder)}
        if result.returncode:
            entry["error"] = message(result.stderr)
        report.append(normalize(json.dumps(entry, indent=1, ensure_ascii=False)))
    return report, seconds


def compare(work, name, case, clis):
    try:
        theirs, their_time = run_case(work, name, case, clis[0], 0)
        ours, our_time = run_case(work, name, case, clis[1], 1)
    except Exception as e:  # pylint: disable=broad-except
        return name, f"{type(e).__name__}: {e}", 0, 0
    diff = []
    for step, a, b in zip(case["steps"], theirs, ours):
        if '"error": null' in a:
            b = re.sub(r'"error": ".*"', '"error": null', b)
        lines = list(difflib.unified_diff(a.split("\n"), b.split("\n"), "upstream", "dcforge",
                                          lineterm="", n=2))
        if lines:
            diff += [f"--- after {step}"] + lines
    return name, "\n".join(diff), their_time, our_time


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--upstream", required=True)
    parser.add_argument("--ours", required=True)
    parser.add_argument("--fixtures", help="also use upstream's test fixtures")
    parser.add_argument("--jobs", type=int, default=8)
    parser.add_argument("cases", nargs="*", help="names or prefixes, default all")
    options = parser.parse_args()
    clis = [os.path.abspath(options.upstream), os.path.abspath(options.ours)]
    cases = dict(CASES)
    if options.fixtures:
        for path, _, names in sorted(os.walk(os.path.abspath(options.fixtures))):
            is_dot = ".devcontainer.json" in names
            if is_dot or os.path.isfile(os.path.join(path, ".devcontainer/devcontainer.json")):
                name = "fixture-" + os.path.relpath(path, options.fixtures).replace("/", "-")
                cases[name] = {"files": path, "steps": FIXTURE_STEPS}
    names = [n for n in cases if not options.cases or n.startswith(tuple(options.cases))]
    failed, known, times = [], [], [0, 0]
    # The path is part of the output, so it should not be a link.
    work = os.path.realpath(tempfile.mkdtemp(prefix="dcforge-features-"))
    try:
        with concurrent.futures.ThreadPoolExecutor(options.jobs) as pool:
            jobs = [pool.submit(compare, work, n, cases[n], clis) for n in names]
            for job in concurrent.futures.as_completed(jobs):
                name, diff, their_time, our_time = job.result()
                times = [times[0] + their_time, times[1] + our_time]
                reason = KNOWN.get(name) if diff else None
                status = "known" if reason else "DIFF" if diff else "same"
                print(f"{status:5} {name}  ({their_time:.1f} s / {our_time:.1f} s)")
                if reason:
                    known.append(name)
                    print(f"    {reason}")
                elif diff:
                    failed.append(name)
                    print(diff)
                sys.stdout.flush()
    finally:
        shutil.rmtree(work)
    print(f"{len(names) - len(failed) - len(known)} of {len(names)} cases are the same,"
          f" {len(known)} have known differences, {len(failed)} differ. Total time in the CLIs:"
          f" upstream {times[0]:.0f} s, dcforge {times[1]:.0f} s")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
