#!/usr/bin/env python3
"""Prints the results of run.sh, with the reason for failures: summary.py <results folder>"""
import collections
import glob
import json
import os
import re
import sys

total = collections.Counter()
for path in sorted(glob.glob(os.path.join(sys.argv[1], "*.json"))):
    with open(path) as f:
        result = json.load(f)
    counts = collections.Counter()
    lines = []
    for test in result["tests"] + [f for f in result["failures"] if '" hook' in f["title"]]:
        reason = "passed"
        if "Metadata Utils" in test["fullTitle"] or "merge gpu req" in test["fullTitle"] \
                or re.match("tests? (function|generate)", test["fullTitle"]):
            reason = "TypeScript only"  # Does not run the CLI.
        if test in result["pending"]:
            reason = "skipped"
        elif test["err"]:
            reason = "FAILED"
        counts[reason] += 1
        message = test["err"].get("message", "").strip().replace("\n", " ")[:300]
        lines.append(f"  {reason:15} {test['fullTitle']}" + (f"\n      {message}" if reason == "FAILED" else ""))
    print(f"{os.path.basename(path)[:-5]}: {dict(counts)}")
    print("\n".join(lines))
    total += counts
print(f"Total: {dict(total)}")
