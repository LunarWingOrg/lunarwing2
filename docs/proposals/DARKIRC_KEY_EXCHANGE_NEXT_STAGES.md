# DarkIRC Key Exchange Next Stages

**Status (2026-12-26):** Phase 0/1, Stage A, the Stage B library and operator
path, and the Stage C library and operator path are implemented. Stage A
live-host acceptance remains pending, Stage B has not been validated on a real
host, and Stage C's operator path is closed by default: every Stage C command
refuses without `--enable-stage-c`, which is not authorized for live operation.
Stage D and the delivery surfaces remain disabled.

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

### Operator Path

The key manager still never restarts a service or opens an authenticated adapter
connection. mt-admin owns every lifecycle step, and it does so through three
explicit operations rather than one opaque command:

```text
darkirc-contact activate <tenant> --exchange-id <id>
    records the journaled intent, then restarts the daemon and adapter
darkirc-contact confirm-activation <tenant> --exchange-id <id>
    runs both gates, then confirms or rolls back and verifies the rollback
darkirc-contact resolve-activation <tenant> --exchange-id <id> \
    --resolution retried|cancelled
    resolves a rolled-back activation explicitly
darkirc-contact rollback-activation <tenant> --exchange-id <id>
    explicit contact-only rollback, including after the activation deadline
```

`activate` records the intent **before** the restart, so a crash between the two
recovers to the pre-activation state or to the intent, never to a half-applied
one. Restarts go through the tenant user manager or OpenRC only.

**Health and loaded configuration are two separate gates.** A healthy service
can still be running a configuration that predates the activation write, and the
adapter's `/health` carries no loaded-config fingerprint at all. `confirm-activation`
therefore promotes a contact to `LocallyActivated` only when both hold:

1. `darkirc_health_strict` passes — both init-managed units active and an
   authenticated adapter `/health` with `status == "ok"` and
   `irc_connected == true`.
2. The running daemon is independently shown to have loaded the intended
   configuration, through the **generation record** mt-admin writes around the
   restart it performs itself — never by hashing the configuration path.

   Because mt-admin owns the restart, it can observe the generation on both
   sides of it and keep both observations in admin-owned state the tenant cannot
   reach (the DarkIRC writer lock root, `0700`, root-owned, beside the lock that
   already serializes every activation step):

   | Observation | Subject | Taken |
   |---|---|---|
   | `intended` | the file on disk, hashed by root | immediately before the restart |
   | `after` | the file on disk, hashed by root | immediately after the restart |
   | `loaded` | the daemon's own descriptor on the configuration's inode | after the restart |

   A record holds no secret — a configuration digest, an inode identity and a
   process ID — and is scoped to one exchange ID whose shape is validated before
   it is used to build a path. This makes the evidence an observation rather
   than a re-derivation: a confirmation that re-hashed the path would certify
   whatever bytes are there now.

   **This closes the pre-start forge (note 36984, measured).** A daemon that
   parses its configuration and closes it leaves no descriptor, so the digest
   leg used to degrade to hashing the path while the ordering leg only proved
   "the file changed before the process started". An attacker with write access
   to the tenant's own DarkIRC state directory could therefore forge the file
   **before** the restart and have the forged bytes certified as the
   configuration the daemon loaded. The path fallback is gone: with no
   descriptor there is nothing observable that proves what the daemon read, so
   that now yields **no** evidence at all. A parse-and-closed loader is normal,
   so this is a documented limit rather than a refusal.

   Within a held descriptor the ordering proof is unchanged: the daemon's argv
   must name this tenant's configuration path, the process must have started
   **strictly after** that file's last inode change, and the configuration must
   not change while it is read. Process start is ordered through a subsecond
   boot-relative clock (not `/proc/stat`'s whole-second `btime`) against the
   nanosecond inode **ctime**, and the descriptor is selected by **inode
   identity**: an atomic replacement leaves the held descriptor rendering as
   `<path> (deleted)`, so a path-string match would miss it.

   Neither evidence source is host-writable. `ctime` is maintained by the
   kernel and cannot be backdated with `touch -d`, unlike `mtime`; every content
   write, replacement, rename and chmod moves it forward, while reading the file
   — through the path or through `/proc/<pid>/fd` — does not. Identity selection
   uses `stat -Lc '%d:%i'`, which still resolves for an unlinked inode. Both
   legs are required: an in-place overwrite keeps the inode and is caught only
   by the `ctime` ordering, while a backdated atomic replacement is caught by
   the ordering and by the inode mismatch. Unverifiable evidence yields **no**
   digest, never a path digest.

   A start within the clock/tick resolution is inconclusive and yields **no**
   evidence. So does a generation that moved across the restart window — the
   before and after observations describe different files, so no claim about
   what the daemon loaded can be made — and so does a record whose PID is no
   longer the running daemon.

Three verdict outcomes are kept deliberately distinct:

- **`match`** — the daemon's own descriptor holds the intended generation and
  the file did not move across the restart window. Only this promotes
  `LocallyActivated`.
- **`mismatch`** — a proven difference. This reaches the contact-only rollback.
- **nothing** — evidence unavailable, which is **not** a failed health check.
  The intent stays recoverable and only an explicit `rollback-activation`
  resolves it. A missing record behaves the same way.

Every terminal path clears the record — a healthy confirmation, a rolled-back
activation, a cancelled resolution and a retry — so no stale claim can be read
as evidence for a later activation. Unavailable evidence deliberately does not
clear it: the record is the only thing that could still prove the generation on
a retry.

The helper enforces the second leg independently: a healthy verdict must also
carry `--expect-config-digest`, the digest is rechecked under the confirmation
lock before anything commits, and a missing or mismatched digest is refused
rather than silently downgraded to a rollback. An explicit unhealthy rollback
carries no digest requirement. An operator rollback stays an explicit decision.

The two refusal classes are deliberately different:

- **Failed health** passes an explicit `unhealthy` verdict, which reverts
  **only** the affected contact. Because the library only rewrites the file, the
  reverted configuration is then applied to the running service once through the
  same lifecycle path and verified there — strict health plus the reverted
  configuration. A failed restart or verification is surfaced as a failed
  command, never retried in a loop.
- **Unavailable or ambiguous configuration evidence** commits nothing at all.
  The intent stays recoverable, the command fails, and it names the explicit
  `rollback-activation` command to run. That command also works after the
  activation deadline.

A helper refusal — a duplicate activation, a premature retry or cancellation, an
unreadable digest — fails the command immediately, before any service action and
before any success message. Both lock wrappers disable `errexit` around their
callbacks, so every failure is tested explicitly rather than relying on the
shell to stop.

No evidence is never treated as evidence. A daemon that cannot be resolved, is
not tenant-owned, is not the pinned release binary, or did not open this
tenant's configuration yields no evidence, and the confirmation does not
promote.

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
holds one bounded rollback snapshot per contact. Only one activation intent may
be in flight per tenant: a second contact is refused until the first resolves,
so the intent-scoped digest read owns exactly one snapshot. The snapshot is the
config rebuilt **without** the contact: Stage A already wrote the contact into
the active TOML, so restoring that file would restore the key whose activation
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

**Leave an imported deferred Stage A contact `Installed` and unactivated.**
It is settled for maintenance. Do not copy, synthesize or manually delete
pending exchange records.

The `darkirc-contacts-v1` manifest carries the ledger metadata and the contact
tables. Import merges the contact's local private key (`my_dm_chacha_secret`)
into the destination config. Treat the export as an owner-only
[credential archive](DARKIRC_SECURE_KEY_EXCHANGE.md#existing-contact-migration)
and stage it outside `/tmp`.

The manifest excludes pending exchange records and rollback snapshots.
`begin_activation` requires the original `Installed` pending record to verify
the exchange against the ledger reservation and current config. Without that
record on the destination, `begin_activation` returns `InvalidLedger` before
creating a snapshot or recording intent. After successful validation, the
library derives the snapshot from the current config with that contact removed.

The helper cannot retire an installed contact. Cancelling the installed
exchange returns `InvalidExchangeState`, and a fresh `prepare` for the same
contact name returns `ContactConflict`. Retirement and re-exchange are future
work. Any return to the source requires a controlled handback: stop the
destination before restarting the source and keep only one host active for
that tenant scope.

Remaining before Stage B acceptance: **real-host validation**. The operator
path, strict health and loaded-configuration gates are implemented and covered
by committed harnesses, but they have not been exercised on a real host, on
either init system, and no secret-leak scan has been run against them. The
gates must be re-verified there before an operator relies on them, including
timeout, interruption and expiry behaviour and crash recovery across a restart.

Stage B may advance `Installed` to `LocallyActivated`. It must not infer peer
installation or encrypted-message success from local health.

## Stage C: Peer Verification And Rollback — Implemented, Gated Off

Stage B leaves a `LocallyActivated` contact whose own daemon and adapter passed
the strict health gate. That proves nothing about the peer: the peer may never
have installed matching keys, or may hold a different key entirely. Only this
stage may advance `LocallyActivated` to `PeerVerified`, and it does so from a
round-trip verdict the caller measured, never from local health.

The bidirectional encrypted-DM round trip stays entirely with the caller. This
module owns tenant state and must not open an adapter connection or restart a
service — the same split that makes Stage B testable without a live daemon. What
the library owns is the binding.

```text
LocallyActivated ──begin_verification──▶ verification intent (snapshot held)
    ├──confirm_verification(Verified)──▶ PeerVerified        (snapshot retired)
    ├──confirm_verification(Failed)────▶ VerificationFailed  (snapshot held)
    └──past the deadline───────────────▶ VerificationOverdue (snapshot held)
                                                └──retire_verification──▶ Cancelled
```

`begin_verification` records a durable intent under the normal transaction
journal and holds one bounded rollback snapshot per contact, exactly as Stage
B's activation window does. Only one intent may be in flight per tenant, so the
intent-scoped reads stay unambiguous.

**The challenge binds the exchange, the peer and the generation.** It is derived
from this tenant's own transcript, the full peer fingerprint, the local contact
ID and the locally authorized generation. Stage A retired the secret-bearing
pending record at a healthy activation, so the transcript a verification must be
bound to lives only in the ledger's replay history; an absent, malformed or
disagreeing record is refused rather than attested against. An attestation
captured for another exchange, another peer, or an earlier generation therefore
cannot satisfy this one.

`confirm_verification` accepts a `Verified` verdict only with an attestation that
answers that challenge field by field and in both directions — the locally sent
message decrypted at the peer, and the peer's reply decrypted locally — inside
the recorded window. Anything else is `InvalidRoundTrip` and commits nothing:
the intent stays recoverable.

**A late verdict never promotes.** Past the recorded deadline the intent resolves
to `VerificationOverdue`. A failed round trip resolves to `VerificationFailed`.
Both keep the bounded snapshot, so the operator's retirement still has something
to verify against, and both keep the contact unsettled for every migration
caller.

`retire_verification` is the only exit from those two states, and it is
deliberately an explicit operator decision: nothing in this stage ever restores a
key a failed or overdue verification could not attest. It removes this contact
alone against the configuration as it stands, so a contact installed during the
verification window survives it, and it marks both offer IDs `Cancelled` in one
ledger update so the retired exchange can never be replayed into a fresh contact.

Only a digest of the attestation reaches the journal, and the attestation type
refuses unknown fields so a round-trip payload or plaintext cannot be smuggled
into that digest. Nothing else about the attestation is recorded.

The bounded rollback snapshot is a separate, protected artifact, and the
"nothing else is written" claim does not extend to it. It is the active
configuration with this contact removed, so while an intent is open it still
holds every *other* contact's private configuration; only the verified contact's
own key material is excluded. It is written under
`key-exchange/rollback/<transaction>.toml` with the tenant's own ownership and
mode, referenced by the contact's `rollback_tx_id`, and checked against the
recorded `rollback_contact_toml_hash` before any reader trusts it. It never
travels in a migration bundle, and a contact holding one does not travel either.

For a verified verdict the ledger commits `PeerVerified` and clears the stage
columns first. Snapshot deletion follows that commit. Failed and overdue
decisions keep their snapshot until explicit retirement commits the contact's
removal. If the process stops between commit and deletion, recovery finishes
the cleanup: `finalize_verification_cleanup` checks the ledger reference on
journal replay, and `recover` also removes orphan snapshots.

`PeerVerified` is settled and may travel in a bundle. `VerificationOverdue` and
`VerificationFailed` are writable but deferred: they carry an unfinished decision
the operator must retire. The export preflight and the Rust validator carry the
same settled vocabulary, checked from both layers in both directions.

### Operator path

mt-admin exposes `begin-verification`, `resume-verification`,
`confirm-verification` and `retire-verification` through the attested helper, in
the same shape as the Stage B operations: tenant and scope checks, the lifecycle
lock, the DarkIRC writer lock, and the helper's own attestation of the pinned
release. None of these commands restarts a service. Retirement removes the
contact from the configuration; the next operator restart applies the change.

**The gate is closed by default.** Every operation refuses unless the operator
passes `--enable-stage-c` on that invocation, and the helper refuses again unless
mt-admin asks for it by name. The dispatch checks the gate before the writer lock
is taken, so a disabled command cannot block a tenant's writer lock even briefly.
No exported variable, registry entry or tenant state opens it. This is a release
gate, not a security boundary against a compromised operator.

**Begin and confirmation require a measurement caller.** The shipped helper
has no transport and refuses both operations even with the gate open. It checks
before writing a snapshot or reserving the tenant. Recovery and resume remain
available. The deadline is evaluated on submission, so an unresolved intent
would otherwise block activation and export indefinitely.

Neither CLI accepts a supplied verdict or attestation.
`confirm-verification` reads the recorded intent and
uses a fresh probe bound to its transaction and challenge. The caller checks
the peer's decrypted request and the locally decrypted reply, then rechecks the
intent before submitting the result. A decryption failure submits `Failed`.
Missing delivery evidence, interruption or an incorrect echo preserves the
intent. Only the private test executable links an encrypted-DM transport.

`resume-verification` returns the recorded intent through
`read_verification_intent`. The read is idempotent, takes the tenant lock and can
finish recovery, and never reopens, extends or shortens a window, so retrying a
resume cannot buy a caller more time. It is scoped to one contact under one scope
and proves the intent's own bounded snapshot before returning it.

The helper may lose its reply after a successful read or commit. On helper
failure mt-admin reports an unknown outcome on stderr and directs the operator
to recover and inspect the contact before retrying. If retirement committed,
the operator must still restart the tenant's DarkIRC services.

`ic/scripts/tests/test-darkirc-stage-c-gate.sh` checks dispatch and the
argument contract with a stubbed helper. The isolated round-trip harness
additionally runs the attested helper on both simulated init paths, including
the shipped executable's refusal to begin or confirm without a transport.

Live Stage C still requires separate approval, a live transport, and validation
of delivery and secret handling on systemd-user and OpenRC hosts.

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
