#!/usr/bin/env bash
# WI#1074: prepare the sshd that ic/tests/ssh_kex_policy.rs proves on the
# wire. Without a server the suite self-skips through `ssh_available()`, so
# the job would be green and prove nothing.
#
# The suite spawns its own unprivileged sshd but takes the account name from
# $USER. It gets three things from here that the Rust lane image lacks:
#
# - `sshd` at all (`openssh-server` is not installed);
# - a server that knows mlkem768x25519-sha256 — bookworm's OpenSSH 9.2
#   predates it, bookworm-backports has 10.0;
# - an account sshd will authenticate. The image runs as root, whose shadow
#   field is `*` (locked, and sshd refuses a locked account even for pubkey),
#   and $USER is unset (the suite would fall back to the shellless `nobody`).
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive

if [[ "$(id -u)" -ne 0 ]]; then
    echo "ERROR: installing the KEX test sshd needs root" >&2
    exit 1
fi

echo "deb http://deb.debian.org/debian bookworm-backports main" \
    > /etc/apt/sources.list.d/bookworm-backports.list
apt-get update
apt-get install --yes --no-install-recommends -t bookworm-backports openssh-server
rm -rf /var/lib/apt/lists/*

# sshd needs the privilege-separation dir; it does not create it itself.
mkdir -p /run/sshd

# An empty password field unlocks the account for pubkey auth. The suite
# keeps PasswordAuthentication off, so nothing is actually prompted.
usermod -p "" root

# Name the version and fail loudly when the hybrid group is missing: a
# silent downgrade would make the suite skip or fail obscurely later.
/usr/sbin/sshd -V 2>&1 | head -n 1 || true
if ! ssh -Q kex | grep -qx mlkem768x25519-sha256; then
    echo "ERROR: sshd lacks mlkem768x25519-sha256; the hybrid KEX proof would not run" >&2
    exit 1
fi
