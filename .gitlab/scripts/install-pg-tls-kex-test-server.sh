#!/usr/bin/env bash
# WI#1083: give rust-test-postgres-integration the server that
# ic/tests/db_tls_kex_policy.rs proves on the wire. The harness steers the
# TLS 1.3 group list through `ssl_ecdh_curve`, which PostgreSQL only reads as
# a group list from 18 on, and the hybrid group it asserts on is only known
# to OpenSSL >= 3.5. The trixie-based job image supplies the latter; pgdg
# supplies PostgreSQL 18.
#
# `initdb` refuses to run as root and the suite spawns the cluster under its
# own uid, so this also creates the unprivileged account the job runs as.
# Every version check fails loudly: a silent downgrade would bring back the
# invisible self-skip this job exists to prevent.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
readonly PG_MAJOR="18"
readonly PG_BIN="/usr/lib/postgresql/${PG_MAJOR}/bin"
readonly RUN_USER="pgtls"

if [[ "$(id -u)" -ne 0 ]]; then
    echo "ERROR: installing the PostgreSQL TLS KEX test server needs root" >&2
    exit 1
fi

openssl_version=$(openssl version | cut -d ' ' -f 2)
if [[ "$(printf '3.5\n%s\n' "$openssl_version" | sort -V | head -n 1)" != "3.5" ]]; then
    echo "ERROR: OpenSSL $openssl_version is older than 3.5; PostgreSQL 18 would" \
        "reject the X25519MLKEM768 group list" >&2
    exit 1
fi

# shellcheck source=/dev/null
. /etc/os-release
if [[ "${VERSION_CODENAME:-}" != "trixie" ]]; then
    echo "ERROR: expected a trixie job image for OpenSSL >= 3.5; found" \
        "${VERSION_CODENAME:-unknown}" >&2
    exit 1
fi

install -d /usr/share/postgresql-common/pgdg
curl -fsSL -o /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc \
    https://www.postgresql.org/media/keys/ACCC4CF8.asc
echo "deb [signed-by=/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc]" \
    "https://apt.postgresql.org/pub/repos/apt trixie-pgdg main" \
    > /etc/apt/sources.list.d/pgdg.list
bash "$(dirname "${BASH_SOURCE[0]}")/ci-apt-with-retry.sh" "postgresql-${PG_MAJOR}"
rm -rf /var/lib/apt/lists/*

for tool in initdb postgres pg_ctl; do
    if [[ ! -x "$PG_BIN/$tool" ]]; then
        echo "ERROR: $PG_BIN/$tool is missing after the PostgreSQL ${PG_MAJOR} install" >&2
        exit 1
    fi
done
server_version=$("$PG_BIN/postgres" --version | cut -d ' ' -f 3 | cut -d '.' -f 1)
if [[ "${server_version:-}" != "$PG_MAJOR" ]]; then
    echo "ERROR: $PG_BIN/postgres reports version '$server_version', expected $PG_MAJOR" >&2
    exit 1
fi

if ! id -u "$RUN_USER" >/dev/null 2>&1; then
    useradd --create-home --user-group --shell /bin/bash "$RUN_USER"
fi

# cargo-ci.sh asks git for the repository root, and git refuses a checkout
# owned by another uid. The suite runs as $RUN_USER, so trust this tree there.
setpriv --reuid "$RUN_USER" --regid "$RUN_USER" --clear-groups \
    env HOME="/home/$RUN_USER" \
    git config --global --add safe.directory "$CI_PROJECT_DIR"

# The suite runs through cargo as $RUN_USER, so hand it the project-local
# trees the root bootstrap and cache restore created.
mkdir -p "${CI_PROJECT_DIR:?CI_PROJECT_DIR is required}/ic/target" "$CI_PROJECT_DIR/.ci-cache"
chown -R "$RUN_USER:$RUN_USER" "$CI_PROJECT_DIR/ic/target" "$CI_PROJECT_DIR/.ci-cache"

echo "PostgreSQL TLS KEX test server ready: $(openssl version), $("$PG_BIN/initdb" --version), run as $RUN_USER"
