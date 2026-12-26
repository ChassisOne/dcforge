#!/usr/bin/env python3
"""Runs real configurations with the official CLI and dcforge, and compares what happens. Needs Docker and git.

    run.py --upstream path/to/devcontainer --ours target/release/devcontainer [--list] [case...]

cases.json has the official Templates and public repositories, each at a fixed commit. Nothing of them is stored
here. For each CLI in turn this creates the project again and runs `up`, a check in the container, `up` again,
`read-configuration`, and removes everything. Images that were there before stay, and the others are removed at the end
of a case, so that only one needs disk space at a time. The largest case needs about 10 GB.
"""

import argparse
import difflib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.realpath(os.environ.get("DCFORGE_TEST_DIR", os.path.expanduser("~/dcforge-test/work")))


def sh(*args, timeout=1800, **kwargs):
    return subprocess.run(args, capture_output=True, text=True, timeout=timeout, check=False, stdin=subprocess.DEVNULL, **kwargs)


def docker(*args):
    result = sh("docker", *args)
    return result.stdout.split("\n") if result.returncode == 0 else []


def last_json(stdout):
    try:
        return json.loads(stdout.strip().split("\n")[-1])
    except ValueError:
        return stdout


def containers(folder):
    ids = [i for i in docker("ps", "-aq", "--no-trunc") if i]
    found = [json.loads(sh("docker", "inspect", i).stdout or "[]") for i in ids]
    found = [c[0] for c in found if c]
    mine = [c for c in found if re.search(re.escape(folder) + r"(?![\w-])", json.dumps([c["Config"]["Labels"], c["Mounts"]]))]
    # And the other services of the same Compose projects.
    projects = {c["Config"]["Labels"].get("com.docker.compose.project") for c in mine} - {None}
    return [c for c in found if c in mine or c["Config"]["Labels"].get("com.docker.compose.project") in projects]


def state(container):
    config, host, labels = container["Config"], container["HostConfig"], dict(container["Config"]["Labels"] or {})
    for changing in ["com.docker.compose.image", "com.docker.compose.config-hash", "com.docker.compose.container-number"]:
        labels.pop(changing, None)
    return {
        "name": labels.get("com.docker.compose.service", ""), "status": container["State"]["Status"],
        "config": {k: config.get(k) for k in ["User", "Cmd", "Entrypoint", "WorkingDir"]}, "env": sorted(config["Env"] or []),
        "labels": labels, "host": {k: host.get(k) for k in ["Init", "Privileged", "CapAdd", "SecurityOpt", "PortBindings"]},
        "mounts": sorted(f"{m['Type']} {m.get('Name') or m['Source']} {m['Destination']} {m['RW']}" for m in container["Mounts"]),
    }


def clean(folder):
    found = containers(folder)
    projects = {(c["Config"]["Labels"] or {}).get("com.docker.compose.project") for c in found} - {None}
    if found:
        docker("rm", "-fv", *[c["Id"] for c in found])
    for project in projects:
        for kind in ["network", "volume"]:
            for name in docker(kind, "ls", "-q", "--filter", f"label=com.docker.compose.project={project}"):
                if name:
                    docker(kind, "rm", name)
    if os.path.exists(folder):
        # Files can belong to users of the container.
        docker("run", "--rm", "--label", "dcforge.test=1", "-v", f"{folder}:/x", "public.ecr.aws/docker/library/alpine:3.20",
               "find", "/x", "-mindepth", "1", "-delete")
        shutil.rmtree(folder, ignore_errors=True)


def create(case, folder, cli):
    """The files that the Template or the repository has."""
    os.makedirs(folder)
    if "template" in case:
        applied = sh(cli, "templates", "apply", "--workspace-folder", folder, "--template-id", case["template"])
        assert applied.returncode == 0, applied.stderr
        files = {}
        for path, _, names in os.walk(folder):
            for name in names:
                with open(os.path.join(path, name), encoding="utf-8", errors="replace") as f:
                    files[os.path.relpath(os.path.join(path, name), folder)] = f.read()
        return {"printed": last_json(applied.stdout), "files": dict(sorted(files.items()))}
    for command in [["init", "-q"], ["fetch", "-q", "--depth", "1", case["repository"], case["commit"]], ["checkout", "-q", "FETCH_HEAD"]]:
        done = sh("git", "-c", "advice.detachedHead=false", *command, cwd=folder)
        assert done.returncode == 0, done.stderr
    return {}


def normalize(value, ids):
    text = json.dumps(value, indent=1, ensure_ascii=False)
    for i in ids:
        text = text.replace(i, "<id>").replace(i[:12], "<id>")
    text = re.sub(r"[^ \"=]*/container-features/[-.\w]*|[^ \"=]*/dcforge-\d[-.\w]*", "<tmp>", text)
    text = re.sub(r"(docker-compose\.devcontainer\.\w+)-[-0-9a-f]+\.yml", r"\1-<time>.yml", text)
    return re.sub(r"\b[0-9a-f]{64}\b", "<hash>", text)


def remove_images(before):
    new = [i for i in docker("images", "-aq", "--no-trunc") if i and i not in before]
    for image in dict.fromkeys(new):
        docker("rmi", "-f", image)


def run(case, folder, cli, log):
    """What happened, and how long it took."""
    clean(folder)
    report, times = [("files", create(case, folder, cli))], {}
    skip = ["--skip-post-create"] if case.get("skip-post-create") else []
    steps = [
        ("up", ["up", "--workspace-folder", folder, "--include-merged-configuration", *skip]),
        ("check", ["exec", "--workspace-folder", folder, "bash", "-c", case["check"]]),
        ("up again", ["up", "--workspace-folder", folder, *skip]),
        ("read-configuration", ["read-configuration", "--workspace-folder", folder, "--include-merged-configuration"]),
    ]
    for name, args in steps:
        started = time.time()
        result = sh(cli, *args)
        times[name] = time.time() - started
        with open(log, "a", encoding="utf-8") as f:
            f.write(f"$ {' '.join(args)}\n{result.stdout}\n{result.stderr}\n")
        report.append((name, {"exit": result.returncode, "stdout": last_json(result.stdout) if name != "check" else result.stdout}))
        if name == "up":
            found = sorted((state(c) for c in containers(folder)), key=lambda s: s["name"])
            report.append(("containers", found))
    ids = [c["Id"] for c in containers(folder)]
    clean(folder)
    return [(name, normalize(value, ids)) for name, value in report], times


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--upstream")
    parser.add_argument("--ours")
    parser.add_argument("--list", action="store_true", help="only print the names of the cases")
    parser.add_argument("--little-disk", action="store_true", help="remove the images also between the two CLIs")
    parser.add_argument("--log", help="folder for the output of the CLIs", default=tempfile.gettempdir())
    parser.add_argument("cases", nargs="*", help="names or prefixes, default all")
    options = parser.parse_args()
    with open(os.path.join(HERE, "cases.json"), encoding="utf-8") as f:
        cases = json.load(f)
    if options.cases:
        cases = {k: v for k, v in cases.items() if any(k == c or c not in cases and k.startswith(c) for c in options.cases)}
    if options.list:
        print("\n".join(cases))
        return
    clis = [("upstream", os.path.abspath(options.upstream)), ("dcforge", os.path.abspath(options.ours))]
    os.makedirs(options.log, exist_ok=True)
    failed = []
    for name, case in cases.items():
        # Some projects only work in a folder with their own name.
        folder, before = os.path.join(ROOT, f"dcforge-corpus-{name}", case.get("folder", "")).rstrip("/"), set(docker("images", "-aq", "--no-trunc"))
        try:
            results = []
            for who, cli in clis:
                results.append(run(case, folder, cli, os.path.join(options.log, f"{name}-{who}.txt")))
                if options.little_disk:
                    remove_images(before)
            reports, times = zip(*results)
        except (AssertionError, subprocess.TimeoutExpired) as e:
            reports, times = [[("error", str(e))], [("error", "")]], [{}, {}]
        finally:
            clean(folder)
            remove_images(before)
        diff = []
        for (step, a), (_, b) in zip(*reports):
            diff += difflib.unified_diff(a.split("\n"), b.split("\n"), f"{step}, upstream", "dcforge", lineterm="", n=2)
        works = all('"exit": 0' in text for step, text in reports[1] if step in ["up", "check", "up again", "read-configuration"])
        shown = ", ".join(f"{step} {times[0][step]:.1f} s / {times[1][step]:.1f} s" for step in times[0])
        if case.get("fails"):  # With both CLIs, because of the project itself.
            works, shown = not works, f"both fail: {case['fails']}; {shown}"
        result = "DIFF" if diff else "same" if works else "same, but works" if case.get("fails") else "same, but fails"
        print(f"{result}  {name}  ({shown})", *diff, sep="\n", flush=True)
        if result != "same":
            failed.append(name)
    print(f"{len(cases) - len(failed)} of {len(cases)} are as expected{': not ' if failed else ''}{', '.join(failed)}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
