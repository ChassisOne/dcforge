#!/bin/sh
# Installs dcforge for Linux or macOS from a GitHub release, without root.
#
#   install.sh [--to <folder>] [--version <version>] [--with-devcontainer]
#
#   --to <folder>         where to put the program, by default ~/.local/bin
#   --version <version>   for example 0.1.0, by default the latest release
#   --with-devcontainer   also install it under the name of the official CLI, `devcontainer`
#
# DCFORGE_DOWNLOAD_URL can be another place with the same files as a release.
set -eu

repository=https://github.com/ChassisOne/dcforge
folder=${HOME:?}/.local/bin
version=
with_devcontainer=

say() { printf '%s\n' "$*"; }
fail() { say "install.sh: $*" >&2; exit 1; }
has() { command -v "$1" > /dev/null 2>&1; }

# download <url> <file> [progress], which is only shown if stderr is a terminal.
download() {
	progress=
	if [ -n "${3:-}" ] && [ -t 2 ]; then progress=1; fi
	if has curl; then
		if [ -n "$progress" ]; then quiet=-#; else quiet=-s; fi
		curl --proto '=https,file' --tlsv1.2 "$quiet" -fSL -o "$2" "$1"
	elif has wget; then
		if [ -n "$progress" ]; then
			# BusyBox and old versions don't have this option, and show the progress without -q.
			case $(wget --help 2>&1) in
			*--show-progress*) wget -q --show-progress -O "$2" "$1" ;;
			*) wget -O "$2" "$1" ;;
			esac
		else
			wget -q -O "$2" "$1"
		fi
	else
		fail "curl or wget is required"
	fi || fail "could not download $1"
}

sha256() {
	if has sha256sum; then
		sha256sum "$1"
	elif has shasum; then
		shasum -a 256 "$1"
	else
		fail "sha256sum or shasum is required"
	fi | cut -d ' ' -f 1
}

find_target() {
	architecture=$(uname -m)
	case $(uname -s) in
	Linux) system=unknown-linux-musl ;;
	Darwin)
		system=apple-darwin
		# A shell that runs with Rosetta says x86_64.
		[ "$(sysctl -n sysctl.proc_translated 2> /dev/null || true)" != 1 ] || architecture=arm64
		;;
	*) fail "$(uname -s) is not supported, only Linux and macOS" ;;
	esac
	case $architecture in
	x86_64 | amd64) architecture=x86_64 ;;
	aarch64 | arm64) architecture=aarch64 ;;
	*) fail "there is no program for $architecture. It can be built from source, see the README" ;;
	esac
	target=$architecture-$system
}

# Whether the folder has a `devcontainer` that is not ours.
is_foreign() {
	{ [ -e "$1/devcontainer" ] || [ -L "$1/devcontainer" ]; } && [ "$(readlink "$1/devcontainer" 2> /dev/null || true)" != dcforge ]
}

main() {
	while [ $# -gt 0 ]; do
		case $1 in
		--to) folder=${2:?--to needs a folder}; shift ;;
		--version) version=${2:?--version needs a version}; shift ;;
		--with-devcontainer) with_devcontainer=1 ;;
		-h | --help)
			say "install.sh [--to <folder>] [--version <version>] [--with-devcontainer]"
			say "Installs dcforge to ~/.local/bin or the folder, with --with-devcontainer also as devcontainer."
			return ;;
		*) fail "unknown option $1, see --help" ;;
		esac
		shift
	done
	find_target
	if [ -n "$with_devcontainer" ] && is_foreign "$folder"; then
		fail "$folder/devcontainer exists and is not dcforge. Nothing was installed. Remove it first, or leave out --with-devcontainer."
	fi

	if [ -n "${DCFORGE_DOWNLOAD_URL:-}" ]; then
		url=$DCFORGE_DOWNLOAD_URL
	elif [ -n "$version" ]; then
		url=$repository/releases/download/v${version#v}
	else
		url=$repository/releases/latest/download
	fi
	temporary=$(mktemp -d)
	trap 'rm -rf "$temporary"' EXIT
	trap 'exit 1' HUP INT TERM
	archive=dcforge-$target.tar.gz
	say "Downloading $url/$archive"
	download "$url/SHA256SUMS" "$temporary/SHA256SUMS"
	download "$url/$archive" "$temporary/$archive" progress
	expected=$(awk -v name="$archive" '$2 == name || $2 == "*" name { print $1 }' "$temporary/SHA256SUMS")
	[ -n "$expected" ] || fail "SHA256SUMS has no entry for $archive"
	actual=$(sha256 "$temporary/$archive")
	[ "$actual" = "$expected" ] || fail "the checksum of $archive is $actual and not $expected. Nothing was installed."

	tar -xzf "$temporary/$archive" -C "$temporary" "dcforge-$target/dcforge"
	mkdir -p "$folder"
	# First under another name, so that a program that is running can be replaced.
	new=$folder/.dcforge-new-$$
	cp "$temporary/dcforge-$target/dcforge" "$new"
	chmod 755 "$new"
	"$new" --version > /dev/null || { rm -f "$new"; fail "the program does not run on this machine"; }
	mv -f "$new" "$folder/dcforge"
	say "Installed $folder/dcforge"

	found=$(command -v dcforge || true)
	case $found in
	"$folder/dcforge") ;;
	"") say "$folder is not in your PATH. Add this to the profile of your shell: export PATH=\"$folder:\$PATH\"" ;;
	*) say "Your PATH finds another one first: $found" ;;
	esac
	if [ -n "$with_devcontainer" ]; then
		other=$(command -v devcontainer || true)
		ln -sf dcforge "$folder/devcontainer"
		say "Installed $folder/devcontainer, a link to dcforge"
		if [ -n "$other" ] && [ "$other" != "$folder/devcontainer" ]; then
			say "There is also $other. The first one in your PATH is used, now: $(hash -r; command -v devcontainer)"
		fi
	fi
}

main "$@"
