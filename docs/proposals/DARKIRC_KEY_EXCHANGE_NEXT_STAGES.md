# DarkIRC Key Exchange Next Stages

**Status (2026-08-04):** Phase 0/1 and Stage A implemented. Stage A live-host
acceptance remains pending; later stages remain disabled.

This document is the sequencing boundary for
[`DARKIRC_SECURE_KEY_EXCHANGE.md`](DARKIRC_SECURE_KEY_EXCHANGE.md). A later stage
must not be enabled merely because its data types or journal fields already
exist.

## Implemented Boundary

Phase 0/1 and Stage A provide:

- Contact-preserving, semantic, journaled baseline and ledger updates.
- Root-attested immutable DarkIRC/helper releases with a pinned source revision,
  both executable digests, one atomic durable selector, generator parser
  self-test, and unprivileged disposable builds.
- Stable random tenant scope IDs and mt-admin lifecycle serialization for
  systemd-user and OpenRC.
- Fingerprint-only `list`, `status`, `doctor`, and metadata-only `adopt`.
- Structured `darkirc-contacts-v1` migration that excludes runtime transaction
  state, preserves the same tenant scope only from a stopped source, renders
  target-specific ports, and keeps credential staging outside `/tmp`.
- Public-only `prepare`, `respond`, deferred `complete`, `cancel`, `exchanges`,
  and `recover` commands with mandatory full-fingerprint authorization.
- Bounded pending count, record size, aggregate size, and lifetime; private-key
  reuse checks; durable expiry/cancellation/installation tombstones; and
  candidate-first fsynced pending creation with deterministic recovery.
- Capability-relative no-follow file access with tenant owner/group, exact
  `0700` directories, exact `0600` single-link files, bounded reads, directory
  fsync, and atomic same-directory replacement.
- Mt-admin-owned legacy lifecycle cleanup and adapter restart parity for
  systemd-user and OpenRC; wrappers contain no direct init lifecycle path.
- Strict `darkirc-health <tenant> --strict [--json]` diagnostics covering both
  init systems and authenticated adapter connectivity without putting the
  bearer in argv.

`complete` installs deferred configuration and ledger state only. Its terminal
Stage A result is `Installed`. Mt-admin always forwards `--defer-apply`; it does
not restart, reload, health-gate, activate, roll back, or claim peer verification.

Public artifact delivery may fail after pending state is durable. The error
returns only the committed offer ID; repeating the same semantic operation
returns the stored byte-identical public artifact instead of generating another
private key.

The non-destructive test suite covers code and fixture acceptance. Final Stage A
promotion still requires `ic/scripts/live-tests/darkirc-stage-a-h3.sh` to pass
on dedicated real systemd-user and OpenRC hosts.

## Stage B: Local Activation — Implemented In Source

Stage B drives exactly two transitions out of Stage A's terminal `Installed`
state, and only these two:

```text
Installed ──begin_activation──▶ activation intent (snapshot held)
    ├──confirm_activation(Healthy)───▶ LocallyActivated (pending record retired)
    └──confirm_activation(Unhealthy)─▶ RolledBack      (contact reverted)
                                            ├──resolve(Retried)──▶ Installed
                                            └──resolve(Cancelled)─▶ Cancelled
```

`begin_activation` records a durable activation intent under the normal
transaction journal, sets a bounded `ACTIVATION_WINDOW_SECONDS` deadline, and
holds one bounded rollback snapshot per contact. The snapshot is the config
rebuilt **without** the contact: Stage A already wrote the contact into the
active TOML, so restoring that file would restore the key whose activation
never passed a health check.

`confirm_activation` resolves the intent against a strict health verdict
supplied by the caller. A healthy verdict advances the contact to
`LocallyActivated` and retires Stage A's secret-bearing pending record — the
only path that ever retires an `Installed` record. An unhealthy verdict removes
**only this contact** from the active config and advances it to `RolledBack`;
it never retries and never loops. A verdict past the recorded deadline may only
roll back: a healthy verdict for an overdue intent is refused with
`VerificationOverdue` rather than silently accepted.

The revert is computed against the configuration as it stands when the decision
is made, never by restoring the whole snapshot taken at `begin_activation`.
A rollback that ran after another contact was installed would otherwise drop
that contact from the config while its ledger entry stayed settled, so
`contacts_agree_with_ledger` requires every other contact to still agree with
the ledger in both directions.

A rollback deliberately keeps the pending record and its original transcript so
the local private key is never regenerated, and therefore needs an explicit
next action: `resolve_rolled_back_activation` retries the same transcript —
reinstalling this contact against the current config and returning it to
`Installed` — or cancels it, retiring the record and the exchange. Until its
own window passes the retained record stays resolvable; after that the expiry
pass retires it with the same terminal `Expired` tombstone a live exchange
gets, so an abandoned rollback cannot wedge recovery.

Both activation journals name the snapshot they own, so a crash between the
commit and the cleanup is finished idempotently by recovery, and a snapshot no
ledger contact references is retired rather than left to block every later
caller. When the old and new config hashes coincide — a rollback that removed
the only contact — recovery recognises the already completed rename instead of
demanding a consumed candidate.

The key manager never restarts a service or opens an authenticated adapter
connection itself. It records intent, gates on the caller's verdict, and
commits state; mt-admin still owns every init and lifecycle path. That split
is what makes the transition testable without a live daemon.

Migration fails closed for the whole transition window, not only for the states
Stage B writes. An in-flight intent keeps the `Installed` name while its
rollback columns are populated, so `ensure_migration_settled` checks the
stage-owned columns as well as the state name, and the incoming
`parse_migration_manifest` applies the same rule — a readable ledger is not a
settled one. `LocallyActivated` is settled and travels in a bundle;
`RolledBack` is writable but never migration-permitting, because a rolled-back
activation is an unfinished decision the operator must retry or cancel.

Remaining before Stage B acceptance: init-agnostic restart or verified reload
exclusively through mt-admin, strict service/adapter health plus active-config
fingerprint verification at the call site, and exact systemd-user/OpenRC parity
tests and secret-leak scans on a real host.

Stage B may advance `Installed` to `LocallyActivated`. It must not infer peer
installation or encrypted-message success from local health.

## Stage C: Peer Verification And Rollback — Disabled

Define and review before implementation:

- Explicit bidirectional encrypted-DM round-trip attestation bound to the same
  transcript and full peer fingerprint.
- Verification deadline, overdue state, operator recovery choices, and rollback
  snapshot retention/cleanup.
- Crash recovery for confirmation, keep, and rollback decisions.
- Compromised-key policy that can never restore a suspected key.

Only this stage may advance `LocallyActivated` to `PeerVerified`.

## Stage D: Rotation, Revocation, And Same-Host Pairing — Disabled

Rotation requires monotonic local generation, old/new transcript binding,
private-key non-reuse, explicit maintenance-window semantics, and delayed-message
impact documentation. Remote generation values remain untrusted hints.

Revocation requires a durable tombstone before config removal and must never
remove that tombstone merely to restore service. Same-host pairing requires
stable two-tenant lock ordering, two-sided staging, partial-commit recovery, and
proof that private material never crosses tenant boundaries.

## Delivery Surfaces — Disabled

QR, browser, onboarding, and trusted-channel automation require a separate
threat model. They may transport public artifacts only and must not:

- receive or return a private key;
- create another secret store;
- authorize by nickname, sender pairing, or message receipt;
- bypass the full independently obtained fingerprint;
- activate a contact or enable a later-stage command.

## Promotion Rule

A stage may be enabled only after its own source review, crash-injection tests,
secret-leak scans, systemd-user/OpenRC parity tests, documentation update, and
explicit release-goal approval. Passing Stage A tests is not evidence that a
later stage is safe.
