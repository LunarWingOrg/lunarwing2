# Pairing Store: Crash Behavior, Allowlist Grants and Failure Modes

How DM pairing state is stored, what a crash at each point leaves behind, and
how to recover from a damaged snapshot. Source of truth:
`ic/src/pairing/store.rs`.

The store keeps three snapshots per channel under `LUNARWING_BASE_DIR`
(`~/.lunarwing` on a single-node host, the tenant state directory under
mt-admin), with three sibling lock files, one per snapshot:

| File | Holds | Lock |
|---|---|---|
| `{channel}-pairing.json` | pending pairing requests (`id`, `code`, `created_at`, `meta`) | `{channel}-pairing.json.lock` |
| `{channel}-allowFrom.json` | the approved-sender allowlist | `{channel}-allowFrom.json.lock` |
| `{channel}-approve-attempts.json` | timestamps of failed approve attempts | `{channel}-approve-attempts.json.lock` |

`{channel}` is the *safe channel key*, not the raw channel name. Constants that
shape the behavior: pending requests expire after 15 minutes
(`PAIRING_PENDING_TTL_SECS`), at most 3 are kept per channel
(`PAIRING_PENDING_MAX`), and 10 failed approve attempts inside a 5-minute
window rate-limit the channel (`PAIRING_APPROVE_RATE_LIMIT`,
`PAIRING_APPROVE_RATE_WINDOW_SECS`).

## Approval ordering: grant first, then retire the request

For a nonempty code, `approve_with_status` checks the rate limit and
requires an existing pairing snapshot before taking the pairing lock.

1. Take the pairing lock and recheck the rate limit under it. Another
   process may have spent the last attempt while this one waited.
2. Read the pending snapshot, drop expired rows, and remove the matching
   request from the in-memory list. A miss records a failed attempt and
   returns `Ok(None)`.
3. Keep the pairing lock and call `add_allow_from` to take the allowFrom
   lock and **publish the grant** or confirm it already exists. Immediately
   attempt to release the allowFrom lock.
4. Still holding the pairing lock, write the pending snapshot **without**
   the approved row, even if releasing the allowFrom lock failed.
5. Release the pairing lock and report the cleanup status.

Publishing first keeps the request retryable if writing the grant fails.

### What a crash at each point leaves behind

| Crash point | Allowlist | Pending row | Operator-visible result |
|---|---|---|---|
| Before grant publication, including a failed publish | unchanged | present | Retry only if the request is still pending and unexpired. Resolve any allowlist error first. |
| After grant publication, before the pending snapshot is replaced | **granted** | still present | Access is active. Retrying the same valid code retires the row without duplicating the grant. |
| After the pending snapshot is replaced | granted | removed | Access is active. Do not retry. |

**An immediate `list_pending` can still show an approved sender.** Listing
does not reconcile requests against the allowlist. It rewrites the snapshot
only to repair a parse failure or prune expired rows. An unexpired row
survives even if other rows expire. Without a retry, a later listing prunes
the row once it is older than 15 minutes. The allowlist determines access.

### Idempotent re-approval

`publish_allow_from_locked` refuses to add a duplicate entry, so approving the
same sender twice cannot grow the allowlist. The duplicate check is
case-sensitive for DarkIRC and WeeChat entries that already carry a canonical
principal prefix (`darkirc:nick:…`, `nick:…`, `account:…`) — those channels
applied their own case mapping, and Unicode lowercasing would collapse
distinct principals that the channel compares exactly, leaving the second
sender denied after a "successful" grant. Every other channel compares
case-insensitively.

## `ApprovalStatus`: all three outcomes mean access is active

Once the grant is published, cleanup failures cannot revoke it.
`PendingCleanupFailed` takes precedence if a lock release also fails.

| Status | Meaning | Retry advice |
|---|---|---|
| `Complete` | Grant published, pending row retired, both locks released. | — |
| `PendingCleanupFailed` | Grant published; writing the pending snapshot back failed. Access **is** active. | Retry the same code if it is still pending and unexpired. |
| `UnlockFailed` | Grant published and pending row removed; a lock release failed. | **Do not retry** — there is nothing left to approve. |

`approve` (the simpler entry point) discards the status and returns only the
request. Operator interfaces should call `approve_with_status` so the cleanup
warning is reported instead of silently swallowed. The status messages
deliberately exclude sender IDs, codes and file contents.

## How the store handles damaged snapshots

The store distinguishes missing, valid empty and damaged snapshots. The
response to a parse failure depends on which snapshot was damaged:

| Snapshot | Damaged behavior | Why |
|---|---|---|
| `approve-attempts` | `PairingStoreError::ApproveAttemptsDamaged`; approval is withheld | An under-counted failure history would let a code-guessing client past the rate limit. The old `unwrap_or_default()` turned any damaged snapshot into "zero failures — not rate limited". |
| `allowFrom` | `PairingStoreError::AllowFromDamaged`; callers that deny on error (`is_sender_allowed`, the channel gates) refuse | "Damaged" and "legitimately empty" must never collapse: the writer used to overwrite the only copy of every prior grant with the empty list it parsed from a torn file. |
| `pairing` (pending) | `parsed = false`; **approval never grants from it**, and `list_pending` repairs the file by rewriting it even when there are no expired rows | A torn write must not become a grant, but a pending list is not an authorization decision, so repairing it is safe. |

The allowlist is read as bytes rather than as a `String` so a legacy write
that stopped inside a UTF-8 code point is classified by the parser as damaged
instead of surfacing as an `InvalidData` read error.

The approve-attempts reader takes a **shared** flock. The snapshot is published
by rename, so a shared lock on the sibling makes the observation all-or-nothing;
without it a torn or stale read would fail open to "zero failures, not rate
limited". Writers hold the sibling lock across the whole read-modify-publish,
because a lock on the data file's own inode would not serialize writers against
each other or against that reader.

## Atomic publication

`publish_snapshot_atomically` writes a sibling temp file, fsyncs it, then
renames it over the target. A process exit leaves the previous snapshot
(or no file on first publication) or the complete new snapshot. Each file
is published independently, so a crash can leave the two snapshots at
different stages of approval.

The lock files are siblings that are never renamed over, so writers racing the
publish still serialize on the same inode.

The final directory fsync is best-effort. If it fails, the new snapshot is
visible but the rename may not survive a power loss.

## Recovering from a damaged snapshot

1. **Stop the daemon** (or the tenant) before touching the files, so no writer
   races the repair.
2. **Preserve the damaged file** in private storage before attempting repair.
3. **Allowlist** — restore a verified snapshot. If none exists, delete the file
   and re-pair every sender; the allowlist is the authorization record, so it
   cannot be reconstructed from the pending list.
4. **Approve-attempts** — restore a verified snapshot, or delete the file to
   reset the counter to zero. Deleting it resets the brute-force count, so do
   it only when you accept that.
5. **Pending** — `list_pending` replaces an unparseable snapshot with an
   empty one. Senders whose requests were lost must request new codes if
   they still need access.
6. Restart and confirm with the channel's pairing status output.

## Related

- `docs/architecture/IRC-SENDER-IDENTITY.md` — the normalized principals that
  pairing requests and owner bindings use on DarkIRC and WeeChat.
- `docs/reference/CREDENTIAL-REDACTION.md` — redaction on the display and
  at-rest surfaces (unrelated to pairing state).
