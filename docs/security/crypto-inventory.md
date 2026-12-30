# Cryptographic algorithm inventory (WI#1051)

Single source of truth for every cryptographic key-establishment path in LunarWing:
what algorithm each path negotiates today, how that was verified, who owns it, and
which follow-up item removes the classical holdouts.

Companion research brief: `docs/research/post-quantum-cryptography.md`.

## Rules this document follows

- **Evidence, not capability.** A row records what the shipped code actually
  negotiates, proven by source pin, live probe, or a test — never "the library
  supports it". Capability-only claims are marked as such.
- **Algorithm names only.** Nothing here records key material, ciphertext,
  pre-master secrets, or PSK bytes.
- **No secrets in telemetry.** Log lines below carry algorithm names, curve
  names, and presence flags (`wireguard_psk=present|absent`) only.
- Every row names an owner. Owners are the subsystem that must sign off on a
  policy change for that path.
- Non-goals (recorded once, not re-litigated per row): no algorithm swaps, no
  WireGuard/OMEMO protocol changes, no version pinning. Those belonged to
  #1052/#1053/#1054. All three are closed and #1052/#1053 landed; this document
  records their result rather than re-opening them. Row 3's process-provider
  switch and row 5's inheritance are #1073's work on this branch.

## Policy vocabulary

All three policy names are the *same* three-valued scale, per path, so the
inventory and the env vars line up:

| Policy | Meaning |
|---|---|
| `hybrid-first` | Offer hybrid PQ KEX first, accept a classical session as a documented fallback. Default. |
| `hybrid-required` | Offer hybrid only; a classical session fails closed. |
| `classical-only` | Offer classical KEX only (migration escape hatch). |

A downgrade is never silent: the negotiated result is classified against the
configured policy. Under `hybrid-required` it fails the connection; under
`hybrid-first` it is logged (SSH: `SSH KEX negotiated (classical) below
hybrid-required policy` at `warn`; TLS: `TLS KEX negotiated (classical
fallback)`; PostgreSQL: `PostgreSQL TLS negotiated classical key exchange`).

## Inventory

| # | Path | Where | Key establishment today | Evidence | Policy control | Owner | Status |
|---|---|---|---|---|---|---|---|
| 1 | SSH client, daemon→host | `ic/src/bridge/ssh_client.rs` (`client_config`, `ClientHandler::kex_done`) | `mlkem768x25519-sha256` offered first; `curve25519-sha256` fallback | `ic/src/bridge/ssh_kex.rs` pins the order per `SshKexPolicy`; `ic/tests/ssh_kex_policy.rs` proves hybrid against a live `sshd -o KexAlgorithms=mlkem768x25519-sha256` and proves fail-closed under `hybrid-required`. `kex_done` logs `kex`, `host_key_alg`, `cipher` and classifies the verdict. | `LUNARWING_SSH_KEX_POLICY` | bridge/ssh | Hybrid-capable, policy-locked (#1052) |
| 2 | SSH client, worker→host, rekeys, `ssh_git` preflight | `ic/src/bridge/ssh_client.rs`, `ic/src/bridge/ssh_git.rs` | same order; every KEX (initial and rekey) is re-classified | `session_survives_a_rekey_and_reports_hybrid_each_time`, `ssh_git_command_pins_the_configured_policy`, `ssh_git_preflight_inherits_the_hybrid_requirement` | same env var | bridge/ssh | Hybrid-capable |
| 3 | HTTPS outbound (management plane, OCI registry, tenant HTTP) | `reqwest` 0.13.5 → rustls 0.23.48 aws-lc-rs | `X25519MLKEM768` first, then the classical groups, per the configured policy | `ic/src/main.rs` calls `ic/src/net/tls_kex.rs::activate()` before any TLS client exists; it reads `LUNARWING_TLS_KEX_POLICY`, installs `pq_first_provider()` as the process default (aws-lc-rs), and returns a startup report that `main` logs once the tracing subscriber is initialized (WI#1092). `ic/tests/tls_kex_policy.rs` (provider level) and `ic/tests/tls_kex_reqwest.rs` (real reqwest client, one case per policy) prove the wire behaviour against pinned live servers. All three TLS suites run in `rust-test-kex-policy` (WI#1074). Daemon clients are built with `observed_client_builder()`/`observed_client()` and send through `send_observed()`, which logs the row; the negotiated group/cipher come from the `patches/reqwest` `TlsInfo` fields. Rig LLM traffic uses an observed client and the vendored rig `set_tls_info_observer` boundary forwards group/cipher to `activate()`'s observer before response bodies become lazy; `tls_kex_reqwest.rs` proves a real hybrid rig completion. | `LUNARWING_TLS_KEX_POLICY` | llm/http | Hybrid-capable, policy-locked (#1073) |
| 4 | PostgreSQL TLS | `ic/src/db/tls.rs::client_config_with_extra_roots` → `ic/src/db/tls_kex.rs::DbTlsKexPolicy::provider` | `aws-lc-rs` provider, `X25519MLKEM768` first by default — no longer ring | `DbTlsKexPolicy` replaces the old ring pin (`ic/src/db/tls.rs:69` builds the connector from `policy.provider()`); `ObservedConnectFuture` records the negotiated group per handshake via `negotiated_key_exchange_group()`, so the row is evidence, not capability. `ic/tests/db_tls_kex_policy.rs` and `db_tls_kex_handshake.rs` prove the wire behaviour in `rust-test-postgres-integration`, which runs the policy suite against a local PostgreSQL 18 server (pgdg on the trixie job image, for the OpenSSL >= 3.5 hybrid group list) as an unprivileged account; the suite fails rather than skips when that toolchain is absent, so the job cannot report green without the proof. | `LUNARWING_DB_TLS_KEX_POLICY` | db | Hybrid-capable, policy-locked (#1053) |
| 5 | XMPP client TLS | `ic/src/channels/xmpp/` via `tokio-xmpp` + rustls | process default provider → aws-lc-rs, hybrid offer per policy | `tokio-xmpp` uses `ClientConfig::builder()`, i.e. the process default from row 3's `activate()`. No per-connection provider override; no KEX row is logged here yet. | none (inherits process default, and with it `LUNARWING_TLS_KEX_POLICY`) | channels/xmpp | Hybrid-capable via the shared process provider |
| 6 | NetBird tunnel | `ic/src/tunnel/netbird.rs` | Curve25519 ECDH + ChaCha20-Poly1305 in WireGuard, via the host `netbird` binary (operator-installed; not Cargo-pinned) | `NetBirdTunnel::start` logs `curve`, `cipher`, `wireguard_psk=present\|absent`, the **local** settings `rosenpass` / `mlkem` / `mlkem_strict`, and the **verified per-peer** `peer_quantum=established\|not-established\|unknown` read from `peers.details[].quantumResistance`. Under the v0.85 status contract the two are independent axes: top-level `quantumResistance` is the local Rosenpass setting, `mlkemEnabled`/`mlkemStrict` are local settings, and the negotiated result is per peer. Local mode is never read as a peer result, and a peer that cannot be identified or a failed probe reports `unknown` (#1188). No key bytes. Gateway path only: `netbird expose` rides an enrolled peer, so this row has no policy control of its own. | none here (`SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM` / `_ROSENPASS` cover the sidecar, row 7) | tunnel | **Classical unless the operator opts in**; reporting is evidence, not capability |
| 7 | Sandbox tunnel sidecar / kernel WireGuard | `ic/src/sandbox/tunnel_sidecar.rs`, knob in `ic/src/config/sandbox.rs` | Curve25519 ECDH (`wg`); optional hybrid X25519 + ML-KEM-1024 (NetBird 0.85.0) or Rosenpass (Classic McEliece + Kyber, deprecated) | The sidecar carries `NB_ENABLE_PQ_MLKEM` / `NB_PQ_MLKEM_STRICT`, or `NB_ENABLE_ROSENPASS` / `NB_ROSENPASS_PERMISSIVE`, in its credential env file only when enabled, and the flags form part of the config hash so a toggle recreates the sidecar. `start_fresh` warns once when enabled. Validation refuses strict-without-enable and ML-KEM combined with Rosenpass, since ML-KEM displaces it. Sidecar image is digest-pinned to the NetBird **0.85.0** OCI index (previous 0.82.0 digest recorded as the rollback pin); a rollback image ignores the ML-KEM env names because `SetFlagsFromEnvVars` only visits flags the command defines. Both knobs are false-default and preserved verbatim across env regeneration. | `SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM` (+`_STRICT`, default off), or `SANDBOX_TUNNEL_NETBIRD_ROSENPASS` (+`_PERMISSIVE`, default off) | sandbox | **Classical by default; hybrid optional** (ML-KEM experimental upstream, #1188; Rosenpass deprecated upstream, #1064) |
| 8 | OMEMO (XMPP E2EE) | `ic/src/channels/xmpp/omemo/` — libsignal-protocol-c over legacy `eu.siacs.conversations.axolotl`, not `urn:xmpp:omemo:2` | Curve25519 X3DH + Double Ratchet; HKDF-SHA256; Curvesig over the serialized signed prekey only; Signal v3 AES-256-CBC (PKCS#7) + HMAC-SHA256 (8-byte tag); AES-128-GCM payload | `mod.rs` declares `store` and `pq`; `x3dh.rs` and `ratchet.rs` are **not compiled**. `ratchet.c` establishes the session. `key_helper.c` and `session_builder.c` sign and verify the prekey via `curve.c` (`curve25519_sign` / `curve25519_verify`). `session_cipher.c` selects `SG_CIPHER_AES_CBC_PKCS5`; `DefaultCrypto` in `crypto/native.rs` uses PKCS#7. `protocol.c` authenticates both identity keys and the serialized Signal message with a 32-byte MAC key. `mod.rs` uses the header IV as the GCM nonce with empty AAD. Neither legacy 0.3.0 nor XEP-0384 0.9.1 has a PQ slot; see the [source evidence and interoperability gates](../plans/OMEMO_PQ_EXTENSION_PLAN.md). | `LUNARWING_OMEMO_KEX_POLICY` (classification only — this path has no PQ offer to make) | channels/xmpp | **Classical, not near-term** |
| 9 | Tenant Traefik + ACME | `ic/scripts/` (mt-admin tenant templates) | TLS termination algorithm family and key size are Traefik/Go defaults; ACME account key algorithm is ACME-client default | Deployment-side, outside the rustls configuration. A separate proxy termination hop cannot be upgraded by LunarWing client changes. | none | ops/multi-tenant | **External, unverified from here** |
| 10 | At-rest secrets | `ic/src/secrets/crypto.rs` | AES-256-GCM + HKDF-SHA256 under a random ≥32-byte master secret | `crypto.rs:3` documents the scheme; no KEM involved, so PQ changes nothing. | n/a | secrets | **In scope, correct** |
| 11 | SSH host-key and user authentication | `ic/src/bridge/ssh_hostkeys.rs` | Ed25519 / ECDSA host keys, RSA rejected; Ed25519 user keys | `HOST_KEY_ALGORITHMS` in `ssh_client.rs` and `map_connect_error`'s RSA rejection message. | n/a | bridge/ssh | **Classical signatures** (PQ KEX does not cover authentication) |

## Downgrade detection

Two checks fail closed; the third records rather than refuses, so a tolerated
downgrade is still visible:


- **SSH:** `kex_done` classifies every completed key exchange (initial *and*
  rekey) with `classify_negotiated_kex` and records the negotiated `kex`,
  host-key algorithm, and cipher on the session
  (`VerifiedSession::negotiated_algorithms`). A classical session under
  `hybrid-required` returns `KexVerdict::Downgraded`, logs
  `SSH KEX negotiated (classical) below hybrid-required policy` at `warn`, and
  aborts the handshake with `SshBridgeError::KexPolicyViolation`.
- **TLS:** `ic/src/net/tls_kex.rs::classify_tls_kex` maps a negotiated group to
  `Hybrid` / `ClassicalFallback` / `Downgraded` against the configured policy.
  Under `hybrid-required` the provider's `kx_groups` list drops every classical
  group, so a classical-only server produces a handshake failure rather than a
  silent classical session.
- **OMEMO:** [`OmemoManager::enforce_kex_policy`](../../ic/src/channels/xmpp/omemo/mod.rs#L248)
  classifies each OMEMO encryption attempt against `LUNARWING_OMEMO_KEX_POLICY`
  before producing ciphertext. The shipped path is classical, so
  `hybrid-required` rejects encryption with `OmemoError::KexPolicyViolation`;
  `hybrid-first` logs `OMEMO key establishment classified` at `info` with the
  verdict `classical-fallback`. That is gate G4 of
  [`../plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md).
  XMPP's separate `allow_plaintext_fallback` setting can permit a plaintext DM
  on lookup failure or when no recipients are available, before encryption
  is attempted (`xmpp/mod.rs:882–929` for the two refusal helpers,
  `2258`, `2290` and `2341` for the three lookup-failure sites, and `2358`
  for the separate empty-recipient-list branch, now
  [`no_recipients_plaintext_dm`](../../ic/src/channels/xmpp/mod.rs)). Those four
  send-path sites never reach `encrypt`, so they do not see the G4
  classification: under
  `hybrid-required` they are now refused by
  [`OmemoKexPolicy::permits_plaintext_fallback`](../../ic/src/channels/xmpp/omemo/pq.rs),
  which overrides `allow_plaintext_fallback` for that policy value only.
  `hybrid-first` and `classical-only` still defer to the channel setting. This
  covers the outbound OMEMO **DM** path only: an encrypted room
  (`build_outbound_groupchat_stanza`) has no plaintext substitute and errors
  instead, and a room outside `encrypted_rooms` is a plaintext groupchat by
  design, which the OMEMO policy does not govern. G4
  does not guarantee encrypted delivery across the channel: an *inbound*
  plaintext message is still accepted on the receive path, which is not a
  negotiation this daemon performed.
  For bridge-backed XMPP, set the policy in the `xmpp-bridge` process
  environment. On managed tenants this is
  `/home/<tenant>/lunarwing/env/xmpp-bridge.env` on both systemd and OpenRC.
- **OMEMO capability discovery:** `lunarwing_disco_info`
  (`ic/src/channels/xmpp/mod.rs`) answers `disco#info` and derives the XEP-0115
  caps hash from
  [`pq::advertised_omemo_features`](../../ic/src/channels/xmpp/omemo/pq.rs),
  which builds the published set from `ADVERTISED_NAMESPACES` — the same list
  `route_encrypted_namespace` routes on. `advertises_namespace` is `const`, and
  compile-time assertions fail the build if a namespace this path cannot
  process (`urn:xmpp:omemo:2`, `urn:monocles:omemo-pq:1`) is ever advertised.
  The published set is the legacy namespace alone:
  `advertises_post_quantum_omemo` returns `OFFERS_POST_QUANTUM`, which is
  `false`, so no post-quantum feature and no post-quantum PEP node is
  published. The advertised names are namespace strings only — no key
  material, no session state. `OmemoManager::new` resolves and reports the KEX
  policy once per manager, including when reconnection creates a new manager.
  Blank or absent input uses `hybrid-first`. Invalid names and non-Unicode
  input warn once and use the same default without logging the rejected value.
- **OMEMO peer capability discovery (inbound).** `PeerOmemoCapabilities`
  (`ic/src/channels/xmpp/omemo/pq.rs`) reads a **peer's** advertised
  `disco#info` features and records two separate facts: whether the peer
  advertises the legacy namespace, and whether it claims a post-quantum
  profile by publishing `urn:monocles:omemo-pq:1` or one of the four suffixed
  diagnostics from the peer's §11. Matching is exact and case-sensitive.
  `downgrade_verdict` states the downgrade rule against that signal and returns
  exactly what `classify_omemo_kex` returns; a peer's claim deliberately does
  **not** enter the classification, because those features are unauthenticated
  diagnostics that cannot establish protection or authorize a downgrade. A
  classical session therefore stays `Downgraded` under `hybrid-required`
  whatever a peer advertised, and reading a claim never causes one to be
  advertised back or routed. No key material, no session state. This reader is
  compiled only under `cfg(test)`, so no production build can name it and no
  production caller can exist: `PeerOmemoCapabilities`, its `impl` and the
  peer-side post-quantum constants are each gated, and a test scans `ic/src` to
  confirm no other module references them. The scan and its control skip
  blank lines and lines beginning with `//` after leading whitespace. They
  check all other text, including trailing comments. Wiring the reader to a
  live peer's features awaits the G2/G6 stack decision.
- **OMEMO session access is serialised per account within one process.**
  `OmemoStore::new` creates missing directories and resolves the configured
  root and its `v2` directory. The process-wide registry keys one
  `Arc<tokio::sync::Mutex<()>>` by the same canonical `v2` path used for I/O.
  Managers opened via `..` or symlinks share the lock from the first state
  read, even during concurrent initialisation. Different data directories
  keep independent locks. Every operation on the persisted state takes it
  inside the blocking closure of `run_blocking`, so it is the innermost lock
  and no diagnostic `RwLock` is held while it is. This is required because the
  library's own lock is not sufficient here: `session_cipher.c` and
  `session_builder.c` call `signal_lock`, but that lock belongs to the
  `signal_context`, and `OmemoStore::open_signal_state` builds a fresh
  `Context` per operation — so nothing serialised two operations, and each
  `encrypt`/`decrypt` loads a session record, advances the ratchet and stores
  it back. Two interleaved calls could therefore lose a ratchet step.
  `concurrent_encrypts_on_one_session_all_decrypt` (six concurrent sends from
  one manager) and `two_managers_over_one_store_serialise_concurrent_sends`
  (six concurrent sends alternating between managers opened through different
  paths to the same store) require every tested message to decrypt and the
  received texts to match the sent set. These checks cover those sends only.
  This is gate G5's §7.7 MUST in
  [`../plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md).
- **OMEMO store profiles.** New writes use `profile_tag=legacy-omemo-0.3.0`.
  A missing field identifies a pre-tag store. Unknown or malformed values
  fail the open without changing records. Compile-time checks cover the
  current literal and the rejected example `omemo-pq-1`; a unit test pins
  the label and wire namespace together.
  Automatic replacement requires an explicit source and destination pair.
  No production transition is enabled. The test-only transition replaces
  signed and one-time prekeys, retires sessions and caches, and preserves the
  local identity, device ID and peer trust pins. If the identity rewrite
  fails, the store reverses the file moves and retains backups if rollback
  fails. Every step is journalled and `fsync`ed before it is applied, and the
  live identity is backed up rather than overwritten, so a process killed
  mid-migration is repaired on the next open: the journal is replayed
  backwards before any account state is read. Each journal state is written
  to a sibling snapshot and renamed over the previous one, so an interruption
  during publication leaves a complete journal rather than an empty file.
  Rollback records each reversed step durably and the forward run records
  completion before cleanup, so a second interruption resumes instead of
  replaying a restored record, and a finished migration is never mistaken for
  an unfinished rollback. The failed-rename path shares that accounting rather
  than reversing an in-memory list, and a commit is treated as outstanding
  only while its retired copy is still held in staging, so a restored identity
  is never moved back out of the live store. Cleanup removes the retired
  records first and the completion record last, on success and in recovery
  alike, so an interrupted cleanup is never read as an ambiguous backup. A
  rollback that cannot be verified keeps its staging directory and forgets its
  progress. A staging directory whose journal is unreadable, whose journal is
  missing while it holds retired live material, or whose retired material
  cannot all be restored, is retained and the open fails rather than
  discarding material of unknown provenance. This is recovery, not a
  multi-file transaction.
  `OmemoDiagnostics.profile_tag_state`
  (`absent` / `current` / `purged`) reflects the latest metadata applied to
  the manager. Session lookups leave it unchanged, and the bridge omits it.
  See G5 point 4 in
  [`../plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md).
- **OMEMO per-conversation stack selection is persisted, test-only.** G5
  point 3 requires that which stack serves a conversation is a stored
  property of that conversation, never inferred from a session that happens
  to exist. `pq::ConversationStack` names the two values a selection record
  may hold, and the test-only `stack_selection` module in
  `ic/src/channels/xmpp/omemo/store.rs` persists the choice per conversation
  in `legacy/conversation-stacks.json` under the test account — outside `v2`, so a
  profile migration cannot retire, move or rewrite it. `selected_stack` reads
  that record and nothing else; a session staged in either store never decides
  it. An absent file or an unlisted conversation in a valid map selects legacy.
  An incomplete or unknown record blocks reads and updates for the account.
  The backup test restores the selection and both store roots together.
  A missing selected store fails resolution without fallback or creation
  of a new identity. The record is published by an `fsync`ed sibling rename, so an
  interruption leaves the previous committed record and never serves an
  uncommitted choice. A record that names one conversation twice contradicts
  itself, so it is refused on read, routing and update alike and the original
  bytes survive: the map is parsed through a visitor that preserves repeated
  keys instead of letting insertion order discard the first choice, and a
  repeated top-level field is refused as well. Explicit selection controls
  routing in both directions through a fresh restore and two reopens, with each
  conversation's peer holding a cached session in the store the record does not
  name, so neither store consumes the other's session or trust data. The second stack in the harness is a clearly labelled
  test double (`SecondStackTestDouble`) that reuses the classical record format
  at its own root; it is not a post-quantum stack, and the isolation it proves
  (distinct roots, identities, device IDs, device lists, bundle caches, prekey
  pools and PEP node names, with one peer address reused across both stores)
  cannot discharge G2 or G7. Everything in this bullet is compiled only under
  `cfg(test)`: a production build cannot name `ConversationStack` or reach a
  selection record. A source scan restricts references outside `pq.rs` to the
  body of the test harness. Production PQ publishing stays disabled. See G5 in
  [`../plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md).
- **The OMEMO post-quantum interop gap is named per interface.** The offline
  preflight (`ic/scripts/omemo-pq-interop-preflight.py`) optionally scans the
  vendored C ABI bindings for text hints about PQXDH key agreement, KEM
  encapsulation, ML-KEM key material, ML-DSA signatures, a post-quantum ratchet
  and a hybrid identity. Comments count. The three tracked accessor names
  cover only part of the seven-element §4.3 extension. All operations and
  bundle coverage remain unverified by this scan.
  The current bindings expose eight classical bundle accessors
  (`registration_id`, `device_id`, `pre_key_id`, `pre_key`, `signed_pre_key_id`,
  `signed_pre_key`, `signed_pre_key_signature`, `identity_key`) and none for
  `kem_pk`, `pq_sig` or `ik_sig`. The vendored `PreKeyBundle` type lacks
  fields for post-quantum material, so the shipped session stack cannot
  process the pinned bundle. G2 and G7 remain blocked. See
  [`../ops/OMEMO_PQ_INTEROP_RUNBOOK.md`](../ops/OMEMO_PQ_INTEROP_RUNBOOK.md).
- **Offline §4.3 bundle and signature tests.** Under `#[cfg(test)]`,
  `ic/src/channels/xmpp/omemo/pq_bundle.rs` encodes and parses local XML in
  `urn:monocles:omemo-pq:1`. EC keys use 32 bytes in XML and 33 in the
  identity transcript. KEM signatures and `KEM-BINDING` cover all 1569
  bytes of each ML-KEM-1024 key, including `0x0A`. The signed last-resort
  key remains mandatory when the one-time pool is exhausted.
  `verify_bundle` checks the prekeys and both signatures over the recomputed
  transcript (§4.9.2 step 1): ML-DSA-87 with the FIPS 204 context
  `monocles:omemo2:pqid:v1` and XEdDSA with the classical identity key.
  Steps 2–3 require state to pin `<pq-ik>` by peer bare JID and classical
  identity fingerprint and handle identity changes. The codec has no such
  state, performs no PQXDH handshake or ratchet step and contacts no peer.
  The five new direct dependencies are test-only; some crates also enter
  the default build transitively. `OFFERS_POST_QUANTUM` stays `false`,
  and production advertises and routes only
  `eu.siacs.conversations.axolotl`. G2 and G7 remain blocked on a compatible
  session stack and an authorized independent client. See
  [`../plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md).
- **Local OMEMO device IDs must be in `1..=2^31−1`.** If
  `XMPP_OMEMO_DEVICE_ID` exceeds that range, the open fails before recovery.
  Otherwise, recovery may clean up staging before the store reads the ID
  from `v2/identity.json` or, if absent, the root `identity_key.json`.
  Zero requests automatic selection only in the configuration and legacy
  file. An invalid persisted `v2` ID returns `InvalidDeviceId`
  before profile migration, envelope repair or bundle construction. A valid
  override cannot renumber that account. The peer fork's wider input range
  does not change LunarWing's local ID range.
- **PostgreSQL:** `DbTlsKexPolicy::kx_groups` applies the same rule to the DB
  connector's own provider, and `record_negotiated` logs every completed
  handshake's group at `info` and appends it to the in-process observation sink,
  so a downgrade is visible in the log and assertable in tests even where the
  policy tolerated it.

## Process-wide rustls provider conflicts (WI#1090)

`net::tls_kex::activate()` is a one-shot process install, so a provider
installed by anything else first wins. The WI#1090 assessment found no such
installer in the shipped daemon:

- The only first-party `CryptoProvider::install_default()` call is inside
  `activate()`. `install_process_provider()` is the raw helper and has no
  callers.
- `main` runs only the panic hook, `dotenvy`, and
  `bootstrap::load_lunarwing_env()` before `activate()`; none builds a TLS
  client or touches rustls.
- No dependency installs a provider at load time. `reqwest` 0.13 reads
  `CryptoProvider::get_default()` and otherwise builds a client-local aws-lc-rs
  provider; `bollard` only reads the default; `tokio-xmpp`/`tokio-rustls` build
  `ClientConfig::builder()` from the default; the only `install_default()` in
  `hyper-rustls` is its test helper; `rustls-platform-verifier` never installs;
  and no `ctor`/`linkme` static initialiser is in the dependency graph.
- rustls's own feature-based fallback cannot install silently here: the
  workspace enables both `ring` and `aws_lc_rs` on rustls 0.23, so
  `CryptoProvider::from_crate_features()` is ambiguous and a default-provider
  use before `activate()` panics instead of installing. libsql's opt-in
  remote-replica chain uses rustls 0.22, whose process default is a separate
  install and cannot conflict with 0.23.
- The `lunarwing-darkirc-key-helper` binary builds no TLS client and does not
  call `activate()`.

Decision: the hard startup failure is kept **only for an explicitly configured,
recognised policy** (`LUNARWING_TLS_KEX_POLICY` set to a recognised value)
whose KEX offer a preinstalled provider cannot satisfy. That is the case where
the promise "a set value either takes effect or startup refuses to claim it"
applies; the daemon fails closed with an error that names the variable and the
recovery. When the variable is unset, empty, or unparseable, the same conflict
logs a warning that the default policy is not in force and startup continues —
nothing valid was configured, so there is no set-but-inert value to protect
(an unparseable value already warns and falls back, per #1073 box 3). A
provider with the same group names in the same order counts as the policy being
in force either way.

`activate()` runs before the process has a tracing subscriber, so it does not
log directly: it returns a `TlsKexStartup` report and `main` emits it through
`log_startup()` once `init_tracing` has run (WI#1092). That report also carries
the typo'd raw value, so an unparseable value produces exactly one startup
warning rather than one per outbound response; per-response telemetry reads the
cached `active_policy()` instead of re-reading the environment.

`provider_conflict()` classifies both cases, and the module's unit tests cover
a matching offer, a configured conflict, an unconfigured conflict, and offer
order. The operator-facing recovery is documented in
`docs/ops/TENANT-CONFIGURATION.md`.

## `cargo audit` delta (lockfile at the time of writing)

Run: `cargo audit --file ic/Cargo.lock` on 2026-12-06 (CI installs it via
`.gitlab/scripts/install-cargo-audit.sh`; `--file` selects the lock to scan, so
run it from the repo root).

Versions in `ic/Cargo.lock` for the crypto-relevant crates named by this work
item:

| Crate | Version | Advisories |
|---|---|---|
| russh | 0.65.4 (vendored, `SAFE_KEX_ORDER` at `ic/vendor/russh/src/negotiation.rs:165`) | none |
| rustls | 0.23.48 (current) and 0.22.4 (libsql remote-replica chain) | RUSTSEC-2026-0346, RUSTSEC-2026-0349 — both on 0.22.4 only, reachable only with the opt-in `libsql-remote-replica` feature |
| rustls-webpki | 0.103.17 (current) and 0.102.8 | RUSTSEC-2026-0098, -0049, -0382, -0099, -0104 — all on 0.102.8, same opt-in feature |
| aws-lc-rs | 1.19.0 | none |
| ring | 0.17.14 | none |
| snow | not in the tree (no Noise implementation in `ic/`) | n/a |
| netbird-manager | not a crate here — `netbird` is an external binary, host-supplied | n/a |
| rosenpass | not in `ic/Cargo.lock` — it ships inside the NetBird binary, not the daemon, so `cargo audit` cannot see it at all | rosenpass's own advisory is RUSTSEC-2023-0077 (DoS, patched ≥ 0.2.1); the ≥ 0.2.3 floor sometimes quoted for it comes from no advisory. RUSTSEC-2025-0137 is against **ruint** (patched ≥ 1.17.1), a transitive dep of some Rosenpass/NetBird builds, and is likewise invisible to this lockfile — neither `rosenpass` nor `ruint` is resolved in any tracked lock. |
| ruint | not in any tracked `Cargo.lock` | RUSTSEC-2025-0137 (soundness in `reciprocal_mg10`, patched ≥ 1.17.1); re-check if a future lockfile pulls it in. |

Pre-existing, unrelated to these paths: RUSTSEC-2026-0258 (`h2` 0.3.27 under the
libsql chain), RUSTSEC-2026-0176/-0177 (`pyo3` 0.28.3).

## Follow-ups that own the holdouts

- **#1052** — SSH hybrid proof and policy enforcement. Landed; rows 1 and 2 above
  are its result.
- **#1053** — PostgreSQL TLS provider migration on `LUNARWING_DB_TLS_KEX_POLICY`.
  Landed; row 4 is its result, and its connector builds its own aws-lc-rs
  provider independent of the process default. Row 3's process-wide provider
  switch and row 5's inheritance landed with #1073.
- **#1054** / **#1064** — Rosenpass (deprecated upstream in NetBird 0.82.0) for
  rows 6 and 7. Both are closed; #1064 re-scoped the enablement as
  permissive-by-default config plumbing. The live tracker for the upstream
  replacement mechanism is #1029's 2.2.4.0 release-notes draft plus the
  2027-01-05 re-check recorded in `docs/ops/WI1064_ROSENPASS_SCOPE.md` — no
  item number of its own. Must not be enabled where `wireguard_psk` is already
  set. (No advisory drives a rosenpass version floor here: see the audit table.)
- **OMEMO** — versioned hybrid X3DH extension, namespace + bundle format, no
  local protocol fork. #1154 took the compatibility and test plan for it;
  #1240 discharged gate G4 (the fail-closed downgrade rule) as code, wrote the
  designs for G1, G3, G5 and G6 against the monocles proto-XEP at revision
  0.0.16, and recorded the current gate status. Real second implementations now
  exist (monocles chat's `urn:monocles:omemo-pq:1` profile; ResonChat), but the
  session library this repository vendors has no KEM, so G2 and G7 stay blocked.
  The namespace choice (G1) and the hybrid-identity decision (G6) are maintainer
  decisions, not defaults. The gates, their status and the peer's transcripts
  are in
  [`docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`](../plans/OMEMO_PQ_EXTENSION_PLAN.md).

## Telemetry

| Path | Emitting site | Fields |
|---|---|---|
| SSH | `ClientHandler::kex_done` | `host`, `kex`, `host_key_alg`, `cipher`, `policy` |
| NetBird | `NetBirdTunnel::start` | `curve`, `cipher`, `wireguard_psk`, local `rosenpass` / `mlkem` / `mlkem_strict`, and verified per-peer `peer_quantum` (`established` / `not-established` / `unknown`) |
| PostgreSQL | `ic/src/db/tls_kex.rs::record_negotiated`, from `ObservedConnectFuture` on handshake completion | `policy`, `group` |
| TLS | `ic/src/net/tls_kex.rs::log_negotiated_tls`, reached from an observed response by `send_observed` / `log_response_handshake`; daemon reqwest clients are built by `observed_client_builder`/`observed_client` | `group`, `cipher_suite`, `policy`, verdict |
| OMEMO | `OmemoManager::enforce_kex_policy` (`ic/src/channels/xmpp/omemo/mod.rs:244`) | `policy`, `namespace`, `key_agreement`, `curve`; `verdict` on accepted attempts |
| OMEMO (startup) | `pq::log_omemo_kex_startup`, from `OmemoManager::new` | `env`, `policy`, and a fixed `reason` (`invalid-input`) for invalid settings |
| OMEMO (namespace refusal) | `handle_message_stanza`, from `find_foreign_omemo_payload` | `from`, `namespace` — names only, no payload bytes |
| OMEMO (plaintext fallback refusal) | `kex_policy_refuses_plaintext_fallback`, from the three lookup-failure sites and the separate empty-recipient-list branch (`no_recipients_plaintext_dm`) | `target`, `phase`, `policy` — names only, no message body |
| OMEMO (unsupported profile) | `OmemoStore::resolve_profile_tag`, from `load_persisted_state` | Fixed `reason=unsupported-profile` and local `served=legacy-omemo-0.3.0`; the rejected value is omitted |
| OMEMO (migration recovery) | `OmemoStore::recover_one_staging_dir`, from `open_signal_state` | Fixed `reason=interrupted-profile-migration`; no path, tag or key material |

The OMEMO row is *classification* telemetry, not negotiated telemetry:
libsignal-protocol-c exposes a session version but no algorithm identifier, so
`namespace`, `key_agreement` and `curve` come from the static profile in
`omemo/pq.rs`, not from a live session. `verdict` is `post-quantum` /
`classical-fallback` / `downgraded` against `LUNARWING_OMEMO_KEX_POLICY`, and a
`downgraded` verdict rejects that encryption attempt. Only algorithm
names are logged — `NegotiatedAlgorithms` has no field that can hold key
material.

The recipient-skip warnings in `ic/src/channels/xmpp/omemo/mod.rs` carry `jid`,
`device_id` and `error`.

Inbound routing is also enforced and logged. `pq::route_encrypted_namespace`
classifies an `<encrypted>` element by its namespace alone; anything that is
not `eu.siacs.conversations.axolotl` is refused before parsing, decrypting or
plaintext fallback, and the refusal records `from` and `namespace` only. Before
this rule the payload finder simply did not match a foreign namespace, so such a
stanza fell through to the plaintext branch and its own `<body>` was delivered
as cleartext. That branch was not gated by `allow_plaintext_fallback` — only the
decrypt-failure and parse-failure paths were — so the exposure covered a DM and
an unencrypted groupchat regardless of that setting. No ciphertext was ever
extracted from the foreign element; the delivered value was the stanza's
attacker-supplied body. The refusal now precedes all three branches. This is
namespace refusal, not capability discovery: nothing is advertised, and no
post-quantum session is negotiated.

The tests cover three narrower claims:

- `omemo::tests::established_session_negotiates_the_version_the_profile_assumes`
  reads version 3 from a persisted sender session.
- `omemo::tests::tampered_signed_prekey_fails_fresh_session_bootstrap` checks
  that a tampered signature causes a device-specific bootstrap failure and
  leaves no new session. Existing sessions bypass bundle processing.
- `omemo::pq::tests` checks the static profile's exact fields, Debug and JSON
  against an independent allowlist, including negative controls with base64
  and hex values. Separate startup tests capture the invalid-policy warning
  and check that it and Debug output omit rejected input. These tests do not
  observe live session algorithms.

The SSH and TLS checks below run in `rust-test-kex-policy`:

- `ic/tests/tls_kex_policy.rs` runs a rustls server pinned to one group per case
  and drives the policy provider against it: hybrid under both hybrid policies,
  classical fallback under `hybrid-first`, and both mismatch pairs failing closed.
- `ic/tests/tls_kex_reqwest.rs` repeats those cases through a real `reqwest`
  client, so the `patches/reqwest` `TlsInfo` accessors and the classifier are
  exercised end to end rather than inferred from the provider.
- `ic/tests/ssh_kex_policy.rs::negotiated_algorithms_are_recorded_without_key_material`
  reads `VerifiedSession::negotiated_algorithms()` and asserts the recorded
  `kex`, `host_key_alg`, and `cipher` fields carry no host or user key blob.
  It asserts on state rather than captured log output because sibling tests
  install process-global subscribers.
- `ic/src/net/tls_kex.rs::telemetry_logs_algorithm_names_only` asserts the
  emitted row carries exactly the negotiated group, cipher-suite and policy
  names, and that no token in it has the shape of key material (a >= 32
  character run over the base64/hex alphabet); `blob_detector_separates_key_material_from_names`
  pins that detector against a real 44-character base64 body and a 64-character
  hex body.

