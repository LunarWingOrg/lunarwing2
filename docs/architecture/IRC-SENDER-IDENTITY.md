# IRC Sender Identity

**Source revalidated 2026-12-19 for v2.2.6.0.** The full page was checked
against the current tree; the principal formats, owner-actor precedence,
retention policy, and every cited symbol still hold, and no behavioral change
was found. The source of truth is:

- `darkirc_channel_for_lunarwing/darkirc/src/lib.rs`: `rfc1459_casefold`,
  `darkirc_principal`, and inbound DM scope construction.
- `lunarwing_weechat_wss/weechat_relay/src/lib.rs`: `weechat_sender_identity`,
  `extract_account_from_tags`, `sender_allowed_by_policy`, and inbound scope
  construction. These two channel trees are also exposed through symlinks under
  `ic/channels-src/`.
- `ic/src/config/channels.rs::wasm_channel_owner_actor_id` and
  `ic/src/extensions/manager.rs::current_channel_owner_actor_id`: string-owner
  precedence and runtime setting lookup.
- `ic/src/channels/wasm/wrapper.rs`: owner-scoped dispatch, validated routing
  metadata, and `respond`/`broadcast` translation.

A configured owner actor is required for the owner-match routing update below.
With no owner actor configured, the wrapper maps senders to the instance owner
scope for dispatch; that fallback does not authenticate their IRC identity or
satisfy the explicit owner-match check that updates stored broadcast metadata.
Registry package versions are release metadata, not principal-format versions;
the `v2` in DM keys describes the identity schema.

LunarWing treats IRC sender identity as a routing and continuity hint, not as
cryptographic proof of a person. DarkIRC and WeeChat use versioned,
case-normalized principals so pairing, owner recognition, and Engine V2
conversation scope agree on the same value.

## DarkIRC

DarkIRC exposes only a nick through the local adapter. LunarWing applies the
RFC1459 case mapping and constructs this principal:

```text
darkirc:nick:<case-folded-nick>
```

For example, `Alice`, `ALICE`, and `alice` all map to
`darkirc:nick:alice`. RFC1459 equivalents such as `Nick[One]` and
`nick{one}` also map together. The DM conversation key is:

```text
darkirc:dm:v2:darkirc:nick:<case-folded-nick>
```

The original nick remains the displayed sender name and the adapter reply
target. Pairing requests use the normalized principal. Legacy pairing and
allow-list entries containing a bare nick are still accepted after the same
case fold.

DarkIRC does not provide an authenticated account or stable network-scoped
identity. Nick reuse can therefore transfer continuity to another network
participant. Operators must not treat a paired DarkIRC nick as strong
authentication for high-impact actions.

## WeeChat

Every WeeChat principal includes the IRC network. If the relay line tags carry
an authenticated account (`account_`, `account=`, or `irc_account_`), LunarWing
prefers it:

```text
account:<network>:<case-folded-account>
```

Otherwise it falls back to the nick:

```text
nick:<network>:<case-folded-nick>
```

Thus the same nick on `libera` and `oftc` cannot share a DM principal. The DM
conversation key is `weechat:dm:v2:<principal>`. Group scope is
`weechat:group:<network>:<target>` rather than an individual sender; the full
`irc.<network>.<target>` buffer remains in routing metadata. The original nick
also remains in metadata. The hostmask is used for sender allow-list checks but
is not stored in emitted metadata or treated as an authenticated account.

The adapter may supply `casemapping_ascii`, `casemapping_rfc1459`, or
`casemapping_strict-rfc1459` in line tags. LunarWing uses that mapping when
present and defaults to RFC1459 otherwise; an unrecognized `casemapping_*` tag
also falls back to the default. All three mappings lowercase ASCII letters.
Both `rfc1459` and `strict-rfc1459` fold `[`→`{`, `]`→`}`, and `\`→`|`.
Only `rfc1459` folds `^` to `~`; `strict-rfc1459` and `ascii` preserve `^`.
Pairing requests and owner actor bindings use the same principal as the DM
conversation scope.

## Owner Routing

The legacy `channels.wasm_channel_owner_ids.<channel>` numeric setting remains
supported without conversion. IRC and JID-based channels can instead configure:

```text
channels.wasm_channel_owner_actor_ids.<channel>
```

The string actor setting takes precedence when both are present. Recommended
values are the exact emitted principal, such as `account:libera:alice`,
`nick:libera:alice`, or `darkirc:nick:alice`.

Only messages whose sender principal matches the configured owner actor may
replace owner-scoped proactive routing metadata. WeeChat persists the complete
`irc.<network>.<target>` buffer; DarkIRC persists one validated DM nick. Invalid
or ambiguous targets are rejected before persistence. When a settings store is
available, saved owner routing is restored after restart. Heartbeat, routine,
mission, and message-tool fallbacks address the LunarWing owner scope; they do
not pass the actor principal as a protocol target. The channel wrapper
translates the owner scope through the stored protocol metadata.

### Autonomous push requires an owner binding (WI#1333)

A channel with **no** owner actor configured can never stamp a learned owner
routing target: `resolve_message_scope` classifies every inbound message as
`is_owner_sender = false` in that state, so autonomous owner-scoped broadcasts
(routine notifications, heartbeat alerts, mission notices) fail with
`MissingRoutingTarget`. No amount of direct messages from the actual owner
changes this — the identification gate is disabled by configuration, not by
behavior.

A chat turn's deferred worker reply is a separate path: it is delivered with
`respond` and the original message's adapter metadata, so it reaches the thread
it came from without resolving an owner broadcast target.

Two settings make owner-scoped push deliverable:

| Setting | Effect |
| --- | --- |
| `channels.wasm_channel_owner_actor_ids.<channel>` | Learn-by-contact: the routing target is stamped from the next message sent by that exact principal. |
| `channels.wasm_channel_owner_routing_targets.<channel>` | Explicit target: used as-is for owner-scoped push, with no inbound detection required. |

An explicit target takes precedence over learned metadata and is validated with
the same per-channel rules (an ambiguous DarkIRC target or a malformed WeeChat
buffer is rejected rather than silently replaced by learned metadata). Blank
values are treated as unset, and a blank value in `config.toml` clears a target
saved in the database for both startup and hot activation. The channel logs a
`warn` at `start()` when no target is available — a stored route that survives
the restart counts as available — and the broadcast error names the actual
blocker: "owner identification is unconfigured" instead of advising an inbound
message the code cannot recognize.

## Migration And Retention

The v2 principal format intentionally changes IRC DM conversation keys. Existing
pre-v2 conversations and messages remain in the database and are not deleted,
rewritten, merged, or automatically attached to a new principal. New IRC
traffic uses the v2 key immediately.

This retention policy avoids silently merging two people after a nick or
account change. Operators that need old context should review and migrate it
explicitly after confirming the old and new principals represent the same
person. Legacy bare-nick pairing entries continue to authorize their normalized
equivalent, but new approvals are stored under the v2 principal.
