#!/bin/sh
# Claude Code runs all its commands through this. 'dcforge integrate claude' writes it, and
# 'dcforge integrate claude --remove' removes it.
#
# Only commands of repositories with task environments need dcforge. If it is missing, those of
# others still have to work.
dcforge=@DCFORGE@
enabled=@ENABLED@
line=$1

if [ -x "$dcforge" ]; then
    exec "$dcforge" bridge claude -- "$line"
fi

case $line in
*shell-snapshots/* | *'pwd -P >|'*) ;;
*) exec /bin/sh -c "$line" ;;
esac

# Whether the `.git` folder of the current one is in the list, also if it was moved.
is_listed() {
    [ -f "$enabled" ] || return 1
    common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || common=
    [ -z "$common" ] || common=$(cd "$common" 2>/dev/null && pwd -P)
    here=$(pwd -P)
    while read -r known; do
        [ -n "$known" ] || continue
        [ "$common" != "$known" ] || return 0
        case $here/ in "${known%/.git}"/*) return 0 ;; esac
        folder=$here
        while [ -n "$folder" ]; do
            if [ -f "$folder/.git" ]; then
                read -r pointer <"$folder/.git"
                case $pointer in "gitdir: $known/worktrees/"*) return 0 ;; esac
            fi
            folder=${folder%/*}
        done
    done <"$enabled"
    return 1
}

if [ "$(git config --get dcforge.tasks 2>/dev/null)" = true ] || is_listed; then
    echo "dcforge: '$dcforge' is missing, so the task environment can't be reached. The command did not run. Install dcforge again, and run 'dcforge integrate claude'." >&2
    exit 126
fi

name=
case $line in
"source "*/shell-snapshots/snapshot-*)
    name=${line#*/shell-snapshots/snapshot-}
    name=${name%%-*}
    ;;
esac
for shell in "$CLAUDE_CODE_SHELL" "$SHELL" "/bin/${name:-sh}"; do
    if [ -x "$shell" ] && [ "${shell##*/}" = "${name:-${shell##*/}}" ]; then
        exec "$shell" -c "$line"
    fi
done
exec "${name:-sh}" -c "$line"
