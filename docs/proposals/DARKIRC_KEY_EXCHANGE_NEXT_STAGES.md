# DarkIRC Key Exchange Next Stages

**Status (2026-12-23):** Phase 0/1, Stage A and the Stage B library are
implemented. Stage A live-host acceptance remains pending. Stage B operator
commands and later stages remain disabled.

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
                                            ├──resolve(Cancelled)─▶ Cancelled
                                            └──offer expires─────▶ Expired
```

`begin_activation` records a durable activation intent under the normal
transaction journal, sets a bounded `ACTIVATION_WINDOW_SECONDS` deadline, and
holds one bounded rollback snapshot per contact. The snapshot is the config
rebuilt **without** the contact: Stage A already wrote the contact into the
active TOML, so restoring that file would restore the key whose activation
never passed a health check.

`confirm_activation` resolves the intent against a strict health verdict
supplied by the caller. A healthy verdict advances the contact to
`LocallyActivated` and retires Stage A's secret-bearing pending record.
An unhealthy verdict removes **only this contact** from the active config
and advances it to `RolledBack`. Retry requires an explicit request. After
the recorded deadline only rollback is allowed; a healthy verdict returns
`VerificationOverdue`.

The revert is computed against the configuration as it stands when the decision
is made, never by restoring the whole snapshot taken at `begin_activation`.
A rollback that ran after another contact was installed would otherwise drop
that contact from the config while its ledger entry stayed settled, so
`contacts_agree_with_ledger` requires every other contact to still agree with
the ledger in both directions.

Inspection reports `RolledBack` while the pending file retains the original
transcript. Before the local offer expires, `resolve_rolled_back_activation`
can reinstall that contact against the current config with the same key, or
cancel the exchange. At `now >= expires_at`, explicit resolution and recovery
both expire the exchange. A late retry cannot reinstall the contact.

`Cancelled` and `Expired` are terminal exchange outcomes. Both remove the
reversed contact from the ledger and update the matching local and peer offer
reservations together, preserving their transcript and fingerprints. A
conflicting reservation blocks the update. The pending file is removed after
the ledger commit, so recovery can safely finish an interrupted cleanup.
Between those two steps `inspect_exchanges` reports the committed terminal
state, not the `Installed` name the retained record still carries, so an
operator never reads a settled exchange as one still awaiting activation.

Both activation journals name the snapshot they own, so a crash between the
commit and the cleanup is finished idempotently by recovery, and a snapshot no
ledger contact references is retired rather than left to block every later
caller. When a decision leaves the config unchanged, recovery recognises
the matching config hash even if the rename already consumed its candidate.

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
`RolledBack` blocks migration until retry, cancellation or expiry. A settled
`Installed` contact can migrate, but its pending file stays on the source.
The operator path must require activation on the source before moving a
contact that needs Stage B. The destination cannot activate it from the
migrated config and ledger alone.

### Supported Procedure For An Already-Migrated Contact

A destination that imported a settled `Installed` contact holds the config and
the ledger entry, and nothing else. It has no pending record, so no local
private key for that contact: activation needs a pending record whose private
key matches the contact's ledger `local_fingerprint`, and there is none. A
rollback snapshot cannot be reconstructed either, because the destination never
held a config without that contact. Operator activation must therefore stay
refused on a destination, and the supported procedure is:

1. Leave the contact `Installed` on the destination. It is settled: it does not
   block maintenance there, and it never carries a pending record.
2. If Stage B activation is required, treat the contact as not activated. Either
   return to the source and activate there, or retire the contact on the
   destination and run a fresh exchange with the peer. Hand-copying or
   hand-deleting pending records is not a supported way to enable activation.

The library already fails closed for this case rather than depending on the
operator: `begin_activation` needs a pending record whose state is `Installed`
and whose reservation matches the ledger contact, so a contact with no pending
record is refused with `InvalidExchangeArtifact` before any intent is recorded.
The call site must not weaken that — it may not synthesize, copy, or accept a
pending record from anywhere else.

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
