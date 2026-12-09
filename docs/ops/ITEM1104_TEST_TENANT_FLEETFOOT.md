# WI#1104 — Test tenant `fleetfoot` (v2.2.4.0 WeeChat protocol verification)

> Provisioned 2026-12-09 by Rarity (autonomous), branch
> `rarity/kimi-wi1104-20261209-1200`. Tenant units are `systemctl --user`
> units on the tenant's own manager (rootless podman).
>
> **This tenant is deliberately left running.** `fleetfoot` comes from the
> sanctioned test-tenant list in
> [WI#273](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/273)
> and is not an animal name, so the animal-name teardown routine must not
> target it.

## Purpose

Work item #1104: create test tenant `fleetfoot`, configure it for WeeChat
usage, and exchange multiple messages back and forth with the agent over the
WeeChat protocol. The traffic is the last remaining verification named by
[WI#1077](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1077):

> Keep this item open until a message actually traverses the weechat channel,
> or stamping is confirmed at the binary level.

The tenant needs **no external workers**.

## Result

**Verification passed.** Messages traversed the WeeChat channel in both
directions, in a DM and in a group channel, and the `chat_type` stamp
WI#1077 was waiting on is confirmed **live at runtime**, not only at the
binary level:

- A private-only tool (`memory_search`) **executed in the DM** and was
  **lease-denied in the group** with the room-gate message
  `Tool 'memory_search' cannot run in shared conversations`, from
  `ic/src/bridge/effect_adapter.rs:1489`.
- Zero `relay channel message has no chat_type stamp` warnings
  (`ic/src/channels/channel.rs:201`) across the whole run.
- Postgres records two distinct scoped conversations:
  `weechat:dm:v2:nick:fleetfixture:probe` and
  `weechat:group:fleetfixture:#fleetfoot`.

The WI#1077 close-gate is therefore satisfied, and the separate question it
left open — whether the stale-channel 401 cycle disappears on a correct
rebuild — is answered: **the 401 cycle did not appear at all** on this fresh
2.2.22 build (details under "WI#1077 checks").

One **new v2.2.4.0 regression** was found and is documented below (F1):
a fresh `--with-wasm` build installs all 12 extensions but records every one
of them as `rebuilt: false`, so `verify-extensions` reports 12 of 12 LAGGING
on a brand-new tenant.

## Host

Arch Linux cloud VM `colgatev` (systemd — tenant units are `systemctl --user`
units on the tenant's own manager, rootless podman), 18 threads, 275 GB disk
(113 GB free at provisioning time). Pre-existing tenants: `antelope`
(10000 block), `dash` (10010 block). `fleetfoot` took **10020-10029**.

WeeChat 4.10.0 is installed on the host at `/usr/bin/weechat`; the relay API
reports version 0.6.0.

## Provisioning record (add-tenant)

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh add-tenant fleetfoot \
  --llm-base-url http://100.88.232.146:3000/openai/v1 \
  --llm-api-key dummy-key
```

(`ADD_EXIT=0`; run log `/tmp/add-tenant-fleetfoot.log`.)

- Port block **10020-10029**: gateway 10020, http 10021, bridge 10022,
  postgres 10023, proxy 10024 (disabled), weechat 10025, orchestrator 10026,
  weechat_adapter 10029.
- No external workers selected — `workers: none` in the add-tenant summary.
- The TensorZero upstream was probed before provisioning
  (`POST /openai/v1/chat/completions` with model
  `tensorzero::function_name::lunarwing` returned a completion), so the URL
  is known-good from this host.
- WeeChat relay auto-bootstrap: **configured** — relay.conf generated and
  validated for tenant port 10025 (loopback) at add time.
- SSH harness provisioned (ed25519 keypair, uploaded to the secrets store at
  start; the staged copy was deleted).
- Sandbox image `lunarwing-sandbox:latest` distributed into the tenant's
  rootless store.
- Study Notes MCP not selected (not needed for this verification).

## Build record (build-tenant)

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh build-tenant fleetfoot --with-wasm
```

- Daemon release binary built in **8m48s** from the tenant clone at
  `1725bb3a3` (the branch checkout).
- xmpp-bridge built and reports `version=2.2.4, commit=1725bb3a`.
- WASM lane: **12 installed, 1 skipped** — channels `multica`, `weechat`,
  `xmpp` (darkirc correctly skipped: tenant darkirc disabled); tools
  `cavepony-tool`, `gitlab-tool`, `gotify-tool`, `llm-context-tool`,
  `multica-bridge-tool`, `ssh-tool`, `vision-analyze-tool`,
  `voice-transcribe-tool`, `web-search-tool`.
- WeeChat caps patched to the tenant's ports at install time
  (`relay=http://127.0.0.1:10025 adapter=http://127.0.0.1:10029`).
- Installed `weechat` artifact declares **0.2.22 / wit 0.3.0**, exactly the
  current registry pin — i.e. this tenant runs the build WI#1077's stale-
  channel diagnosis said was missing on 2.2.3 tenants.

## Startup record (start-tenant)

`mt-admin status fleetfoot`: `lunarwing-pg-fleetfoot`,
`lunarwing-fleetfoot`, `xmpp-bridge-fleetfoot`,
`lunarwing-weechat-fleetfoot`, `lunarwing-weechat-adapter-fleetfoot`, and
`lunarwing-vision-fleetfoot` all **started**; unselected worker units are
absent; LunarVision healthy on 20025/20026.

Daemon startup, relevant lines:

```
Loaded WASM channels from directory count=3 channels=["multica","weechat","xmpp"]
WeeChat Relay channel starting (relay configured: true, ws adapter configured: true, connection mode: auto)
Connected to WeeChat 4.10.0 (API v0.6.0)
Found 0 IRC buffers
WeeChat ingest mode: longpoll (seeded cursor 0)
```

`multica` fails to start (`required field 'multica_url' is not configured`) —
expected for an unconfigured channel and consistent with earlier tenant
reports. `xmpp` starts with credentials injected.

## WeeChat fixture and message exchange

The loopback IRC fixture in the repo (`ic/scripts/tests/live_irc_fixture.py`)
was used as the IRC server on `127.0.0.1:16667`; WeeChat was pointed at it
with `/server add fleetfixture 127.0.0.1/16667 -notls` through its FIFO, and
joined `#fleetfoot`. A small probe client (`/tmp/fleetfoot_probe.py`, not
committed) provided the second IRC user `probe`.

The adapter's per-tenant `weechat_local_config.json` was set to
`dm_policy: open`, `group_policy: allowlist`, `allow_from: ["probe"]` so the
room path would exercise the group policy rather than the open DM policy.
(The default `dm_policy: pairing` also worked — see the pairing row.)

Exchange matrix (all sentinels are verbatim in the transcript):

| # | Scope | Sent | Reply observed | Result |
|---|-------|------|----------------|--------|
| 1 | DM | `PROBE-DM-1` | `To pair with this agent, run: lunarwing pairing approve weechat PTEX8NGQ` | pairing gate fired as designed |
| 2 | DM (after approve) | `PROBE-DM-2` | `PROBE-DM-2` | pass |
| 3 | DM | `memory_search("lunarwing")` | tool result table (5 matches) | pass — private tool allowed |
| 4 | group | `PROBE-GROUP-1` | `PROBE-GROUP-1` in `#fleetfoot` | pass |
| 5 | group | `PROBE-GROUP-2` | `PROBE-GROUP-2` in `#fleetfoot` | pass |
| 6 | group | `list_dir` request | model answered it has no such tool | inconclusive (tool not registered) |
| 7 | group | `memory_search` request | `lease denied: Tool 'memory_search' cannot run in shared conversations` (twice), then `Error: Execution made no progress…` | **room gate pass** (see F4) |
| 8 | group (final, after rebuild) | `FINAL-OK` | `FINAL-OK` in `#fleetfoot` | pass — tenant left healthy and live |

Wire evidence from the fixture log:

```
REGISTER fleetfoot
JOIN fleetfoot #fleetfoot
PRIVMSG probe fleetfoot :Hi again - this is probe (now paired). Please reply with exactly: PROBE-DM-2
PRIVMSG fleetfoot probe :PROBE-DM-2
PRIVMSG probe #fleetfoot :probe here in the room. ...
PRIVMSG fleetfoot #fleetfoot :PROBE-GROUP-1
PRIVMSG fleetfoot #fleetfoot :PROBE-GROUP-2
PRIVMSG probe #fleetfoot :Final check: reply with exactly FINAL-OK
PRIVMSG fleetfoot #fleetfoot :FINAL-OK
```

The adapter journal (`state/weechat-adapter-state-journal.jsonl`) carries the
same lines with WeeChat tags (`irc_privmsg`, `nick_probe`, `self_msg` on the
agent's own echoes).

## WI#1077 checks

| Check | Result |
|---|---|
| Installed `weechat` artifact version | **0.2.22** (registry pin 0.2.22, wit 0.3.0) — not stale |
| `chat_type` stamp reaches the host | **Yes** — room gate enforced on the group turn, not on the DM turn |
| `chat_type` warnings (`channel.rs:201`) | **0** |
| `Failed to fetch buffer list` | **0** |
| `401` / `Invalid password` | **0** (whole uptime, real traffic) |
| `poll: buffer list empty` | **0** (ingest mode is `longpoll`) |
| Scoped conversations in Postgres | `weechat:dm:v2:nick:fleetfixture:probe`, `weechat:group:fleetfixture:#fleetfoot` |

This is the second branch of the discriminating test note 27952 proposed on
WI#1077: **the 401 cycle does not survive a correct rebuild with the right
password and setup.** The tenant was configured by `add-tenant` alone (relay
bootstrap wrote `relay.conf` and `weechat.env`), so the result is the normal
operator path, not a hand-fixed one.

## Findings

### F1 (NEW, v2.2.4.0 regression) — a fresh `--with-wasm` build records every artifact as `rebuilt: false`

`verify-extensions fleetfoot` on this brand-new tenant reports:

```
LAGGING: cavepony-tool: artifact was not rebuilt by the last install; its build provenance is unknown
... (all 12)
extension artifacts: 12 of 12 need a refresh (record release 2.2.4)
```

and `state/tools/extension-artifacts.json` shows `"skipped": 12` with
`"rebuilt": false` on all 12 entries, even though the build log says
`12 installed, 1 skipped` and every source `.wasm` exists under
`<crate>/target/wasm32-wasip2/release/`.

Root cause: a trailing-slash key mismatch introduced by
`56d30110b` (WI#1085, "require successful build evidence for provenance").
`install_wasm_tenant` (`ic/scripts/mt-admin-lib/05-tenant-build.sh`) builds
the success-evidence set from registry paths without a doubled slash:

```
built_outputs["tools-src/cavepony/target/wasm32-wasip2/release/cavepony_tool.wasm"]=1
```

but tests membership with `${src_wasm#"$repo/"}` where `src_wasm` derives
from a `for dir in "$repo/channels-src"/*/` glob whose match **ends in a
slash**:

```
$ echo "${src_wasm#"$repo/"}"
channels-src/weechat//target/wasm32-wasip2/release/weechat_relay_channel.wasm
                         ^^ double slash
```

So the lookup never matches, `built_keys` stays empty, and
`extension_artifacts_write` records every artifact as not-rebuilt. Reproduced
on two separate builds on this tenant (fresh and warm target dir) with the
same result.

Impact: `verify-extensions` and the host `extension_artifacts` health
component will flag **every** freshly built tenant as lagging, so the WI#1085
signal is currently all-noise for a clean install. It does not affect the
runtime — the artifacts are installed and active.

Fix shape (one line, in `install_wasm_tenant`): strip `"$repo/"` from the
glob-derived `dir` before the lookup, or normalise with
`src_wasm="${src_wasm//\/\//\/}"` before testing
`built_outputs[...]`, or build the success set from the same glob shape that
the loop uses. A regression assertion in
`ic/scripts/tests/test-mt-admin-extension-artifacts.sh` that a fresh
`--with-wasm` install produces `rebuilt: true` would cover it.

### F2 (pre-existing, minor) — unselected external workers are still configured, and the daemon dials them

`add-tenant` with no worker flags still writes `pebble` and `opencode`
external-worker blocks into `state/config.toml`; `mt-admin status fleetfoot`
warns:

```
Worker config: pebble disabled in registry but still configured in
/home/fleetfoot/lunarwing/state/config.toml — the daemon will dial a lane the operator disabled
```

The daemon then logs, every ~60 s:

```
ERROR External worker 'pebble' unreachable at loopback:10028: IO error: Connection refused
ERROR External worker 'opencode' unreachable at loopback:20027: IO error: Connection refused
WARN  External worker liveness probe: 0 reachable, 2 unreachable
```

Harmless for this verification, but it is steady-state error-level log noise
on a worker-less tenant and an inconsistency between the registry and the
config the daemon reads.

### F3 (cosmetic) — `setup requirements defined but no setup.setup_url` warnings

Both `weechat` and `multica` log this at load (`caps_file.setup` declares
fields but no `setup_url`). Pre-existing and noted only so it is not mistaken
for a WeeChat-channel problem.

### F4 (UX, worth a follow-up) — a room turn that touches a denied tool fails the whole turn

When the group turn tried `memory_search`, the gate correctly lease-denied
both attempts, but the turn ended as:

```
Turn finished ... tool_calls=0 ... outcome="failed"
```

and the user saw `Error: Execution made no progress after a final recovery
attempt. Change approach, enable the required capability, or retry with
clearer constraints.` — raw internal fallback text, not a useful answer. The
gate is doing its job (that is the WI#1077 evidence), but the room user
should get the model's graceful "ask me in a DM" explanation rather than the
no-progress error. The denial text is already correct; the turn-level
recovery is what surfaces instead.

### F5 (cosmetic) — `build-tenant` prints the LLM key reminder even when the key is set

`build_tenant` ends with an unconditional
`Reminder: set your LLM provider API key …` (`05-tenant-build.sh:1243`).
`LLM_API_KEY` was present (supplied at add-tenant). Harmless, but it reads as
a failure signal after a successful build.

## Disposition

The tenant is **left running** with boot persistence, as the work item
requires:

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh status fleetfoot
uid="$(id -u fleetfoot)"
sudo -u fleetfoot XDG_RUNTIME_DIR="/run/user/$uid" systemctl --user status lunarwing-fleetfoot.service
sudo -u fleetfoot XDG_RUNTIME_DIR="/run/user/$uid" podman ps
```

Do not destroy it. When it is eventually decommissioned:
`sudo bash ic/scripts/lunarwing-mt-admin.sh remove-tenant fleetfoot --purge`.

The IRC fixture is a scratch process on `127.0.0.1:16667`; it holds no
tenant state and can be stopped independently.
