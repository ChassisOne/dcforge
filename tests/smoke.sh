#!/bin/bash
# Builds, starts, uses and removes a small dev container: smoke.sh <dcforge>
set -eu
dcforge=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
# In the home folder, because virtual machines for Docker often can't see others.
folder=$(mktemp -d "$HOME/dcforge-smoke-XXXXXX")
image=dcforge-test/smoke:$$ built=
cleanup() {
	"$dcforge" down --workspace-folder "$folder" > "$folder/down.json" 2> /dev/null || true
	docker rmi -f "$image" ${built:+"$built"} > /dev/null 2>&1 || true
	rm -rf "$folder"
}
trap cleanup EXIT
check() {
	[ "$2" = "$3" ] || { echo "FAIL $1: got '$2' and not '$3'"; exit 1; }
	echo "ok   $1"
}
mkdir "$folder/.devcontainer"
cat > "$folder/.devcontainer/Dockerfile" <<-'END'
	FROM public.ecr.aws/docker/library/alpine:3.20
	RUN adduser -D dev
	LABEL dcforge.test=1
END
cat > "$folder/.devcontainer/devcontainer.json" <<-'END'
	{
		// Comments and trailing commas are allowed.
		"build": { "dockerfile": "Dockerfile" },
		"remoteUser": "dev",
		"containerEnv": { "FROM_CONFIG": "yes" },
		"runArgs": ["--label", "dcforge.test=1"],
		"postCreateCommand": "echo created > created.txt",
	}
END
cd "$folder"
"$dcforge" build --workspace-folder . --image-name "$image" > build.json
check build "$(grep -c '"outcome":"success"' build.json)" 1
"$dcforge" up --workspace-folder . > up.json
built=$(docker ps -a --filter "label=devcontainer.local_folder=$folder" --format '{{.Image}}')
check up "$(grep -c '"outcome":"success"' up.json)" 1
check postCreateCommand "$(cat created.txt)" created
check exec "$("$dcforge" exec --workspace-folder . sh -c 'echo "$(whoami) $FROM_CONFIG"')" "dev yes"
code=0
"$dcforge" exec --workspace-folder . sh -c 'exit 7' || code=$?
check "exit code" "$code" 7
"$dcforge" down --workspace-folder . > down.json
check down "$(grep -c '"outcome":"success"' down.json)" 1
check "container is gone" "$(docker ps -aq --filter "label=devcontainer.local_folder=$folder")" ""
