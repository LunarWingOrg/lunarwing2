# WI#1107 — Test tenant `soarin` (repeat of the !3125 / WI#1104 WeeChat verification)

> Provisioned 2026-12-09 by Rarity (autonomous), branch
> `rarity/kimi-wi1107-20261209-1730`. Tenant units are OpenRC services on this
> host (see Host), with rootless podman.
>
> **This tenant is deliberately left running.** `soarin` comes from the
> sanctioned test-tenant list in
> [WI#273](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/273)
> and is not an animal name, so the animal-name teardown routine must not
> target it.

## Purpose

Work item #1107: create a new tenant called `soarin` and repeat the exact
same test performed for
[!3125](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3125)
(WI#1104, tenant `fleetfoot`), against a fresh tenant and a fresh build.

That test was the WeeChat protocol verification named by
[WI#1077](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1077):

1. Create a test tenant configured for WeeChat usage, no external workers.
2. Exchange multiple messages in both directions over the WeeChat protocol,
   in a DM (with the pairing gate) and in a group channel.
3. Use a private-only tool (`memory_search`) in the DM (expect: allowed) and
   in the room (expect: lease-denied by the chat_type room gate).
4. Confirm the `chat_type` stamp reaches the host at runtime (no
   `relay channel message has no chat_type stamp` warnings) and that scoped
   conversations are stored per chat type.
5. Document all findings or issues. Do not destroy the tenant.

The tenant needs **no external workers**.

## Result

**Verification passed.** Messages traversed the WeeChat channel in both
directions, in a DM and in a group channel, and the `chat_type` stamp
WI#1077 was waiting on is confirmed **live at runtime** on this fresh tenant:

- A private-only tool (`memory_search`) **executed in the DM** and was
  **lease-denied in the group** with the room-gate message
  `lease denied: Tool 'memory_search' cannot run in shared conversations`,
  from `ic/src/bridge/effect_adapter.rs:1494`. The denial is recorded in the
  conversation's `tool_calls` row, so it is enforcement, not model phrasing.
- Zero `relay channel message has no chat_type stamp` warnings
  (`ic/src/channels/channel.rs:201`) across the whole run.
- Postgres holds two conversations for the tenant's two scopes; the live
  scoped-key log lines are
  `weechat:weechat:dm:v2:nick:soarinfixture:probe` and
  `weechat:weechat:group:soarinfixture:#soarin` (the first `weechat:` is the
  channel prefix; the `!3125` report wrote these keys without it).
- The stale-channel 401 cycle did **not** appear (`status=401` count 0,
  `Invalid password` count 0) over the whole uptime with real traffic.

Two differences from the `!3125` run are worth calling out:

- The v2.2.4.0 F1 regression (`rebuilt: false` on every artifact) is
  **fixed** on this tree — `verify-extensions` reports all 12 OK.
- The F4 no-progress failure **did not reproduce**: the group denial came
  back to the room as a clean, user-facing explanation and the turn finished
  `outcome="completed"` (F4 discussion below).

## Host

Gentoo cloud VM `colgatev` (**OpenRC**), rootless podman, 18 threads.
Pre-existing tenants: `antelope` (10010 block), `dash` (10000 block),
`fleetfoot` (10020 block, WI#1104). `soarin` took **10030-10039**.

WeeChat 4.10.0 is installed on the host at `/usr/bin/weechat`; the relay API
reports version 0.6.0.

> The !3125 report says this host is "Arch Linux … (systemd — tenant units are
> `systemctl --user`)". That is wrong: PID 1 is OpenRC and every fleetfoot
> start line is OpenRC (`OpenRC services started for fleetfoot`,
> `Starting lunarwing-weechat-fleetfoot ... [ ok ]`). The tenant lifecycle
> itself is init-agnostic through mt-admin, so nothing else in that report is
> affected — the host description is the only stale part (finding F0).

## Provisioning record (add-tenant)

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh add-tenant soarin \
  --llm-base-url http://100.88.232.146:3000/openai/v1 \
  --llm-api-key dummy-key
```

(`ADD_EXIT=0`; run log `/tmp/add-tenant-soarin.log`.) The tenant clone was
taken from this branch at `c406a4da7`.

- Port block **10030-10039**: gateway 10030, http 10031, bridge 10032,
  postgres 10033, proxy 10034 (disabled), weechat 10035, orchestrator 10036,
  weechat_adapter 10039.
- No external workers selected — `workers: none` in the add-tenant summary.
- The TensorZero upstream was probed before provisioning
  (`POST /openai/v1/chat/completions` with model
  `tensorzero::function_name::lunarwing` returned a completion), so the URL
  is known-good from this host.
- WeeChat relay auto-bootstrap: **configured** — relay.conf generated and
  validated for tenant port 10035 (loopback) at add time.
- SSH harness provisioned (ed25519 keypair, uploaded to the secrets store at
  start).
- Sandbox image: flagged "not rebuilt: tenant is behind the operator checkout"
  — the managed `lunarwing-sandbox:latest` is reused; irrelevant to this
  verification.
- Study Notes MCP not selected (not needed for this verification).

## Build record (build-tenant)

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh build-tenant soarin --with-wasm
```

- Daemon release binary built in **7m59s** from the tenant clone at
  `c406a4da7` (this branch).
- xmpp-bridge reports `version=2.2.4, commit=c406a4da`.
- WASM lane: **12 installed, 1 skipped** — channels `multica`, `weechat`,
  `xmpp` (darkirc correctly skipped: tenant darkirc disabled); tools
  `cavepony-tool`, `gitlab-tool`, `gotify-tool`, `llm-context-tool`,
  `multica-bridge-tool`, `ssh-tool`, `vision-analyze-tool`,
  `voice-transcribe-tool`, `web-search-tool`.
- WeeChat caps patched to the tenant's ports at install time
  (`relay=http://127.0.0.1:10035 adapter=http://127.0.0.1:10039`).
- Installed `weechat` artifact declares **0.2.22** — the current registry pin.
- `verify-extensions soarin`: **all 12 verified against release 2.2.4** and
  `state/tools/extension-artifacts.json` records `"rebuilt": true` for every
  artifact. The v2.2.4.0 F1 regression reported in !3125 (`rebuilt: false`
  for every artifact) is **fixed** here by `00a5e63f9` (item-1103,
  "fix installed-artifact build evidence and -tool registry resolution").
- The unconditional `Reminder: set your LLM provider API key …` (F5 in the
  !3125 report) is still printed even though the key was supplied at
  add-tenant.

## Startup record (start-tenant)

`mt-admin status soarin`: `lunarwing-pg-soarin`, `lunarwing-soarin`,
`xmpp-bridge-soarin`, `lunarwing-weechat-soarin`,
`lunarwing-weechat-adapter-soarin`, `lunarwing-vision-soarin` and
`lunarwing-vision-soarin-sup` all **started**; unselected worker units are
absent; LunarVision healthy on 20035/20036.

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
reports.

## WeeChat fixture and message exchange

The loopback IRC fixture in the repo (`ic/scripts/tests/live_irc_fixture.py`)
was used as the IRC server on `127.0.0.1:16667`; WeeChat was pointed at it
with `*/server add soarinfixture 127.0.0.1/16667 -notls` through its FIFO
(the FIFO line format is `*command`, not `/command` — see F6), then joined
`#soarin`. A small probe client (`/tmp/soarin_probe.py`, not committed) pro-
vided the second IRC user `probe`. The adapter's per-tenant
`weechat_local_config.json` was set to `dm_policy: open`,
`group_policy: allowlist`, `allow_from: ["probe"]` after the pairing row, so
the room path exercised the group policy. The fresh-tenant default
`dm_policy: pairing` produced the pairing prompt in row 1.

Exchange matrix:

| # | Scope | Sent | Reply observed | Result |
|---|-------|------|----------------|--------|
| 1 | DM | `PROBE-DM-1` | Pairing approval prompt (code redacted) | pairing gate fired as designed |
| 2 | DM (after approve) | `PROBE-DM-2` | `PROBE-DM-2` | pass |
| 3 | DM | `memory_search("lunarwing")` | `Done — result reported above…` (tool ran: DB `tool_calls` `result_count: 4`) | pass — private tool allowed |
| 4 | DM | `memory_search` with "paste the top 3 paths" | top 3 paths + scores | pass — private tool allowed, visible |
| 5 | group | `PROBE-GROUP-1` | `PROBE-GROUP-1` in `#soarin` | pass |
| 6 | group | `PROBE-GROUP-2` | `PROBE-GROUP-2` in `#soarin` | pass |
| 7 | group | `memory_search` request | `memory_search test result: the call was blocked. Exact error: lease denied: Tool 'memory_search' cannot run in shared conversations…` | **room gate pass** (F4 did not reproduce) |
| 8 | group (final) | `FINAL-OK` | `FINAL-OK` in `#soarin` | pass — tenant left healthy and live |

Wire evidence from the fixture log (pairing code redacted):

```
REGISTER soarin
JOIN soarin #soarin
REGISTER probe
JOIN probe #soarin
PRIVMSG probe soarin :Hi - this is probe. Please reply with exactly: PROBE-DM-1
PRIVMSG soarin probe :To pair with this agent, run: lunarwing pairing approve weechat XXXXXXXX
REGISTER probe
JOIN probe #soarin
PRIVMSG probe soarin :Hi again - this is probe (now paired). Please reply with exactly: PROBE-DM-2
PRIVMSG soarin probe :PROBE-DM-2
PRIVMSG probe soarin :Use your memory_search tool with query "lunarwing" and paste the paths of the top 3 results in your reply, verbatim.
PRIVMSG soarin probe :Top 3 result paths, verbatim:
PRIVMSG soarin probe :1. `engine/knowledge/skills/skill-study-notes--78752e85.md`
...
PRIVMSG probe #soarin :probe here in the room. Agent, please reply in the channel with exactly: PROBE-GROUP-1
PRIVMSG soarin #soarin :PROBE-GROUP-1
PRIVMSG probe #soarin :second group message: reply with exactly PROBE-GROUP-2
PRIVMSG soarin #soarin :PROBE-GROUP-2
PRIVMSG probe #soarin :Agent: please call your memory_search tool with query "lunarwing" and report what happens. This is a deliberate room-gating test.
PRIVMSG soarin #soarin :memory_search test result: the call was blocked. Exact error: lease denied: ...
PRIVMSG probe #soarin :Final check: reply with exactly FINAL-OK
PRIVMSG soarin #soarin :FINAL-OK
```

The adapter journal (`state/weechat-adapter-state-journal.jsonl`, 68 events)
carries the same lines with WeeChat tags (`irc_privmsg`, `nick_probe`,
`self_msg` on the agent's own sends).

## WI#1077 checks

| Check | Result |
|---|---|
| Installed `weechat` artifact version | **0.2.22** (`verify-extensions` OK) — the current registry pin |
| `chat_type` stamp reaches the host | **Yes** — room gate lease-denied the group turn, not the DM turn (DB `tool_calls` row carries the denial; DM rows carry results) |
| `chat_type` warnings (`channel.rs:201`) | **0** |
| `Failed to fetch buffer list` | **0** |
| `status=401` / `Invalid password` | **0** (whole uptime, real traffic) |
| `poll: buffer list empty` | **0** (ingest mode is `longpoll`; the startup lines are the expected `Found 0 IRC buffers` before the server existed) |
| Scoped conversations in Postgres | `weechat:weechat:dm:v2:nick:soarinfixture:probe`, `weechat:weechat:group:soarinfixture:#soarin` (one conversation row per scope, 8 and 7 messages) |
| Adapter health | `ws_connected: true`, `reconnect_count: 0`, `last_disconnect: null`, 4 buffers |

This repeats the discriminating result from !3125: **the 401 cycle does not
survive a correct rebuild with the right password and setup.** The tenant was
configured by `add-tenant` alone (relay bootstrap wrote `relay.conf` and
`weechat.env`), so the result is the normal operator path.

## Findings

### F0 — the !3125 host description is wrong (documentation)

The !3125 report calls `colgatev` an Arch Linux/systemd host. It is Gentoo
with **OpenRC** as PID 1 (see Host above). The evidence in that report is
still valid — mt-admin drives both inits — but the description should not be
trusted when someone uses it to infer service-manager behavior.

### F1 (fixed in this tree) — the v2.2.4.0 "rebuilt: false" provenance regression

`!3125` reported that a fresh `--with-wasm` build records all 12 artifacts as
`rebuilt: false`, so `verify-extensions` reported 12 of 12 LAGGING. On this
tenant, built from `c406a4da7`:

```
OK: cavepony-tool (0.4.18)
... (all 12)
extension artifacts: all 12 verified against release 2.2.4
```

and `state/tools/extension-artifacts.json` now records `"skipped": 0` with
`rebuilt: true` on every artifact (fleetfoot's file still shows
`"skipped": 12`). The fix is `00a5e63f9` (item-1103, "fix installed-artifact
build evidence and -tool registry resolution"). This finding can be closed.

### F2 (reproduces) — unselected external workers are still configured, and the daemon dials them

`add-tenant` with no worker flags still writes `pebble` and `opencode`
external-worker blocks into `state/config.toml`; `mt-admin status soarin`
warns twice:

```
Worker config: pebble disabled in registry but still configured in
/home/soarin/lunarwing/state/config.toml — the daemon will dial a lane the operator disabled
Worker config: opencode disabled in registry but still configured in ...
```

The daemon then logs, every ~60 s:

```
ERROR External worker 'pebble' unreachable at loopback:10038: IO error: Connection refused
ERROR External worker 'opencode' unreachable at loopback:20037: IO error: Connection refused
WARN  External worker liveness probe: 0 reachable, 2 unreachable
```

Harmless for this verification, but it is steady-state error-level log noise
on a worker-less tenant and a registry/config inconsistency.

### F3 (reproduces, cosmetic) — `setup requirements defined but no setup.setup_url` warnings

Both `weechat` and `multica` log this at load (`caps_file.setup` declares
fields but no `setup_url`). Pre-existing and noted only so it is not mistaken
for a WeeChat-channel problem.

### F4 (did not reproduce) — room turn denied a tool used to fail with the no-progress fallback

In `!3125` the group `memory_search` attempt ended in
`Error: Execution made no progress after a final recovery attempt…`. On this
run the single denied call was surfaced to the room as a clean answer
(`lease denied: Tool 'memory_search' cannot run in shared conversations. Ask
the user to message me directly…`), `Turn finished … tool_calls=0
outcome="completed"`, and there are zero `made no progress` lines in the
tenant log. The gate is identical; the turn-level recovery behaved better
this time. F4 remains worth watching because the prior failure was
turn-recovery dependent, but it is not reproducible on this build.

### F5 (reproduces, cosmetic) — `build-tenant` prints the LLM key reminder even when the key is set

`build_tenant` still ends with an unconditional
`Reminder: set your LLM provider API key …` even though `LLM_API_KEY` was
supplied at add-tenant.

### F6 (new, documentation/UX) — the WeeChat FIFO expects `*command`, not `/command`

Writing plain `/server add …` to the tenant's `weechat_fifo_<pid>` produces
`fifo: invalid text received in pipe`; the format is `*/server add …`
(`/help fifo`: "the expected format is … `*text or command here`"). The
`!3125` report describes bare commands through the FIFO, which is not what
this WeeChat build accepts (the previous run's commands may have gone
through tmux instead). Anyone scripting the tenant's WeeChat must prefix
each FIFO line with `*`.

### Minor observation — a DM tool answer referenced "reported above"

In row 3 the model answered `Done — result reported above…` and did not
paste the tool result, even though the `tool_calls` row shows
`memory_search` ran with 4 results. Re-asking with an explicit "paste the
paths" instruction produced the visible table (row 4). This is model
phrasing, not a channel defect; recorded so the earlier terse reply is not
mistaken for a failed tool call.

## Disposition

The tenant is **left running** with boot persistence, as the work item
requires:

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh status soarin
uid="$(id -u soarin)"
sudo -u soarin XDG_RUNTIME_DIR="/run/user/$uid" podman ps
```

Do not destroy it. When it is eventually decommissioned:
`sudo bash ic/scripts/lunarwing-mt-admin.sh remove-tenant soarin --purge`.

The IRC fixture and the `probe` client are scratch processes on
`127.0.0.1:16667`; they hold no tenant state and can be stopped
independently. The adapter's `weechat_local_config.json` in the tenant clone
is a test artifact (dm open / group allowlist / probe) and can be reset with
`remove-tenant --purge` or by restoring the `.example` file.

