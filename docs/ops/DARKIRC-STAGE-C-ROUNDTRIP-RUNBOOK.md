# DarkIRC Stage C isolated round-trip runbook

**Status (2026-12-26):** Stage C is **disabled for live use**. The operator
harness drives `mt-admin` through the attested helper with isolated peers.
Only the test executable links the encrypted-DM transport. The shipped helper
refuses both begin and confirmation even with the release gate open. Live
enablement requires separate approval.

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

The driver seeds Stage B using the library's own intent-scoped digest.
Operator cases simulate the init endpoints, PID lookup and strict health.
They run the installed launcher with a local TOML parser and use mt-admin's
real generation records, confirmation and rollback checks. Both init paths
cover parser closure before restart returns and after capture, loss of
descriptor evidence, and refusal to write the intended record. Recovery checks
the original transaction and deadline, snapshot cleanup and preservation of an
unrelated contact. These simulations do not establish live host acceptance.

## Files

| File | Role |
| --- | --- |
| `ic/tests/darkirc_stage_c_roundtrip.rs` | isolated driver; every case is `#[ignore]`d and refuses to run outside the sandbox |
| `ic/tests/darkirc_stage_c/` | operator cases, test helper entry point and isolated peer transport |
| `ic/src/bin/lunarwing-darkirc-key-helper/verification.rs` | challenge, reply, measurement and confirmation |
| `ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh` | operator harness; runs the compiled tests with an empty `/home` in a private mount namespace |
| `ic/scripts/live-tests/darkirc-stage-c-operator.sh` | disposable accounts, registry and pinned releases for the mt-admin dispatcher |
| `ic/scripts/tests/fixtures/darkirc-init.sh` and `darkirc-loader.py` | simulated init calls and local parser used by both operator harnesses |

## Run

Use an unprivileged Linux operator account with Bash, `cargo`, `rustc`,
`taskset`, `unshare`, `mount`, `realpath`, `jq`, `flock`, `awk` and Python 3.11+.
The isolated operator clears the caller's environment. Before compilation the
runner checks that `/usr/bin/env -i PATH=/usr/bin:/bin python3 -I -c 'import tomllib'`
succeeds. An interpreter available only in `/usr/local/bin` or a virtual
environment can run the standalone Stage B tests but cannot run this driver.

The host must allow unprivileged user, PID and mount namespaces, private procfs,
bind mounts and executable tmpfs. Exiting the driver tears down all parser
processes in its PID namespace.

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
- Cargo builds outside the namespace. The runner stages the operator scripts
  and both helper executables and bind-mounts the driver and any home-based
  runtime library directories before hiding `/home`.
- The fixture installs two digest-pinned releases on a private tmpfs. The test
  helper opens and measures exchanges using the same CLI, release checks and
  key manager as the shipped helper. The shipped helper handles resume,
  recovery, retirement and migration. The registry and account mapping are
  disposable; no host service manager is invoked.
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
Guidance goes to stderr. The helper can finish the operation and then lose
its response. After a helper error mt-admin returns nonzero and reports an
unknown outcome. Discard any partial JSON and follow the recovery steps below.

The shell gate fixture checks argument handling and locks. The isolated
operator cases check the following behavior against real tenant state:

- **Refusal is the default.** Without `--enable-stage-c` every command refuses
  before the writer lock is taken, so a disabled command cannot block a tenant's
  writer lock even briefly. No exported variable opens the gate; the helper
  refuses again unless mt-admin asks for it by name.
- **Begin requires a transport.** With the gate open, the shipped helper still
  refuses before writing the ledger or a rollback snapshot. The harness checks
  that export and another contact's activation remain available. An existing
  intent can still be recovered and resumed. Its deadline is evaluated only
  on submission; waiting or restarting cannot resolve it.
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

## Operator and library outcomes

The operator cases exercise the encrypted exchange. Direct library cases
also check missing and mismatched attestation fields that neither CLI accepts.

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

**Lost helper response.** Run `darkirc-contact recover <tenant>`, then inspect
`darkirc-contact status <tenant> <contact>` before retrying. Stop if recovery
fails. Use the same tenant and contact throughout.

- **Begin or resume:** Check `resume-verification` for the original intent
  before attempting another begin. A failed read can mean a lost reply.
- **Confirm:** `PeerVerified` means confirmation committed. If `status` reports
  an unfinished transaction, try `resume-verification` to check for an open
  intent. Failed and overdue decisions retain a snapshot that blocks `status`
  and cannot be resumed. If neither check establishes the outcome, stop and
  investigate before retrying or authorizing retirement.
- **Retire:** If `status` reports `contact not found` for the previously
  installed contact after successful recovery, restart the tenant's DarkIRC
  services to apply the removal. No command here restarts them automatically.

1. **Interrupted before or during the round trip.** Run `recover` and resume the original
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
2. **Interrupted after a committed decision.** The ledger commits the verified
   state and clears the snapshot reference first. Deletion follows. Recovery
   finishes interrupted cleanup and preserves snapshots still referenced by
   open, failed or overdue decisions.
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

## Recovery and migration checks

- The Stage B cases compare the helper's original transaction ID and deadline
  with the recovered ledger. If the intended record cannot be written, neither
  service restarts. If the loader loses its input descriptor, two confirmations
  leave the ledger unchanged. Explicit rollback restarts each service once and
  verifies the reverted generation. The fixture's historical offers expire on
  subsequent recovery; the unrelated contact stays installed throughout.
- The driver directs each verb's stdout to `/dev/full` to lose the response.
  Fresh processes recover the original intent, the verified, failed or overdue
  decision, or the committed retirement. The test checks the recovery guidance
  on stderr, including the conditional restart after retirement.
- The overlap cases start Stage B activation and Stage C verification in both
  orders for different contacts on one tenant. Recovery preserves the first
  ledger and its single snapshot after the second command is refused. The
  first operation can still complete.
- Missing observations, wrong decrypted messages and invalid observation
  times leave the original intent intact. After each refusal a new process
  runs `recover`, checks the protected snapshot and verifies that
  `export-migration` refuses to create a manifest. A correct retry can
  succeed at the original deadline. A decision one second later is overdue.
- For `PeerVerified`, the driver runs `export-migration`, feeds the mode
  `0600` manifest to `validate-migration --in -` and `stage-migration --in -`
  on protected file descriptors, then runs `import-migration` in a fresh
  home with the same scope. A different scope must reject staging and retain
  its own ledger. Treat the manifest as private key material.
  Never print it or put it in argv, logs or environment variables.
- Fresh helper processes run `recover`, `status` and `migration-ready` on
  the destination. The test compares the full ledger, peer fingerprint and
  installed key, and checks that no pending records or snapshots arrived.
  This exercises process restart and recovery without starting a daemon.

The separate shell regression `ic/scripts/tests/test-darkirc-migration-safeguards.sh`
needs an executable `TMPDIR` for its scripts. Its former `/tmp` refusal check
derived the forbidden path from `TMPDIR`, so it failed when the fixtures were
elsewhere. It now creates that one directory explicitly under `/tmp`. Production
import staging still requires a protected absolute path outside `/tmp`.

## Verification performed

### Stage B recovery (2026-12-27)

The isolated operator test passed all eight combinations of simulated init
system and activation outcome: early close, late close, missing descriptor
and failed intended-record write on systemd-user and OpenRC. The run used
the shipped helper and a private ledger. Both close timings also passed during
rollback. The local key-manager and helper suites passed 148 and 34 tests
respectively, and Clippy passed with warnings denied on the affected targets.

### Earlier verification (2026-12-26)

The isolated Linux checks use a minimal offline package pointing at the
repository's key manager, helper and test sources. The namespace runner
verifies that the prior synthetic tenant is hidden before starting the driver.

| Check before the Stage B recovery cases | Result |
| --- | --- |
| direct key-manager driver | 9/9 |
| isolated mt-admin cases | 9/9 |
| key-manager tests | 147/147 |
| helper tests | 34/34 |
| Stage C gate harness | all passed |
| migration safeguards with `TMPDIR` inside and outside `/tmp` | 100/100 each |
| Stage B activation, writer-lifecycle, attestation, release-selector, Stage A, loaded-config, shell-review harnesses | all passed |
| `cargo clippy` on the isolated package | clean with warnings denied |
| `check_no_panics.py` over the changed Rust | clean |

## Known limits

- The transport connects two isolated peers. No live IRC exchange takes place.
- The host acceptance runs still require separate approval on systemd-user
  and OpenRC: Stage A H3 isolation, Stage B loaded-configuration evidence,
  rollback and recovery, and bidirectional Stage C delivery with real peers.
- The isolated tests scan output and tenant state for exact synthetic key
  values and payload markers. Process, environment and service-log checks
  remain part of host acceptance. Encoded or truncated leaks can evade these
  substring checks.
