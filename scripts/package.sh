#!/bin/sh
# Packs a program for a release: package.sh <target> <program> <output folder>
set -eu
target=$1 program=$2 output=$3
cd "$(dirname "$0")/.."
name=dcforge-$target
# Rust stores the paths of source files for panic messages.
if LC_ALL=C grep -qF "$HOME/" "$program"; then
	echo "$program contains the path of your home folder. Build it with RUSTFLAGS=\"--remap-path-prefix=$HOME=/build\"." >&2
	exit 1
fi
temporary=$(mktemp -d)
trap 'rm -rf "$temporary"' EXIT
mkdir -p "$temporary/$name" "$output"
install -m 755 "$program" "$temporary/$name/dcforge"
case $target in
# Cargo leaves the symbols in if its own tool for this does not work, with only a warning.
*-apple-darwin) strip "$temporary/$name/dcforge" ;;
esac
install -m 644 LICENSE README.md CHANGELOG.md "$temporary/$name"
scripts/third-party.py > "$temporary/$name/THIRD_PARTY_NOTICES.md"
chmod 644 "$temporary/$name/THIRD_PARTY_NOTICES.md"
# No attributes and user names of the machine that packs it.
if tar --version | grep -q bsdtar; then
	set -- --no-xattrs --no-mac-metadata --uid 0 --gid 0 --uname "" --gname ""
else
	set -- --owner 0 --group 0 --numeric-owner --sort name
fi
COPYFILE_DISABLE=1 tar -C "$temporary" "$@" -cf - "$name" | gzip -9n > "$output/$name.tar.gz"
ls -l "$output/$name.tar.gz"
