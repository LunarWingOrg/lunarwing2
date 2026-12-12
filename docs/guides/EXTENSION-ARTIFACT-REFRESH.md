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
Standalone installs preserve the prior build provenance (`release`,
`source_commit`, `rebuilt`) for matching bytes and version, but re-resolve the
registry identity (`registry_name`, `registry_version`, `source`) from the
checkout, so a record written before the exact-name registry lookup cannot
keep an `unknown` baseline forever (WI#1106). An artifact without a matching
earlier entry is recorded as `rebuilt: false` with no release/commit
claim. The record's top-level `skipped` count says how many artifacts this
install carried over. Run `install-wasm` without a fresh build and a stale
artifact still reads as stale — it is never re-stamped with the new release.

The record is rewritten on every install, including when the extension source
has not changed. Only `.wasm` files, capabilities files and this record are
replaced: tenant configuration, channel credentials and stored secrets live
elsewhere and are never touched by a refresh.

The artifact record is published only after the installer hands the artifact
directories and any existing record to the tenant (WI#1099). This also handles
legacy installs whose directory or record is still root-owned. The handoff is
`chown -hR -- "<tenant>:$(id -g <tenant>)"` — numeric gid, no group named after
the user required, and a failed handoff stops the install instead of silently
degrading to "no provenance record". The writer stages the complete record in a
root-private `mktemp`, then publishes it through the fleet-standard
`write_tenant_file_atomic` tenant-side writer, which refuses a pre-planted
symlink at the destination and renames into place. A failed producer leaves the
committed record untouched and no temp file behind.

Ownership is not the only precondition. `write_tenant_file_atomic`'s
`owned-parent` policy also refuses a parent directory carrying group or other
write bits, and mt-admin creates `<state>/tools` and `<state>/channels` with a
tenant-side `mkdir -p`, so they take the *tenant account's* umask: on a host
configured with user-private groups (`USERGROUPS_ENAB yes` + `UMASK 002`) they
land `0775` and every publish into them was refused. The install therefore
normalizes the mode — `tenant_dir_owned_parent_ok` clears the group/other write
bits as the tenant, never adds write bits, and refuses a foreign-owned or
symlinked directory — right after the ownership handoff, and again in
`patch_weechat_caps`, `patch_ssh_tool_allowlist` and
`configure_gotify_capabilities`, which also run from `start-tenant`,
`configure-ssh` and `configure-gotify` (WI#1113). Publishing the record is
fatal: an install that cannot land it exits non-zero instead of reporting
success for a state that verifies `UNVERIFIED` on every run. `install-wasm-all`
contains a per-tenant failure in a subshell and reports the fleet status.

## Refresh policy between daemon releases

An upgrade contains exactly two `build_tenant` call sites, and only one of
them is strict. Both live in `ic/scripts/mt-admin-lib/04-tenant-lifecycle.sh`:

| Call site | Path | `with_wasm` | `require_wasm` |
| --- | --- | --- | --- |
| `:2392`, in `upgrade_tenant_locked` | **forward** upgrade path | `true` | **`true`** |
| `:2224`, in `upgrade_converge_after_failure` | **failure-recovery** (restore) path | `true` | **`false`** |

The **forward** path — the one `upgrade-tenant` (and the `upgrade-tenant*.sh`
wrappers) runs when the upgrade is going somewhere — requires a fresh WASM
build (`build-tenant <tenant> --with-wasm --require-wasm`) before the
installed artifacts are replaced. That build recompiles every registered
extension even when its source is unchanged, so a daemon release transition
refreshes the installed shell tool and its provenance record.

The **failure-recovery** path deliberately does not. `upgrade_converge_after_failure`
is reached when a late step of the upgrade fails — a failed target build, a
failed worker-image promote, or a failed unit render/env patch — and it
returns the tenant to `previous_commit`. Its non-strict call is intentional
(TJ-8, `04-tenant-lifecycle.sh:2220-2223`): **if the target build failed
*because* the WASM toolchain is broken, a strict restore fails the same way
and leaves the tenant stopped although the previous binary and its installed
artifacts are intact.** The tenant gets back up on its previous build rather
than staying down.

`require_wasm` is the 7th positional argument of `build_tenant`
(`ic/scripts/mt-admin-lib/05-tenant-build.sh:1169-1177`), so the two calls
read `… "true" "false" "false" "false" "false" "true" "false"` (strict) and
`… "true" "false" "false" "false" "false" "false" "false"` (non-strict).

What `require_wasm=false` changes in `build_tenant` is whether a WASM problem
is fatal (`05-tenant-build.sh:1221-1246`):

| Condition | `require_wasm=true` (forward) | `require_wasm=false` (restore) |
| --- | --- | --- |
| `ensure_tenant_wasm_toolchain` reports an incomplete toolchain | `die "WASM toolchain incomplete for $name; refusing to continue upgrade"` | warns `skipping WASM build for $name (toolchain incomplete …)`; no build, no install |
| `scripts/build-wasm-extensions.sh` reports errors | `die "WASM extension build failed for $name; refusing to install stale artifacts"` | warns, then `skipping WASM install for $name; existing installed artifacts were preserved` |
| The WASM build succeeds | `install_wasm_tenant "$name" built` | `install_wasm_tenant "$name" built` |

So the restore path never installs over a failed build, and it never advances
the artifacts to the release the upgrade was heading for: it checks out
`previous_commit` (`04-tenant-lifecycle.sh:2219`) before it builds, so an
install that does happen re-installs the *previous* release's artifacts
rather than refreshing them to the new one.

**A tenant left on the restore path reads healthy on both consumers, and
`verify-extensions` will not tell you the upgrade never landed.** The
release-axis check reports only a *disagreement*
(`18-extension-artifacts.sh:978-980`:
`"$expected_release" != "unknown" && "$release" != "unknown" && "$expected_release" != "$release"`),
and a rollback checks out `previous_commit`, so the record's release equals
the checkout's release and the comparison is skipped. Measured on a rolled-back
tenant whose record and checkout agree: `OK: shell-tool (0.4.2)` /
`all 1 verified against release 2.2.3`, rc=0. The standing monitor has the
same guard shape
(`ic-infrastructure-health-check/health-extension-artifacts.sh:660`), so the
health tick is blind the same way. **The only signal that the upgrade failed
is the upgrade's own output** — `upgrade aborted: … tenant '<name>' was
automatically restored and is running <previous>` — or the `automatically
restored … FAILED` variant when the restore itself could not finish and the
tenant is left stopped. After repairing the toolchain, run
`refresh-extensions <tenant>` (or re-run the upgrade) to move the artifacts to
the new release.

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
release. Refresh safety is regression-covered over the real
`refresh-extensions` → `install-wasm` chain
(`ic/scripts/tests/test-mt-admin-extension-refresh-preserves-state.sh`), which
runs the real `patch_weechat_caps`, `patch_ssh_tool_allowlist` and
`configure_gotify_capabilities` and makes two separate claims, both after a
refresh and after a repeated refresh:

- **Files the install does not write over stay byte-identical** — an unrelated
  tool config, a credential file in the tools directory, the workspace gotify
  config, the tenant `config.toml`, and the capabilities file of a channel with
  no rebuilt source.
- **A rebuilt credential-bearing lane keeps its tenant-derived sidecar state** —
  the install replaces the capabilities file with the source copy and the real
  patcher then re-applies the tenant's WeeChat relay and adapter ports, the
  `[[ssh.hosts]]` allowlist and the gotify host from `workspace/config/gotify.json`.
  The fixture's shipped sidecars carry the placeholders a real install has to
  overwrite (generic `9001`/`6681` ports, the ssh `myhost` allowlist, the
  shipped gotify host), so a patcher that did not run would leave them behind.

What is *not* preserved: manual edits inside a rebuilt extension's own
capabilities file. That file is replaced by the source copy and re-patched from
the port registry, `config.toml` and the gotify config on every install, so a
hand-edit there is overwritten — put the value in the source sidecar or in the
tenant config it is derived from.

### The no-source-change release transition

The case this item exists for is a daemon release that moves while the
extension source does not. It is regression-covered over the real
`install_wasm_tenant`, record writer, verifier, `refresh_extensions_tenant`
and build lock by
`ic/scripts/tests/test-mt-admin-extension-release-transition.sh`, which drives
a tenant checkout from release 2.2.2 to 2.2.4 with the tool and channel source
trees byte-identical (measured by digest, not asserted) and proves, in order:

- the installed set verifies at the release that built it;
- the transition alone strands it — `verify-extensions` names the old release,
  the release the checkout moved to, and `refresh-extensions <tenant>`;
- a standalone `install-wasm` (no build evidence) **cannot** launder the
  stranded artifact into "current": the recorded release and commit survive
  and the artifact stays `LAGGING`. This is the leg that fails if a future
  change lets a copy-only install claim the checkout's build provenance;
- `refresh-extensions` rebuilds the unchanged source, reinstalls and rewrites
  provenance, and the refreshed state verifies.

Because unchanged sources rebuild to the same bytes, the installed `.wasm` is
byte-identical after the refresh: what the refresh moved is the artifact's
*proven* build identity, which is exactly what a stranded artifact lacks. The
artifact's own capabilities `version` is deliberately not the daemon release
and does not move with it — the fixture pins that too, so a future change
cannot quietly turn the extension version into a daemon-version oracle.

The same fixture covers the commit-only half of the policy: a checkout that
moves with no release change and no extension source change is still stranded,
and the commit leg is the only leg that can see it, because the release and the
registry baseline both still agree.

### Periodic refresh between daemon releases

A refresh runs at every daemon release transition an upgrade actually
completes, because the upgrade wrappers' forward path requires a fresh WASM
build. An upgrade that ends on the failure-recovery path is the exception: it
restores the previous artifacts instead of refreshing them, so no release
transition happened and there is nothing to refresh to. For the time between
releases the host maintenance tick (the same timer/cron entry that runs the
infrastructure health check) carries an **opt-in** refresh step:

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
| `DRIFT: <key>: recorded artifact <file> is missing on disk` | Record describes an artifact that is gone | `refresh-extensions` |
| `DRIFT: <key>: recorded file '<file>' is not a bare <name>.wasm artifact` | The record names a path, not an artifact in its own directory; it is reported, never resolved | `install-wasm` to rewrite the record |
| `DRIFT: <key>: recorded artifact <file> is not a contained regular file inside <dir>` | The named path is a symlink, FIFO or other non-regular object | `install-wasm` |
| `DRIFT: <key>: capabilities file <file> is missing` | The checkout's registry says this extension ships a sidecar and it is gone | `install-wasm` |
| `DRIFT: <key>: capabilities declare no version; cannot compare with registry baseline X` | The sidecar no longer declares the artifact's identity: it is absent, or a JSON object with no `version` (`{}`, `{"version":null}`) | `install-wasm` |
| `DRIFT: install record entry key '<key>' is not a plain artifact key` | A record key carries bytes that could forge a report line | `install-wasm` to rewrite the record |
| `DRIFT: <key>: recorded registry_name '<name>' is not a bare registry entry name` | The record's registry identity carries a path component; it is reported, never resolved, and the baseline is re-resolved from the installed file stem | `install-wasm` to rewrite the record |
| `DRIFT: install record entry key '<key>': recorded registry_kind '<kind>' is not tools or channels` | The record's kind does not name one of the checkout's two registry directories | `install-wasm` to rewrite the record |
| `DRIFT: <key>: no registry entry under <kind> resolves installed artifact <file>; its baseline cannot be compared` | The checkout has no manifest for this installed artifact, so there is no trusted baseline to compare it with | `install-wasm`, then `refresh-extensions` |
| `UNRECORDED: <name>: installed artifact has no entry in the install record` | A `.wasm` is installed that the record does not mention | Remove it, or `install-wasm` to record it |
| `UNIDENTIFIED: <name>: installed artifact has no capabilities sidecar` | No record exists and the installed `.wasm` has no sidecar, so nothing declares its build identity | `install-wasm` |
| `UNVERIFIED: no installed-artifact record` | Install predates provenance (or the record was removed) | `install-wasm`, then re-verify |
| `UNVERIFIED: install record at … is corrupt or unreadable` | The record does not parse as `{artifacts: {<key>: {…}}}`; nothing in it can be proven, so the baseline scan still runs and names any lagging artifact behind it | `install-wasm` to rewrite it |

### The record is not ground truth

`<state>/tools/extension-artifacts.json` lives in a tenant-owned directory and
`install_wasm_tenant` hands it to the tenant, so everything in it is attacker
-controlled input while verification runs as root. Both `verify-extensions` and
the health component therefore treat it as a claim to be corroborated:

- A recorded `file` must be a bare `<name>.wasm`. Anything carrying a path
  component (`../../id_ed25519`, `/etc/passwd`, `sub/name.wasm`) is reported as
  `DRIFT` and is never stat'd, opened or hashed, so root cannot be pointed at an
  arbitrary host path.
- Bytes and capabilities sidecars are read through a descriptor that is
  validated to resolve inside the artifact directory, and the directory itself
  must resolve directly under the tenant state directory. A tenant swapping the
  path after the check cannot redirect the read, a symlink is never followed,
  and the open is read-only so an absent artifact stays absent.
- The open itself is non-blocking (WI#1116). The `-f` type test and the open are
  two steps on a path the tenant owns, so a tenant flipping the path to a FIFO
  between them used to land root in a blocking open — and nothing in
  `verify-extensions` has a timeout, so the operator command hung indefinitely
  and the health tick fell through to the orchestrator's 30s timeout, reporting
  the whole component `unknown` instead of a degraded-with-a-cause line. The
  open now runs through a small `O_NONBLOCK|O_NOFOLLOW` helper that `fstat()`s
  the descriptor and reports only a regular file, so a FIFO that wins the race
  is `DRIFT` rather than a hang. The helper needs `python3`; without it the
  artifact is reported as not a contained regular file rather than opened
  unsafely.
- Record rows are carried as base64 fields, one per line, so no byte in a
  tenant-authored value can forge a column or row boundary; record keys that
  are not plain tokens are rejected because they are printed in the report.
- A sidecar is required whenever the **checkout's** registry says the
  extension ships one. The record cannot waive that requirement, and a deleted
  sidecar is `DRIFT` rather than a silent fallback to "no version to compare".
- A sidecar that is a valid JSON object declaring **no** version (`{}`,
  `{"version":null}`) is `DRIFT` whenever the checkout ships a registry
  baseline: the artifact's identity cannot be compared with anything trusted,
  so it is not current. The sidecar reader prints the empty string for that
  shape while the record fields use the `unknown` sentinel, so both
  implementations test "no version" through one predicate
  (`extension_version_is_absent` / `version_is_absent`) — `verify-extensions`
  and the health component cannot disagree on the same on-disk state (WI#1114).
  Because `refresh-extension-artifacts.sh` only refreshes a tenant whose
  `verify-extensions` fails, a versionless sidecar that verified OK also kept
  a stale `.wasm` out of the refresh loop.
- The artifact directories are enumerated, so a `.wasm` the record omits
  degrades the check instead of disappearing from it. A record narrowed to
  `artifacts: {}` is no longer an empty-install pass while artifacts are
  installed.
- The same enumeration runs when **no** record exists. The sidecars are
  tenant-owned, so deleting one used to make the artifact contribute nothing to
  the check at all and a pre-WI#1085 tenant read `healthy, checked 0` while an
  installed artifact had no verifiable identity. An installed `.wasm` with no
  sidecar is now reported as `UNIDENTIFIED` (CLI) / drift (health).
- The record's `registry_name` and `registry_kind` never reach a path. A name
  that is not a bare registry token (`../../../../etc/hostname`) is `DRIFT` and
  is never opened, so root cannot be pointed at a JSON file outside
  `<repo>/registry/<kind>`; a kind that is not `tools` or `channels` is `DRIFT`
  before it selects the artifact directory or any registry path. The registry
  baseline is re-resolved from the installed file stem against the trusted
  checkout (WI#1106), so the lag check does not depend on the tenant's field,
  and an installed artifact the checkout cannot resolve is `DRIFT` rather than
  a baseline that reads `unknown` and silently skips the comparison (WI#1115).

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
is older than the checkout's registry baseline, or when an installed artifact
has no capabilities sidecar at all and therefore no identity to compare — and it
keeps the version comparison when a record *is* present: the record's version
field was copied from the same capabilities file, so comparing the two would be
circular. A **corrupt** record
(one that does not parse as `{artifacts: {<key>: {…}}}`) degrades instead:
nothing in it can be proven, so it must not read as an empty install, and it
is reported as the cause. Because the record proves nothing in that case, both
`verify-extensions` and the health component also run the record-independent
baseline scan, so an artifact lagging the checkout's registry pin is still
named rather than hidden behind the corrupt-record diagnostic. That scan reads
tenant-owned capabilities sidecars as root and therefore only runs behind the
contained-descriptor boundary described above. Every issue string carries the
`refresh-extensions` command.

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
