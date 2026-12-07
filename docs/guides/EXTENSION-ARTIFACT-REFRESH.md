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

- the release in the tenant checkout's `ic/Cargo.toml` at install time,
- the checkout's `git rev-parse HEAD`,
- the artifact's own package version (capabilities `version`) and the
  registry baseline version shipped with that checkout,
- the artifact's SHA-256 and size.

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
# Rebuild every registered extension in the tenant checkout and fail if any
# extension could not be built.
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant <tenant> --with-wasm --require-wasm

# Install the freshly built artifacts and refresh the provenance record.
sudo ic/scripts/lunarwing-mt-admin.sh install-wasm <tenant>
```

Both commands are safe to repeat. `install-wasm` is also the manual recovery
step for an artifact whose build was skipped: an unbuilt source artifact no
longer leaves the previous install in place silently — `install-wasm` prints a
warning naming the artifact, its recorded release, and these two commands.

Cadence: a refresh runs at every daemon release transition, because the
upgrade wrappers require a fresh WASM build. There is deliberately no
background timer that rebuilds extensions: a WASM rebuild is a host-wide,
memory-heavy operation, so scheduling one is an operator decision. To add a
periodic check without rebuilding, schedule `verify-extensions <tenant>` from
the host's maintenance tick and act on a nonzero exit. A periodic *rebuild*
tick, where wanted, is the same two commands above.

## Detection

```bash
sudo ic/scripts/lunarwing-mt-admin.sh verify-extensions <tenant>
```

Exit status is zero only when every installed artifact is proven current. One
line per artifact is printed:

| Line | Meaning | Action |
| --- | --- | --- |
| `OK: <key> (<version>)` | Record, bytes, artifact version, release, commit and registry baseline all agree | none |
| `LAGGING: <key>: artifact built by release X; checkout is Y` | Installed by an older daemon release (the no-source-change case) | rebuild + install (above) |
| `LAGGING: <key>: artifact version X lags registry baseline Y` | Capabilities version is behind the checkout's registry manifest | rebuild + install |
| `LAGGING: <key>: artifact built from <commit>; checkout is <commit>` | Artifact predates the current checkout | rebuild + install |
| `DRIFT: <key>: <file> does not match its install record` | Installed bytes changed after install | reinstall from a fresh build |
| `DRIFT: <key>: capabilities version X != recorded Y` | Capabilities replaced without a reinstall | reinstall |
| `DRIFT: <key>: recorded artifact <file> is missing on disk` | Record describes an artifact that is gone | reinstall |
| `UNVERIFIED: no installed-artifact record` | Install predates provenance (or the record was removed) | `install-wasm <tenant>` |

`install-wasm` and `verify-extensions` never start, stop or probe a service
unit, so they behave identically on systemd-user and OpenRC hosts. Run
`verify-extensions` after an upgrade or after host image-store maintenance; it
reads only the tenant state directory and the tenant checkout.

## Daemon-visible identity

`extension_info` reports an extension's `version` from its capabilities file
together with `artifact` (installed file and size), `host` (the running
daemon's version and commit) and a `version_scope` note. The extension version
describes the installed artifact; `host` is the daemon build. Do not use an
extension version as a daemon-version oracle.
