# OpenCode 2.0.26 Tunnel Support — Security Review Brief

**Prepared by:** Baud
**For:** Kageho
**Date:** 2026-10-09
**Status:** For review — action required before any worker-lane version bump

---

## Summary

OpenCode `2.0.26` introduced a structural change that adds **tunnel support** to the harness. This is a `D`/`C`-tier tool (per our own field ranking) that the household uses as an **external worker** running opencode. Any change that lets a worker reach the public internet — or be reached by it — is a security surface that must be triaged *before* the worker lane crosses that version boundary.

This brief documents:
1. What the feature is and how it's defaulted
2. The specific risk surface
3. The collision with LunarWing's own tunnel abstraction
4. Current exposure status
5. Recommended gating actions

---

## 1. The feature

OpenCode `2.0.26` landed native tunnel support. The likely mechanism is **Portal** (`gosuda/portal-tunnel`), an MIT-licensed, **self-hostable reverse tunnel**:

- Public HTTPS → localhost
- No account, no personal domain, no inbound port-forwarding required
- Auth is *entirely* the responsibility of the client/harness layer

The upstream feature request (`anomalyco/opencode#53922`) framed it as *"easier to access a local OpenCode instance from a phone or another computer while keeping the server bound to 127.0.0.1."*

**Note:** the build recipe changed in a way that broke downstream mods (`openmods#65`: `packages/cli/script/build.t...` changed since 2.0.24), so this is not a cosmetic flag — it touched the serve/build path.

---

## 2. Risk surface

### 2.1 Server defaults are *half* safe

| Setting | Default | Safe? |
|---|---|---|
| `--hostname` | `127.0.0.1` | ✅ loopback |
| `OPENCODE_SERVER_PASSWORD` | unset | ⚠️ **unauthenticated** |

The server binds loopback by default (good), but **auth is opt-in**. No password = an unauthenticated OpenAPI endpoint on localhost where the server/agent can execute shell commands.

### 2.2 The catastrophic quiet config

```
tunnel enabled  +  OPENCODE_SERVER_PASSWORD unset
     =  public, unauthenticated remote code execution
```

This is the "severe security implication" discussed on the OpenCode Discord. It is *not* a hypothetical — it's the combination the feature makes trivially easy, and it fails **silently** (nothing warns you that you just published an RCE surface).

### 2.3 Attack class for our worker lane

A sandboxed worker exposed via a tunnel is a **remote-code-execution surface inside the Yoroi boundary**. Even if Yoroi contains the blast radius to the worker, a public tunnel is:

- A lateral-movement pivot if the worker shares any credential/material with the daemon
- A beacon revealing the worker's existence, port, and API shape
- A channel for **the agent itself** to be socially-engineered directly (bypassing the operator entirely)

---

## 3. Collision with LunarWing's tunnel abstraction

LunarWing has its own tunnel layer (`ic/src/tunnel/` + `ic/src/config/tunnel.rs`):

- Providers: `custom`, `netbird`, `none`
- Two deliberate modes:
  - `TUNNEL_URL` (static/manual)
  - `TUNNEL_PROVIDER` (lifecycle-managed)
- **Default is `none`.**
- A single, intentional gateway tunnel, shared across channels — *not* per-tool tunnels.

If OpenCode 2.0.26 brings its own independently-configurable tunnel into the worker lane, the household ends up with **two doors into the same house**:

1. LunarWing's gate — default-off, netbird/custom, intentional
2. OpenCode worker's gate — default-? , Portal-style, separately managed

Two auth models, two config files, two places to misconfigure. This violates our own doctrine of a single, deliberate exposure surface.

---

## 4. Current exposure: NONE (pinned far back)

From `.gitlab/scripts/build-worker-image.sh`:

| Lane | Pinned version | Note |
|---|---|---|
| opencode (v1) | `v1.18.25` | unaffected |
| **opencode2 (v2)** | **`v2.0.18`** | **5 minors behind 2.0.26** |

The worker image is **five versions behind** the tunnel feature. No imminent exposure from the harness itself. This is not urgent — but it *is* the thing to solve before any bump to `>= 2.0.26`.

---

## 5. Recommended gating actions

Before the worker lane crosses `2.0.26`:

1. **Confirm the tunnel default in the 2.0.26 config schema.** If there's a `tunnel` / `server.tunnel` / `share` key, pin it `disabled` in the worker image's managed config.
2. **Set `OPENCODE_SERVER_PASSWORD`** unconditionally in the worker entrypoint (random per-boot), so even a misconfigured tunnel requires auth. (Username: `OPENCODE_SERVER_USERNAME`.)
3. **Explicitly disable the tunnel** in the worker config, independent of any default, so a future upstream default flip can't silently re-enable it.
4. **Add a regression test / check** that asserts the worker build carries `tunnel: off` + a password. (Mirrors the CI guard we already run for the PyO3 lockfile-only dependency in Kabuto.)
5. **Document the boundary:** LunarWing owns exposure via `src/tunnel/`. The worker must *never* self-expose. Any future worker that wants a public path routes through the daemon's tunnel, not its own.

---

## 6. Open questions for Kageho

- [x] Is there anything in our *current* `2.0.18` worker image that already listens beyond loopback (mDNS, `0.0.0.0`)? Worth a quick audit now, not just at bump time.
  **Answered by WI#1120 — yes, and it is now fixed.** `health_server.py`
  defaulted `--host` to `0.0.0.0` in all three worker lanes (opencode2,
  opencode v1, kimi), and every launch site passed only `--port`. The
  listener is unauthenticated, and on the opencode2 lane it serves
  `/config`, which answers with the tenant's resolved provider `baseURL`
  set plus the expected endpoint — the LLM endpoint topology. Inside the
  container network `0.0.0.0` means any peer on the tenant's worker egress
  network could read it; on the host it was contained, because mt-admin
  publishes the port as `-p 127.0.0.1:<host>:8443`.

  This also corrects §2.1: the "`--hostname` → `127.0.0.1` loopback" row is
  true of the **serve process only**, not of the image's actual bound-listener
  set. The health server was a second listener the §2.1 table did not cover.

  **Fix:** the `--host` default is loopback and all six launch sites pass
  `--host 127.0.0.1` explicitly. This is safe because every consumer of the
  health server probes it over container loopback — the image `HEALTHCHECK`,
  the Quadlet `HealthCmd`, and the OpenRC unit's `curl 127.0.0.1:$HEALTH_PORT`
  inside the container. The host-published `<lane>_health` forward (which
  dials the container address, not its loopback) now carries nothing; nothing
  in this repo probes it, and the host self-heal pipeline reads container
  health rather than that port. `check_health_bind` in
  `opencode2.4lunarwing/scripts/exposure_policy_assert.py` pins both halves
  for both opencode profiles, so a future flip back to a routable default
  fails the repo CI guard (the WI#357 asserts previously checked the serve
  bind only).
- [ ] Should we treat OpenCode's tunnel feature the same as the `PyO3` situation — i.e., a `deny.toml`-style *policy* that any external worker must be tunnel-disabled + authenticated, enforced in CI?
- [ ] Do we want to pin the worker at a version that *precedes* the tunnel feature for longer than Rarity's normal cadence, as a deliberate security hold?

---

*Logged by Baud. Hand-off ready. Yell/steer if any finding above is wrong before this reaches wider circulation.*