# DarkIRC Stage C isolated round-trip runbook

**Status (2026-12-26):** Stage C is **disabled for live use**. The operator
harness drives `mt-admin` through the attested helper with isolated peers.
Only the test executable links the encrypted-DM transport. The shipped helper
refuses confirmation even with the release gate open. Live enablement requires
separate approval.

Companion documents:

- [Stage requirements](../proposals/DARKIRC_KEY_EXCHANGE_NEXT_STAGES.md)
- [Key-exchange status](DARKIRC-KEYEXCHANGE-STATUS.md)
- [Stage A H3 live harness](../../ic/scripts/live-tests/README.md)

## What this harness does and does not prove

The library cases exercise the public key-manager API. The operator cases
use separate mt-admin and helper processes to measure both encrypted
deliveries, interrupt and resume the original intent, and inspect the ledger
after recovery.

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
| `ic/tests/darkirc_stage_c/` | operator cases, test helper entry point and isolated peer transport |
| `ic/src/bin/lunarwing-darkirc-key-helper/verification.rs` | challenge, reply, measurement and confirmation |
| `ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh` | operator harness; runs the compiled tests with an empty `/home` in a private mount namespace |
| `ic/scripts/live-tests/darkirc-stage-c-operator.sh` | disposable accounts, registry and pinned releases for the mt-admin dispatcher |

## Run

Use an unprivileged Linux operator account with Bash, `cargo`, `rustc`,
`taskset`, `unshare`, `mount`, `realpath`, `jq`, `flock` and `awk`. The host must allow
unprivileged user and mount namespaces, bind mounts and executable tmpfs. No tenant account or
service restart is required.

```bash
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh
```

Useful options:

```bash
# prove default refusal and correct gated dispatch on the shipped surface
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh --assert-stage-c-gated

# prove the library grew no entry point that bypasses a measured verdict
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh --assert-no-stage-c-promotion

# list the driver cases without running them
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh --list

# retain the disposable namespace artifacts for inspection
ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh --keep
```

The defaults are `taskset -c 0-11` and `-j12`. Use `--taskset` and `--jobs`
to select a subset of those CPUs or fewer build jobs. The driver cases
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
two divergent ones. The Stage C operator path has the same property: it reaches
the tenant only through the attested helper, exactly as the Stage A and Stage B
operations do, and the gate harness asserts that no Stage C operation grew an
init-specific call.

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

## The operator path

Run the harness above to exercise these steps. The commands below describe its
private namespace. Do not run them against live tenants.

| Step | Library call the driver uses | Gated operator command |
| --- | --- | --- |
| open the window | `begin_verification(paths, scope, contact, now)` | `darkirc-contact begin-verification <tenant> --contact <c> --enable-stage-c` |
| measure and decide | `read_verification_intent`, encrypted request and reply, `confirm_verification` | `darkirc-contact confirm-verification <tenant> --contact <c> --enable-stage-c` |
| retire | `retire_verification(paths, scope, contact, now)` | `darkirc-contact retire-verification <tenant> --contact <c> --enable-stage-c` |
| resume | `recover`, then `read_verification_intent(paths, scope, contact)` | `darkirc-contact resume-verification <tenant> --contact <c> --enable-stage-c` |

With `--json`, each successful command emits one JSON object on stdout.
Guidance goes to stderr. A failed `begin-verification` can mean the helper
committed the intent and lost its response. Run `resume-verification` for the
same tenant and contact before attempting another begin.

The shell gate fixture checks argument handling and locks. The isolated
operator cases check the following behavior against real tenant state:

- **Refusal is the default.** Without `--enable-stage-c` every command refuses
  before the writer lock is taken, so a disabled command cannot block a tenant's
  writer lock even briefly. No exported variable opens the gate; the helper
  refuses again unless mt-admin asks for it by name.
- **Confirmation measures the exchange.** Both CLIs reject `--round-trip` and
  `--attestation-in`. The helper reads the original intent, sends its transaction
  ID, challenge and a fresh probe to the peer, checks the decrypted request,
  and checks the peer's distinct reply after local decryption. It rechecks the
  intent before submission. Only a complete exchange produces an attestation.
  A decryption failure produces a failed verdict. A missing observation,
  interruption or wrong echo leaves the intent available for resume.
- **Local health is never Stage C evidence.** No Stage C operation consults
  strict health or loaded-configuration evidence, and none restarts a service:
  verification changes no configuration, so there is nothing for the daemon to
  reload. Retirement removes the contact, and the operator's next restart picks
  that up.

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
   intent through `read_verification_intent`, which is the public read from
   [#1278](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1278)
   (BJY-2). The driver compares the entire resumed intent with the original,
   field by field — transaction ID, challenge, transcript, generation, opening
   time and deadline — and reads it twice to prove the resume is idempotent and
   never extends the window. Never open a second window.

   While an intent holds its bounded snapshot, `read_ledger` and
   `inspect_contacts` deliberately refuse (`RecoveryRequired`), because they
   only ever present a settled state directory. The driver still reads
   `key-exchange/ledger.json` directly, but only to assert the ledger state a
   decision actually recorded. No caller reads the ledger file to reconstruct an
   intent.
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

- **Resume contract.** `read_verification_intent(paths, scope, contact_name)` is
  merged and the driver uses it after `recover`, keeping the complete intent
  comparison and the migration checks.
- **Challenge derivation.** The driver no longer reimplements the published
  binding. The challenge is read back from the recorded intent, so a change to
  the derivation can no longer be masked by a test-local copy of it.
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
runner before the test executable started.

Since then the stub was replaced by the public read and the operator path was
added behind a release gate. At this revision the driver was rerun in the
isolated namespace and all nine cases passed again, including the resume case
with the public read and the migration assertions. The new gate harness,
`ic/scripts/tests/test-darkirc-stage-c-gate.sh`, passes, and the Stage B
activation, writer-lifecycle, attestation, Stage A, loaded-config and
shell-review harnesses still pass.

| Check at this revision | Result |
| --- | --- |
| isolated driver, nine cases | 9/9 |
| key-manager tests | 147/147 |
| helper tests | 34/34 |
| Stage C gate harness | all passed |
| Stage B activation, writer-lifecycle, attestation, Stage A, loaded-config, shell-review harnesses | all passed |
| `cargo clippy` on the helper and the driver | no warning in either file |
| `check_no_panics.py` over the changed Rust | clean |
| repo `shell-syntax.sh` and `shellcheck.sh` | clean |

The migration-safeguards harness reports one failure, `import rejects
secret-bearing staging under /tmp`. It fails identically on the unmodified
baseline commit and touches none of the files changed here, so it is a
pre-existing failure and not a regression from this work.

Not verified: a live round trip, either init system's service path, and any
host-level secret-leak scan. The driver runs no daemon, so the OpenRC and
systemd-user statements above are about the *absence* of init-specific code in
this harness and in the Stage C operator path, not about tested init behaviour.
The gate harness exercises the real lock wrappers and the real dispatch, but with
a stubbed helper: it proves the gate and the argument contract, not the helper's
own refusal on a live tenant. `cargo clippy` reports three pre-existing warnings
in `src/agent/session.rs`, `src/channels/web/util.rs` and
`src/db/libsql/reflex.rs`; none is in a file this work touches.

## Known limits

- The transport connects two isolated peers. No live IRC exchange takes place.
- The Stage B loaded-configuration evidence is the library's own read, not a
  daemon measurement (see above).
- A synthetic pair proves the caller's contract, not the peer's implementation.
- Secret-leak coverage is a substring scan of tenant state for the synthetic
  private keys and the driver domain separator; it is not a transformed,
  truncated or encoded leak scan.
