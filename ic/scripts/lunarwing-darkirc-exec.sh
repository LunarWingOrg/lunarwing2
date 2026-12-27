#!/bin/sh
# Run as the tenant on both init systems. Keep the exact startup input open
# across exec. DarkIRC can open and close its own parser handles repeatedly;
# each --config read still uses the same inode as the inherited descriptor.
set -eu
[ "$#" -ge 3 ] && [ "$2" = --config ] || exit 1
daemon=$1
config=$3
shift 3
# Keep optional unit flags, but accept only one configuration argument.
for arg do
  case "$arg" in --|--config|--config=*|-c*) exit 1 ;; esac
done
[ -f "$config" ] && [ ! -L "$config" ] || exit 1
exec 3<"$config"
[ -f /proc/self/fd/3 ] || exit 1
exec "$daemon" "$@" --config /proc/self/fd/3
