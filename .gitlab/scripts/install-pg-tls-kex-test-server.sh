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
# The PGDG signing key is the trust root for everything this script installs,
# so it is pinned by SHA-256 like every other CI download (sccache, shellcheck,
# the Go toolchain). Fetching it unpinned would let whoever controls the URL or
# its TLS choose what the job trusts, and would make the job unreproducible.
readonly PGDG_KEY_URL="https://www.postgresql.org/media/keys/ACCC4CF8.asc"
readonly PGDG_KEY_SHA256="0144068502a1eddd2a0280ede10ef607d1ec592ce819940991203941564e8e76"
readonly PGDG_KEY_PATH="/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc"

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
pgdg_key_tmp="$(mktemp)"
trap 'rm -f "${pgdg_key_tmp:-}"' EXIT
curl -fsSL --proto '=https' --tlsv1.2 -o "$pgdg_key_tmp" "$PGDG_KEY_URL"
pgdg_key_actual="$(sha256sum "$pgdg_key_tmp" | cut -d ' ' -f 1)"
if [[ "$pgdg_key_actual" != "$PGDG_KEY_SHA256" ]]; then
    echo "ERROR: $PGDG_KEY_URL hashed to $pgdg_key_actual, expected $PGDG_KEY_SHA256;" \
        "refusing to trust it" >&2
    exit 1
fi
install -m 0644 "$pgdg_key_tmp" "$PGDG_KEY_PATH"
echo "deb [signed-by=$PGDG_KEY_PATH]" \
    "https://apt.postgresql.org/pub/repos/apt trixie-pgdg main" \
    > /etc/apt/sources.list.d/pgdg.list
# The same integration job runs the real Kawarimi Python loader (WI#1251).
bash "$(dirname "${BASH_SOURCE[0]}")/ci-apt-with-retry.sh" "postgresql-${PG_MAJOR}" python3-psycopg2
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
