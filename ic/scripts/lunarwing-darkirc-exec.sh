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
# Both init systems run this launcher as the tenant, including on automatic
# restarts. Refuse an incomplete mode repair before opening the configuration.
case "$config" in
  */*) state_dir=${config%/*}; state_dir=${state_dir:-/} ;;
  *) state_dir=. ;;
esac
mode=$(PATH=/usr/local/bin:/usr/bin:/bin stat -c '%a' -- "$state_dir" 2>/dev/null) || mode=unknown
if [ "$mode" != 700 ] || [ ! -d "$state_dir" ] || [ -L "$state_dir" ]; then
  printf 'DarkIRC: refusing %s (observed mode: %s, expected directory mode 0700)\n' "$state_dir" "$mode" >&2
  exit 1
fi
[ -f "$config" ] && [ ! -L "$config" ] || exit 1
exec 3<"$config"
[ -f /proc/self/fd/3 ] || exit 1
exec "$daemon" "$@" --config /proc/self/fd/3
