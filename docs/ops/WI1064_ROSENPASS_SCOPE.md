# WI#1064 — Rosenpass re-scope for 2.2.4.0

Decision record for [work item #1064](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1064),
which re-scopes [#1054](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1054).
Recorded 2026-12-05 by SweetieBot.

## Why this exists

NetBird **deprecated Rosenpass in v0.82.0** (netbirdio/netbird#8372). The client
flags `--enable-rosenpass` and `--rosenpass-permissive` are hidden from
`netbird up --help`, print a deprecation warning, and the docs say new
deployments "should not enable it". The rc notes say a replacement is in final
testing. #1054 was written as if Rosenpass were a long-lived foundation, so the
enablement has to be shaped for a known migration.

## Decisions

1. **Enable it anyway, permissive.** Rosenpass still buys real post-quantum
   protection (Classic McEliece + Kyber rotating WireGuard PSKs every two
   minutes). The migration cost is bounded, so protection now wins. Permissive
   is the default because **strict mode partitions the mesh** — a Rosenpass peer
   only talks to other Rosenpass peers — and the herd spans mixed NetBird
   versions. Permissive keeps PSK negotiation where the peer supports it and
   falls back to classical WireGuard for the rest.
2. **Config-plumbed, never hard-wired.** `SANDBOX_TUNNEL_NETBIRD_ROSENPASS` and
   `SANDBOX_TUNNEL_NETBIRD_ROSENPASS_PERMISSIVE` (both default `false`) are
   carried into the sidecar credential env file as `NB_ENABLE_ROSENPASS` /
   `NB_ROSENPASS_PERMISSIVE`. Nothing else in the sandbox path names Rosenpass
   except one start-time warning and this record. The replacement lands as a
   flag/env change plus plumbing, not a rewrite.
3. **Per-device is the only path.** The NetBird dashboard has no account-wide
   Rosenpass switch, and the MDM policy keys (`rosenpassEnabled` /
   `rosenpassPermissive`) do not reach a container image that runs its own
   `netbird up`. The sandbox sidecar is exactly that case.

## Where the NetBird binary comes from (closes the #1054 question)

There is no `rosenpass` cargo dependency in this tree; `cargo audit` cannot see
it. NetBird is never a library here, and there are **two separate NetBird
paths**:

| Path | Binary | Pin |
|---|---|---|
| Sandbox tunnel sidecar | container image | **pinned by digest**, `docker.io/netbirdio/netbird@sha256:a67bb1…`, version 0.85.0 (`TunnelProvider::default_image` in `ic/src/sandbox/tunnel_sidecar.rs`); the previous 0.82.0 digest `sha256:eca5b2…` is the rollback pin (#1188) |
| Gateway public tunnel | host `netbird` binary | **unpinned**; distribution/operator package. `PathBuf::from("netbird")` in `ic/src/tunnel/netbird.rs`. This dev host has Gentoo `net-vpn/netbird-0.83.1` |

Only the **sidecar** runs `netbird up`, so only the sidecar carries the
Rosenpass switch. The gateway path runs `netbird expose` against an
already-enrolled peer and its Rosenpass state belongs to the operator's host
client. The deprecation floor is **v0.82.0**; `lunarwing doctor` notes a host
client below it. Below v0.82.0 there is no deprecation warning, but Rosenpass
(v0.27.0+) still works.

Verified against the real host 0.83.1 binary on 2026-12-05:
`netbird up --enable-rosenpass=true --help` prints
`Flag --enable-rosenpass has been deprecated, Rosenpass support may be removed
in a future release`, and the flag is absent from `--help`. The
`NB_ENABLE_ROSENPASS` / `NB_ROSENPASS_PERMISSIVE` env route is what makes the
sidecar work at all: NetBird's `SetFlagsFromEnvVars` maps `NB_ + upper(flag)`
onto every persistent flag and calls `pflag.Set`, which both marks the flag
`Changed` and prints the same warning. The image entrypoint runs `netbird up`
with no arguments, so argv is not an option — env is the insertion point.

The **kernel ≥6.2 gate from #1054 is not a real constraint on this path**:
NetBird's Rosenpass is a userspace Go UDP key exchange that applies
`SetPresharedKey` to an existing WireGuard peer, with no separate kernel module
(the module-based Rosenpass was the earlier Rust implementation). Anything the
WireGuard side already needs applies, but a version check is not required.

## Replacement tracking

- Status: **shipped.** NetBird v0.85.0 (stable) added the experimental
  post-quantum key exchange that replaces Rosenpass: `netbird up` now carries
  `--enable-pq-mlkem` and `--pq-mlkem-strict` (env `NB_ENABLE_PQ_MLKEM` /
  `NB_PQ_MLKEM_STRICT`). Peers that support it derive the WireGuard preshared
  key from a hybrid X25519 + ML-KEM-1024 exchange; others connect classically
  unless strict mode is on. Enabling it turns Rosenpass off.
- Re-pointed in [#1188](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1188)
  (2026-12-30): the sidecar default image moved to the 0.85.0 index and the
  plumbing now carries `SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM` /
  `SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM_STRICT` (both default `false`) as
  `NB_ENABLE_PQ_MLKEM` / `NB_PQ_MLKEM_STRICT`.
- Re-check date: **2027-03-01**, or when NetBird promotes ML-KEM out of
  experimental, whichever is first.
- What to look for: ML-KEM leaving `[Experimental]`, an account-level default,
  or an MDM key replacing `mlkemEnabled`.
- Still true: the old settings stay as aliases for one release, and nothing is
  switched on implicitly — ML-KEM and its strict mode are both explicit opt-ins,
  and validation refuses strict without enable as well as ML-KEM combined with
  Rosenpass.

### Migration checklist (applied in #1188)

- Point the plumbing at the new flags — done (`NB_ENABLE_PQ_MLKEM` /
  `NB_PQ_MLKEM_STRICT` in the credential env file, only when enabled).
- Drop the "replacement is in testing" claim from the `TunnelSidecar::start_fresh`
  warning — done; the Rosenpass branch now names the shipped replacement and the
  ML-KEM branch states the permissive fallback and the strict refusal.
- Keep the old settings as aliases for one release — done; the Rosenpass knobs
  are unchanged and still work against the 0.85.0 pin.
- Bump the sidecar pin — done, with the previous 0.82.0 digest recorded as the
  rollback pin in `ic/src/sandbox/tunnel_sidecar.rs`.
- Preserve tenant intent on regeneration — done; `06-env-generation.sh` reads
  and re-emits both new booleans verbatim.

## Operational note

Toggling any of the four settings changes the config hash and recreates the
sidecar. The peer-identity volume does not change, so no setup key is spent. Do
not enable Rosenpass together with a manually supplied account PSK expectation:
Rosenpass uses a supplied PSK as its rendezvous key, and permissive mode is a
downgrade from PSK-alone only for peers that lack Rosenpass.

ML-KEM is a different mechanism with a different default: permissive ML-KEM
falls back to classical WireGuard for peers that cannot run the exchange, which
is not the same as enabling Rosenpass alone. Strict mode blocks traffic to a
peer until the ML-KEM key is established, so it refuses mixed-version peers —
never enable it fleet-wide. Enabling ML-KEM displaces Rosenpass, so the two
cannot be combined and validation rejects the combination.

The host-side gateway tunnel reports the two axes separately: the locally
configured mechanism and the verified per-peer negotiation result. A local
opt-in never establishes that a peer negotiated it, and an unidentifiable peer
or a failed probe is reported as unknown rather than as classical.

## Release-notes text for v2.2.4.0

> **Rosenpass is upstream-deprecated; ML-KEM has shipped.** NetBird deprecated
> Rosenpass in v0.82.0 and shipped the experimental hybrid ML-KEM replacement in
> v0.85.0. The `SANDBOX_TUNNEL_NETBIRD_ROSENPASS` opt-in still works and stays
> permissive by default so mixed-version peers keep connecting. The new
> `SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM` opt-in (with
> `SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM_STRICT`, default off) uses the 0.85.0
> mechanism; enable one mechanism at a time.
