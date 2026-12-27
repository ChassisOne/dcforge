#!/bin/sh
# Tests install.sh with archives in a folder: tests/install.sh <folder with archives and SHA256SUMS> [shell]
set -eu
release=$(cd "$1" && pwd) shell=${2:-sh}
script=$(cd "$(dirname "$0")/.." && pwd)/install.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOME="$work/home" DCFORGE_DOWNLOAD_URL="file://$release"
mkdir -p "$HOME"
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; cat "$work/out"; exit 1; }
run() { "$shell" "$script" "$@" > "$work/out" 2>&1; }

run || bad "installs"
[ "$("$HOME/.local/bin/dcforge" --version)" = 0.93.0 ] || bad "installs"
[ ! -e "$HOME/.local/bin/devcontainer" ] || bad "no devcontainer unless asked"
grep -q "not in your PATH" "$work/out" || bad "PATH"
ok "installs only dcforge, and says that the folder is not in the PATH"

if grep -q '[%#]' "$work/out"; then bad "progress without a terminal"; fi
# As in `curl ... | sh`: stdin is a pipe, and the rest a terminal.
python3 -c 'import pty, sys; sys.exit(pty.spawn(sys.argv[1:]) != 0)' \
	"$shell" -c 'cat "$1" | "$2" -s -- --to "$3"' - "$script" "$shell" "$work/terminal" < /dev/null > "$work/out" 2>&1 || bad "terminal"
[ "$("$work/terminal/dcforge" --version)" = 0.93.0 ] && grep -q '100[.,]0%' "$work/out" || bad "progress in a terminal"
ok "shows the progress only in a terminal"

run --to "$work/bin with space" --with-devcontainer || bad "folder"
[ "$(readlink "$work/bin with space/devcontainer")" = dcforge ] || bad "link"
run --to "$work/bin with space" --with-devcontainer || bad "again"
[ "$("$work/bin with space/devcontainer" --version)" = 0.93.0 ] || bad "runs"
ok "another folder, with devcontainer, twice"

mkdir "$work/official"
echo official > "$work/official/devcontainer"
if run --to "$work/official" --with-devcontainer; then bad "overwrites"; fi
[ "$(cat "$work/official/devcontainer")" = official ] && [ ! -e "$work/official/dcforge" ] || bad "overwrites"
ok "does not overwrite another devcontainer"

chmod +x "$work/official/devcontainer"
PATH="$work/official:$PATH" run --to "$work/second" --with-devcontainer || bad "other in PATH"
grep -q "There is also $work/official/devcontainer" "$work/out" || bad "other in PATH"
ok "says that there is another devcontainer in the PATH"

mkdir "$work/damaged"
cp "$release"/*.tar.gz "$release/SHA256SUMS" "$work/damaged"
for archive in "$work"/damaged/*.tar.gz; do echo x >> "$archive"; done
if DCFORGE_DOWNLOAD_URL="file://$work/damaged" run --to "$work/third"; then bad "checksum"; fi
grep -q checksum "$work/out" && [ ! -e "$work/third" ] || bad "checksum"
ok "refuses an archive with another checksum"

if DCFORGE_DOWNLOAD_URL="file://$work/none" run --to "$work/third"; then bad "download"; fi
grep -q "could not download" "$work/out" && [ ! -e "$work/third" ] || bad "download"
ok "says that a download failed"
if run --bogus; then bad "option"; fi
ok "refuses unknown options"
