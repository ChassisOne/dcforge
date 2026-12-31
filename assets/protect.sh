# Mounts files and folders read-only over themselves in the container whose processes we see, where
# such a mount went away. The arguments are pairs: the path there, and the SHA-256 of the file on the
# host, or "-" for a folder. Prints the paths that are not protected.
#
# `mount -N` only enters the namespace of the container. With `nsenter`, programs of the container
# would run with our rights.
is_protected() {
  # The kernel escapes spaces there.
  grep -qF " $(printf %s "$1" | sed 's/ /\\040/g') ro" /proc/1/mountinfo
}
is_current() {
  if [ "$2" = - ]; then
    [ -d "/proc/1/root$1" ]
  else
    [ "$(sha256sum 2>/dev/null < "/proc/1/root$1" | cut -c1-64)" = "$2" ]
  fi
}
protect() {
  tries=0
  while [ $tries -lt 100 ]; do
    tries=$((tries + 1))
    if is_current "$1" "$2"; then
      if is_protected "$1"; then
        # Caches of virtual machines can still have the old mount.
        [ -n "$seen" ] && return
        seen=1
      else
        seen=
        mount -N /proc/1/ns/mnt --bind "$1" "$1" && mount -N /proc/1/ns/mnt -o remount,bind,ro "$1"
      fi
    else
      seen=
    fi
    sleep 0.05
  done
  printf '%s\n' "$1"
}
while [ $# -gt 1 ]; do
  seen=
  protect "$1" "$2"
  shift 2
done
