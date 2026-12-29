# Release Notes for LunarWing v2.2.6.1

## Codename: Yamabiko (山彦) — "Mountain echo."

> A call through the pines.<br>
> The path bends around the ridge.<br>
> My own voice comes home. 山彦

*The path turns. The answer still finds the caller.*

Yamabiko is the mountain echo: the voice that comes back after the path has
turned.

**Release date:** 2026-12-29

## Highlights

- **A security fix for Linux credential storage.** This patch updates `zbus`
  from `6.9.0` to `6.10.0` in the daemon and XMPP bridge. It is the only
  change to the software since [v2.2.6.0](docs/releases/RELEASE-v2.2.6.0.md).
  ([Commit `16e98d031`](https://git.lunarwing.org/lunarwing/lunarwing2/-/commit/16e98d03148fcf5d39a0c66ce7bc91959ab46678).)

## Security and reliability

- **D-Bus denial of service ([RUSTSEC-2026-0740](https://rustsec.org/advisories/RUSTSEC-2026-0740.html)).**
  A single message from an authorized peer could disconnect a program from
  D-Bus, exhaust memory or trigger a panic. `zbus 6.10.0` limits memory use
  during message handling and connection setup, ignores invalid messages and
  returns errors where affected versions could panic.
- **Both lockfiles and the vendored sources carry the fix.** `secret-service`
  stays at `6.0.0`. The update includes `zbus_macros 6.10.0` and
  `zbus_utils 6.2.1`. `zbus` uses `zruntime 0.3.1`, while `secret-service`
  continues to use `zruntime 0.2.5`. The advisory policy is unchanged.

## Tools and workers

- **Worker and WASM extension versions are unchanged.** This patch requires
  no changes to worker selection, tool settings or channel configuration.

## Documentation and testing

- **All four advisory checks passed** on [pipeline 10801](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10801)
  after the update. The new advisory had caused `cargo-deny` and
  `satellite-advisory-sweep` to fail on the
  [v2.2.6.0 tag](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10800)
  and [master](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10798).
- **Offline compilation checks passed** for `secret-service` with both the
  daemon and XMPP bridge lockfiles. Both dependency trees resolve `zbus 6.10.0`.

## Compatibility

| Component | Version / status |
|---|---|
| LunarWing packages | `2.2.6`; Rust MSRV `1.96.1` |
| WASM channel crates | `2.2.6` (XMPP, Multica, DarkIRC, WeeChat) |
| Channel capabilities metadata | XMPP `0.1.33`, Multica `0.1.31`, DarkIRC `0.1.24`, WeeChat `0.2.25` |
| Tool registry pins | cavepony `0.4.20`, gitlab `0.1.28`, gotify `0.1.12`, llm-context `0.1.18`, multica-bridge `0.1.20`, ssh `0.1.16`, vision-analyze `0.2.13`, voice-transcribe `0.1.17`, web-search `0.2.19` |
| Wasmtime / `wasmtime-wasi` | `48.0.12` |
| Wasmtime cache patch | `wasmtime-internal-cache` `48.0.12`; resolved `zstd` `0.14.5`, `zstd-safe` `8.4.0` (the patch's requirement floor stays `0.14.3`) |
| HTTP / TLS / SSH | reqwest `0.13.5` (patched), rustls `0.23.49` (a transitive `0.22.4` also resolves), russh `0.65.4` |
| Server-sent events | `eventsource-stream 0.2.3` with the RUSTSEC-2026-0733 fix in both the daemon and XMPP bridge |
| Linux credential storage | `secret-service 6.0.0` with `zbus 6.10.0` |
| Held dependencies | rig-core `0.40.0`, html-to-markdown-rs `3.19.1` |
| Kimi Code / OpenCode 1 / OpenCode 2 | `2.9.0` / `v1.19.6` / `v2.5.1` |
| Shared Debian snapshot | `20261219T084158Z` |
| Ports registry | v19 |
| Database schema | Unchanged since `v2.2.5.0`; V29 remains the latest migration (PostgreSQL and libSQL) |
| Standing advisory acceptances | 15 IDs in `ic/deny.toml` |

All eleven product manifests checked by the tag guard remain at `2.2.6`.

## Upgrade notes

1. **Back up before upgrading.** If you are upgrading from a version earlier
   than v2.2.6.0, also follow the
   [v2.2.6.0 upgrade notes](docs/releases/RELEASE-v2.2.6.0.md#upgrade-notes).
2. **Rebuild and restart the daemon and XMPP bridge** from v2.2.6.1 wherever
   they are deployed. A running v2.2.6.0 binary still uses the affected
   dependency. This patch requires no database migration or configuration change.
3. **Verify the upgrade.** Check that the services start and that Linux
   credential storage works on hosts that use it. Rolling back to v2.2.6.0
   restores the affected `zbus 6.9.0` dependency.

## Known limitations

- **The [v2.2.6.0 limitations](docs/releases/RELEASE-v2.2.6.0.md#known-limitations)
  still apply.** Production OMEMO sessions remain classical. DarkIRC live-host
  acceptance remains open, and Stage D and delivery remain disabled.

## Contributors

Git credits the following author for changes since `v2.2.6.0`:
**Paseo Lunarwing**.

Thank you also to the members of the LunarWing foundation who contributed
anonymously.

*The path turns. The answer still finds the caller.*
