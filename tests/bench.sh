#!/bin/bash
# Startup time and memory compared to the official CLI. Needs Docker with Compose, hyperfine, and on Linux GNU time.
#
#   bench.sh <official devcontainer> <our devcontainer> [results folder]
set -eu
upstream=$(realpath "$1") ours=$(realpath "$2")
results=${3-$(mktemp -d)}
mkdir -p "$results"
# In the home folder, because virtual machines for Docker often can't see others.
temporary=$(mktemp -d "$HOME/dcforge-bench-XXXXXX")
true=$(type -P true)
folder=$temporary/dcforge-bench compose=$temporary/dcforge-bench-compose
mkdir "$folder" "$compose"
echo '{"image":"alpine:3.20","runArgs":["--label","dcforge.test=1"]}' > "$folder/.devcontainer.json"
echo '{"dockerComposeFile":"compose.yml","service":"app"}' > "$compose/.devcontainer.json"
cat > "$compose/compose.yml" <<-'EOF'
	services:
	  app:
	    image: alpine:3.20
	    command: sleep infinity
	    labels: [dcforge.test=1]
EOF
down="docker compose -p dcforge-bench-compose -f $compose/compose.yml down -t 0"
id=
trap 'docker rm -f $id > /dev/null; $down 2> /dev/null; rm -r "$temporary"' EXIT
id=$("$ours" up --workspace-folder "$folder" 2> /dev/null | sed -E 's/.*"containerId":"([^"]*)".*/\1/')

# `true` in place of Docker shows the time and memory of the CLI itself.
measure() {
	local name=$1 runs=$2
	shift 2
	hyperfine -N --warmup 3 --runs "$runs" ${prepare:+--prepare "$prepare"} --export-json "$results/$name.json" \
		-n upstream "$upstream $*" -n dcforge "$ours $*" > "$results/$name.log" 2>&1
	python3 - "$name" "$results/$name.json" <<-'EOF'
		import json, statistics, sys
		# The second form is that of hyperfine 2.
		times = lambda r: r.get("times") or [m["time_wall_clock"]["value"] for m in r["measurements"]]
		a, b = map(times, json.load(open(sys.argv[2]))["results"])
		show = lambda t: f"{statistics.mean(t)*1000:.1f} ± {statistics.stdev(t)*1000:.1f} ms"
		print(f"{sys.argv[1]}: upstream {show(a)}, dcforge {show(b)}, {statistics.mean(a)/statistics.mean(b):.1f}x")
	EOF
	for cli in "$upstream" "$ours"; do
		# The largest process of the tree, median of 5 runs.
		for _ in 1 2 3 4 5; do
			${prepare:-true} 2> /dev/null
			if [ "$(uname)" = Darwin ]; then
				# In bytes, and not in KB.
				/usr/bin/time -l "$cli" "$@" 2>&1 > /dev/null | awk '/maximum resident/ { print int($1 / 1024) }'
			else
				/usr/bin/time -f %M "$cli" "$@" 2>&1 > /dev/null | tail -1
			fi
		done | sort -n | sed -n 3p
	done | xargs printf '    max. RSS: upstream %s KB, dcforge %s KB\n'
}
measure version 30 --version
measure read-configuration-without-docker 30 read-configuration --workspace-folder "$folder" --docker-path "$true" --id-label a=b
measure read-configuration 30 read-configuration --workspace-folder "$folder"
measure exec 15 exec --workspace-folder "$folder" true
measure up-existing 10 up --workspace-folder "$folder"

measure compose-read-configuration 30 read-configuration --workspace-folder "$compose"
measure compose-read-configuration-merged 15 read-configuration --workspace-folder "$compose" --include-merged-configuration
prepare=$down measure compose-up-new 10 up --workspace-folder "$compose"
"$ours" up --workspace-folder "$compose" > /dev/null 2>&1
measure compose-exec 15 exec --workspace-folder "$compose" true
measure compose-up-existing 10 up --workspace-folder "$compose"
