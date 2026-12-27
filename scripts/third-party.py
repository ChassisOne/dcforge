#!/usr/bin/env python3
"""Prints THIRD_PARTY_NOTICES.md with the crates in the released programs and their licenses, for release archives.

The list is not in the repository, so that updates of Cargo.lock don't have to change it too.
"""

import glob
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FILE = os.path.join(ROOT, "THIRD_PARTY_NOTICES.md")
MARKER = "<!-- In release archives, scripts/third-party.py replaces the rest of this file with the list of crates. -->\n"
TARGETS = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "x86_64-apple-darwin", "aarch64-apple-darwin"]


def cargo(*args):
    return subprocess.run(["cargo", *args], cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True).stdout


def crates():
    """Those that are linked into the program: no build scripts, macros or tests."""
    linked = set()
    for target in TARGETS:
        tree = cargo("tree", "--locked", "--target", target, "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}")
        linked |= {tuple(line.split()[:2]) for line in tree.splitlines()}
    metadata = json.loads(cargo("metadata", "--locked", "--format-version", "1"))
    found = [p for p in metadata["packages"] if (p["name"], "v" + p["version"]) in linked and p["source"]]
    return sorted(found, key=lambda p: (p["name"], p["version"]))


def license_files(package):
    """All license files. Of those that can be chosen, only the MIT License if there is one."""
    folder = os.path.dirname(package["manifest_path"])
    names = sorted(os.path.relpath(p, folder) for p in glob.glob(f"{folder}/*") + glob.glob(f"{folder}/LICENSES/*")
                   if re.match(r"(\w+-)?(LICEN[SC]E|COPYING|COPYRIGHT|NOTICE|UNLICENSE)", os.path.basename(p), re.I) and os.path.isfile(p))
    choice = re.split(r" OR |/", package["license"])
    mit = [n for n in names if "MIT" in n.upper()]
    if "MIT" in choice and mit:
        names = mit + [n for n in names if re.match("NOTICE|COPYRIGHT", n, re.I)]
    texts = []
    for name in names:
        with open(os.path.join(folder, name), encoding="utf-8") as f:
            texts.append("\n".join(line.rstrip() for line in f.read().strip().splitlines()))
    return texts


def generate():
    packages = crates()
    lines = ["", "## Rust crates", "", "| Crate | Version | License |", "|---|---|---|"]
    lines += [f"| [{p['name']}]({p['repository']}) | {p['version']} | {p['license']} |" for p in packages]
    texts, missing = {}, []
    for p in packages:
        found = license_files(p)
        if not found:
            missing.append(p)
        for text in found:
            texts.setdefault(text, []).append(f"{p['name']} {p['version']}")
    if missing:
        lines += ["", "The packages of these crates contain no license text: "
                  + ", ".join(f"{p['name']} {p['version']} ({p['license']}, by {re.sub(' <[^>]*>', '', ', '.join(p['authors'])) or 'its contributors'})" for p in missing) + "."]
    lines += ["", "### License texts"]
    for text, names in sorted(texts.items(), key=lambda t: t[1]):
        fence = "~~~~"
        lines += ["", "**" + ", ".join(names) + "**", "", fence, text, fence]
    return "\n".join(lines) + "\n"


def main():
    with open(FILE, encoding="utf-8") as f:
        head, marker, _ = f.read().partition(MARKER)
    if not marker:
        sys.exit("THIRD_PARTY_NOTICES.md has no marker for the list of crates.")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stdout.write(head + generate().lstrip("\n"))


main()
