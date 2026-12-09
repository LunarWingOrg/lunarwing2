# Extension Artifact Refresh (WI#1085)

LunarWing ships two different kinds of "shell" identity, and they refresh
differently:

- The builtin `shell` tool is compiled into the daemon binary. It refreshes
  only when the daemon binary is rebuilt and the tenant is restarted. Its
  command environment is the sandbox image, managed separately by
  `build-sandbox-image` / `upgrade-tenant` (WI#223).
- A WASM extension named `shell` (or any other WASM tool/channel) is an
  **installed artifact** in the tenant state directory. It can lag the daemon
  indefinitely if it is never rebuilt or reinstalled.

An extension's build-time version (`env!("CARGO_PKG_VERSION")` in the
component, or `version` in its capabilities file) is the **artifact's**
identity. It is not the daemon version. A shell tool built by the 2.2.2
release (`e484a026`) and left installed while the daemon moved to 2.2.3
reports 2.2.2: that is a stale artifact, not a second daemon.

## Installed-artifact provenance

`install-wasm <tenant>` copies `<name>.wasm` and its capabilities file into
`<state>/tools` and `<state>/channels`, then writes
`<state>/tools/extension-artifacts.json`. That record binds every installed
artifact to:

- the artifact's own package version (capabilities `version`) and the
  registry baseline version shipped with that checkout,
- the artifact's SHA-256 and size,
- for an artifact the install actually rebuilt: `rebuilt: true` and the release
  in the tenant checkout's `ic/Cargo.toml` plus the checkout's
  `git rev-parse HEAD` at install time.

Release and commit are recorded for outputs from a successful managed build.
Standalone installs preserve prior identity for matching bytes and version.
An artifact without a matching earlier entry is recorded as `rebuilt: false` with no release/commit
claim. The record's top-level `skipped` count says how many artifacts this
install carried over. Run `install-wasm` without a fresh build and a stale
artifact still reads as stale — it is never re-stamped with the new release.

The record is rewritten on every install, including when the extension source
has not changed. Only `.wasm` files, capabilities files and this record are
replaced: tenant configuration, channel credentials and stored secrets live
elsewhere and are never touched by a refresh.

## Refresh policy between daemon releases

`upgrade-tenant` (and the `upgrade-tenant*.sh` wrappers) already requires a
fresh WASM build (`build-tenant <tenant> --with-wasm --require-wasm`) before
the installed artifacts are replaced. That build recompiles every registered
extension even when its source is unchanged, so a daemon release transition
refreshes the installed shell tool and its provenance record.

For a tenant that was not upgraded through the wrappers:

```bash
# Rebuild every registered extension in the tenant checkout, reinstall the
# artifacts and rewrite the provenance record — even when no source changed.
sudo ic/scripts/lunarwing-mt-admin.sh refresh-extensions <tenant>

# Every registered tenant; one tenant's failure does not stop the others.
sudo ic/scripts/lunarwing-mt-admin.sh refresh-extensions-all
```

`refresh-extensions` runs the same build lock as `build-tenant`, builds every
registered extension with `scripts/build-wasm-extensions.sh`, and only then
reinstalls. A build failure leaves the installed artifacts untouched. The two
lower-level commands remain available when a full daemon build is wanted:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant <tenant> --with-wasm --require-wasm
sudo ic/scripts/lunarwing-mt-admin.sh install-wasm <tenant>
```

All of these are safe to repeat. `install-wasm` prints a warning when an
extension's source artifact was not rebuilt, naming the artifact, its recorded
release and the refresh command; it no longer leaves the previous install in
place silently, and it does not re-record that artifact as built by the new
release.

### Periodic refresh between daemon releases

A refresh runs at every daemon release transition, because the upgrade
wrappers require a fresh WASM build. For the time between releases the host
maintenance tick (the same timer/cron entry that runs the infrastructure
health check) carries an **opt-in** refresh step:

```bash
# /etc/lunarwing/health.env
HEALTH_EXTENSION_ARTIFACT_REFRESH=true
HEALTH_EXTENSION_ARTIFACT_MT_ADMIN=/path/to/ic/scripts/lunarwing-mt-admin.sh
# optional, default 7 days
HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS=604800
```

When enabled, `refresh-extension-artifacts.sh` (run by `cron-wrapper.sh` before
the health check) verifies each tenant and rebuilds only those whose record
lags, at most once per interval per tenant. It always exits zero, so a failed
refresh is reported by the health check on subsequent ticks instead of
aborting the maintenance run; a failed attempt is also rate-limited to one per
interval, so a broken build cannot turn the hourly tick into a rebuild every
hour. It is off by default: a WASM rebuild is a host-wide, memory-heavy
operation, so scheduling one stays an operator decision.

## Detection

```bash
sudo ic/scripts/lunarwing-mt-admin.sh verify-extensions <tenant>
```

Exit status is zero only when every installed artifact is proven current. One
line per artifact is printed:

| Line | Meaning | Action |
| --- | --- | --- |
| `OK: <key> (<version>)` | Record, bytes, artifact version, release, commit and registry baseline all agree | none |
| `LAGGING: <key>: artifact built by release X; checkout is Y` | Installed by an older daemon release (the no-source-change case) | `refresh-extensions` |
| `LAGGING: <key>: installed build X lags registry baseline Y` | The artifact's own declared version is behind the checkout's registry manifest — reported whether or not a record exists | `refresh-extensions` |
| `LAGGING: <key>: artifact was not rebuilt by the last install; its build provenance is unknown` | An install carried the artifact over without rebuilding it and has no earlier entry to prove what built it | `refresh-extensions` |
| `LAGGING: <key>: installed against registry baseline X; checkout expects Y` | Record baseline no longer matches the checkout (typically an unparseable artifact version) | `refresh-extensions` |
| `LAGGING: <key>: artifact built from <commit>; checkout is <commit>` | Artifact predates the current checkout | `refresh-extensions` |
| `DRIFT: <key>: <file> does not match its install record` | Installed bytes changed after install | `refresh-extensions` |
| `DRIFT: <key>: capabilities version X != recorded Y` | Capabilities replaced without a reinstall | `refresh-extensions` |
| `DRIFT: <key>: capabilities file <name> is missing` | The capabilities sidecar was deleted; the runtime would load capability defaults, losing the declared configuration | `install-wasm`, then re-verify |
| `DRIFT: <key>: recorded artifact <file> is missing on disk` | Record describes an artifact that is gone | `refresh-extensions` |
| `DRIFT: <key>: recorded file '<file>' is not a bare artifact name` | The record names a path (`../…`, an absolute path, a subdirectory). It is reported and never resolved: the record is tenant-writable and the verifier runs as root | `install-wasm` to rewrite it |
| `DRIFT: <key>: recorded artifact <file> resolves outside <dir>` | The recorded path (or a symlink planted at it) resolves outside the artifact directory; root does not hash it | `install-wasm` to rewrite it |
| `DRIFT: <key>: install record entry names no artifact file` | A record entry has an empty `file`, so it cannot prove anything | `install-wasm` to rewrite it |
| `UNRECORDED: <key>: installed artifact has no entry in the install record` | A `.wasm` is installed that the record does not mention (dropped in after install, or left over from a removed extension). The record is not the definition of what is installed | remove it if it is no longer built, or `install-wasm` to record it |
| `UNVERIFIED: no installed-artifact record` | Install predates provenance (or the record was removed) | `install-wasm`, then re-verify |
| `UNVERIFIED: install record at … is corrupt or unreadable` | The record does not parse as `{artifacts: {…}}`; nothing in it can be proven | `install-wasm` to rewrite it |

The record is tenant-writable (`install_wasm_tenant` chowns it to the tenant)
while `verify-extensions` and the health tick run as root, so it is treated as
a claim to corroborate, never as ground truth. Only a bare `<name>.wasm` `file`
is resolved, inside its own `tools`/`channels` directory, and its resolved path
must stay there (a symlink to a host file is drift, not a hash), and the
installed directories are enumerated independently of the record so an omitted
artifact cannot be hidden from the audit.

The same comparison runs on the health tick as the `extension_artifacts`
component (`health-extension-artifacts.sh`), so a lagging artifact is surfaced
even when nobody runs `verify-extensions` by hand:

```bash
jq '.components[] | select(.component == "extension_artifacts")' \
  ~/.lunarwing/workspace/reports/health/<timestamp>.json
```

The component is read-only and init-agnostic. It reports a tenant with no
provenance record as healthy (`record: false`) so a pre-WI#1085 install does
not page forever, but it still degrades when an installed capabilities version
is older than the checkout's registry baseline — and it keeps that comparison
when a record *is* present: the record's version field was copied from the same
capabilities file, so comparing the two would be circular. A **corrupt** record
(one that does not parse as `{artifacts: {…}}`) degrades instead: nothing in it
can be proven, so it must not read as an empty install. Like `verify-extensions`
it rejects a record `file` that is not a bare `<name>.wasm`, reports a recorded
artifact whose capabilities file is missing, and degrades on any installed
`.wasm` the record omits. Every issue string carries the `refresh-extensions`
command.

`install-wasm`, `verify-extensions` and `refresh-extensions` never start, stop
or probe a service unit, so they behave identically on systemd-user and OpenRC
hosts. Run `verify-extensions` after an upgrade or after host image-store
maintenance; it reads only the tenant state directory and the tenant checkout.

## Daemon-visible identity

`extension_info` reports an extension's `version` from its capabilities file
together with `artifact`, `host` (the running daemon's version and commit) and
a `version_scope` note. The extension version describes the installed
artifact; `host` is the daemon build. Do not use an extension version as a
daemon-version oracle.

`artifact` carries the installed file and size, plus a `provenance` object with
the recorded `release`, `source_commit`, `registry_version`, `artifact_version`,
`rebuilt` and `sha256` when `install-wasm` left a record beside the artifact.
`rebuilt: false` means the last install carried the artifact over without
rebuilding it, so its release is not proof that the current checkout produced
it. That is the authoritative answer to "which release built this extension?" —
the capabilities version alone only says which package version the extension
declares.
