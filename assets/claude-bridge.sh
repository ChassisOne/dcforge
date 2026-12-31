#!/bin/sh
# Claude Code runs all its commands through this, and its hooks for dcforge. 'dcforge integrate claude' writes it, and
# 'dcforge integrate claude --remove' removes it.
#
# Only commands of repositories with task environments need dcforge. If it is missing, those of
# others still have to work.
dcforge=@DCFORGE@
enabled=@ENABLED@
line=$1

case $line in
session-start | session-end)
    # The hooks of dcforge itself.
    [ ! -x "$dcforge" ] || exec "$dcforge" hook claude "$line"
    line='shell-snapshots/'
    ;;
esac
if [ -x "$dcforge" ]; then
    exec "$dcforge" bridge claude -- "$line"
fi

case $line in
*shell-snapshots/* | *'pwd -P >|'*) ;;
*) exec /bin/sh -c "$line" ;;
esac

@USES_ENVIRONMENT@
if uses_environment; then
    echo "dcforge: '$dcforge' is missing, so the task environment can't be reached. The command did not run. Install dcforge again, and run 'dcforge integrate claude'." >&2
    exit 126
fi

name=
case $line in
shell-snapshots/) exit 0 ;;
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
