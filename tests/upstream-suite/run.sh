#!/bin/bash
# Runs test files of the upstream CLI's suite, unmodified, against a `devcontainer` binary.
#
#   run.sh <upstream checkout with dependencies> <binary> <results folder> <test file in src/test>...
#
# The suite installs `devcontainers-cli-<version>.tgz` from the checkout, so we provide a package
# with that name that runs the binary. Every test file gets its own copy of the checkout, and they
# run at the same time, or one after the other with SERIAL=1. That is needed for files with Docker
# Compose tests: they use the same projects, whose names come from the folders of the test
# configurations. GREP='/compose/i' only runs the tests with matching names.
#
# The tests leave images (vsc-*, image-metadata-test-base, those of Compose projects), the base
# images they pulled, and anonymous volumes behind.
set -eu
upstream=$(realpath "$1") binary=$(realpath "$2") here=$(dirname "$(realpath "$0")")
mkdir -p "$3"
results=$(realpath "$3")
shift 3
version=$(node -p "require('$upstream/package.json').version")
work=$(mktemp -d "$results/work.XXXXXX")
compose_networks() { docker network ls -q --no-trunc --filter label=com.docker.compose.project | sort; }
compose_networks > "$work/networks"

mkdir -p "$work/package" "$work/bin"
cp "$here/docker-labelled" "$work/bin/docker"
chmod +x "$work/bin/docker"
cat > "$work/package/devcontainer.js" <<EOF
#!/usr/bin/env node
const result = require('child_process').spawnSync('$binary', process.argv.slice(2), { stdio: 'inherit' });
if (result.signal) { process.kill(process.pid, result.signal); }
process.exit(result.status);
EOF
chmod +x "$work/package/devcontainer.js"
echo "{\"name\":\"@devcontainers/cli\",\"version\":\"$version\",\"bin\":{\"devcontainer\":\"devcontainer.js\"}}" > "$work/package/package.json"

for file in "$@"; do
	name=$(basename "$file" .test.ts)
	copy="$work/$name"
	mkdir "$copy"
	tar cf - -C "$upstream" --exclude=./node_modules --exclude=./.git --exclude=./src/test/tmp . | tar xf - -C "$copy"
	ln -s "$upstream/node_modules" "$copy/node_modules"
	tar czf "$copy/devcontainers-cli-$version.tgz" -C "$work" package
	cp "$work/package/devcontainer.js" "$copy/"
	(
		cd "$copy"
		# Some tests change the default builder.
		export BUILDX_CONFIG="$copy/buildx-config" PATH="$work/bin:$PATH"
		timeout 1500 npx mocha -r ./build/ts-register.js --exit --reporter json \
			--reporter-option "output=$results/$name.json" ${GREP:+--grep "$GREP"} "src/test/$file" \
			> "$results/$name.log" 2>&1 || true
	) &
	[ -z "${SERIAL:-}" ] || wait
done
wait

# Leftovers of failed tests.
docker ps -a --filter label=dcforge.test=1 --format '{{.ID}} {{.Label "devcontainer.local_folder"}}' |
	grep -F " $work/" | cut -d ' ' -f 1 | xargs -r docker rm -fv > /dev/null
docker ps -a --format '{{.ID}} {{.Label "com.docker.compose.project.working_dir"}}' |
	grep -F " $work/" | cut -d ' ' -f 1 | xargs -r docker rm -fv > /dev/null
compose_networks | comm -13 "$work/networks" - | xargs -r docker network rm > /dev/null
docker run --rm --label dcforge.test=1 -v "$work:/x" alpine:3.20 find /x -mindepth 1 -delete
rmdir "$work"
