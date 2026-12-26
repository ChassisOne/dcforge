#!/usr/bin/env python3
"""Stands in for the Docker CLI: records what it is asked to do in $FAKE_DOCKER_LOG, and pretends
that building works and that every image exists. This compares what the CLIs pass to Docker, for
which nothing has to be built."""

import json
import os
import re
import sys

args = sys.argv[1:]
command = " ".join(args[:2])


def show(path):
    if not os.path.isfile(path):
        return path
    with open(path, errors="replace") as f:
        return f.read()


def record(entry):
    with open(os.environ["FAKE_DOCKER_LOG"], "a") as f:
        f.write(json.dumps(entry, indent=1) + "\n")


def feature_files(folder):
    """What the Features' build reads, without the content of their other files."""
    files = {}
    for path, _, names in sorted(os.walk(folder)):
        if os.path.basename(path) == "ociCache":
            continue  # Upstream leaves its download there.
        for name in sorted(names):
            file = os.path.join(path, name)
            if name.endswith((".env", "devcontainer-features-install.sh", ".buildContent", "Dockerfile")) \
                    or name.startswith("Dockerfile"):
                text = show(file).split("\n")
            else:
                text = oct(os.stat(file).st_mode & 0o777)
            files[os.path.relpath(file, folder)] = text
    return files


def compose():
    """`docker compose` for a project whose first file is JSON."""
    files = [args[i + 1] for i, arg in enumerate(args) if arg == "-f"]
    if "version" in args:
        print(os.environ.get("FAKE_DOCKER_COMPOSE", "5.4.0"))
    elif "config" in args:
        with open(files[0]) as f:
            print(f.read())
    elif "build" in args:
        overrides = [show(file) for file in files[1:]]
        # The Dockerfiles, contexts, and images that the generated file mentions.
        paths = set(re.findall(r"(/[^\s\"',]*devcontainercli[^\s\"',]*)", "\n".join(overrides)))
        folders = {os.path.dirname(p) if os.path.isfile(p) else p for p in paths}
        entry = {"args": args, "overrides": [text.split("\n") for text in overrides],
                 "files": [feature_files(folder) for folder in sorted(folders, key=os.path.basename)
                           if os.path.isdir(folder)]}
        record(entry)
        if "FAKE_DOCKER_FAIL" in os.environ:
            print("the build failed", file=sys.stderr)
            sys.exit(17)
    else:
        record({"args": args, "unexpected": True})
        sys.exit(1)


if args[0] == "compose":
    compose()
elif args[0] == "build" or command == "buildx build":
    entry = {"args": args, "files": {}}
    for i, arg in enumerate(args):
        if arg == "-f":
            entry["dockerfile"] = show(args[i + 1]).split("\n")
        context = re.match(r"dev_containers_feature_content_source=(.*)", arg)
        folder = context and context[1] or i == len(args) - 1 and arg
        if folder and os.path.isdir(folder) and "devcontainercli" in folder:
            entry["files"].update(feature_files(folder))
    record(entry)
    if "FAKE_DOCKER_FAIL" in os.environ:
        print("the build failed", file=sys.stderr)
        sys.exit(17)
elif command == "buildx version":
    version = os.environ.get("FAKE_DOCKER_BUILDX", "0.24.0")
    if version == "no":
        sys.exit(1)
    print(f"github.com/docker/buildx v{version} d0e5e86")
elif args[0] in ("-v", "version"):
    print("Docker version 29.7.0, build 0000000" if args[0] == "-v"
          else os.environ.get("FAKE_DOCKER_ENGINE", "29.7.0"))
elif args[0] == "inspect" and "image" in args:
    metadata = [{"id": "base", "init": True}, {"remoteUser": "dev"}]
    print(json.dumps([{
        "Id": "sha256:1", "Os": "linux", "Architecture": "amd64",
        "Config": {"User": "", "Env": ["PATH=/bin"], "Entrypoint": None, "Cmd": ["sh"],
                   "Labels": {"devcontainer.metadata": json.dumps(metadata)}},
    }]))
elif args[0] == "ps":
    pass
elif args[0] in ("tag", "push", "pull"):
    record({"args": args})
else:
    record({"args": args, "unexpected": True})
    sys.exit(1)
