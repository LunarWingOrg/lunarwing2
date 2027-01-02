#!/bin/sh
# Smoke probe for the pebble worker image: prove that cargo, rustc, go and
# rustup resolve (and run) from the worker's task shell, and that ssh is
# available for every image profile. WI#1089 made the SSH check unconditional:
# mt-admin gives the task container SSH_AUTH_SOCK for git-over-SSH operations.
#
# Upstream pebble's Bash tool spawns every task command as
# `/bin/sh -lc <cmd>` with the process environment inherited
# (pebble/crates/runtime/src/bash.rs, pinned PEBBLE_REF). On the Debian base
# that login shell reads /etc/profile, which resets PATH — dropping the
# Dockerfile ENV toolchain entries (the WI#320 gauntlet F6 failure) — and
# then sources /etc/profile.d/*.sh. Leg 1 below probes exactly that spawn
# mode with the image environment. Leg 2 probes a fully sanitised non-login
# shell (`env -i /bin/sh -c`), where only the /usr/local/bin real-binary
# symlinks and the rustup wrapper can resolve the toolchains — this is the
# leg that exercises them (in leg 1 the profile.d snippet restores the image
# PATH order, so the symlinks are shadowed by design). Both legs check the
# exact Go version and architecture and compile and run a standalone Go
# program. Rust checks cover resolution and versions: with no PATH exported,
# children of cargo cannot re-locate rustc in leg 2.
#
# usage:
#   smoke-task-shell-toolchain.sh [image [ref [go-version]]]  # default ref: lunarwing-worker-pebble:latest
#   smoke-task-shell-toolchain.sh ssh <ref>        # explicit SSH-only image gate
#   smoke-task-shell-toolchain.sh container <name> [go-version]
#
# Runtime choice: ${CONTAINER_RT:-} is honoured first (mt-admin passes the
# runtime it just built with, so the smoke can never probe a different
# store); otherwise podman is preferred over docker, matching historical
# behaviour. Image mode never pulls: --pull=never keeps the probe on the
# locally built image.
#
# Exit status: 0 only when every probe succeeds in both legs. The `command
# -v` lines in the output are the evidence of which binary resolved. Image
# mode runs with --network=none. All container output is piped through
# `cat -v` so a compromised image cannot spray terminal escapes at the
# operator. Container mode probes a live, untrusted worker and is a
# diagnostic, never a gate.
set -eu

ssh_probe='set -e; command -v ssh'
# mt-admin supplies the selected revision's pin. Manual probes default to
# this checkout's pin. Pass it as sh's $1 so it survives env -i as data.
go_version="${3-1.27.5}"
# shellcheck disable=SC2016 # The task shell expands the probe's variables.
probe='set -e; go_smoke=$(mktemp -d); trap "rm -rf ${go_smoke}" EXIT; export HOME="${go_smoke}"; command -v cargo; command -v rustc; command -v go; command -v rustup; cargo --version; rustc --version; go version; rustup --version; [ "$(GOTOOLCHAIN=local go version)" = "go version go${1} linux/$(dpkg --print-architecture)" ]; printf "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"lunarwing go smoke ok\") }\n" > "${go_smoke}/main.go"; cd "${go_smoke}"; GOTOOLCHAIN=local GOPROXY=off GOCACHE="${go_smoke}/cache" GOPATH="${go_smoke}/gopath" go run main.go'

if [ -n "${CONTAINER_RT:-}" ]; then
  runtime="${CONTAINER_RT}"
  command -v "${runtime}" >/dev/null 2>&1 || {
    echo "smoke: CONTAINER_RT=${runtime} is not an executable on PATH" >&2
    exit 2
  }
else
  runtime=""
  for candidate in podman docker; do
    if command -v "${candidate}" >/dev/null 2>&1; then
      runtime="${candidate}"
      break
    fi
  done
  [ -n "${runtime}" ] || { echo "smoke: podman or docker is required" >&2; exit 2; }
fi

run_leg() {
  desc=$1
  shift
  echo "smoke: ${desc}"
  if output=$("$@" 2>&1); then
    rc=0
  else
    rc=$?
  fi
  # Sanitise terminal control characters from the (image-controlled) output.
  printf '%s\n' "${output}" | cat -v
  if [ "${rc}" -ne 0 ]; then
    echo "smoke: FAIL — ${desc} (exit ${rc})" >&2
    exit 1
  fi
  echo "smoke: ${desc} — ok"
}

mode="${1:-image}"
case "${mode}" in
  ssh)
    ref="${2:-lunarwing-worker-pebble:latest}"
    run_leg "ssh client on image ${ref}" \
      "${runtime}" run --rm --pull=never --network=none --entrypoint /bin/sh "${ref}" -lc "${ssh_probe}"
    ;;
  image)
    ref="${2:-lunarwing-worker-pebble:latest}"
    run_leg "task-shell spawn mode (/bin/sh -lc, image env) on image ${ref}" \
      "${runtime}" run --rm --pull=never --network=none --entrypoint /bin/sh "${ref}" -lc "${probe}" sh "$go_version"
    run_leg "sanitised shell (env -i /bin/sh -c) on image ${ref}" \
      "${runtime}" run --rm --pull=never --network=none --entrypoint env "${ref}" -i /bin/sh -c "${probe}" sh "$go_version"
    ;;
  container)
    name="${2:?usage: smoke-task-shell-toolchain.sh container <name>}"
    run_leg "ssh client in container ${name}" \
      "${runtime}" exec "${name}" /bin/sh -lc "${ssh_probe}"
    run_leg "task-shell spawn mode (/bin/sh -lc, image env) in container ${name}" \
      "${runtime}" exec "${name}" /bin/sh -lc "${probe}" sh "$go_version"
    run_leg "sanitised shell (env -i /bin/sh -c) in container ${name}" \
      "${runtime}" exec "${name}" env -i /bin/sh -c "${probe}" sh "$go_version"
    ;;
  *)
    echo "usage: smoke-task-shell-toolchain.sh [ssh <ref> | image [ref [go-version]] | container <name> [go-version]]" >&2
    exit 2
    ;;
esac

echo "smoke: PASS — requested SSH client and toolchain probes resolved"
