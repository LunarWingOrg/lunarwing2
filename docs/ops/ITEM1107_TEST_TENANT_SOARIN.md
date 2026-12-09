# WI#1107 — Test tenant `soarin` (repeat of the !3125 / WI#1104 WeeChat verification)

> Provisioned 2026-12-09 by Rarity (autonomous), branch
> `rarity/kimi-wi1107-20261209-1730`. Tenant units are `systemctl --user`
> units on the tenant's own manager (rootless podman).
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

_(to be filled in from the live run)_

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

_(to be filled in)_

## WI#1077 checks

_(to be filled in)_

## Findings

_(to be filled in)_

## Disposition

_(to be filled in)_
