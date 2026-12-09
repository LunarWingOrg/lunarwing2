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

Arch Linux cloud VM `colgatev` (systemd — tenant units are `systemctl --user`
units on the tenant's own manager, rootless podman), 18 threads.
Pre-existing tenants: `antelope` (10010 block), `dash` (10000 block),
`fleetfoot` (10020 block, WI#1104). `soarin` took **10030-10039**.

WeeChat 4.10.0 is installed on the host at `/usr/bin/weechat`.

## Provisioning record (add-tenant)

```bash
sudo bash ic/scripts/lunarwing-mt-admin.sh add-tenant soarin \
  --llm-base-url http://100.88.232.146:3000/openai/v1 \
  --llm-api-key dummy-key
```

_(run log `/tmp/add-tenant-soarin.log`; fill in exit + port facts after the
run completes)_

## Build record (build-tenant)

_(to be filled in)_

## Startup record (start-tenant)

_(to be filled in)_

## WeeChat fixture and message exchange

_(to be filled in)_

## WI#1077 checks

_(to be filled in)_

## Findings

_(to be filled in)_

## Disposition

_(to be filled in)_
