# Whether the repository of the current folder is marked for task environments or in the list of
# this computer, also if its `.git` was moved.
uses_environment() {
    [ "$(git config --get dcforge.tasks 2>/dev/null)" != true ] || return 0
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
