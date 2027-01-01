# Pairing Store: Crash Behavior, Allowlist Grants and Failure Modes

How DM pairing state is stored, what a crash at each point leaves behind, and
how to recover from a damaged snapshot. Source of truth:
`ic/src/pairing/store.rs`.

The store keeps three snapshots per channel under `LUNARWING_BASE_DIR`
(`~/.lunarwing` on a single-node host, the tenant state directory under
mt-admin), plus two sibling lock files:

| File | Holds | Lock |
|---|---|---|
| `{channel}-pairing.json` | pending pairing requests (`id`, `code`, `created_at`, `meta`) | `{channel}-pairing.json.lock` |
| `{channel}-allowFrom.json` | the approved-sender allowlist | its own sibling flock |
| `{channel}-approve-attempts.json` | timestamps of failed approve attempts | its own sibling flock |

`{channel}` is the *safe channel key*, not the raw channel name. Constants that
shape the behavior: pending requests expire after 15 minutes
(`PAIRING_PENDING_TTL_SECS`), at most 3 are kept per channel
(`PAIRING_PENDING_MAX`), and 10 failed approve attempts inside a 5-minute
window rate-limit the channel (`PAIRING_APPROVE_RATE_LIMIT`,
`PAIRING_APPROVE_RATE_WINDOW_SECS`).

## Approval ordering: grant first, then retire the request

`approve_with_status` publishes in a fixed order, and that order is the whole
crash contract:

1. Take the pairing flock, and re-check the rate limit under it — another
   process may have spent the last attempt while this one waited.
2. Read the pending snapshot, drop expired rows, and remove the matching
   request from the in-memory list. A miss records a failed attempt and
   returns `Ok(None)`.
3. **Publish the grant** to the allowlist (`add_allow_from`), under the
   allowFrom flock. The pairing flock is *not* taken here, so this cannot
   deadlock against `list_pending` or `upsert_request`.
4. Write the pending snapshot back **without** the approved row.
5. Release both locks.

The comment at step 3 records why: removing the pending row first meant a
crash — or a failed grant publish — left the sender approved nowhere and
unapprovable without a fresh DM.

### What a crash at each point leaves behind

| Crash point | Allowlist | Pending row | Operator-visible result |
|---|---|---|---|
| Before step 3 | unchanged | present | Nothing happened. The code is still valid; re-run approve. |
| Between 3 and 4 | **granted** | still present | Access is active. The stale pending row expires after 15 minutes, or `list_pending` rewrites the file on its next pass. Re-running approve with the same code is harmless: the grant is idempotent (see below). |
| After step 4 | granted | removed | Normal completion. |
| Step 3 fails (damaged allowlist, I/O error) | unchanged | present | An error is returned **before** the grant is published. The request stays pending and retryable. |

Because the grant is published before the request is consumed, the pending row
is never the authority on access. `is_sender_allowed` and the channel gates
read the allowlist only.

### Idempotent re-approval

`publish_allow_from_locked` refuses to add a duplicate entry, so approving the
same sender twice cannot grow the allowlist. The duplicate check is
case-sensitive for DarkIRC and WeeChat entries that already carry a canonical
principal prefix (`darkirc:nick:…`, `nick:…`, `account:…`) — those channels
applied their own case mapping, and Unicode lowercasing would collapse
distinct principals that the channel compares exactly, leaving the second
sender denied after a "successful" grant. Every other channel compares
case-insensitively.

## `ApprovalStatus`: three outcomes, one of which is still a success

Once the grant is published, cleanup failures cannot revoke it. The API returns
a status rather than an error for anything that happens after step 3:

| Status | Meaning | Retry advice |
|---|---|---|
| `Complete` | Grant published, pending row retired, both locks released. | — |
| `PendingCleanupFailed` | Grant published; writing the pending snapshot back failed. Access **is** active. | Retry the same code if it is still pending and unexpired. |
| `UnlockFailed` | Grant published and pending row removed; a lock release failed. | **Do not retry** — there is nothing left to approve. |

`approve` (the simpler entry point) discards the status and returns only the
request. Operator interfaces should call `approve_with_status` so the cleanup
warning is reported instead of silently swallowed. The status messages
deliberately exclude sender IDs, codes and file contents.

## Damaged snapshots fail closed, never empty

Each snapshot distinguishes *missing*, *legitimately empty* and *damaged*. A
file that exists but does not deserialize is an error, not an empty list:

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

`publish_snapshot_atomically` writes a sibling temp file, fsyncs it, and renames
it over the target, then best-effort fsyncs the directory so the rename itself
is durable. A crash at any point therefore leaves either the previous complete
snapshot or the new complete snapshot — never a truncated one. The earlier
in-place rewrite (`set_len(0)` + `write_all`) left exactly that torn window,
which deserializes to zero rows and permanently lost the pending list and the
whole allowlist.

The lock files are siblings that are never renamed over, so writers racing the
publish still serialize on the same inode.

Directory-fsync failure is not fatal: the snapshot is already complete on disk.

## Recovering from a damaged snapshot

1. **Stop the daemon** (or the tenant) before touching the files, so no writer
   races the repair.
2. **Preserve the damaged file** — copy it aside first. All three errors say so
   for a reason: it is the only record of what was there.
3. **Allowlist** — restore a verified snapshot. If none exists, delete the file
   and re-pair every sender; the allowlist is the authorization record, so it
   cannot be reconstructed from the pending list.
4. **Approve-attempts** — restore a verified snapshot, or delete the file to
   reset the counter to zero. Deleting it resets the brute-force count, so do
   it only when you accept that.
5. **Pending** — no action needed. `list_pending` rewrites it on the next pass;
   pending rows carry no authorization.
6. Restart and confirm with the channel's pairing status output.

## Related

- `docs/architecture/IRC-SENDER-IDENTITY.md` — the normalized principals that
  pairing requests and owner bindings use on DarkIRC and WeeChat.
- `docs/reference/CREDENTIAL-REDACTION.md` — redaction on the display and
  at-rest surfaces (unrelated to pairing state).
