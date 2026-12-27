# DarkIRC Secure Staged Key Exchange Status

- **Status:** Stage A implementation and source hardening committed; local validation complete; live-host acceptance pending.
- **Acceptance:** OPEN. Do not check off release goal item 7 yet.
- **Stage A implementation baseline:** `cae4770` (`fix(darkirc): harden Stage A exchange recovery`).
- **Acceptance-hardening baseline:** `fb548a6` (`fix(darkirc): harden Stage A acceptance gates`).
- **Current integration branch:** `rarity/kimi-7-20260805-1803`.
- **Last updated:** 2026-12-26.
- **Historical live evidence:** OpenRC run on 2026-08-05, before immutable release v2.

## Current Decision

Stage A source and acceptance hardening are ready for live validation. No known
source-review finding remains open. Release acceptance is not closed because no
current run has validated immutable release v2 and measured-descriptor execution
under either required init path. Historical OpenRC evidence remains supporting
evidence only. Final release CI must run after both current live-host H3 runs.

| Gate | Current state | Closure evidence |
|---|---|---|
| Stage A implementation | Complete | Public-only prepare/respond, deferred complete, cancellation, inspection, adoption, migration, recovery, and authorization are implemented. |
| Source-audit findings | Complete | H1/H2, M1-M4, and L1-L2 are fixed; final read-only review found no actionable issue. |
| Local validation | Complete | Rust, Python, shell, analyzer, lint, format, and diff checks pass on `fb548a6`. |
| OpenRC H3 | Pending | Run release-v2 harness on a disposable real OpenRC host and retain secret-free summary. |
| systemd-user H3 | Pending | Run same release-v2 harness with a real systemd user manager and retain journal evidence. |
| Final release CI | Pending | Run release pipeline on committed tree after both live H3 runs. |
| Stages B-D and delivery | Stage B library and operator path implemented; Stage C library and gated operator path implemented, disabled by default; D and delivery still disabled | The key manager covers healthy activation, rollback, recovery and migration, and now peer verification with a bounded deadline, an overdue state and explicit retirement. mt-admin exposes `activate`, `confirm-activation`, `resolve-activation` and `rollback-activation`, gating `LocallyActivated` on strict health **and** independent loaded-configuration evidence drawn from an admin-owned generation record rather than the configuration path, plus four Stage C verbs that refuse without `--enable-stage-c`. Real-host parity and secret-leak scans remain open for both. |
| Stage B-D migration contract | Pinned | Every ledger state is classified settled, deferred, unwritable, or in-flight by one exhaustive production classifier, checked from both layers in both directions. The vocabulary tests' coverage list is a compile-time contract too, so a new state cannot land classified but untested. |
| Stage B review findings | Closed in source | BJC-1 through BJC-4 and the BJG-1 display nit are fixed and covered by committed tests. BJR-1 through BJR-5 from the closed !3505 review are addressed in the operator path: the digest read is scoped to the recorded intent, helper refusals fail the command, the rollback is applied and verified in the running service, and ambiguous loaded-configuration evidence is inconclusive rather than a failed health check. From !3508, only a healthy confirmation requires the config digest, the loaded-config ordering uses subsecond boot-relative time, and a second activation intent is refused while one is in flight. Note 36984 then replaced the path-derived digest with a recorded generation, so a configuration forged before the restart is no longer certified. `activate`, `confirm-activation`, `resolve-activation` and `rollback-activation` are reachable through mt-admin. |
| Cancelled-activation recovery window | Covered; reported wedge does not reproduce | An interrupted cancellation swept at or after offer expiry converges and settles for migration, on both exchange sides. Two committed tests drive it; see "Rolled-Back Activations". |

## Which Transitions Permit Migration

`export-tenant`, `upgrade-tenant`, baseline rewrite, and `darkirc-contact adopt`
all gate on one question: does this ledger contact state permit migration?

A state permits migration only when an implemented path can write it **and** the
record it describes carries no unfinished Stage B–D decision. The vocabulary has
exactly four classes:

| Class | States | Behaviour |
|---|---|---|
| Settled | `legacy-active`, `legacy-noncompliant`, `Installed`, `LocallyActivated`, `PeerVerified` | Permits migration. `validate_ledger` accepts them and the export preflight carries the same list. |
| Deferred | `RolledBack`, `VerificationOverdue`, `VerificationFailed` | An implemented path writes them, but each carries an unfinished decision, so none travels in a bundle. |
| Unwritable | `Expired`, `Cancelled`, `Revoked` | These contact states make a ledger unreadable. `Expired` and `Cancelled` are valid only in exchange history. |
| In flight | `Prepared`, `PeerReceived`, `Confirmed` | Describe an exchange still in flight and never reach a ledger contact at all. |

The settled half is owned by one production constant
(`SETTLED_LEDGER_CONTACT_STATES` in `ic/src/darkirc_key_manager.rs`), which
`validate_ledger` reads through `ledger_contact_state_permits_migration`. Which
states an implemented path may write at all is decided by `classify_ledger_state`,
an exhaustive match over `ExchangeState` with no wildcard arm, so a new variant
cannot arrive unclassified and quietly decide for itself whether a bundle may
carry it. The export preflight carries its own copy of the settled list, and
`ic/scripts/tests/test-darkirc-migration-safeguards.sh` asserts the two agree —
in both directions, over every deferred and unwritable state and every settled
one. The two lists were previously independent hand-maintained copies
that drifted in both directions at once: the shell refused `Installed` while Rust
accepted it, and the shell admitted four Stage B–D states Rust rejects.

**Being classified is not the same as being tested.** `as_str`,
`parse_exchange_state` and `classify_ledger_state` are all exhaustive, so a new
variant cannot arrive unclassified — but nothing forced the *coverage list* the
vocabulary tests iterate to grow with them. A variant that landed together with
its renderer, parser and classifier arms left every vocabulary test green while
the new state went unexercised, which is the hole `PeerVerified`,
`VerificationOverdue` and `Revoked` would fall into when their stages land.
`exchange_state_slot` closes it: it matches the enum with no wildcard arm, so a
new variant fails to compile until `ALL_EXCHANGE_STATES` is extended to match,
and `coverage_list_covers_every_exchange_state_slot_exactly_once` proves at
runtime that the list is a bijection onto the enum's slots rather than a
duplicate of one variant with another dropped.

Migration also checks the stage-owned columns, not only the state name. An
in-flight Stage B activation keeps the `Installed` name while its bounded
rollback snapshot is retained, so a settled name alone no longer proves a
contact is settled: `ensure_migration_settled` refuses the whole transition
window.

The same rule applies to the **incoming** side. `parse_migration_manifest`
requires `ledger_contacts_permit_migration` as well, so a manifest carrying an
in-flight contact is refused at staging and import rather than accepted because
its ledger happens to be readable. Ordinary recovery still reads in-flight
state; settlement is a migration question, not a readability one.

Widening the settled half is a stage decision, not a preflight fix. A state may
move to settled only when its stage lands with the transitions, recovery, and
rollback that make the state truthful; until then a bundle must not carry an
unconfirmed activation, verification, rollback, or revocation.

## Rolled-Back Activations

`inspect_exchanges` reports `RolledBack` while a failed activation awaits a
decision. Migration stays blocked. The pending record retains its original
`Installed` state and transcript so the local private key can be reused for
this exchange. Before the local offer expires, the key manager accepts two
actions:

- `resolve_rolled_back_activation(..., Retried, ...)` reinstalls exactly this
  contact against the **current** configuration and returns it to `Installed`
  with its durable reservation intact, so a fresh activation can open.
- `resolve_rolled_back_activation(..., Cancelled, ...)` retires the exchange
  and leaves the contact out of the active configuration.

A rollback reverts only the contact whose activation failed, against the
configuration as it stands when the decision is made. It never restores a
whole-file snapshot taken at `begin_activation`, so a contact installed during
the activation window cannot be undone by another contact's rollback, and
`contacts_agree_with_ledger` requires every other contact to still agree with
the ledger in both directions.

At `now >= expires_at`, recovery expires the rollback. A direct request at or
after that deadline also expires the exchange and returns `InvalidExchangeState`.
The offer deadline is separate from the activation health deadline.

On either side of the exchange, cancellation and expiry verify both offer
reservations against the retained transcript. One ledger update removes the
reversed contact and marks **both** offer IDs `Cancelled` or `Expired`. The
pending file is removed only after that update is durable. Recovery can finish
the removal after an interruption. The replay history travels with the ledger,
and migration is allowed once all other contacts are settled.

That commit-then-clean ordering leaves one visible window: the ledger already
holds the terminal decision while the retained record still carries Stage A's
`Installed` name. `inspect_exchanges` reports the committed `Cancelled` or
`Expired` state in that window, using the same predicate the recovery sweep
applies, so an operator never reads a settled exchange as one still awaiting
activation. Migration stays blocked and recovery removes the stale file.

The same window is the one place the sweep itself has to agree with the ledger.
`terminal_reservation_matches` rebuilds its expected reservation from the
**tombstone's own** state, not from the retained record's Stage A name, so a
`Cancelled` tombstone and an `Installed` pending record describe the same
exchange and the sweep finishes the cleanup instead of refusing. A report that
the expiry sweep hard-fails this window with `OfferConflict` — permanently
wedging the tenant, because retry and cancellation both route through the same
sweep — was checked and does not reproduce: `interrupted_cancellation_converges_when_the_sweep_runs_after_expiry`
and `interrupted_cancellation_does_not_wedge_later_verbs_after_expiry` recreate
the crash window and drive the sweep at and after the offer's expiry, on both
exchange sides. Both pass without a production change. Do not re-open this
without an executed reproduction.

## Boundary

Phase 0/1 and Stage A provide public-only `prepare` and `respond` artifacts,
deferred `complete`, cancellation, inspection, adoption, structured migration,
mandatory full-fingerprint authorization, bounded pending state, private-key
reuse checks, durable tombstones, and deterministic recovery.

Installed Stage A records remain secret-bearing pending state. Stage A does not
activate contacts. An `Installed` record whose durable ledger reservation and
active config both match it is nonetheless *settled* for maintenance: it no
longer blocks `upgrade-tenant`, `export-tenant`, `patch-env`, or
`darkirc-contact adopt`, because the exchange reached its terminal state and
nothing in the migration payload depends on the record. `export-tenant --dry-run`
reports that readiness is deferred without invoking mt-admin. A real export
asks `darkirc-contact migration-ready` and fails closed on an unavailable or
negative verdict.

**Protect the export as an owner-only credential archive.** The
`darkirc-contacts-v1` manifest carries the ledger and the contact tables,
including each installed contact's local private key (`my_dm_chacha_secret`).
Import merges those tables into the destination config. The pending exchange
record stays on the source, and rollback snapshots are excluded from migration.

**Leave an imported `Installed` contact settled and unactivated.** It permits
maintenance. Without the pending record, `begin_activation` returns
`InvalidLedger` before recording intent. Do not copy, fabricate or manually
delete pending records. Retirement and re-exchange are future work. If local
activation is required, defer migration until activation can be completed on
the source.

**Stage B operator activation is implemented but not host-validated.**
`darkirc-contact activate`, `confirm-activation`, `resolve-activation` and
`rollback-activation` drive the transitions through mt-admin's own init path on
both systemd user services and OpenRC. A contact reaches `LocallyActivated` only
when strict health passes **and** the running daemon is independently shown to
have loaded the intended configuration; the two are separate verdicts, because a
healthy service can still hold a configuration that predates the activation
write and the adapter's `/health` exposes no loaded-config fingerprint.

What each command does, and what a refusal means:

- `activate` records the journaled intent **before** any restart, then restarts
  the daemon and adapter once. A refused intent fails the command, restarts
  nothing and prints no success message. Only one activation intent may be in
  flight per tenant; a second contact is refused until the first resolves.
  If mt-admin cannot record the intended generation, it stops **before either
  restart**. The helper has already committed the intent. Correct the reported
  error, then run `darkirc-contact rollback-activation <tenant> --exchange-id <id>`.
  A restart or observation write failure also fails the command; services may
  already have restarted. If rollback itself reports an on-disk commit, inspect
  service state before intervening: repeating the decision cannot verify it.
- `confirm-activation` runs strict health, then compares the generation the
  running daemon holds against the digest the key manager reads for that
  recorded intent. Only both gates succeeding inside the activation window
  commits `LocallyActivated`. The digest is rechecked under the confirmation
  lock, so evidence that no longer matches commits nothing. The evidence comes
  from the generation record described below, never from hashing the
  configuration path.
- A **failed health check** rolls this contact alone back, then applies the
  reverted configuration to the running service once through the same lifecycle
  path and verifies strict health and the reverted configuration there. A failed
  restart or verification is surfaced as a failed command, never retried in a
  loop.
- **Unavailable or ambiguous configuration evidence is not a failed health
  check.** Nothing is committed, the intent stays recoverable, and the command
  fails with the explicit rollback command to run. `rollback-activation` performs
  that contact-only rollback deliberately and also works after the activation
  deadline.
- `resolve-activation --resolution retried|cancelled` resolves a rolled-back
  activation. A retry reinstalls the contact and restarts the services; a
  cancellation retires the exchange and restarts nothing. A refusal fails the
  command before any service action.

**Loaded-configuration evidence comes from a generation record, not from the
configuration path.** mt-admin performs the activation restart itself, so it
observes the configuration generation on both sides of that restart and keeps
both observations in admin-owned state the tenant cannot reach:

| Observation | Subject | Taken |
|---|---|---|
| `intended` | the file on disk, hashed by root | immediately before the restart |
| `after` | the file on disk, hashed by root | immediately after the restart |
| `loaded` | the daemon's configuration input descriptor, opened before exec | hashed after the restart |

The record lives under the DarkIRC writer lock root (`0700`, root-owned) beside
the lock that already serializes every activation step, and holds no secret: a
configuration digest, device, inode, nanosecond ctime, observation time,
process identity (PID and start ticks), and the original transaction ID and
deadline or a rollback marker. The file name includes both the locked tenant
scope and the validated exchange ID. Each restart replaces earlier rows.

This is what makes the evidence an observation rather than a re-derivation. The
pre-fix gate degraded to hashing the path whenever the daemon had parsed the
file and closed it, and the ordering leg only proved "the file changed before
the process started" — so an attacker with write access to the tenant's own
DarkIRC state directory could forge the file **before** the restart and have the
forged bytes certified as the configuration the daemon loaded (note 36984,
measured). Three outcomes are now kept apart:

- **`match`** — the daemon's own descriptor holds the intended generation and
  the file did not move across the restart window. Only this promotes
  `LocallyActivated`.
- **`mismatch`** — a proven difference. This reaches the contact-only rollback.
- **nothing** — evidence unavailable, which is **not** a failed health check.
  The intent stays recoverable and only an explicit `rollback-activation`
  resolves it.

Upgrade the attested helper together with mt-admin and re-render the managed
units before testing this change. `activate` now returns the digest validated
when opening the intent. The first observation must match it, and the helper
rechecks the original transaction, deadline and digest on healthy confirmation.
Older helpers or generation records cannot complete this protocol. For an
already-open intent without compatible evidence, use explicit rollback.

The tenant launcher opens the configuration read-only on descriptor 3, then
execs the selected daemon with `--config /proc/self/fd/3`. DarkIRC reads
through that descriptor. Its parser can close its own handle before or after
restart returns. The inherited input remains available for mt-admin to verify
independently, including on rollback. An older unit with no remaining handle
cannot supply this evidence. `loaded closed` records an unavailable observation;
repeating confirmation cannot fill it in by reading the path.

Both confirmation and rollback use `darkirc_generation_verdict`. It requires
one complete record, the same daemon invocation (including its configuration
argument), and the same device, inode and **ctime** at capture and decision.
The process must have started strictly after both the intended observation and
the last inode change. mt-admin derives a conservative lower bound from process
start ticks, realtime and `/proc/uptime`, allowing for centisecond truncation.
An ambiguous start, reused PID, same-byte rewrite, replacement or older record
format leaves the running configuration unverifiable. Backdating `mtime`
cannot restore the kernel-maintained `ctime`.

Every terminal path clears the record — a healthy confirmation, a rolled-back
activation, a cancelled resolution and a retry — so no stale claim can be read
as evidence for a later activation. Unavailable evidence deliberately does not
clear it: the record is the only thing that could still prove the generation on
a retry.

`ic/scripts/tests/test-darkirc-loaded-config.sh` checks real `/proc` entries,
including the pre-start forge and its held-descriptor control.
`test-darkirc-stage-b-activation.sh` uses a TOML reader to exercise both close
timings, unavailable evidence and rollback through simulated systemd-user and
OpenRC. The isolated Stage C driver repeats these cases with the shipped
helper and real ledger, checking recovery and unrelated contacts.

The Stage B harness's loader fixture resolves its interpreter through `PATH`.
It previously named `/usr/bin/python3`, which does not exist in the CI image
(`python:3.12-slim-bookworm` keeps `python3` at `/usr/local/bin`), so every
simulated restart exited 127 before the loader started and CI reported only
`loader did not signal ready` on two different runners. The fixture now also
separates an early child exit (status plus a sanitized first stderr line) from a
readiness timeout, and `test-darkirc-stage-b-activation.sh` asserts both the
`PATH`-resolved interpreter and that split. The isolated Stage C operator clears
the caller's environment. Its preflight checks that `python3 -I` can import
`tomllib` with `PATH=/usr/bin:/bin` before compilation. An installation only
under `/usr/local/bin` suffices for Stage B but fails the Stage C preflight.

Neither init system has been exercised on a real host, and no secret-leak scan
has been run against this path, so it must not be relied on for a live
activation yet.

**Stage C peer verification is implemented and its operator path exists behind a
release gate that is closed by default.** `begin_verification`,
`read_verification_intent`, `confirm_verification` and `retire_verification`
drive the transitions in the key manager, and mt-admin now exposes
`begin-verification`, `resume-verification`, `confirm-verification` and
`retire-verification` through the attested helper. Every one of them refuses
unless the invocation passes `--enable-stage-c`, and the helper refuses again
unless mt-admin asks for it by name; no exported variable opens the gate. No live
round trip can be driven today. Only this stage may advance `LocallyActivated` to
`PeerVerified`, and only from a round-trip verdict the caller measured — never
from local health.

On `confirm-verification`, the helper measures decryption of the request at
the peer and the reply locally. Both CLIs reject supplied verdicts
and attestations. The [isolated harness](DARKIRC-STAGE-C-ROUNDTRIP-RUNBOOK.md)
links a test transport into the same helper dispatch. The shipped executable
has no live transport and refuses both begin and confirmation even with
`--enable-stage-c`. It can still recover and resume an existing intent.
The deadline is checked at submission; waiting alone cannot resolve an intent.
Stage C never consults local health or loaded-configuration evidence and
never restarts a service. Resume preserves the original intent and deadline.

The bidirectional encrypted-DM round trip stays with the caller. The library owns
the binding: the challenge is derived from this tenant's own transcript, the full
peer fingerprint, the local contact ID and the locally authorized generation, so
an attestation captured for another exchange, another peer, or an earlier
generation cannot satisfy it. A verified verdict therefore requires an attestation
that answers that challenge field by field and in both directions, inside the
recorded window; anything else is `InvalidRoundTrip` and commits nothing.

A failed round trip resolves to `VerificationFailed` and a late verdict resolves
to `VerificationOverdue`. Both keep the bounded snapshot and keep the contact
unsettled for every migration caller. `retire_verification` is the only exit from
either state and is deliberately an explicit operator decision: nothing in this
stage ever restores a key a failed or overdue verification could not attest. It
removes this contact alone against the configuration as it stands, so a contact
installed during the verification window survives it.

Only a digest of the attestation reaches the journal, and the attestation type
refuses unknown fields so a round-trip payload or plaintext cannot be smuggled
into that digest. Nothing else about the attestation is recorded.

The bounded rollback snapshot is a separate, protected artifact. It is the
active configuration with this contact removed, so while an intent is open it
still holds every *other* contact's private configuration — only the verified
contact's own key material is excluded. It is written under
`key-exchange/rollback/<transaction>.toml` with the tenant's own ownership and
mode, referenced by the contact's `rollback_tx_id`, and checked against the
recorded `rollback_contact_toml_hash` before any reader trusts it. It is never
exported: pending records and rollback snapshots are excluded from migration
bundles, and a contact holding one does not travel at all.

On success, the ledger commits `PeerVerified` and clears the contact's stage
columns first. The key manager then deletes the unreferenced snapshot. Failed
and overdue decisions retain it until `retire_verification` commits the
contact's removal. If cleanup is interrupted, `recover` finishes journal
cleanup and removes orphan snapshots. A snapshot still referenced by the
ledger survives recovery.

The isolated harness covers the transitions, deadline, binding, recovery
and migration of a verified contact. Live delivery and host-level leak checks
remain pending on both init systems.

These later surfaces remain separately disabled and gated:

- Stage D rotation, revocation, and same-host pairing.
- QR, web, and trusted-channel delivery.

## Audit Ledger

| ID | Severity | Status | Finding |
|---|---|---|---|
| H1 | High | Fixed; verified 2026-08-03 | Semantic retry stays under the exchange lock, invokes one generator, publishes no-replace, and safely repairs identical post-rename retries. |
| H2 | High | Fixed; verified 2026-08-03 | Migration export retains lifecycle and DarkIRC writer locks through bundle seal; passphrases use inherited descriptors and failed archives are removed. |
| H3 | High | Harnesses locally verified; current live evidence pending | Six completion crash windows have regression coverage. Real-host harnesses cover cross-user isolation, process argv/environment, stdout/stderr, public artifacts, and systemd/OpenRC logs. |
| M1 | Medium | Fixed; locally verified 2026-08-05 | Daemon, helper, helper source revision, and attestation publish as one immutable, fsynced release. Readers pin one generation and helper executes the measured daemon descriptor. Upgrades require current helper source while digest-valid retained releases remain rollback-capable. Stale units and systemd drop-ins fail closed. |
| M2 | Medium | Fixed; verified 2026-08-03 | Import pins one validated descriptor, rejects unsafe ownership/links/modes, and resumes interrupted imports only with matching protected state and stopped writers. |
| M3 | Medium | Fixed; locally verified 2026-08-05 | Legacy WeeChat cleanup and adapter restart now route through mt-admin with systemd-user/OpenRC parity before upgrade starts. |
| M4 | Medium | Fixed; verified 2026-08-03 | Generator runtime and combined output are bounded; timeout or overflow kills and reaps the isolated process group. |
| M5 | Medium | Fixed; locally verified 2026-12-25 | Security-hunter note 36931: the loaded-config gate could certify a digest of bytes the running daemon never loaded. The descriptor leg matched `readlink`'s path string, which misses after an atomic replacement (`<path> (deleted)`) and fell back to hashing the replacement's bytes; the ordering leg used a host-writable `mtime` that root can backdate. The gate now selects the descriptor by `stat -Lc '%d:%i'` inode identity and orders against the kernel-maintained `ctime`. Regression coverage drives backdated atomic replacement, backdated in-place overwrite, honest replacement and a decoy descriptor against real processes; the backdated replacement case fails against the pre-fix gate. |
| M6 | Medium | Fixed in source; locally verified, host acceptance open | Kumo note 36984: the remaining hole after M5. A daemon that parses its configuration and closes it leaves no descriptor, so the digest leg degraded to hashing the path and the ordering leg only proved the file changed before the process started. An attacker with write access to the tenant's own DarkIRC state directory could forge the file **before** the restart and have the forged bytes certified (measured: `CERTIFIED-FORGED-BYTES`); the restore-after-start variant was already refused. The path fallback is removed, and mt-admin now records the intended generation around the restart it performs itself and compares confirmation against that admin-owned record. The pre-start forge is reproduced as a committed regression alongside its held-descriptor negative control. |
| L1 | Low | Fixed; locally verified 2026-08-05 | `doctor` uses capability-relative, no-follow transaction-directory inspection and fails closed on unsafe paths or I/O errors. |
| L2 | Low | Fixed; locally verified 2026-08-05 | Active docs distinguish implemented Stage A source from pending live acceptance and later lifecycle stages. |

## H3 Harnesses

`ic/scripts/live-tests/darkirc-stage-a-h3.sh` is the acceptance harness. It
requires an explicit destructive-test acknowledgement, two real DarkIRC-enabled
tenants, root, a real systemd or OpenRC boot, and `strace` exec-delay injection.
It drives mt-admin through a real Stage A exchange and fails unless `/proc`
captures observe mt-admin, the attested helper, and the measured daemon. It
scans exact private-key canaries across process argv/environment, command
stdout/stderr, public artifacts, and systemd journals or OpenRC logs.

Process evidence is structured by PID and executable. Helper and daemon
cmdline/environment captures must come from the same observed PID, so unrelated
or stale processes cannot satisfy coverage. systemd capture starts from a
pre-restart journal cursor. OpenRC capture tracks device/inode plus byte offset,
so rotation cannot hide or replay log evidence. Cross-user probes distinguish
expected permission denial from missing or otherwise broken paths.

`ic/scripts/tests/test-darkirc-live-isolation.sh` creates two scratch OS users
for a narrower host test. It now requires a real operator-supplied DarkIRC
daemon (`DARKIRC_LIVE_DAEMON`, default `/usr/local/bin/darkirc`) plus an
explicitly trusted helper and matching source revision (`DARKIRC_LIVE_HELPER`,
`DARKIRC_LIVE_HELPER_SOURCE_REVISION`) plus its independently recorded digest
(`DARKIRC_LIVE_HELPER_SHA256`). The real daemon also requires an independently
recorded `DARKIRC_LIVE_DAEMON_SHA256`. Both source paths must be canonical,
root-owned, single-link, and non-writable. It copies both into a temporary
immutable release-v2 layout, runs the same public/deferred exchange, and checks
cross-user denial plus process/output/log surfaces. Missing destructive-test
prerequisites skip this optional shell-suite entry; a skip is not acceptance
evidence.

## Historical OpenRC Evidence

On 2026-08-05, the scratch-user suite passed three times on a Gentoo OpenRC
host. It observed 12 live process snapshots, captured helper output, public
artifacts, ledgers, `/var/log/messages`, and an OpenRC-supervised execution log;
three extracted private canaries appeared in none. Cross-user pending-state
reads and helper operations were denied, and tenant state had no group/other
permission bits.

That run used the former fixed-path compatibility-v1 publication and a
test-only Python X25519 generator. It remains useful evidence for core Stage A
secret handling, but does not validate immutable release v2, measured-descriptor
execution, or current mt-admin service wiring. Do not treat it as current H3
closure.

## Local Validation

Commit `fb548a6` on the v2.0.5 integration branch passed:

- 89 core DarkIRC key-manager tests.
- 22 key-helper tests.
- Full GitLab shell harness.
- Locked `cargo check`, rustfmt, and all-feature Clippy with warnings denied.
- Eleven H3 analyzer tests, ShellCheck, and `git diff --check`.
- Final read-only security/correctness review with no actionable findings.

The optional scratch-user live suite skipped on the integration VM because
trusted real daemon/helper inputs were not supplied. This was an expected
prerequisite skip, not a pass and not H3 acceptance. No full debug build was
used.

## Remaining Gates

1. Run `ic/scripts/live-tests/darkirc-stage-a-h3.sh` against two disposable DarkIRC-enabled tenants on a real OpenRC host using the immutable release-v2 selector. Record only its secret-free summary.
2. Run the same committed harness against two disposable tenants under a real systemd user manager. Retain secret-free process coverage and post-cursor journal evidence.
3. Run final release CI, including the full shell harness, Rust checks, Python tests, and ShellCheck, on the commit containing any live-evidence documentation updates.
4. Confirm both live runs exercised the attested helper and measured daemon from one immutable release, denied peer access, and found no private canary in argv, environment, output, artifacts, or init logs.
5. Check off goal item 7 only after gates 1-4 pass. Keep Stage D and delivery disabled and separately gated; Stage C's operator path exists but stays disabled by default, and real-host validation remains open.

## Relevant Files

- `ic/src/darkirc_key_manager.rs`
- `ic/src/bin/lunarwing-darkirc-key-helper/unix.rs`
- `ic/scripts/lunarwing-mt-admin.sh`
- `ic/scripts/lunarwing-darkirc-exec.sh`
- `ic/scripts/mt-admin-lib/04-tenant-lifecycle.sh`
- `ic/scripts/mt-admin-lib/06-env-generation.sh`
- `ic/scripts/tests/test-darkirc-stage-b-activation.sh`
- `ic/scripts/tests/test-darkirc-loaded-config.sh`
- `ic/scripts/live-tests/darkirc-stage-a-h3.sh`
- `ic/scripts/live-tests/darkirc_h3_analyzer.py`
- `ic/scripts/tests/test-darkirc-live-isolation.sh`
- `ic/scripts/tests/test-darkirc-release-selector.sh`
- `ic/scripts/tests/test-darkirc-attestation.sh`
- `ic/scripts/tests/test-darkirc-h3-analyzer.sh`
- `ic/scripts/tests/test_darkirc_h3_analyzer.py`
- `ic/scripts/tests/test-cleanup-legacy-weechat.sh`
- `ic/scripts/tests/test-darkirc-shell-review-fixes.sh`
- `ic/scripts/upgrade-tenant.sh`
- `ic/scripts/upgrade-tenant-version.sh`
- `ic/scripts/upgrade-tenant-kageho.sh`
- `docs/proposals/DARKIRC_SECURE_KEY_EXCHANGE.md`
- `docs/proposals/DARKIRC_KEY_EXCHANGE_NEXT_STAGES.md`
