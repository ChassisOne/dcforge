# Codex runs a command on this computer if its hook fails in another way than with the exit code 2.
dcforge=@DCFORGE@
enabled=@ENABLED@
if [ -x "$dcforge" ]; then
    "$dcforge" hook codex && exit 0
    why="'$dcforge' failed"
else
    why="'$dcforge' is missing"
fi
@USES_ENVIRONMENT@
uses_environment || exit 0
echo "dcforge: $why, so the task environment can't be reached. The command did not run. Install dcforge again, and run 'dcforge integrate codex'." >&2
exit 2
