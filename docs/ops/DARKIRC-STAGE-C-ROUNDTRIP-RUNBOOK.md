# DarkIRC Stage C isolated round-trip runbook

**Status (2026-12-26):** the Stage C *caller* exists only as an isolated,
test-only driver. There is **no Stage C production command**: the attested
helper and `mt-admin` are unchanged, and the harness asserts that on every run.
Live enablement is still gated on
[#1278](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1278) and
on a separate approval.

Companion documents:

- [Stage requirements](../proposals/DARKIRC_KEY_EXCHANGE_NEXT_STAGES.md)
- [Key-exchange status](DARKIRC-KEYEXCHANGE-STATUS.md)
- [Stage A H3 live harness](../../ic/scripts/live-tests/README.md)

## What this harness does and does not prove

It proves that a caller which *measures* a bidirectional encrypted-DM round
trip can drive Stage C end to end through the public key-manager API, and that
every refusal, timeout, interruption, retirement and isolation case behaves as
specified.

It does **not** prove a live round trip. Both peers are synthetic: real x25519
keypairs, real ECDH, real HKDF and AES-GCM, with contacts installed through the
normal Stage A/B path. No daemon, adapter, IRC server or network listener is
involved, so nothing here is evidence for live enablement.

The Stage B loaded-configuration gate is *not* exercised as a live gate. The
driver has no daemon, so it passes the library's own intent-scoped digest to
`confirm_activation_verified`. That is legitimate only because there is no
running process to disagree with. A live caller must pass independently measured
loaded-configuration evidence; see
[note 36984](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1111#note_36984),
which is tracked as a separate Stage B follow-up.

## Files

| File | Role |
| --- | --- |
| `ic/tests/darkirc_stage_c_roundtrip.rs` | isolated driver; every case is `#[ignore]`d and refuses to run outside the sandbox |
| `ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh` | operator harness; builds a disposable `/home` overlay in a private mount namespace and runs the driver inside it |

The two files are deliberately separate: the driver is the caller, the harness
is the operator wrapper. Neither one changes production behaviour.

## Run

Unprivileged, on any Linux host with `cargo`, `taskset`, `unshare`, `python3`
and `mount`. No root, no tenant account, no service restart.

```bash
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh
```

Useful options:

```bash
# prove only that no Stage C command reached the shipped surface
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh --assert-no-stage-c-surface

# list the driver cases without running them
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh --list

# retain the disposable namespace artifacts for inspection
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh --keep
```

CPU and job limits default to `taskset -c 0-17` and `-j18`; override with
`--taskset` and `--jobs`.

### systemd-user hosts

Nothing init-specific is required: the driver never touches a unit. Run the
command above as the unprivileged operator account. Do **not** run it as a
tenant account, and do not point it at a tenant home — the namespace overlay
already replaces `/home`.

### OpenRC hosts

Identical. The harness contains no `systemctl` or `rc-service` call, which is
why systemd-user and OpenRC are exercised by the same code path rather than by
two divergent ones. Init-specific behaviour belongs to the Stage C operator
integration, which is not implemented yet.

## Isolation contract

- The driver refuses to run unless `LUNARWING_DARKIRC_STAGE_C_SANDBOX=1`; only
  the harness sets it, and only inside the namespace.
- `TenantPaths::for_tenant` resolves `/home/<tenant>/lunarwing/state/darkirc`
  and refuses any other shape, so the driver deliberately uses the production
  path shape and gets its isolation from the namespace instead of from a
  test-only path constructor.
- The harness mounts an overlay over `/home` with `lowerdir=/home`, so every
  write lands in a throwaway upper layer and is deleted on exit.
- The overlay and namespace require unprivileged user namespaces. When they are
  unavailable the harness fails closed; it never falls back to writing into the
  real `/home`.
- Tenant state directories are created `0700` and files `0600`, matching the
  library's own path validation.

## Helper requests this driver makes

The driver calls the **library** directly; it does not invoke the attested
helper binary and it does not add a helper verb. The equivalent helper requests
a future Stage C operator path would need are listed here so the contract is
written down before it is implemented:

| Step | Library call used today | Helper request a Stage C operator path would need |
| --- | --- | --- |
| open the window | `begin_verification(paths, scope, contact, now)` | a `begin-verification` verb returning the recorded intent: contact, contact ID, offer ID, transaction ID, peer fingerprint, deadline, challenge, transcript, generation, opened time |
| measure | driver-side round trip | none — the round trip is the caller's, never the helper's |
| decide | `confirm_verification(paths, scope, contact, outcome, attestation, now)` | a `confirm-verification` verb taking the measured verdict plus the attestation JSON, and returning the resolved state |
| retire | `retire_verification(paths, scope, contact, now)` | an explicit `retire-verification` verb, operator-initiated only |
| resume | `read_ledger` + recomputed challenge | a `resume-verification` verb returning the recorded intent without reopening a window |

Nothing in that table exists yet. It is a specification, not an interface.

## Operator outcomes

| Situation | Expected result | Contact state | Migration |
| --- | --- | --- | --- |
| both directions decrypted, attestation bound to this intent | promoted | `PeerVerified` | allowed |
| outbound decryption failed | failed verdict | `VerificationFailed`, snapshot kept | blocked |
| inbound decryption failed | failed verdict | `VerificationFailed`, snapshot kept | blocked |
| both directions failed | failed verdict | `VerificationFailed`, snapshot kept | blocked |
| verified verdict with no attestation | refused, nothing commits | intent unchanged | blocked |
| attestation bound to another schema, challenge, transcript, peer, contact ID, generation, direction or time | refused, nothing commits | intent unchanged | blocked |
| verdict after the recorded deadline | overdue | `VerificationOverdue`, snapshot kept | blocked |
| observation outside the accepted clock skew | refused, nothing commits | intent unchanged | blocked |
| second intent while one is open | refused | unchanged | blocked |
| explicit retirement | contact removed, both offer IDs `Cancelled` | `Cancelled` | allowed |
| unrelated contact in the same tenant | untouched throughout | unchanged | unaffected |

A refused verdict is never a rollback and never a promotion: it commits nothing
and leaves the intent recoverable.

## Recovery steps

1. **Interrupted before the round trip.** Run recovery (`recover`) or simply
   retry. The ledger keeps the `LocallyActivated` name with its stage columns
   populated, the original deadline is preserved, and the challenge and opening
   time are recomputable from public metadata. Resume with the *same* deadline;
   never open a second window.
2. **Interrupted after a committed decision.** Recovery retires the snapshot the
   committed decision no longer references, so the contact does not stay
   unsettled forever.
3. **Overdue.** The intent can only be retired. Retirement is an explicit
   operator decision: nothing in this stage restores a key a failed or overdue
   verification could not attest.
4. **Failed.** Same as overdue — explicit retirement, then re-exchange from
   Stage A if the peer is still wanted.
5. **Retired.** The contact is gone from the ledger and the configuration, and
   both offer IDs are `Cancelled` so the exchange cannot be replayed into a
   fresh contact. Retiring twice, or verifying after retirement, is refused.
6. **Unrelated contact present.** Every decision and every retirement is scoped
   to one contact; the snapshot is the configuration rebuilt *without* that
   contact, and a contact installed during the window survives it.

## Verification performed

Recorded from an actual run on the branch that introduced this harness; re-run
before relying on it.

```text
(host, date, kernel and rustc version recorded here)
result: <pass/fail per case>
```

## Known limits

- The round trip is a driver-side simulation of an encrypted DM exchange, not a
  live IRC/OMEMO exchange.
- The Stage B loaded-configuration evidence is the library's own read, not a
  daemon measurement (see above).
- A synthetic pair proves the caller's contract, not the peer's implementation.
- Secret-leak coverage is a substring scan of tenant state for the synthetic
  private keys and the driver domain separator; it is not a transformed,
  truncated or encoded leak scan.
