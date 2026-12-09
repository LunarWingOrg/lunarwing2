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

## Host

Arch Linux cloud VM `colgatev` (systemd — tenant units are `systemctl --user`
units on the tenant's own manager, rootless podman), 18 threads. Pre-existing
tenants: `antelope` (10010), `dash` (10000). `fleetfoot` took the next free
block, **10020-10029**.

WeeChat 4.10.0 is installed on the host at `/usr/bin/weechat`.

## Provisioning record (add-tenant)

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh add-tenant fleetfoot \
  --llm-base-url http://100.88.232.146:3000/openai/v1 \
  --llm-api-key dummy-key
```

(`ADD_EXIT=0`; run log was `/tmp/add-tenant-fleetfoot.log`.)

- Port block **10020-10029**: gateway 10020, http 10021, bridge 10022,
  postgres 10023, proxy 10024 (disabled), weechat 10025, orchestrator 10026,
  weechat_adapter 10029.
- No external workers selected (`workers: none` in the add-tenant summary).
- `--llm-base-url` is the WireGuard-mesh TensorZero upstream already used by
  `dash`.
- WeeChat relay auto-bootstrap: **configured** (relay.conf generated and
  validated for tenant port 10025, loopback).
- SSH harness provisioned (ed25519 keypair, staged for secrets upload).
- Sandbox image `lunarwing-sandbox:latest` distributed into the tenant's
  rootless store.
- Study Notes MCP not selected (not needed for this verification).
