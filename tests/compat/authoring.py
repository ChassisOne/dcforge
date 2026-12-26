#!/usr/bin/env python3
"""Compares the commands for authors of Features and Templates with the official CLI.

    authoring.py --upstream path/to/devcontainer --ours target/release/devcontainer
        [--fixtures path/to/upstream/src/test] [--registry localhost:18200] [--features-test] [case...]

`package` and `generate-docs` need nothing else. `publish`, `templates apply` and `templates metadata`
need a registry, which must be a local one: with `--start-registry` the script starts a container with
`registry:2` and removes it at the end. `--features-test` also compares `features test`, with Docker.
What is published by one CLI is also used with the other one.
"""

import argparse
import difflib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

LABEL = "dcforge.test=1"
DEBIAN = "public.ecr.aws/docker/library/debian:stable-slim"
BASE = f"dcforge-test/authoring:{os.getpid()}"
CLIS = {}
REGISTRY = None
WHO = ["official", "dcforge0"]  # Of the same length.
CASES = {}


def case(needs=None):
    return lambda function: CASES.setdefault(function.__name__, (function, needs)) and function


def write(folder, files):
    for name, content in files.items():
        path = os.path.join(folder, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        if isinstance(content, dict):
            content = json.dumps(content)
        with open(path, "wb") as f:
            f.write(content if isinstance(content, bytes) else content.encode())
        if name.endswith(".sh"):
            os.chmod(path, 0o755)


def tree(folder):
    result = {}
    for path, _, names in os.walk(folder):
        for name in names:
            file = os.path.join(path, name)
            with open(file, "rb") as f:
                content = f.read()
            name = os.path.relpath(file, folder)
            if name.endswith(".tgz"):
                content = archive(content)
            elif b"\0" in content:
                content = repr(content)
            else:
                content = content.decode()
            result[name] = [oct(os.stat(file).st_mode & 0o777), content]
    return dict(sorted(result.items()))


def archive(content):
    result = {"compressed": content[:2] == b"\x1f\x8b"}
    with tarfile.open(fileobj=io.BytesIO(content)) as tar:
        for entry in tar:
            text = tar.extractfile(entry).read().decode(errors="replace") if entry.isfile() else entry.linkname
            if entry.name == "./devcontainer-template.json":
                text = template_metadata(text)
            result[entry.name] = [entry.type.decode(), oct(entry.mode & 0o777), text]
    return dict(sorted(result.items()))


def template_metadata(text):
    """The order of the files in it is random in the official CLI."""
    value = json.loads(text)
    for template in value.get("templates", [value]):
        template.get("files", []).sort()
    return value


class Run:
    """The steps of a case with one CLI."""
    def __init__(self, who, folder):
        self.who, self.folder, self.report, self.seconds = who, folder, [], 0
        self.namespace = f"{who}/{os.path.basename(folder)}"

    def cli(self, *args, who=None, **options):
        started = time.time()
        env = {**os.environ, "TMPDIR": self.folder + "-tmp"}
        os.makedirs(env["TMPDIR"], exist_ok=True)
        result = subprocess.run([CLIS[who or self.who], *args], capture_output=True, text=True, cwd=self.folder,
                                timeout=600, env=env, stdin=subprocess.DEVNULL, **options)
        self.seconds += time.time() - started
        stdout = result.stdout
        try:
            stdout = json.loads(stdout)
            if isinstance(stdout, dict) and "files" in stdout:
                stdout["files"].sort()
        except ValueError:
            pass
        self.add([a for a in args if not a.startswith("/")], {"exit": result.returncode, "stdout": stdout})
        with open(f"{self.folder}-{self.who}.log", "a") as f:
            f.write(f"$ {args}\n{result.stderr}\n")
        return result

    def add(self, name, value):
        text = json.dumps([name, value], indent=1, ensure_ascii=False)
        # Archives include times.
        text = re.sub(r'"digest": "sha256:\w{64}"', '"digest": "<digest>"', text)
        text = text.replace(self.folder, "{folder}").replace(self.who, "{who}")
        self.report.append(text)

    def files(self, name="."):
        self.add(f"files in {name}", tree(os.path.join(self.folder, name)))

    def get(self, path, accept="*/*"):
        request = urllib.request.Request(f"http://{REGISTRY}/v2/{path}", headers={"accept": accept})
        try:
            with urllib.request.urlopen(request) as response:
                return response.read()
        except urllib.error.HTTPError as e:
            return json.dumps({"error": e.code}).encode()

    def published(self, name=""):
        """The tags and what they contain."""
        path = self.namespace + (f"/{name}" if name else "")
        tags = json.loads(self.get(f"{path}/tags/list")).get("tags") or []
        result = {}
        for tag in sorted(tags):
            manifest = json.loads(self.get(f"{path}/manifests/{tag}", "application/vnd.oci.image.manifest.v1+json"))
            layer = manifest["layers"][0]
            content = self.get(f"{path}/blobs/{layer['digest']}")
            assert len(content) == layer["size"], layer
            layer["content"] = archive(content) if name else template_metadata(content)
            if name:
                layer["size"] = "-"
                metadata = manifest["annotations"]["dev.containers.metadata"]
                manifest["annotations"]["dev.containers.metadata"] = template_metadata(metadata)
            result[tag] = manifest
        self.add(f"published {name}", result)


def feature(name, version="1.0.0", **more):
    metadata = {"id": name, "version": version, "name": f"The {name}", **more}
    return {f"src/{name}/devcontainer-feature.json": "// comment\n" + json.dumps(metadata, indent=2),
            f"src/{name}/install.sh": f"#!/bin/sh\necho {name} > /{name}\n"}


OPTIONS = {
    "one": {"type": "string", "proposals": ["a", "b"], "default": "a", "description": "The $first|one"},
    "two": {"type": "boolean", "default": False}, "three": {"type": "string", "default": ""},
    "four": {"type": "string"}, "five": {"description": "No type", "default": 5},
}
COLLECTION = {
    **feature("plain"),
    **feature("full", "2.3.4", description="It costs $5 & more.", options=OPTIONS, deprecated=True,
              legacyIds=["old", "older"], customizations={"vscode": {"extensions": ["a.b", "c.d"]}}, dependsOn={}),
    "src/full/NOTES.md": "Some *notes*, $5.\n", "src/full/README.md": "old",
    "src/full/sub/data.bin": b"\0\1\2\xff", "src/full/sub/deep/x": "x",
    "src/.hidden/x": "", "src/empty/x": "", "src/file.txt": "text",
}
TEMPLATE = {
    "src/demo/devcontainer-template.json": {
        "id": "demo", "version": "1.2.3", "name": "Demo", "description": "A demo",
        "options": {"tag": {"type": "string", "default": "latest", "description": "Tag"},
                    "flag": {"type": "boolean", "default": True}, "off": {"type": "boolean", "default": False}},
        "optionalPaths": [".github/*", "docs/*", "one.txt"]},
    "src/demo/.devcontainer/devcontainer.json":
        '{\n    // Comment\n    "image": "alpine:${templateOption:tag}",\n    "features": {"ghcr.io/devcontainers/features/git:1": {}, "./local": {}},\n'
        '    "x": "${templateOption: flag }${templateOption:off}${templateOption:unknown}${localEnv:HOME}"\n}\n',
    "src/demo/.github/workflow.yml": "on: push\n", "src/demo/docs/a": "a", "src/demo/docs/b/c": "c",
    "src/demo/one.txt": "${templateOption:tag}", "src/demo/README.md": "readme", "src/demo/NOTES.md": "Notes",
    "src/demo/run.sh": "#!/bin/sh\n",
    "src/other/devcontainer-template.json": {"id": "other", "version": "0.1.0", "name": "Other"},
    "src/other/.devcontainer.json": {"build": {"dockerfile": "Dockerfile"}}, "src/other/Dockerfile": "FROM alpine",
}


@case()
def package(run):
    write(run.folder, COLLECTION)
    run.cli("features", "package", "src")
    run.files("output")
    run.cli("features", "package", "./src")  # Exists.
    run.cli("features", "package", "-f", "-o", "other/folder", "src/full")
    run.files("other")
    run.cli("features", "package", "--force-clean-output-folder", "src/full", "--output-folder", "other/folder")
    run.files("other")
    run.cli("features", "package", "nope")
    run.cli("features", "package", "src", "extra")


@case()
def package_errors(run):
    write(run.folder, {**feature("a"), "bad/x/devcontainer-feature.json": {"id": "x", "name": "x", "version": "1"},
                       "none/x": "", **{k.replace("src/a", "anon/a"): v.replace('"version"', '"v"')
                                        for k, v in feature("a").items()}})
    for target in ["bad", "none", "anon", "anon/a", "src/a"]:
        # The official CLI leaves the archive of an incomplete Feature behind.
        if run.cli("features", "package", "-f", target).returncode == 0:
            run.files("output")


@case()
def docs(run):
    write(run.folder, {**COLLECTION, "src/noid/devcontainer-feature.json": "{}"})
    run.cli("features", "generate-docs", "-p", "./src", "-n", "me/repo")
    run.files("src")
    run.cli("features", "generate-docs", "--project-folder", "./src", "--namespace", "me/repo", "--registry", "x.io",
            "--github-owner", "me", "--github-repo", "repo")
    run.files("src")
    run.cli("features", "generate-docs", "-p", "nope", "-n", "me/repo")
    run.cli("features", "generate-docs", "-p", "src")


@case()
def docs_templates(run):
    write(run.folder, TEMPLATE)
    run.cli("templates", "generate-docs", "-p", "src", "--github-owner", "me", "--github-repo", "repo")
    run.files("src")


def publish_features(run, *more):
    return run.cli("features", "publish", "src", "-r", REGISTRY, "-n", run.namespace, *more)


@case("registry")
def publish(run):
    write(run.folder, COLLECTION)
    publish_features(run)
    for name in ["plain", "full", "old", "older", ""]:
        run.published(name)
    publish_features(run, "--log-level", "trace")
    write(run.folder, {**feature("plain", "1.0.1"), **feature("new", "0.1.0-beta.1")})
    publish_features(run)
    write(run.folder, feature("plain", "1.1.0"))
    publish_features(run)
    write(run.folder, {**feature("plain", "1.0.2"), **feature("new", "0.0.9")})
    publish_features(run)
    write(run.folder, feature("plain", "2.0.0"))
    publish_features(run)
    for name in ["plain", "new", ""]:
        run.published(name)
    for who in WHO:
        run.cli("features", "info", "tags", f"{REGISTRY}/{run.namespace}/plain", "--output-format", "json", who=who)
    write(run.folder, feature("plain", "x"))
    publish_features(run)


@case("registry")
def publish_errors(run):
    write(run.folder, feature("a"))
    run.cli("features", "publish", "src", "-r", REGISTRY)
    run.cli("features", "publish", "src", "-r", REGISTRY, "-n", "Not Valid!")
    run.cli("features", "publish", "nope", "-r", REGISTRY, "-n", run.namespace)
    run.cli("features", "publish", "src", "-r", "localhost:1", "-n", run.namespace)
    write(run.folder, {"bad/x/devcontainer-feature.json": "{}"})
    run.cli("features", "publish", "bad", "-r", REGISTRY, "-n", run.namespace)
    run.published("a")


@case("registry")
def templates(run):
    write(run.folder, TEMPLATE)
    run.cli("templates", "publish", "src", "-r", REGISTRY, "-n", run.namespace)
    run.cli("templates", "publish", "src/demo", "-r", REGISTRY, "-n", run.namespace)
    for name in ["demo", "other", ""]:
        run.published(name)
    template = f"{REGISTRY}/{run.namespace}/demo"
    for user, who in enumerate(WHO):
        run.cli("templates", "metadata", template, who=who)
        run.cli("templates", "metadata", template + ":9", who=who)
        run.cli("templates", "metadata", "Not valid", who=who)
        apply = lambda folder, *more, who=who, user=user: (  # pylint: disable=unnecessary-lambda-assignment
            os.makedirs(os.path.join(run.folder, str(user), folder)),
            run.cli("templates", "apply", "-t", template, "-w", f"{user}/{folder}", *more, who=who),
            run.files(f"{user}/{folder}"))
        apply("default")
        apply("options", "--template-args", '{"tag": "3.20", "flag": "no", "off": "yes"}')
        apply("features", "-f", '[{"id": "ghcr.io/x/y:1", "options": {"a": "b"}}, {"id": "ghcr.io/x/z"},'
              ' {"id": "ghcr.io/devcontainers/features/git:1", "options": {"version": "2"}}]')
        apply("omit", "--omit-paths", '[".github/*", "docs/b/*", "one.txt"]', "--tmp-dir", f"{run.folder}/tmp-{user}")
        for number, arguments in enumerate([["-a", "{"], ["-a", '{"tag": 1}'], ["-a", "[]"], ["-f", "{}"], ["-f", "[{}]"],
                                            ["--omit-paths", "{}"], ["-t", template + ":9"]]):
            apply(f"error{number}", *arguments)
        run.cli("templates", "apply", who=who)


TESTS = {
    **feature("hello", options={"greeting": {"type": "string", "proposals": ["hey", "hi"], "default": "hey"}}),
    "src/hello/install.sh": '#!/bin/sh\necho "$GREETING" >> /hello\n',
    # The file belongs to root, not to who runs the CLI.
    **feature("color", onCreateCommand="touch marker"),
    "test/hello/test.sh": "#!/bin/bash\nset -e\nsource dev-container-features-test-lib\n"
                          "check greeting grep hey /hello\ncheck user [ $(whoami) = root ]\nreportResults\n",
    "test/hello/duplicate.sh": "#!/bin/bash\nset -e\nsource dev-container-features-test-lib\n"
                               'check both [ "$(sort /hello | tr -d "\\n")" = "heyhi" ]\n'
                               'check env [ "$GREETING$GREETING__DEFAULT" = hihey ]\nreportResults\n',
    "test/hello/scenarios.json": {
        "say_hi": {"image": BASE, "features": {"hello": {"greeting": "hi"}}},
        "dockerfile": {"build": {"dockerfile": "Dockerfile"}, "features": {"hello": {}, "color": {}}}},
    "test/hello/say_hi.sh": "#!/bin/bash\nsource dev-container-features-test-lib\ncheck hi grep hi /hello\nreportResults\n",
    "test/hello/dockerfile.sh": "#!/bin/bash\nsource dev-container-features-test-lib\n"
                                "check file cat /file\ncheck color cat /color\nreportResults\n",
    "test/hello/dockerfile/Dockerfile": f"FROM {BASE}\nRUN touch /file\n",
    "test/color/test.sh": "#!/bin/bash\nsource dev-container-features-test-lib\ncheck fails false\nreportResults\n",
    "test/_global/scenarios.json": {"all": {"image": BASE, "remoteUser": "nobody", "updateRemoteUserUID": False, "features": {"color": {}}}},
    "test/_global/all.sh": "#!/bin/bash\nwhoami\ncat /color\n",
}


@case("docker")
def features_test(run):
    # What is built from it inherits the label.
    label = f"dcforge.test.run={os.getpid()}"
    subprocess.run(["docker", "build", "-q", "-t", BASE, "-"], input=f"FROM {DEBIAN}\nLABEL {LABEL} {label}\n", text=True,
                   check=True, capture_output=True)
    try:
        run_features_test(run)
    finally:
        images = subprocess.run(["docker", "images", "-q", "--filter", f"label={label}"], capture_output=True, text=True,
                                check=False).stdout.split()
        subprocess.run(["docker", "rmi", "-f", *set(images)], capture_output=True, check=False)


def run_features_test(run):
    write(run.folder, TESTS)
    args = ["features", "test", "-i", BASE]
    run.cli(*args, ".")
    run.cli(*args, "-p", ".", "-f", "hello", "color", "--skip-scenarios", "--skip-duplicated", "-q")
    run.cli(*args, "--global-scenarios-only")
    run.cli(*args, "--filter", "say", "-f", "hello", "--skip-autogenerated", "--skip-duplicated")
    run.cli(*args, "-f", "nope")
    run.cli(*args, "src")
    run.cli(*args, "-f", "hello", "--global-scenarios-only")
    run.report = [re.sub(r"\{folder\}-tmp[-\w./]*/container-features-test/[-\d]+", "{workspace}", r) for r in run.report]
    run.report = [re.sub(r"\b[0-9a-f]{64}\b|\b[0-9a-f]{12}\b", "<id>", r) for r in run.report]
    # As many as it takes.
    run.report = [re.sub(r"\.{2,}\\n|(?<=n)\.\\n", "...", r) for r in run.report]


def compare(name, root):
    function = CASES[name][0]
    reports, seconds = [], []
    for who in WHO:
        # The same path for both.
        folder = os.path.join(root, name)
        shutil.rmtree(folder, ignore_errors=True)
        shutil.rmtree(folder + "-tmp", ignore_errors=True)
        os.makedirs(folder)
        run = Run(who, folder)
        try:
            function(run)
        finally:
            leftovers = [f for f in os.listdir(folder + "-tmp") if not f.startswith(("devcontainercli", "container-features", "vsch-template"))]
            if who == WHO[1] and leftovers:
                run.report.append(f"temporary files: {leftovers}")
        reports.append(run.report)
        seconds.append(run.seconds)
    lines = []
    for theirs, ours in zip(*reports):
        diff = list(difflib.unified_diff(theirs.split("\n"), ours.split("\n"), "official", "dcforge", lineterm="", n=3))
        if diff:
            lines += ["--- in " + " ".join(theirs.split("\n")[1:14])] + diff
    if len(reports[0]) != len(reports[1]):
        lines += reports[1][len(reports[0]):] or ["fewer steps"]
    return "\n".join(lines), seconds


def main():
    global REGISTRY  # pylint: disable=global-statement
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--upstream", required=True)
    parser.add_argument("--ours", required=True)
    parser.add_argument("--registry", help="a local registry, like localhost:5000")
    parser.add_argument("--start-registry", type=int, metavar="PORT", help="start a local registry on this port")
    parser.add_argument("--features-test", action="store_true")
    parser.add_argument("--keep", action="store_true", help="keep the folders and logs")
    parser.add_argument("cases", nargs="*")
    options = parser.parse_args()
    CLIS.update(zip(WHO, map(os.path.abspath, [options.upstream, options.ours])))
    REGISTRY = options.registry
    root, container, failed = tempfile.mkdtemp(prefix="dcforge-authoring-"), None, 0
    try:
        if options.start_registry:
            REGISTRY = f"localhost:{options.start_registry}"
            container = subprocess.run(
                ["docker", "run", "-d", "--name", f"dcforge-test-registry-{options.start_registry}", "--label", LABEL,
                 "--tmpfs", "/var/lib/registry", "-p", f"127.0.0.1:{options.start_registry}:5000", "registry:2"],
                check=True, capture_output=True, text=True).stdout.strip()
            time.sleep(2)
        if REGISTRY and not re.fullmatch(r"(localhost|127\.0\.0\.1):\d+", REGISTRY):
            sys.exit("Only a local registry can be used.")
        for name, (_, needs) in CASES.items():
            if options.cases and name not in options.cases:
                continue
            if needs == "registry" and not REGISTRY or needs == "docker" and not options.features_test:
                print(f"skipped  {name}, needs {needs}")
                continue
            diff, (theirs, ours) = compare(name, root)
            failed += bool(diff)
            print(f"{'DIFF' if diff else 'same'}  {name}  ({theirs:.1f} s / {ours:.1f} s)")
            if diff:
                print(diff)
            sys.stdout.flush()
    finally:
        if container:
            subprocess.run(["docker", "rm", "-fv", container], check=False, capture_output=True)
        if options.keep:
            print("kept", root)
        else:
            shutil.rmtree(root)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
