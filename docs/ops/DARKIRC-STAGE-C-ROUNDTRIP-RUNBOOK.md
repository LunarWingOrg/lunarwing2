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
| `ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh` | operator harness; runs the compiled tests with an empty `/home` in a private mount namespace |

The two files are deliberately separate: the driver is the caller, the harness
is the operator wrapper. Neither one changes production behaviour.

## Run

Use an unprivileged Linux operator account with Bash, `cargo`, `rustc`,
`taskset`, `unshare`, `mount`, `realpath` and `awk`. The host must allow
unprivileged user and mount namespaces and bind mounts. No tenant account or
service restart is required.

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

The defaults are `taskset -c 0-11` and `-j12`. Use `--taskset` and `--jobs`
to select a subset of those CPUs or fewer build jobs. The nine driver cases
run serially. With `--keep`, the retained directory contains synthetic private
keys; keep it owner-only and remove it after inspection.

### systemd-user hosts

Nothing init-specific is required: the driver never touches a unit. Run the
command above as the unprivileged operator account. Do **not** run it as a
tenant account or point it at a tenant home. The harness supplies its own
empty `/home`.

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
- Cargo builds outside the namespace. Its test runner bind-mounts the selected
  executable and any home-based runtime library directories into a private
  work directory before hiding `/home`. The checkout and Rust toolchain can
  live under `/home`.
- As a control, the runner first mounts a synthetic home containing the
  `stage-c-success-a` tenant. It then binds a new, empty directory over `/home`
  and checks both the mount identity and the absence of that tenant before
  enabling the driver. The driver also refuses to reuse a tenant directory.
- Namespace or mount failures stop the run. The private mounts disappear on
  exit and the harness removes its work directory unless `--keep` was set.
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
| resume | `recover`, then the test stub `intent_from_ledger` reads `key-exchange/ledger.json` and recomputes the challenge | a `resume-verification` verb returning the recorded intent without reopening a window |

The four helper verbs are proposals. The harness checks the helper, mt-admin
entry point and delegated `06-env-generation.sh` operation cases for them.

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

1. **Interrupted before the round trip.** Run `recover` and resume the original
   intent. The driver compares the entire resumed intent with the original,
   including the transaction ID, deadline, challenge and opening time. Never
   open a second window.

   Note the gap this driver works around: while an intent holds its bounded
   snapshot, `read_ledger` and `inspect_contacts` deliberately refuse
   (`RecoveryRequired`), because they only ever present a settled state
   directory. The driver therefore reads `key-exchange/ledger.json` directly and
   recomputes the challenge from public metadata. **That is a test stub for the
   public resume contract tracked in
   [#1278](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1278)
   (BJY-2)** — replace it with the real API when it lands, and do not ship a
   caller that reads the ledger file itself.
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

## Coordination with #1278

This harness deliberately touches none of the files #1278 owns:
`ic/src/darkirc_key_manager.rs`, the migration classifier and preflight, and
their tests are untouched, and no BJY-4 documentation edit is made here.

- **Resume contract.** After [!3527](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3527)
  merges, rebase onto the corrected release branch. Replace `intent_from_ledger`
  with `read_verification_intent(paths, scope, contact_name)` after `recover`.
  Keep the complete intent comparison and migration checks, then rerun the
  driver and key-manager tests before any operator integration.
- **Challenge derivation.** The driver reimplements the published binding
  (`ROUNDTRIP_DOMAIN_SEPARATOR`, then scope ID, contact ID, peer fingerprint and
  transcript each prefixed with a NUL byte, then the generation in big-endian)
  and asserts it against the recorded challenge. If the derivation changes, this
  driver's resume test fails loudly rather than silently passing.
- **Overlapping operations.** A second intent while one is open must be refused
  in either order, and the first operation must still be able to finish (BJY-1).
  This driver covers the verification-side refusal only; the cross-stage
  overlap belongs to #1278's regressions.
- **Rejected observations block migration.** After missing evidence, each
  mismatched field and an observation outside the clock skew, the driver checks
  that `migration_ready` returns `RecoveryRequired` before retry or exit.
  A successful retry restores migration eligibility.

## Verification performed

On 2026-12-26 all nine cases passed in the full workspace with the default
limits. A second check used a minimal offline package on Linux with
Rust 1.96.1, `taskset -c 0-11` and `--jobs 4`. The checkout, target directory,
temporary directory and dynamically linked Rust toolchain were under a
synthetic `/home` containing a prior `stage-c-success-a` ledger. The ledger
was unchanged after each run.

| Key manager | Driver cases passed | Key-manager tests passed |
| --- | --- | --- |
| Release `8ff1a0551` | 9/9 | 137/137 |
| !3527 `b0055fbeb` | 9/9 | 147/147 |

A separate scratch run with !3527's `read_verification_intent` also passed
all nine cases and returned the same intent as the stub. A failed mount and
a mount that reported success without changing `/home` both stopped the
runner before the test executable started. The command check rejected each
of the four proposed verbs in each of the three dispatch files.

Not verified: a live round trip, either init system's service path, and any
host-level secret-leak scan. The driver runs no daemon, so the OpenRC and
systemd-user statements above are about the *absence* of init-specific code in
this harness, not about tested init behaviour.

## Known limits

- The round trip is a driver-side simulation of an encrypted DM exchange, not a
  live IRC/OMEMO exchange.
- The Stage B loaded-configuration evidence is the library's own read, not a
  daemon measurement (see above).
- A synthetic pair proves the caller's contract, not the peer's implementation.
- Secret-leak coverage is a substring scan of tenant state for the synthetic
  private keys and the driver domain separator; it is not a transformed,
  truncated or encoded leak scan.
