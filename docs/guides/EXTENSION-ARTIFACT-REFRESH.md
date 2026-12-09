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

The record is tenant-writable, so verification treats it as a set of claims to
check, never as ground truth. A recorded `file` must be a bare
`<name>.wasm`: a value with a path component (`../../id_ed25519`) is reported
and never resolved, so a root-run verify cannot be pointed at a host path. The
bytes and the capabilities sidecar are read through a descriptor whose
resolved target is confirmed to stay inside the tenant's artifact directory, so
a symlink (or a path swapped between check and read) cannot redirect the read.
The `tools` and `channels` directories are also enumerated directly: an
installed artifact the record omits is reported as `UNRECORDED` and degrades
the check, so a narrowed record cannot hide a guest. A capabilities sidecar is
required when the checkout's registry manifest names one for that extension
(or when the record claims a version only the sidecar can corroborate);
missing, malformed or version-less sidecars are drift rather than a skipped
comparison.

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
| `DRIFT: <key>: capabilities file <name> is missing` | The artifact's declared-identity sidecar is gone; the runtime would load capability defaults | `install-wasm` |
| `DRIFT: <key>: capabilities file <name> is not valid JSON` | The sidecar is unreadable, so nothing it declares can be trusted | `install-wasm` |
| `DRIFT: <key>: capabilities declare no version; cannot compare with registry baseline X` | A version-less sidecar would otherwise skip the staleness comparison | `install-wasm` |
| `DRIFT: <key>: recorded file '…' is not a bare <name>.wasm artifact` | The record names a path instead of a file in its artifact directory; it is never resolved | `install-wasm` |
| `DRIFT: <key>: recorded artifact <file> is not a contained regular file inside <dir>` | The named artifact is a symlink or special file escaping the artifact directory; it is never read | `install-wasm` |
| `DRIFT: <key>: recorded artifact <file> is missing on disk` | Record describes an artifact that is gone | `refresh-extensions` |
| `UNRECORDED: <name>: installed artifact has no entry in the install record` | An installed `.wasm` the record does not mention; the record cannot narrow the audited set | remove it, or `install-wasm` to record it |
| `UNVERIFIED: no installed-artifact record` | Install predates provenance (or the record was removed) | `install-wasm`, then re-verify |
| `UNVERIFIED: install record at … is corrupt or unreadable` | The record does not parse as `{artifacts: {…}}`; nothing in it can be proven | `install-wasm` to rewrite it |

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
capabilities file, so comparing the two would be circular. It applies the same
record-as-untrusted rules as `verify-extensions`: a recorded `file` must be a
bare name, artifact and sidecar reads are bound to a descriptor that resolves
inside the tenant's artifact directory, a missing or invalid capabilities
sidecar degrades, and an installed `.wasm` with no record entry is reported as
unrecorded. A **corrupt** record (one that does not parse as
`{artifacts: {…}}`) degrades too: nothing in it can be proven, so it must not
read as an empty install. Every issue string carries the `refresh-extensions`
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
