#!/bin/sh
# Prints the section of a version in CHANGELOG.md: release-notes.sh 0.1.0
set -eu
notes=$(awk -v version="$1" '
	/^## / || /^\[.*\]: / { found = index($0, "## [" version "]") == 1; next }
	found { print }
' "$(dirname "$0")/../CHANGELOG.md")
[ -n "$notes" ] || { echo "CHANGELOG.md has no section for $1" >&2; exit 1; }
printf '%s\n' "$notes"
