# LunarWing post-quantum cryptography implementation brief

Source-verified 2026-12-05 UTC against `lunarwing/lunarwing2` master `5a6b676744d458299d74008899a46ad54d977677` (2.2.4 development). No implementation changes made.

## Bottom line

Do not replace AES-256-GCM, ChaCha20-Poly1305, HKDF, or SHA-256. PQ migration primarily replaces classical key establishment (X25519/ECDH) and, separately, authentication signatures (Ed25519/ECDSA/RSA). Prefer hybrid classical+ML-KEM establishment so both must hold.

LunarWing is already closer than a greenfield migration:
- Vendored russh 0.65.4 has unconditional `mlkem768x25519-sha256` support, `SAFE_KEX_ORDER` puts it first, and `test_mlkem_kex.rs` exercises it. `ic/src/bridge/ssh_client.rs:client_config()` inherits `Preferred::DEFAULT`, changing only host-key algorithms. Therefore the in-process client should OFFER hybrid SSH KEX by default. This is source evidence, not evidence of a live negotiated session.
- reqwest 0.13 `rustls` selects AWS-LC, and rustls's AWS-LC provider includes X25519MLKEM768. Ordinary reqwest HTTPS is therefore likely hybrid-capable already. Confirm negotiated groups against a controlled endpoint and remove provider ambiguity explicitly.
- PostgreSQL TLS was a confirmed classical holdout: `ic/src/db/tls.rs` built rustls with `ring::default_provider()` (ring has no PQ KEX). WI#1053 migrates it to the aws-lc-rs provider with an explicit `LUNARWING_DB_TLS_KEX_POLICY` (`hybrid-first` default), so it now offers `X25519MLKEM768` first and can be pinned hybrid-only.

## Surface inventory and priority

### P0: make negotiated cryptography observable
Add algorithm-only audit results (never keys, secrets, or full transcripts) for TLS, SSH, WireGuard configuration and OMEMO. Build an inventory/CBOM covering reqwest HTTP, PostgreSQL, XMPP TLS, XMPP bridge, SSH/russh, OpenSSH/ssh-agent/worker execution, Traefik/NetBird termination, tunnel sidecars, secrets at rest, backups, and OMEMO state. Add negative tests for unsupported algorithms and fail-closed behavior.

### P0/P1: PostgreSQL TLS — DONE (WI#1053)
Previously: `ic/Cargo.toml` declared rustls with the `ring` feature only, and `ic/src/db/tls.rs` explicitly built with `ring::default_provider()`.
As shipped:
1. The PostgreSQL connector builds rustls with `rustls::crypto::aws_lc_rs::default_provider()`, passed explicitly to `ClientConfig::builder_with_provider` — no process-default rewrite, so XMPP (`tokio-xmpp`), reqwest, and worker HTTP paths keep their own provider selection.
2. `LUNARWING_DB_TLS_KEX_POLICY` (`hybrid-first` default, `hybrid-required`, `classical-only`) sets the provider's `kx_groups` explicitly (`ic/src/db/tls_kex.rs`). `hybrid-first` leads with `X25519MLKEM768`; `hybrid-required` offers only hybrid groups and fails closed against a classical-only server.
3. rustls 0.23.48 documents `prefer-post-quantum` as obsolete (aws-lc-rs defaults already lead with the hybrid group and the flag cannot express the stricter policies), so the group list is pinned in code rather than by the feature flag.
4. TLS 1.3 and existing certificate/hostname verification are unchanged; the connector still loads system roots and mirrors `tokio-postgres-rustls` channel binding.
5. Negotiated-group logging (algorithm name only) comes from the handshake future; `ic/tests/db_tls_kex_policy.rs` spawns a throwaway `initdb` cluster and proves hybrid negotiation, classical fallback, `hybrid-required` fail-closed, and `classical-only`.
6. **`cargo audit` delta (2026-12-06):** no new vulnerabilities. `aws-lc-rs 1.19.0`, `aws-lc-sys`, `tokio-postgres 0.7.19`, `tokio-postgres-rustls 0.14.0`, `tokio-rustls 0.26.6`, `x509-cert 0.2.5`, and `rustls-pemfile 2.2.0` are clean. The `rustls 0.22.4` / `rustls-webpki 0.102.8` advisories are the pre-existing libSQL-remote chain (WI#331), not this path. The lockfile delta is only the direct edge onto already-locked crates.
7. **Migration-budget:** no refinery migration and no dependency-prefetch change — only manifest features and already-locked crates.
Do not switch the process provider globally before auditing every rustls consumer, including XMPP and worker-facing HTTP paths.

### P0/P1: SSH/russh
Current client already inherits hybrid-first KEX. Do not accidentally regress this through feature pruning or a russh upgrade.
Implementation:
1. Make the intended KEX policy explicit in `client_config()` rather than relying on upstream defaults: `MLKEM768X25519_SHA256`, then `CURVE25519` for compatibility. Offer an optional PQ-required mode containing only the hybrid name.
2. Preserve Ed25519/ECDSA-only host keys and RSA rejection. PQ KEX protects recorded transport against future key-establishment attacks; it does not make host/user authentication signatures PQ-safe.
3. Add live tests against current OpenSSH with `KexAlgorithms mlkem768x25519-sha256`, verifying negotiated KEX and command/git execution. Add a classical-only endpoint to verify deliberate fallback or PQ-required failure.
4. Repeat live tests for rekey, multiple channels, timeouts, host-key pinning, and `ssh_git` separately. russh tests are not proof that LunarWing's managed paths negotiated PQ in production.
5. Current OpenSSH upstream `myproposal.h` also lists mlkem768x25519-sha256 first. Prefer supported OpenSSH servers and pin their versions in CI rather than relying on host distro defaults.

### P1: HTTPS, XMPP TLS, Traefik termination
Reqwest 0.13's `rustls` feature selects AWS-LC; rustls AWS-LC includes X25519MLKEM768. Treat this as a verification/explicit-policy task, not a rewrite.
- Install/select AWS-LC once before constructing any TLS client; use per-client explicit providers where possible.
- Keep `prefer-post-quantum` on for compatibility. A strict PQ-required mode may be useful for internal endpoints only.
- Test every representative client family against a controlled TLS endpoint, recording only the selected group and TLS version.
- Traefik/NetBird TLS passthrough is outside LunarWing's rustls configuration. Verify the deployed Traefik/Go runtime's supported `CurvePreferences`, explicitly enable the standardized hybrid group where available, and test externally. LunarWing client changes cannot upgrade a separate proxy termination hop.

### P2: WireGuard and NetBird tunnels
`docs/guides/SANDBOX_TUNNEL_NETWORKING.md` deploys kernel WireGuard or NetBird sidecars. WireGuard's protocol uses Curve25519 ECDH and ChaCha20-Poly1305; there is no standardized PQ WireGuard drop-in.
Options:
1. Track upstream and document classical-only limitation; lowest engineering cost, no PQ confidentiality for captured tunnel traffic.
2. Evaluate WireGuard PresharedKey as defense in depth only. Do not claim it supplies PQ forward secrecy or replaces a hybrid handshake.
3. Put WireGuard inside a PQ-hybrid protected outer transport for controlled peers. This can protect recorded WireGuard handshakes/traffic on that path, but adds MTU, routing, health-check, and operational complexity; requires an end-to-end prototype.
4. For new controlled site-to-site links, evaluate IKEv2 with RFC 9370 additional/hybrid key exchanges. This is a different protocol/deployment, not a NetBird patch.
Do not invent a WireGuard config field or locally fork the wire protocol.

### P2/P3: XMPP/OMEMO
LunarWing's [legacy OMEMO path](../plans/OMEMO_PQ_EXTENSION_PLAN.md) uses libsignal-protocol-c for Curve25519 X3DH and the Double Ratchet (AES-256-CBC with PKCS#7 padding and a truncated HMAC-SHA256 tag), and AES-128-GCM for the payload. The standalone `x3dh.rs` and `ratchet.rs` are not compiled. XEP-0384 0.9.1 remains a specific interoperable protocol, not an algorithm plug-in.
- Adding ML-KEM locally to X3DH or ratchet outputs would produce a new incompatible protocol, not PQ OMEMO.
- Keep existing OMEMO for compatibility. Pursue a versioned PQ/hybrid extension only with an explicit namespace, bundle/prekey format, downgrade rules, peer capability discovery, migration, and interoperability participants.
- Use Signal's PQXDH work as a design reference only, not a drop-in XEP-0384 replacement.
- PQ establishment and PQ authentication are separate: the legacy Curvesig signature over the serialized signed prekey remains classical even after a KEM upgrade.
- Persisted ratchet/prekey state and backups need their own protection review.

### Separate at-rest work: no PQ KEM needed
`ic/src/secrets/crypto.rs` uses a random >=32-byte master secret, HKDF-SHA256 per-secret derivation, and AES-256-GCM. That architecture is not made obsolete by quantum computers. Retain it and focus on key custody, rotation, backup encryption, and authenticated metadata.
Independent existing finding: the encryption/decryption API has no row-identity AAD; `docs/proposals/OLDPROJECT_PORT_ANALYSES/ironclaw-1.0.0-rc.1-port-analysis.md` documents whole-record substitution risk. Treat AAD/versioned migration as a separate conventional security fix, not as part of PQ.

## Recommended policy and rollout

Policy modes per protocol: `hybrid-preferred` (default), `hybrid-required` (controlled internal peers), and explicit temporary `classical-only` rollback. Record effective algorithms in diagnostics without logging key material. Never silently reinterpret failed PQ negotiation as success.

Rollout order:
1. Inventory + negotiated-algorithm assertions and live test harness.
2. Explicit SSH hybrid-first policy + OpenSSH interop/rekey/git tests.
3. Explicit AWS-LC selection and PostgreSQL hybrid TLS; audit all process-wide rustls consumers.
4. Traefik/NetBird termination verification and external tests.
5. WireGuard threat-model/prototype decision.
6. OMEMO standards/interoperability project; no silent local fork.

Acceptance gates:
- PQ-capable controlled peer negotiates X25519MLKEM768 (TLS) or mlkem768x25519-sha256 (SSH), proven from both peers where possible.
- Classical-only peer behavior matches configured fallback mode.
- PQ-required never falls back silently.
- No secret/private-key material in logs or telemetry.
- Existing host-key pinning, certificate validation, tenant isolation, and timeouts remain intact.
- Offline/vendored builds reproduce the selected crypto provider and lockfile.
