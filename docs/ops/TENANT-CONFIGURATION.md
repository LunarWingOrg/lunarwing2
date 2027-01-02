# Tenant Configuration Guide

### TODO: unify some of the other guides in docs/guides and docs/ops and create a unified tenant configuration guide

This guide covers how to customize a LunarWing multi-tenant instance after it has been created by `lunarwing-mt-admin.sh`. It is written for both operators (who manage the host) and tenant users (who want to adjust their own settings).

## File Layout

Each tenant's configuration lives under their home directory:

```
/home/<tenant>/lunarwing/
├── env/
│   ├── lunarwing.env       # Main daemon and worker settings (mode 0600)
│   ├── pg.secret           # Stable PostgreSQL password (mode 0600)
│   ├── xmpp-bridge.env     # XMPP bridge service environment
│   ├── weechat.env         # WeeChat relay credential only (mode 0600)
│   ├── vision.env          # LunarVision sidecar environment
│   ├── proxy.env           # Present only when --enable-proxy is selected
│   ├── darkirc-adapter.env # Present only when --enable-darkirc is selected
│   ├── pebble.env          # Present after configure-pebble
│   └── (no gotify file: see state/workspace/config/gotify.json below)
├── state/
│   ├── config.toml         # Daemon settings (auto-seeded on first start)
│   ├── workspace-template/ # Identity files (SOUL.md, IDENTITY.md, etc.)
│   ├── workspace/config/gotify.json # Gotify settings (write via configure-gotify)
│   ├── tools/              # Installed WASM tools
│   ├── channels/           # Installed WASM channels
│   ├── darkirc/            # DarkIRC state when enabled
│   ├── gateway-client-tokens.json # tui-access client-token digests (optional, 0600)
│   └── xmpp/               # OMEMO key store
├── logs/                   # OpenRC service log output
├── run/                    # Runtime sockets and PID files
└── ic/                     # Repo clone (source + build artifacts)
```

**Priority order**: environment variable > `config.toml` > database settings > compiled defaults.

After changing any env file, restart the affected service for changes to take effect (see [Applying Changes](#applying-changes)).

## LLM Provider Configuration

The LLM backend is configured in `env/lunarwing.env`. The per-tenant TensorZero
proxy is opt-in. Without `--enable-proxy`, provisioning derives TensorZero's
OpenAI-compatible `/openai/v1` surface from `LUNARWING_MT_TENSORZERO_URL`, or
uses an explicit `--llm-base-url` unchanged.

### Setting your API key

The most common post-setup task. Edit `lunarwing.env` and set:

```bash
LLM_API_KEY=sk-your-actual-key-here
```

If using TensorZero as a proxy, the key is passed through to the upstream provider. If pointing directly at an LLM API, this is the key for that provider.

### Switching LLM backends

The default setup connects directly to the configured upstream TensorZero URL:

```bash
LLM_BACKEND=openai_compatible
LLM_BASE_URL=http://tensorzero.example.com:3000/openai/v1
LLM_MODEL=tensorzero::function_name::lunarwing
```

Set the upstream root or `/openai/v1` URL with `LUNARWING_MT_TENSORZERO_URL`;
mt-admin adds `/openai/v1` when absent. Alternatively, set `LLM_BASE_URL`
directly at provisioning time with `add-tenant --llm-base-url <url>` (fleet-wide:
`LUNARWING_MT_LLM_BASE_URL`). When `--enable-proxy` is selected and no explicit
LLM base URL is supplied, mt-admin instead writes
`http://127.0.0.1:<proxy_port>/v1`. The daemon appends `/chat/completions` to
that base, so a proxied tenant reaches
`http://127.0.0.1:<proxy_port>/v1/chat/completions`; the proxy then forwards it
to `<upstream>/openai/v1/chat/completions` (see TensorZero proxy configuration
below for the exact join).

To point directly at OpenAI (bypassing TensorZero):

```bash
LLM_BACKEND=openai_compatible
LLM_BASE_URL=https://api.openai.com/v1
LLM_API_KEY=sk-...
LLM_MODEL=gpt-4o
```

To point at Anthropic:

```bash
LLM_BACKEND=anthropic
LLM_API_KEY=sk-ant-...
LLM_MODEL=claude-sonnet-4-20250514
```

To point at a local Ollama instance:

```bash
LLM_BACKEND=ollama
LLM_BASE_URL=http://127.0.0.1:11434
LLM_MODEL=llama3
```

To point at any OpenAI-compatible endpoint (e.g. LiteLLM, vLLM, OpenRouter):

```bash
LLM_BACKEND=openai_compatible
LLM_BASE_URL=https://your-endpoint.example.com/v1
LLM_API_KEY=your-key
LLM_MODEL=your-model-name
```

### Retry and billed-empty token limits

Configure same-provider retries and the billed-empty input-token threshold in
`lunarwing.env`:

```bash
LLM_MAX_RETRIES=3
LLM_EMPTY_STREAM_RETRY_INPUT_TOKEN_BUDGET=100000
```

`LLM_MAX_RETRIES` is the maximum number of retries after the initial attempt;
`0` disables these retries. The billed-empty threshold defaults to `100000`
reported input tokens. With retries enabled, the first transient billed-empty
attempt always receives one retry, even if it reaches the threshold by itself.
Subsequent billed-empty attempts stop once their cumulative reported input
tokens reach the threshold. Set the threshold to `0` to disable only this token
limit.

Both controls apply per provider leg and per call. Each failover leg and each
engine or agent recovery request starts a fresh retry sequence and token
budget; neither control is a per-turn bound. mt-admin preserves operator-set
values for both variables across full tenant env re-renders.

### Optional response cache

Response caching is disabled by default. Enable it in `lunarwing.env` with
`LLM_RESPONSE_CACHE_ENABLED=true`; the TTL and entry limit are controlled by
`LLM_RESPONSE_CACHE_TTL_SECS` and `LLM_RESPONSE_CACHE_MAX_ENTRIES`.

The cache only stores responses with user-visible content and never stores
streams containing tool calls. Smart routing and failover select a backend during
dispatch, so configuring either one makes the response cache bypass every request
rather than risk replaying a response from the wrong model. Startup logs call out
this bypass when caching is enabled.

Cache keys include request metadata. Because the agent supplies a thread ID in
that metadata, entries are normally isolated to one conversation thread instead
of being shared across threads; this improves isolation but reduces hit rates.

### TensorZero proxy configuration

The proxy is disabled by default. Provision it with
`add-tenant <name> --enable-proxy` (the command is idempotent for an existing
tenant). mt-admin then
creates `env/proxy.env`, renders the init-specific proxy unit, and defaults the
daemon to that loopback endpoint:

```bash
PROXY_PORT=<allocated_port>
PROXY_BIND=127.0.0.1
TENSORZERO_URL=http://tensorzero.example.com:3000/openai/v1
```

`TENSORZERO_URL` is the upstream instance that the per-tenant proxy forwards to.
Change it through `--tensorzero-url` or `LUNARWING_MT_TENSORZERO_URL`, then
re-render/restart the tenant as appropriate.

Both the systemd unit (`--tensorzero <url>`) and the OpenRC unit
(`--tensorzero-env`) launch the same `lunarwing-proxy.py`, so the request-path
join below is identical for either init system. The proxy always forwards to
`<upstream authority + mount>/openai/v1/<route>`, and the API version appears
exactly once:

| Client request to the proxy | Upstream `TENSORZERO_URL` | Upstream request |
| --- | --- | --- |
| `POST /v1/chat/completions` | `http://tz:3000` | `POST /openai/v1/chat/completions` |
| `POST /v1/chat/completions` | `http://tz:3000/openai/v1` | `POST /openai/v1/chat/completions` |
| `GET /v1/models` | `http://tz:3000` | `GET /openai/v1/models` |
| `GET /v1/models` | `http://tz:3000/openai/v1` | `GET /openai/v1/models` |
| `GET /v1/models` | `https://gw.example.com/tz` | `GET /tz/openai/v1/models` |
| `GET /v1/models` | `https://gw.example.com/tz/openai/openai/v1` | `GET /tz/openai/openai/v1/models` |
| `GET /models` (legacy) | `http://tz:3000` | `GET /openai/v1/models` |
| `GET /openai/v1/models` (legacy) | `http://tz:3000/openai/v1` | `GET /openai/v1/models` |

An upstream that already ends in `/openai/v1` (or `/openai`) keeps its own
surface instead of gaining a second one, and a mount prefix that already
contains the surface keeps every segment. The surface is recognised on the
upstream's **path only**: a query value that merely looks like a surface
(`http://tz:3000/openai?next=/openai/v1`) is never treated as one. Only a
whole `/v1` segment is dropped from a client path — `/v1beta/...` is forwarded
unchanged under the surface. Isolated path coverage lives in
`tensorzero-proxy-configurations/tests/test_proxy_request_paths.py`.

The proxy trims trailing slashes from the configured **path** before matching
`/openai/v1` or `/openai`. It preserves slashes in query values, including a
value of `/`. When both URLs have queries, the configured pairs come first.

| Where the query lives | Example | Upstream request |
| --- | --- | --- |
| Incoming request only | `TENSORZERO_URL=http://tz:3000`, client `GET /v1/models?limit=2` | `GET /openai/v1/models?limit=2` |
| Configured upstream only | `TENSORZERO_URL=http://tz:3000?tenant=a`, client `GET /v1/models` | `GET /openai/v1/models?tenant=a` |
| Both | `TENSORZERO_URL=http://tz:3000?tenant=a`, client `GET /v1/models?limit=2` | `GET /openai/v1/models?tenant=a&limit=2` |
| Both, trailing path slashes | `TENSORZERO_URL=http://tz:3000/tz/openai/v1//?tenant=a`, client `GET /v1/models?limit=2` | `GET /tz/openai/v1/models?tenant=a&limit=2` |
| Both, trailing query slash | `TENSORZERO_URL=http://tz:3000/tz/openai?prefix=/docs/`, client `POST /v1/chat/completions?limit=2` | `POST /tz/openai/v1/chat/completions?prefix=/docs/&limit=2` |

Keep per-tenant selectors out of `TENSORZERO_URL` if you can: mt-admin copies
that URL verbatim into `env/proxy.env`, so a `?` in it has to survive an
`EnvironmentFile=` line and the OpenRC `env-exec --env-file` boundary.

## LunarVision Configuration

LunarVision defaults to a per-tenant local sidecar. Its local container settings
and stable local token live in `env/vision.env`; the daemon consumes
`VISION_SERVICE_URL` and `VISION_AUTH_TOKEN` from the mode-`0600`
`env/lunarwing.env`.

To move inference and OCR to a more capable machine, deploy LunarVision behind
an HTTPS reverse proxy, prepare a root-readable one-line file containing the
remote sidecar's `LUNARWING_AUTH_TOKEN`, then run:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-vision-external <tenant> \
  --url https://vision.example.com \
  --token-file /root/lunarvision.token
```

Remote URLs must be origins only: `https://host[:port]`, with no userinfo, path,
query, or fragment. The command verifies `/health` before switching, stops and
removes local LunarVision supervision, persists `vision.mode=external` and the
non-secret URL in `/etc/lunarwing/ports.json`, updates the daemon credentials,
and restarts the daemon when it is active. Both systemd-user and OpenRC tenant
lifecycles then treat the external instance as operator-managed. Host health
checks discover mixed local/external deployments directly from the registry.

Return to the local sidecar with:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-vision-local <tenant>
```

That command restores the local URL/token, recreates the health-gated container
and init supervision, and reloads the daemon. Do not hand-edit only one of the
environment files or the registry; use these commands so mode, credentials,
health discovery, and units change transactionally.

### Tenants with no LunarVision sidecar (WI#1136)

`vision.mode` accepts a third value, `disabled`, for tenants that run **no**
vision service at all. It is the explicit, registry-declared way to say "there
is no sidecar here":

- The health pipeline leaves such a tenant out of its target list entirely, so
  it cannot produce a critical (and is not reported as a fake healthy instance).
  `metrics.skipped_disabled` counts how many tenants were skipped.
- No `VISION_SERVICE_URL` / `VISION_AUTH_TOKEN` keys are rendered into
  `env/lunarwing.env`, no sidecar container is started, and no vision units or
  boot entries are registered.
- `configure-vision-local` and `configure-vision-external` remain the supported
  way to bring a tenant back.

This matters because `migrate-ports-v10` reserved `vision_service` and
`vision_health` ports for **every** tenant, including tenants created before the
sidecar became standard. Those ports are reservations only — nothing ever
listens on them. Before `disabled` existed, such a tenant had no `vision` stanza
at all, defaulted to `local`, and was probed forever against a port that would
never answer, pinning the `lunarvision` health component critical on every
15-minute sweep. Port presence has never implied service presence.

An **absent** `vision` stanza still means `local`, deliberately: absence is
never inferred from the filesystem, so a tenant whose sidecar genuinely died is
still probed and still reports critical.

The v19 registry migration records `vision.mode=disabled` for tenants that have
no vision stanza and no trace of a sidecar (no OpenRC init script or supervisor,
no systemd Quadlet or fallback unit, no container). It never rewrites an
explicit `local` or `external` mode, moves no ports, and is safe to re-run:

```bash
sudo ic/scripts/migrate-ports-v19.sh
```

Detection fails conservative — an unreadable path, a missing tenant uid, or a
container store that cannot be queried counts as "has a sidecar", so the
migration can never silence a real service. A rootless tenant whose OS account is
gone is recorded `disabled` only when its former identity is also proven idle
(WI#1147), the same pairing `remove-tenant` and the stop lanes require: a gone
account is not proof that the workloads are gone, and a sidecar of the former uid
can outlive `userdel`. A tenant whose former identity cannot be proven idle —
live former-uid process, missing or malformed identity record — keeps the `local`
default and stays in the health target list. To mark a tenant by hand:

```bash
sudo jq '.tenants["<tenant>"].vision = {"mode": "disabled"}' \
  /etc/lunarwing/ports.json > /tmp/p.json && sudo mv /tmp/p.json /etc/lunarwing/ports.json
```

The external endpoint/token are deployment-specific and are deliberately not
carried by `export-tenant.sh`. After importing a tenant on another host, run
`configure-vision-external` again if that host should use the remote instance.
See [`../guides/VISION_OCR_SIDECAR.md`](../guides/VISION_OCR_SIDECAR.md) for the
remote ingress and endpoint contract.

## LunarVoice Configuration

LunarVoice (local sherpa-onnx speech-to-text sidecar) is opt-in per tenant and
managed through mt-admin:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh install-voice <tenant> --model-manifest <trusted.json>
sudo ic/scripts/lunarwing-mt-admin.sh activate-voice <tenant>
sudo ic/scripts/lunarwing-mt-admin.sh deactivate-voice <tenant>   # restores prior transcription provider
```

Activation requires verified STT artifacts, publishes the registry
`voice_service`/`voice_health` ports, health-gates the sidecar, and sets
`TRANSCRIPTION_PROVIDER=lunarvoice` in the daemon environment. The gateway-side
voice API (desktop clients) is documented in
[`../guides/GATEWAY_VOICE_API.md`](../guides/GATEWAY_VOICE_API.md); sidecar
configuration and deployment live in `projects/voice-sidecar/README.md`.

## XMPP Configuration

XMPP settings in `lunarwing.env` control how the tenant connects to the XMPP network:

```bash
XMPP_JID=tenant@xmpp.example.com        # Tenant's XMPP account
XMPP_PASSWORD=...                        # XMPP account password
XMPP_RESOURCE=tenant                     # XMPP resource identifier
XMPP_DM_POLICY=allowlist                 # "allowlist" or "open"
XMPP_ALLOW_FROM=user@xmpp.example.com   # Comma-separated JIDs allowed to DM
XMPP_ALLOW_ROOMS=                        # Comma-separated room JIDs to join
XMPP_ENCRYPTED_ROOMS=                    # Rooms requiring OMEMO encryption
```

### Allowing direct messages

By default, `XMPP_DM_POLICY=allowlist` restricts who can message the agent.
Configure the authorized JIDs in `XMPP_ALLOW_FROM`:

```bash
XMPP_ALLOW_FROM=alice@xmpp.example.com,bob@xmpp.example.com
```

On a new mt-admin tenant, `XMPP_JID` defaults to `<tenant>@xmpp.localhost`
and `XMPP_ALLOW_FROM` defaults to `user@xmpp.localhost` (not the agent's
own JID). The bridge's JSON allowlist mirrors the daemon's list. Set a real
domain and authorized senders with `--xmpp-jid` and `--xmpp-allow-from` when
provisioning outside the local test XMPP network; existing values survive a
re-render. An explicit `--xmpp-allow-from` adds senders alongside the agent JID.

Set `XMPP_DM_POLICY=open` to allow messages from anyone (not recommended for production).

### Joining group chats

```bash
XMPP_ALLOW_ROOMS=room1@conference.xmpp.example.com,room2@conference.xmpp.example.com
```

For OMEMO-encrypted rooms, also add them to:

```bash
XMPP_ENCRYPTED_ROOMS=room1@conference.xmpp.example.com
```

### OMEMO encryption

```bash
XMPP_OMEMO_DEVICE_ID=0                  # Auto-generated on first run
XMPP_OMEMO_STORE_DIR=/home/<tenant>/lunarwing/state/xmpp
XMPP_ALLOW_PLAINTEXT_FALLBACK=true      # Set to false to require encryption
```

The XMPP bridge has its own env file (`xmpp-bridge.env`) that mirrors the JID, password, and bridge token. Both files must agree on `XMPP_BRIDGE_TOKEN`.

Set `LUNARWING_OMEMO_KEX_POLICY` in `env/xmpp-bridge.env`. The bridge reads
this setting directly, and mt-admin preserves recognized policies on re-render.
The default is `hybrid-first`. The current stack is classical, so
`hybrid-required` rejects OMEMO encryption attempts. Plaintext DM fallback
is a separate setting. See [bridge policy and restart instructions](../../ic/bridges/xmpp-bridge/README.md#omemo-key-establishment-policy).

## Multi-Agent Coordination

Tenant provisioning writes coordination defaults to `env/lunarwing.env`:

```bash
COORD_ENABLED=false
COORD_AGENT_ID=<tenant-name>
COORD_AGENT_ALIASES=
COORD_RESPONDER_ROSTER=
COORD_CHANNELS=
COORD_ADMIN_USERS=
COORD_ADMIN_TOKEN=<generated-secret>
COORD_ADMIN_PORT=<allocated-port>
```

Set `COORD_CHANNELS` to exact room JIDs, then set `COORD_ENABLED=true` and
restart tenant. Agent-ID aliases are derived automatically; add
`COORD_AGENT_ALIASES` only for extra names. To let an unaddressed `QUERY:` select
one responder across daemons, set the same comma-separated
`COORD_RESPONDER_ROSTER` on every participant, using each participant's exact
`COORD_AGENT_ID`. `add-tenant` preserves existing coordination values and token;
`patch-env <tenant>` backfills missing keys without rotating or printing token.
Agent IDs must be 1–128 ASCII characters using letters, digits, `@.-_/:+~`.
Transient XMPP thinking, tool, and reasoning statuses are suppressed in those
rooms by default. Set `COORD_XMPP_STATUS_UPDATES=true` only to show them.

`COORD_ADMIN_USERS` is a comma-separated list of exact sender IDs. In an
XMPP room, use the full occupant JID, e.g. `ops@conference.example/sun`.
The account JID `sun@example.org` does not match that room identity.
This applies to both the engagement bypass and task reassignment.

### Task hand-off (WI#1081)

Durable delegation between tenants in the same room, ledgered per tenant:

```bash
COORD_TASK_SHARE=false
COORD_TASK_PUBLISH=false
COORD_TASK_PUBLISHERS=
```

Set `COORD_TASK_SHARE=true` to record incoming tasks. An empty
`COORD_TASK_PUBLISHERS` denies all offers. As with `COORD_KNOWLEDGE_PUBLISHERS`,
the list matches case-insensitively. Prefer full occupant JIDs such as
`ops@conference.example/Alpha,ops@conference.example/beta` and reserve
trusted nicknames on the server. Listing `ops@conference.example` explicitly
allows **every occupant** of that room to offer tasks. It does not let them
accept tasks on another owner's behalf.

Each `TASK:` record must fit on one line of at most 420 characters,
including the tag, fields, separators and spaces. Multibyte characters count
once. Replies, direct sends and broadcasts reject overlong records and control
characters before queueing them in a configured coordination room. For a
longer goal, send a short description and a link to the full instructions.

```text
TASK: NEW    | <task-id> | @<owner>    | <goal-or-pointer>
TASK: ACCEPT | <task-id> | @<accepter>
TASK: DONE   | <task-id> | <completion-summary-or-#wi-ref>
TASK: DROP   | <task-id> | <reason>
```

The offering agent mints `<task-id>` as `<agentslug>-<6-char-base32>`.
In XMPP, prefix the full occupant JID with `@` for both owner and accepter.
The bridge supplies `ops@conference.example/applejack` as the sender, so
`@applejack` alone cannot claim the task. For example:

```text
TASK: NEW | rarity-a2c3d4 | @ops@conference.example/applejack | Review the release
TASK: ACCEPT | rarity-a2c3d4 | @ops@conference.example/applejack
TASK: DONE | rarity-a2c3d4 | Release reviewed
```

Include `@ops@conference.example/applejack` in the receiving agent's
`COORD_AGENT_ALIASES` for the engagement hook to recognize that mention.
An admin may use `ACCEPT` to reassign a task in its original room.
With ingestion enabled, an unknown operation, incorrect field count, or
unauthorized `NEW` incurs a coordination strike.

Roll out recognition before emission. With ingestion off, this build ignores
`TASK:` records even when they mention the local agent. Replays and refused
transitions also stay out of the model's input.

Older builds can strike senders for an unknown tag. Enable
`COORD_TASK_PUBLISH` only after every listener accepts `TASK:`. The switch
controls model instructions and messages beginning with `TASK:` in replies,
direct message tool sends and proactive broadcasts.
`add-tenant` preserves these settings and the election settings below;
`patch-env` fills in missing keys with the defaults shown.

The ledger at `$LUNARWING_BASE_DIR/coordination-tasks.json` indexes only
incoming operations. XMPP drops a tenant's own groupchat messages. A local
send confirms queueing only, so it does not update the ledger or trigger
model engagement. Use the room transcript to check what was delivered.

**Ledger load failures fail closed (WI#1341).** A missing
`coordination-tasks.json` initializes a genuinely new ledger. Any other file
the daemon cannot fully trust — larger than 8 MiB, not parseable ledger JSON,
unreadable, or holding more than `MAX_LEDGER_TASKS` (1024) records — is
refused on load instead of being reset: task ingestion pauses, the original
bytes stay in place, and no flush ever overwrites them. The pause survives
restarts until an operator recovers the file, so a replayed `TASK:` line
cannot be re-applied against a lost history. Refused lines are rejected
without a strike and counted as `ledger_unavailable`; the refusal is logged at
`error!` with the path and byte size and counted as `ledger_load_failures`.
`GET /coord/tasks` then lists nothing because nothing was loaded — read
`GET /coord/tasks/diagnostics`, which also carries the body-free reason in
`ledger_paused`, before treating an empty list as a clean ledger:

```bash
curl -sS -H "Authorization: Bearer ${COORD_ADMIN_TOKEN:?}" \
  "http://127.0.0.1:${COORD_ADMIN_PORT:?}/coord/tasks/diagnostics"
```

To recover, stop the tenant, repair or move the file (an over-cap file must be
pruned to 1024 records or fewer; a corrupt file can be restored from a backup,
or removed to accept a genuinely new ledger), then start the tenant and confirm
`ledger_paused` is absent. A tenant with `COORD_TASK_SHARE=false` never opens
the ledger, so the file stays dormant there. A file at exactly 1024 records
still loads and keeps duplicate detection; only genuinely new offers are
refused with `ledger_full`.

**Verifying a live XMPP hand-off:** Use a third tenant in the room as an
observer. Set `COORD_TASK_SHARE=true` on the observer and include the
offerer's occupant JID in `COORD_TASK_PUBLISHERS`. The observer can leave
`COORD_TASK_PUBLISH=false`. In the example above, Rarity sends `NEW` and
Applejack sends `ACCEPT` and `DONE`. Rarity may have no row and Applejack
may still see `offered`. The observer that received all three records in
order should show `done`. Check the observer's loopback admin server,
substituting the task ID from your replay:

```bash
curl -sS -H "Authorization: Bearer ${COORD_ADMIN_TOKEN:?}" \
  "http://127.0.0.1:${COORD_ADMIN_PORT:?}/coord/tasks"
curl -sS -H "Authorization: Bearer ${COORD_ADMIN_TOKEN:?}" \
  "http://127.0.0.1:${COORD_ADMIN_PORT:?}/coord/tasks/rarity-a2c3d4"
curl -sS -H "Authorization: Bearer ${COORD_ADMIN_TOKEN:?}" \
  "http://127.0.0.1:${COORD_ADMIN_PORT:?}/coord/tasks/diagnostics"
```

### Availability-aware election (WI#1081)

`COORD_RESPONDER_ROSTER` election is a stateless hash over the roster: if the
elected agent is down or mid-hop, the `QUERY:` dies silently. Availability-aware
election walks the same deterministic ranking and elects the first member
present in the room, leaving offline members as a standby tail:

```bash
COORD_PRESENCE_ELECTION=false   # false = v1 election, byte-identical
COORD_QUIET_ROSTER_SECS=900     # dark-roster window before one escalation
COORD_ELECT_ESCALATE=off        # captain | off
```

Election v2 changes only inbound acceptance and emits no new tags. Each
daemon sees its own presence snapshot. Different views can lead to duplicate
or missing answers; the first-responder claim only deduplicates deliveries
within one daemon. With `COORD_ELECT_ESCALATE=captain`, a query after
`COORD_QUIET_ROSTER_SECS` of observed roster absence triggers a structured
warning once per quiet window. The hook does not send a room reply or a push.

Presence needs a channel adapter to feed the snapshot. The daemon's live
coordination transport is the installable XMPP channel, which currently exposes
no presence surface, so with no adapter the source is empty and election falls
back to the v1 ranking — the flag stays off until an adapter exists.

## Gateway (Web UI)

```bash
GATEWAY_ENABLED=true
GATEWAY_HOST=127.0.0.1                   # Bind address (127.0.0.1 = local only)
GATEWAY_PORT=<allocated_port>
GATEWAY_AUTH_TOKEN=<auto-generated>       # Required for API/UI access
MASCOT_ENABLED=false                      # Opt in to the animated mascot
```

The web mascot is disabled by default. Set `MASCOT_ENABLED=true` in the tenant's
`lunarwing.env` and run `lunarwing-mt-admin.sh restart-tenant <tenant>` to load
its script and sprite routes. Full env re-renders preserve an existing choice;
older tenant envs gain the disabled default when they are next re-rendered.

To expose the gateway on all interfaces (e.g. behind a reverse proxy):

```bash
GATEWAY_HOST=0.0.0.0
```

The auth token is generated during tenant creation. To retrieve it:

```bash
grep GATEWAY_AUTH_TOKEN /home/<tenant>/lunarwing/env/lunarwing.env
```

That lookup serves the web login. To give a desktop user's Wingtip terminal UI (`tui/`) access, do not copy the token by hand: run `tui-access` as root. It writes the token into `~<user>/.config/wingtip/tenants/<tenant>.json` (0600, owned by that user) and never prints it.

```bash
# Grant a dedicated, revocable client token (refused, nothing written, unless the
# running daemon lists client_tokens in GET /api/chat/capabilities):
sudo ic/scripts/lunarwing-mt-admin.sh tui-access <tenant> --for-user <user> --expires-in-days 90
# Stopgap for daemons that predate client tokens: copy the master token (warned):
sudo ic/scripts/lunarwing-mt-admin.sh tui-access <tenant> --for-user <user> --use-master-token
# Revoke:
sudo ic/scripts/lunarwing-mt-admin.sh tui-access <tenant> --for-user <user> --revoke
# Invalidate every copy of the master token (restarts a running tenant):
sudo ic/scripts/lunarwing-mt-admin.sh rotate-gateway-token <tenant>
```

A client-token grant registers only the token's SHA-256 in `state/gateway-client-tokens.json`, which daemons with client-token support reload every 2 s, so neither the grant nor the revocation needs a restart; the grant refuses to register anything unless the running daemon advertises that support. A master-token grant removes any earlier client-token entry of the same user from that file, and stays valid until `rotate-gateway-token <tenant>` replaces `GATEWAY_AUTH_TOKEN` and restarts the tenant. That rotation is disruptive by design: the web login, every master-token TUI file, the worker token fallback and the DarkIRC and Brave key uploads all hold the old value afterwards and must be refreshed (`tokens <tenant>` shows the new value; re-grant the TUI users who keep access). Flags, exit codes and file details: [MT-ADMIN-QUICKSTART](../guides/MT-ADMIN-QUICKSTART.md#tui-access-for-a-desktop-user).

## Engine V2 Channel Rollout

As of v2.0.6.0, multi-tenant provisioning writes Engine V2 into every
tenant's `lunarwing.env` with all eligible channels on by default:

```bash
ENGINE_V2=true
ENGINE_V2_CHANNELS=xmpp,weechat,darkirc   # default for new tenants
```

Existing tenants whose env lacks these keys gain the defaults on the next
upgrade/rebuild/re-render. An operator-set value is never overwritten:
`write_tenant_lunarwing_env` preserves both `ENGINE_V2` and
`ENGINE_V2_CHANNELS` across re-runs. An empty `ENGINE_V2_CHANNELS=` counts as
unset (the default returns on re-render). The only durable opt-out is
`ENGINE_V2=false`: a value like `ENGINE_V2_CHANNELS=none` is an ignored
unknown entry — the gateway and any allowlisted channels keep routing while
`ENGINE_V2=true`.

The gateway always uses Engine V2 when `ENGINE_V2=true`; other channels stay
on the legacy engine unless explicitly allowlisted. The only eligible
non-gateway names are `xmpp`, `darkirc`, and `weechat`. Entries are
comma-separated, trimmed, lowercased, and matched exactly; empty or unknown
entries do nothing. Listing `darkirc` is harmless for tenants without a
DarkIRC adapter — the allowlist only permits routing, it does not spawn
channels. `ENGINE_V2=false` disables Engine V2 for every channel regardless
of the allowlist.

Gateway responses stream incrementally. Current WASM channels ignore provider
chunks and receive one final response through their existing `on_respond`
contract, preserving the original JID/room, nick, or buffer metadata. No WIT
migration or WASM reinstall is required for this rollout.

Enable one configured channel at a time and restart through
`lunarwing-mt-admin.sh`. To roll back a channel, remove only its allowlist
entry and restart the tenant — the edited allowlist survives subsequent
re-renders. Setting `ENGINE_V2=false` immediately restores the legacy engine
for every channel without a database migration or state restore. Back up the
tenant env file before editing it; do not replace the rest of `env/` or
anything under `state/`.

### Engine V2 timeouts and model recovery

These optional overrides go in `env/lunarwing.env`. `lunarwing-mt-admin.sh
add-tenant` writes `ENGINE_V2_MODEL_RECOVERY_ATTEMPTS=2`,
`ENGINE_V2_MODEL_RECOVERY_TOTAL_ATTEMPTS=2` (WI#239) and
`ENGINE_V2_MAX_OUTPUT_TOKENS=8192` on the first render and preserves whatever
value is already there on re-render; the timeout is not written. The daemon
reads them from its process environment at startup, so restart the tenant
after adding or changing them.

```bash
ENGINE_V2_MAX_OUTPUT_TOKENS=8192        # Per-call output budget (max_tokens) for every Engine V2
                                        # model request; a fixed 4096 before 2.1.5.0. Thinking
                                        # models count their reasoning against it: if turns end
                                        # with "used its entire output budget before producing
                                        # visible text", raise it to 16384 or more. The adapter
                                        # retries an exhausted budget once at twice this value
                                        # before reporting that error. Values below 256 fall
                                        # back to the default.
ENGINE_V2_TOOL_ASYNC_TIMEOUT_SECS=300   # Per-future cap for a deferred tool or LLM call
                                        # awaited during an Engine V2 ResolveFutures round.
                                        # When the task exceeds this timeout it is aborted
                                        # (warn logged with timeout_type/call_id/action) and the
                                        # call resolves as an error instead of hanging the
                                        # thread forever. Default: 300 (5 minutes).
ENGINE_V2_MODEL_RECOVERY_ATTEMPTS=2     # Per-step model failure recovery attempts.
                                        # Provisioned as 2; the daemon's own default when
                                        # unset is 1; clamped to 0-3; 0 disables engine
                                        # recovery for every failure kind. When >= 1 it does
                                        # not clamp context_overflow (WI#298): its shrink
                                        # ladder changes the inputs instead of blindly
                                        # retrying, so it uses the policy cap (2); the
                                        # total-attempts cap below still bounds it.
ENGINE_V2_MODEL_RECOVERY_TOTAL_ATTEMPTS=2  # Total engine-level recovery attempts allowed
                                        # per thread lifetime. Bounds cumulative recovery
                                        # time. Provisioned as 2 (one full context-overflow
                                        # ladder uses it up); daemon default when unset is 4;
                                        # clamped to 16; 0 disables all engine recovery.
```

The defaults are correct for normal operation. Raise
`ENGINE_V2_TOOL_ASYNC_TIMEOUT_SECS` only if you observe delayed tool calls
(e.g. slow long-running builds invoked through tools) timing out at 5 minutes;
lower it if wedged tool futures should fail faster. Raise the recovery
attempts only if brief upstream model errors should be retried more
aggressively; note that supervised approval prompts are separately bounded by
the fixed 300s `supervised_timeout_secs` fail-closed auto-deny, which has no
env override.

When a turn ends for lack of progress or consecutive code errors,
the error text after the headline names the failing actions (if any)
and the thread's own limits. Each displayed cause belongs to that call.
The repeated-failure guard issues one warning per thread. Successful work
resets the no-progress streak, but a later streak can still end without another warning.
Only clean code resets consecutive code errors. A successful structured action
can use the warning without starting a new code streak.
Check the individual failure before adjusting a timeout:
`ENGINE_V2_TOOL_ASYNC_TIMEOUT_SECS` governs deferred tool futures and does
not extend a tool's own deadline or resolve a rejected argument. A counter
with no setting, such as `max_consecutive_errors` (engine default 5), is
reported as a value, not as something to raise. `AGENT_MAX_TOOL_ITERATIONS`
raises `max_iterations` for foreground threads only; a mission thread's limit
is the engine default and is reported without an environment name.

### Live provider reasoning (WI#546)

`ENGINE_V2_STREAM_REASONING=false` is the default. Set it to `true` (or `1`)
in the tenant's `lunarwing.env` and restart the tenant to show live provider
reasoning in browser and Wingtip gateway clients. mt-admin writes `false` for
new tenants and preserves an existing value on env re-render. Snapshots carry
only the latest 16 KiB UTF-8 tail, with updates coalesced at 300 ms per LLM
stream; they are not stored in durable history or sent to XMPP/WASM/REPL.
Wingtip replaces one multiline reasoning block without filling the activity
log and hides it when the turn is sealed.

Keep this flag off on shared gateways until routine-originated Engine V2 turns
carry a `user_id`: statuses without that metadata use the existing broadcast
path to all subscribers, including live reasoning when enabled (MR !2212 VV-5).
This flag does not change tool-selection summaries.

## WASM Extensions

```bash
WASM_ENABLED=true
WASM_CHANNELS_ENABLED=true
WASM_TOOLS_DIR=/home/<tenant>/lunarwing/state/tools
WASM_CHANNELS_DIR=/home/<tenant>/lunarwing/state/channels
```

WASM tools and channels are installed into the tenant's state directory. Disable WASM entirely by setting `WASM_ENABLED=false`.

Set `TOOL_ACTIVITY=true` to route tool-activity status updates (`ToolStarted` / `ToolCompleted` / `ToolResult`, plus `ImageGenerated`, which replaces the image tool's `ToolResult`) to the WASM channels. Off by default: the host drops those events before they reach a guest, so channels stay quiet. When enabled, the XMPP guest renders them in DMs and the DarkIRC/WeeChat guests emit them as `[status]` lines. Native channels (REPL, Signal) keep their own per-channel `/debug` toggles regardless of this flag.

## Multica channel

Use Extensions setup to save `multica_url`, `workspace_id` and the separate
`multica_api_token` secret. Saved fields work for hot activation and take
precedence at startup. For startup-only fallback, set `MULTICA_URL` and
`MULTICA_WORKSPACE_ID` as single-line values in the intended tenant's
`env/lunarwing.env` and restart that tenant. Check the server and workspace
together. Regeneration preserves each existing field; `mt-admin` does not
import either from the invoking shell or fill gaps from another tenant.
Confirm polling after restart; without the stored token it stays disabled.

The startup error names those sources against the installed channel name —
the `multica.wasm` file stem, not the `name` inside the sidecar — so the
settings object it names, `extensions.multica.setup_fields`, is the one the
resolver reads. A channel that is not a bundled first-party channel never
gets an environment-variable hint, because the env gate refuses it.

## WeeChat Relay Configuration

During `add-tenant`, the WeeChat relay is configured automatically. The relay password is generated and stored as the literal expression `${env:RELAY_PASSWORD}` in `relay.conf`. The resolved value is provided through a dedicated `env/weechat.env` file (mode `0600`, owned by the tenant user) that contains only `RELAY_PASSWORD`. The full `lunarwing.env` is never loaded into the WeeChat process.

If the automatic bootstrap failed or was skipped before creating configuration, generate it with:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-weechat-relay <tenant>
```

This command refuses to overwrite any existing non-empty WeeChat configuration (preserve-and-fail). On a fresh or empty target it generates a complete loopback-only relay config and writes the minimal `env/weechat.env`. See [`WEECHAT-SERVICES.md`](WEECHAT-SERVICES.md) for full details.

## Gotify Notifications

Configure Gotify with `configure-gotify` (or `add-tenant --gotify-url/--gotify-title` at
provisioning time); it writes `state/workspace/config/gotify.json`, which is
`<LUNARWING_BASE_DIR>/workspace/config/gotify.json`:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-gotify <tenant> https://gotify.example.com "TenantName"
```

```json
{"url": "https://gotify.example.com", "title": "TenantName"}
```

The daemon merges that file into the Gotify WASM tool's workspace view on every
execution, so the tool asks the configured server. The same command rewrites the
installed capability allowlist and credential host pattern from the same host;
do not hand-edit either file. The app token is the `gotify_app_token` secret, not
part of this file. See [`../guides/gotify-wasm/README.md`](../guides/gotify-wasm/README.md).

## Study Notes / Knowledge Seeding and Refresh

These env keys in `env/lunarwing.env` control self-knowledge wiring:

```bash
LW2STUDYMCP_HOME=/var/cache/lunarwing/lw2studymcp   # Root-managed, published checkout
KNOWLEDGE_SEED_FROM_STUDY_MCP=1                     # One-shot first-boot import
KNOWLEDGE_SYNC_ENABLED=true                         # Independent additive refresh cadence
KNOWLEDGE_SYNC_CADENCE_HOURS=6
KNOWLEDGE_SYNC_MAX_RECORDS_PER_RUN=500
KNOWLEDGE_SYNC_MAX_BYTES_PER_RUN=10485760
```

`add-tenant <name> --with-study-mcp` sets the checkout, seed flag, and bounded
sync defaults. The seed flag is written only on that provisioning path:
`configure-study-mcp` never re-arms it and `upgrade-tenant` never invents either
opt-in. Existing tenants enable refresh explicitly with
`configure-study-mcp <name> --sync --enable-knowledge-sync` and restart once.
Set the seed flag to `0` before first boot to suppress bootstrap, or use
`--disable-knowledge-sync` to stop periodic refresh.

The one-shot state is `state/knowledge_seed_state.json`; additive cadence,
revision, and failure/backoff state are in `state/knowledge_sync_state.json`.
The host publishes a validated Git generation hourly through a systemd timer or
OpenRC cron entry; tenant imports remain bounded, additive-only, and never
replace existing paths. That timer executes a root-owned snapshot of mt-admin
under `/usr/local/lib/lunarwing-study-notes-sync/current`, not this checkout:
`upgrade-tenant` restages it from the upgraded-from checkout when the hourly
schedule is still installed, and each release records the staging commit in
`STAGED-FROM`. A schedule an operator removed or disabled stays that way: the
upgrade refreshes the staged files so a later re-arm runs fixed code, but it
never re-creates the unit or re-enables the timer. On OpenRC a managed cron
block whose entry is commented out counts as disabled; on systemd a timer that
is enabled but stopped is started again. When the staging is refused or fails,
the upgrade prints the reason and leaves the schedule and the previous staged
copy as they were; when a later step of the schedule install fails, it says
that the copy was replaced and the install did not finish. A managed cron
block without its exact END line is not counted as a schedule, and
`--enable-knowledge-sync` refuses to rebuild root's crontab around it until
the block is repaired by hand.
`lunarwing-mt-admin.sh
doctor` prints the staged commit, warns when it lags the checkout, and says
when the snapshot has outlived its schedule. Run an immediate pass with
`refresh-knowledge <name> [--sync-source]`. Full guide:
[`../guides/TENANT_KNOWLEDGE_SEED.md`](../guides/TENANT_KNOWLEDGE_SEED.md).

## SSH Key Exchange (WI#1052)

Set `LUNARWING_SSH_KEX_POLICY` in the tenant's `lunarwing.env` to configure
the daemon's `ssh` and `ssh_git` tools. Tenant environment regeneration
preserves this setting. Restart the tenant daemon to apply a change.

| Value | Behavior |
|-------|----------|
| `hybrid-first` (default) | Prefer ML-KEM-768 with X25519 and allow classical fallback. |
| `hybrid-required` | Require ML-KEM-768 with X25519. Servers without it fail key exchange. |
| `classical-only` | Offer classical algorithms only. |

The in-process `ssh` tool needs nothing extra. `ssh_git` shells out to the
host's `openssh-client`, whose `KexAlgorithms` list is validated against its
own algorithm table at config-parse time, so the policy is gated on the client
(WI#1070):

| Host `openssh-client` | `ssh_git` under `hybrid-first` | `ssh_git` under `hybrid-required` |
|-----------------------|-------------------------------|-----------------------------------|
| >= 9.9 | ML-KEM-768 + X25519 first | ML-KEM-768 only |
| 8.5 – 9.8 | NTRU Prime hybrid first, then classical | explicit "client too old" error |
| < 8.5 | explicit classical list | explicit "client too old" error |

The client is probed once with `ssh -Q kex` and cached. Debian 12 (9.2) and
Ubuntu 24.04 (9.6) therefore work out of the box under the default policy, and
`mt-admin doctor` reports the client version plus a hard failure below 8.5.

## PostgreSQL TLS Key Exchange (WI#1053)

The PostgreSQL TLS connector builds rustls with the aws-lc-rs provider and
offers the hybrid `X25519MLKEM768` group first. Set
`LUNARWING_DB_TLS_KEX_POLICY` in the tenant's `lunarwing.env` to choose how
strictly that is enforced. Tenant environment regeneration preserves the
setting; restart the tenant daemon to apply a change. It only matters when
`DATABASE_SSLMODE` is `prefer` or `require`.

| Value | Behavior |
|-------|----------|
| `hybrid-first` (default) | Offer ML-KEM-768 with X25519, then classical groups. |
| `hybrid-required` | Offer hybrid groups only. A classical-only server fails the handshake. |
| `classical-only` | Offer classical groups only (migration escape hatch). |

Each new TLS connection logs the negotiated group name (algorithm only, never
key material) so `hybrid-required` rollouts and classical fallbacks are
visible in the daemon log.

## Outbound HTTPS TLS Key Exchange (WI#1073)

The daemon installs its rustls provider once at startup (aws-lc-rs, hybrid
`X25519MLKEM768` offered first) and offers groups according to
`LUNARWING_TLS_KEX_POLICY`. Set it in the tenant's `lunarwing.env`; tenant
environment regeneration preserves it and a restart applies a change. The
resolved policy is logged at startup, so a set value is never silently inert.

| Value | Behavior |
|-------|----------|
| `hybrid-first` (default) | Offer hybrid first, accept a classical session as a documented fallback. |
| `hybrid-required` | Offer hybrid only. A classical-only server fails the handshake. |
| `classical-only` | Offer classical groups only (migration escape hatch). |

The provider is process-wide, so this policy also governs the XMPP client TLS
path. It does not apply to the PostgreSQL connector, which has its own
variable above. Daemon-owned reqwest clients are built through
`ic/src/net/tls_kex.rs`'s observed builder and send through the observed send
helper, which emits the negotiated group, cipher suite, policy and verdict
(algorithm names only, never key material). Rig-based LLM clients also use an
observed reqwest client; the vendored rig response boundary forwards TLS-info
to the observer installed by `tls_kex::activate()`, before rig builds its lazy
response body. Unary, streaming, multipart, and error responses are observed.
The `rig_openai_completion_emits_negotiated_tls_kex` test drives a real hybrid
LLM completion in `ic/tests/tls_kex_reqwest.rs`. A client that bypasses all of
these observation paths gets the process-provider policy but emits no row.

If a different rustls provider is already installed process-wide before the
daemon starts, the configured policy cannot take effect. With
`LUNARWING_TLS_KEX_POLICY` set to a recognised value, the daemon refuses to
start and the error names the variable: a configured policy is never allowed to
run silently inert (see `docs/security/crypto-inventory.md`). Unset the
variable, or remove whatever installs a provider first, to start. With the
variable unset (or unparseable), the same conflict only logs `outbound HTTPS TLS
KEX default policy not in force` and startup continues.

## Sandbox Tunnel Networking (WI#248/592)

`SANDBOX_NETWORK=tunnel` gives the generic shell sandbox outbound access to a
NetBird or WireGuard overlay through a daemon-owned sidecar whose kernel
firewall drops new inbound flows and non-tunnel egress. WireGuard's default
runtime-resolver DNS remains a residual uplink channel; NetBird permits DNS
only to its `wt0` listener. Host loopback, other tenants, the LAN, and cloud
metadata stay unreachable. It is opt-in per tenant; new multi-tenant envs
default to `SANDBOX_NETWORK=proxy-enforced` (WI#537), while an existing `none`,
`proxy-enforced`, `tunnel`, or `proxy` value is preserved.

NetBird uses its own managed resolver. Leave `SANDBOX_TUNNEL_DNS` unset and
configure upstreams as NetBird nameserver groups reachable through the overlay;
an outside upstream fails closed. The setting is rejected before any
container-runtime call:

```bash
SANDBOX_NETWORK=tunnel
SANDBOX_TUNNEL_PROVIDER=netbird
SANDBOX_TUNNEL_IMAGE=localhost/lunarwing-tunnel-netbird@sha256:<64-hex-digest>  # nft + provider tools; the amd64 default base lacks nft (WI#1347)
SANDBOX_TUNNEL_NETBIRD_MANAGEMENT_URL=https://netbird.example.com
SANDBOX_TUNNEL_NETBIRD_SETUP_KEY=<dedicated-setup-key>  # secret
SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM=true   # opt-in ML-KEM post-quantum KEX (0.85.0, experimental); false when unset
# SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM_STRICT=true  # refuse peers without ML-KEM; never fleet-wide
# SANDBOX_TUNNEL_NETBIRD_ROSENPASS=true  # deprecated alternative; cannot be combined with ML-KEM
# SANDBOX_TUNNEL_NETBIRD_ROSENPASS_PERMISSIVE=true  # also accept non-Rosenpass peers
SANDBOX_TUNNEL_STARTUP_TIMEOUT_SECS=90  # 1-600 seconds
# SANDBOX_TUNNEL_DNS stays unset; use NetBird nameserver groups instead.
```

All four post-quantum settings default to `false`. Choose at most one
mechanism. Enabling ML-KEM alone permits fallback; enabling Rosenpass alone
requires Rosenpass peers. A custom image must report the requested ML-KEM
mode in the sidecar's `netbird status --json`. The previous 0.82.0 pin
requires an [explicit rollback decision](../guides/SANDBOX_TUNNEL_NETWORKING.md#post-quantum-key-exchange)
for a tenant using ML-KEM.

**Upgrade note for a NetBird tenant already on `SANDBOX_NETWORK=tunnel`.**
Before 2.2.0.0, which moved NetBird sandboxes to NetBird's managed resolver,
such a tenant's sandbox resolved public names through the runtime resolver its
uplink still allowed. That allowance is gone: the firewall now accepts port 53
only to NetBird's `wt0` listener. At the tenant's first start after the
upgrade, a sandbox without a NetBird **primary** nameserver group resolves no
public names — `example.com`, package mirrors, and every other public name
fail. It still resolves peer names, and with a match-domain group the names
under that group's domains. Before upgrading, create a primary nameserver group
whose upstream is reachable through the overlay to keep public names, or accept
that the tenant resolves only peer and match-domain names. Nothing else in the
tenant configuration changes: `upgrade-tenant` preserves the existing
`SANDBOX_NETWORK` value verbatim.

WireGuard can instead use overlay resolvers for joined runs and an optional
WireGuard-only canary:

```bash
SANDBOX_NETWORK=tunnel
SANDBOX_TUNNEL_PROVIDER=wireguard
SANDBOX_TUNNEL_IMAGE=localhost/lunarwing-tunnel-wireguard@sha256:<64-hex-digest>
SANDBOX_TUNNEL_WIREGUARD_CONFIG=/etc/lunarwing/tenants/<tenant>/wg0.conf  # mode 0600
SANDBOX_TUNNEL_WIREGUARD_CANARY=10.231.0.1
SANDBOX_TUNNEL_DNS=100.100.0.53,fd00::53  # joined-run resolvers; disables direct uplink DNS
SANDBOX_TUNNEL_STARTUP_TIMEOUT_SECS=90  # 1-600 seconds
```

NetBird's daemon-staged resolver and backup files are non-secret mode `0644`;
the sidecar mounts them `rw,z`, and joined runs mount the resolver `ro,z` under
every supported keep-id mapping. Startup must observe exactly one nameserver,
NetBird's `wt0` IPv4 listener, within the provider timeout. A runtime resolver,
another or malformed nameserver, or DNS management left off prevents firewall
installation and joined execution instead of restoring the old uplink path.
Later firewall checks derive from `wt0`, not from file rewrites. WI#695 note
**17394** records the unchanged-target measurements and direct-listener control.

WireGuard custom DNS is mounted only into joined runs. The sidecar retains its
runtime resolver file for bootstrap, but the firewall also blocks its own
post-start lookups when custom DNS is set.
DNS/canary addresses reject loopback, link-local, broadcast, unspecified, and
multicast values. Peered WireGuard configs need
`PersistentKeepalive = 1..=60` on at least one peer or an overlay canary, which
is re-probed after firewall installation. Cold starts use a 6-second adoption
re-probe and retain the configured `SANDBOX_TUNNEL_STARTUP_TIMEOUT_SECS` budget
(at most 600 seconds) for a fresh provider; image pull and runtime start have
separate bounds, and the default 90-second setting's cold-start worst case of
270 seconds is documented in the sandbox tunnel guide.
Per-command health verification has no aggregate ceiling beyond its probes:
seven 10-second probes total 70 seconds for WireGuard, and six total 60 for
NetBird. The health path never pulls an image (WI#651): a missing image fails
the check fast and the single-flight recovery pulls it under its per-run
budget. A recovery pull uses the smaller of the configured startup timeout and
the remaining 60-second recovery budget, and its timeout error names the pull.
Recovery also uses the same 6-second re-probe and at most 20
seconds for fresh provider readiness (or a lower configured timeout). Initial
verification, recovery, and final verification total at most 200 seconds for
WireGuard or 180 for NetBird, image present or not, plus the wait for the
lifecycle lock, which precedes the recovery budget and has no timeout of its
own. Only the queued cleanup of a cut-off start can hold it ahead of a
command, for up to about 40 seconds (45 with a retried spawner probe). The
30-second failure back-off starts when that cleanup takes the lock, so a
command normally waits at most about 10 to 15 seconds, and about 50 to 55 when
two cleanups are queued. Joining a cold start
with its independently bounded phases can exceed those per-run totals. Only an
actual failed recovery starts
the 30-second failure back-off; a slow health check does not record or blame a
recovery that never ran. A provider that needs longer after recreation requires
a daemon restart. The sidecar-owned attempt still finishes and records its
result when the calling command is cancelled or its result channel closes.
Shutdown signals active recovery, uses bounded waits, removes late starts, and
permits a later explicit cold start.

`add-tenant` renders none of these; `upgrade-tenant` and every other
re-render preserve each operator-set value verbatim, so a tenant that opted in
keeps starting. With the multi-tenant default `SANDBOX_AUTO_PULL=false` the
sidecar image must already be in the tenant's container store; use the
provider-specific manual build/load path in the operator guide (there is no
dedicated mt-admin tunnel-image build step). Prefer digest-pinned references;
mutable references warn with auto-pull enabled. LunarWing also hashes the
resolved local image ID so tag rotation cannot reuse stale credentials or
network state. Sidecar names and NetBird volumes are instance-scoped. The
NetBird identity hash uses a persistent 32-byte mode-`0600` salt at
`<tenant-state>/sandbox-tunnel-identity.salt`, not the runtime-directory label
salt, so host reboots and image changes retain the peer; management URL or
setup-key rotation changes it. The first start after the WI#602 fix re-enrols
once under a new persistent-salt volume name and prunes the old instance-scoped
volume, so plan one valid setup-key use and revoke the old peer. WI#600
validated core NetBird 0.82.0 interoperability on 2026-11-11; WI#695 makes the
managed `wt0` resolver the only joined-run DNS path and keeps custom DNS
rejected. Operator guide:
[`../guides/SANDBOX_TUNNEL_NETWORKING.md`](../guides/SANDBOX_TUNNEL_NETWORKING.md).

## Sandbox Git Grant (WI#816/860/875)

Manifest-backed shell calls can clone, fetch and (with a write grant) push to
operator-granted remotes. The settings are opt-in, have no defaults, and are
preserved verbatim by `upgrade-tenant` and every other `lunarwing.env`
re-render, together with each daemon variable a credential binding names:

```bash
SANDBOX_GIT_REMOTES=origin=http://git.lan:3000/org/repo.git  # name=url[,name=url...]
SANDBOX_GIT_WRITE_REMOTES=origin          # names from SANDBOX_GIT_REMOTES that may push
SANDBOX_GIT_CREDENTIALS=origin=SANDBOX_GIT_TOKEN_ORIGIN  # remote=VARIABLE; http:// remotes only
SANDBOX_GIT_PRIVATE_REMOTES=origin        # IP-literal LAN/overlay remotes the git proxy may reach (WI#875)
SANDBOX_GIT_TOKEN_ORIGIN="Basic <base64 user:token>"  # the Authorization header value; a secret
```

The per-call proxy adds the bound header host-side, only to that repository's
own smart-HTTP endpoints. It forwards a push only to a write-granted remote
and refuses every ref deletion; protect branches on the forge against force
pushes. A binding's variable must be named `SANDBOX_GIT_TOKEN_*` (WI#876):
the daemon refuses any other name at load, so a binding cannot send an
unrelated daemon variable such as `LLM_API_KEY` as the remote's
`Authorization` header. On re-render, mt-admin carries only variables with
valid names bound to granted remotes. For a granted remote with an invalid
variable name, it warns with the remote and variable name, never the value.
The variable must also be set; a variable the renderer writes itself (for
example `LLM_MODEL`) keeps its rendered line.

`SANDBOX_GIT_PRIVATE_REMOTES` names granted remotes whose URL host is a LAN
(RFC 1918) or overlay (CGNAT `100.64.0.0/10`, IPv6 ULA) IP literal; a host
name is a load error, because the allowance trusts no DNS answer. It opens
only the named remote's own address and port, never its subnet; loopback,
link-local and the metadata addresses stay refused. Only the per-call
git proxy carries the allowance. Rules and limits:
[`../guides/SANDBOX_CAPABILITY_MANIFEST.md`](../guides/SANDBOX_CAPABILITY_MANIFEST.md#git-remotes-wi816-wi860).

## Runtime Behavior

```bash
AGENT_NAME=tenant                        # Display name in conversations
CLI_ENABLED=false                        # Disable interactive CLI (daemon mode)
HEARTBEAT_ENABLED=false                  # Disable periodic background execution
ONBOARD_COMPLETED=true                   # Skip setup wizard
RUST_LOG=lunarwing=info                  # Log verbosity
LUNARWING_TOKIO_WORKER_THREADS=8         # Optional; default is min(host CPUs, 8)
LUNARWING_TOKIO_MAX_BLOCKING_THREADS=4   # Optional; default is min(host CPUs, 4)
```

Tokio's worker and blocking-pool caps keep idle memory stable on large hosts.
Increase them only after measuring sustained runtime saturation; they do not
limit Cargo or other subprocess parallelism.

Tool runtime estimation (WI#191/WI#318) defaults to **observation-only**: the
daemon calibrates per-user/per-tool EMA runtime models in memory but shows
nothing. Set `LUNARWING_TOOL_ESTIMATES=1` before daemon start to opt into
advisory "typical runtime" hints in approval descriptions (after a five-sample
warmup), or `LUNARWING_TOOL_ESTIMATES=0` to disable both recording and hints.
The value is read once at startup, learned statistics reset on restart, and
scheduling, approval policy, timeouts, and budgets are never changed.
`LUNARWING_TOOL_ESTIMATES_CATEGORIES` gates **display** only (comma-separated
canonical tool names; `-name`/`!name` suppresses a category). Malformed rules,
names over 256 bytes, or more than 256 distinct rules disable hints and log
a startup warning without stopping recording.
`GET /api/estimates` shows only the caller's own models.
`GET /api/estimates/counters` is owner-only and reports registry-wide totals,
including estimate eligibility in observe mode.
`LUNARWING_TOOL_ESTIMATES_TRACE=1` enables the bounded held-out evaluation
trace. `GET /api/estimates/evaluation` is owner-only and reports paired errors,
warmup and cold-start metrics; categories without paired data cannot pass the
accuracy gate. Details:
[`../../ic/src/estimation/README.md`](../../ic/src/estimation/README.md).

Local job and mission-run timing (WI#318 Phase C) use the same
`LUNARWING_TOOL_ESTIMATES` display switch. In observe mode a local job's
historical duration is recorded and frozen at dispatch but not shown; `1` adds
it to `job_status`, `GET /api/jobs` and `GET /api/jobs/{id}` (elapsed and
remaining are always reported separately, remaining is `unknown` for an
open-ended job) and to `GET /api/missions/{id}` as `run_timing`, whose median
and last-run duration appear only after five valid runs. Sandbox and
external-worker jobs are not estimated. `LUNARWING_TOOL_ESTIMATES_CATEGORIES`
does not gate jobs or missions — its entries are tool names.

LLM logical-call timing (WI#318 Phase B) is a separate, daemon-wide cache.
`LUNARWING_LLM_TIMINGS=0` disables it; unset or any other value observes. One
timer decorates the provider chain built at startup, so v1 chat, local jobs,
routines, the container path and the v2 bridge share one clock. It includes
stream setup and same-provider retry backoff. Cache hits, failures, incomplete
streams and calls that switch provider/model do not train. Cost is not learned
here — the v2 adapter's `cost_usd: 0.0` means "unavailable", never "free".
Models are keyed by configured provider ID and model, contain no user identity,
and reset on restart. `GET /api/estimates/llm` is owner-only and reports the
duration EMA, confidence, sample counts, dispatches, retries, switches and
first-chunk timing.

A full `add-tenant` env re-render preserves existing values of
`LUNARWING_TOOL_ESTIMATES`, `LUNARWING_TOOL_ESTIMATES_CATEGORIES`,
`LUNARWING_TOOL_ESTIMATES_TRACE`, and `LUNARWING_LLM_TIMINGS`. Unset keys stay
unset so daemon defaults still apply.

The mt-admin env writer sets `AGENT_AUTO_APPROVE_TOOLS=false` on new tenants.
Re-rendering preserves an existing canonical override; an older tenant with
only `AUTO_APPROVE_TOOLS` has that value migrated to the canonical key.

### Lightweight routine tool rounds (WI#291)

`add-tenant` writes `ROUTINES_LIGHTWEIGHT_MAX_ITERATIONS=6` on the first render
and preserves an existing value on re-render; `upgrade-tenant` and `patch-env`
do not add it, so older tenants run with the daemon default of 3. The daemon
reads it at startup: restart the tenant after changing it (see
[Applying Changes](#applying-changes)).

A tool-enabled lightweight (v1) routine gets
`min(its max_tool_rounds, ROUTINES_LIGHTWEIGHT_MAX_ITERATIONS, 10)` tool-calling
rounds, then one final text-only reply. The variable is a ceiling: it does not
lift a routine's own `max_tool_rounds` (3 unless set), so raising it alone
changes nothing for a routine still at 3. Tenant chats run on Engine V2 by
default (the gateway plus the opted-in XMPP, WeeChat and DarkIRC channels),
where the `routine_*` tools redirect to mission tools and cannot edit v1
routines. Raise one of the owner's routines from the host instead, as the
tenant, with the tenant's environment loaded by the safe loader mt-admin uses
for `refresh-knowledge`. It is invoked through `bash` and is init-agnostic
despite its name, so this works on systemd and OpenRC hosts:

```bash
sudo -u <tenant> bash /home/<tenant>/lunarwing/ic/scripts/lunarwing-openrc-env-exec.sh \
  --env-file /home/<tenant>/lunarwing/env/lunarwing.env -- \
  /home/<tenant>/lunarwing/ic/target/release/lunarwing --no-onboard \
  routines edit --name <routine> --max-tool-rounds <n>
```

`<n>` is 1–10; run `routines list` the same way to see the names. The binary
is under `target/release` unless `LUNARWING_MT_PROFILE` selected another build
profile. The command edits routines owned by the tenant's `LUNARWING_OWNER_ID`
and prints a note when the routine runs without tools, when tools are disabled
for lightweight routines, or when the cap is below `<n>`. Cron and manual
routines use the new value at their next fire, event routines after the next
event-cache refresh (about a minute); the daemon needs no restart. When a run
uses up its rounds, its final reply names the knob that bounded it (both, when
the routine's value equals the cap). Every round is one model call plus its
tools, so keep `ROUTINES_LIGHTWEIGHT_TIMEOUT_SECS` (default 300) in mind when
raising either value.

### Enabling heartbeat

The heartbeat system runs proactive periodic tasks. To enable:

```bash
HEARTBEAT_ENABLED=true
```

Then customize `state/workspace-template/HEARTBEAT.md` with instructions for periodic execution.

### Adjusting log verbosity

```bash
RUST_LOG=lunarwing=debug                 # More detail
RUST_LOG=lunarwing=trace                 # Maximum verbosity
RUST_LOG=lunarwing::agent=debug          # Agent loop only
```

## Identity Files

On first start, the daemon seeds `state/workspace-template/` with default identity files from `ic/deploy/workspace-template/`. These are injected into the agent's system prompt:

| File | Purpose |
|------|---------|
| `SOUL.md` | Core personality and behavioral guidelines |
| `IDENTITY.md` | Agent identity, name, and role |
| `AGENTS.md` | Agent rules and constraints |
| `USER.md` | Information about the primary user |
| `HEARTBEAT.md` | Instructions for periodic heartbeat execution |
| `TOOLS.md` | Tool usage guidance |
| `MEMORY.md` | Memory system configuration |

Edit these files to customize the agent's behavior for each tenant. Changes take effect on the next conversation session.

## config.toml

The `state/config.toml` file is auto-seeded on first daemon start. It provides defaults that can be overridden by environment variables. A minimal example:

```toml
llm_backend = "openai_compatible"
selected_model = "tensorzero::function_name::lunarwing"
openai_compatible_base_url = "http://tensorzero.example.com:3000/openai/v1"

[agent]
name = "tenant"
default_timezone = "America/New_York"
```

Environment variables always take precedence over `config.toml` values.

## Settings scope (`lunarwing config`)

`lunarwing config list|get|set|reset` read and write the same database rows the
daemon reads: the settings scope named by the owner id (`LUNARWING_OWNER_ID`,
then `owner_id` in `config.toml`, then `default`). On a tenant that scope is
the tenant name, so a write is not silently lost.

Run the command with the tenant's environment loaded, which is what supplies
`LUNARWING_OWNER_ID` (the same loader the routine example above uses):

```bash
sudo -u <tenant> bash /home/<tenant>/lunarwing/ic/scripts/lunarwing-openrc-env-exec.sh \
  --env-file /home/<tenant>/lunarwing/env/lunarwing.env -- \
  /home/<tenant>/lunarwing/ic/target/release/lunarwing --no-onboard \
  config set sandbox.extra_allowed_domains '["host.example"]'
```

Every command names the scope it used (`Set … (scope: <tenant>)`,
`Settings (scope: …)`), and `config get` prints `Scope: <tenant>` on stderr so
`$(lunarwing config get <path>)` still yields the bare value. If the printed
scope is `default` on a tenant, the command did not get the tenant environment
and the daemon will not read that row — rerun it with the env loader above.
Settings written this way are read at daemon start, so restart the tenant
afterwards (see [Applying Changes](#applying-changes)).

## Applying Changes

After editing configuration files, restart the affected service. The simplest,
init-agnostic way is the admin script, which restarts the whole tenant stack in
the correct order on either init system:

```bash
sudo lunarwing-mt-admin.sh restart-tenant <tenant>
```

For granular restarts, use the per-init commands below.

External workers have init-agnostic lifecycle commands. Prefer these over raw
`podman`: tenant containers use tenant-owned rootless stores, and their init
supervisors must be stopped before the container or they will respawn it.

```bash
sudo lunarwing-mt-admin.sh stop-worker <tenant> opencode
sudo lunarwing-mt-admin.sh start-worker <tenant> opencode
sudo lunarwing-mt-admin.sh restart-worker <tenant> opencode

# Emergency immediate stop. Disables supervision first, then uses a zero-grace
# tenant-scoped container stop and leaves the worker stopped.
sudo lunarwing-mt-admin.sh kill-worker <tenant> opencode
```

The same commands accept `pebble`, `kimi`, and `opencode2`. Running `podman stop` as root
targets root's unrelated store and runtime directory (`/run/user/0/libpod`), not
the tenant container. Do not use raw root Podman for tenant workers.

### Systemd

Per-tenant units are **user** units owned by the tenant's OS user, so they are
restarted on that user's bus — **not** with a system-level `systemctl restart`.
For each unit:

```bash
sudo -u <tenant> XDG_RUNTIME_DIR=/run/user/$(id -u <tenant>) \
  systemctl --user restart <unit>
```

The per-tenant units are:

```text
lunarwing-<tenant>.service                  # main daemon
xmpp-bridge-<tenant>.service                # XMPP bridge
lunarwing-proxy-<tenant>.service            # TensorZero proxy
lunarwing-weechat-<tenant>.service          # weechat backend
lunarwing-weechat-adapter-<tenant>.service  # weechat WS adapter
lunarwing-pg-<tenant>.service               # Postgres (rootless Quadlet)
lunarwing-pebble-<tenant>.service           # pebble worker (rootless Quadlet)
lunarwing-opencode-<tenant>.service         # opencode worker (rootless Quadlet)
lunarwing-opencode2-<tenant>.service        # opencode2 worker (rootless Quadlet)
lunarwing-kimi-<tenant>.service             # Kimi Code worker (rootless Quadlet)
```

There is no per-tenant `.target`; restart units individually, or use
`restart-tenant` above for the whole stack.

### OpenRC

Per-tenant units are system services under `/etc/init.d/`:

```bash
sudo rc-service lunarwing-<tenant> restart                  # main daemon
sudo rc-service xmpp-bridge-<tenant> restart                # XMPP bridge
sudo rc-service lunarwing-proxy-<tenant> restart            # TensorZero proxy
sudo rc-service lunarwing-pg-<tenant> restart               # Postgres container
sudo rc-service lunarwing-weechat-<tenant> restart          # weechat backend
sudo rc-service lunarwing-weechat-adapter-<tenant> restart  # weechat WS adapter
# workers (if provisioned): lunarwing-pebble-<tenant>, lunarwing-opencode-<tenant>, lunarwing-opencode2-<tenant>, lunarwing-kimi-<tenant>
# each worker also has a <unit>-sup babysitter; stop it before stopping a container manually
```

### Verifying

Check that the service started cleanly:

```bash
# Systemd
sudo journalctl -u lunarwing-<tenant>.service -n 20 --no-pager

# OpenRC
tail -20 /home/<tenant>/lunarwing/logs/lunarwing.log
```

## Operator Reference

### Creating a tenant with custom LLM settings

```bash
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant myagent \
  --llm-api-key sk-your-key \
  --tensorzero-url http://your-tz-host:3000/openai/v1 \
  --xmpp-jid myagent@xmpp.example.com \
  --gotify-url https://gotify.example.com
```

### Environment variable overrides for the admin script

These environment variables change the defaults used by `lunarwing-mt-admin.sh` when creating tenants:

| Variable | Default | Description |
|----------|---------|-------------|
| `LUNARWING_MT_TENSORZERO_URL` | (empty — required at `add-tenant` since WI#330) | Upstream TensorZero URL |
| `LUNARWING_MT_GOTIFY_URL` | (empty) | Default Gotify server URL |
| `LUNARWING_MT_GOTIFY_TITLE` | (empty) | Default Gotify notification title |
| `LUNARWING_MT_SOURCE_REPO` | (auto-detected) | Source repo to clone from |
| `LUNARWING_MT_PROFILE` | `release` | Cargo build profile |
| `LUNARWING_MT_WORKLOAD_SLICE` | `lunarwing-workloads.slice` | Slice for agent-spawned shell/compile scopes (BUG-005) |
| `LUNARWING_MT_WORKLOAD_MEMORY_HIGH` | `6G` | Workload slice throttling threshold |
| `LUNARWING_MT_WORKLOAD_MEMORY_MAX` | `8G` | Workload slice hard memory cap |
| `LUNARWING_MT_WORKLOAD_CPU_QUOTA` | `800%` | Workload slice CPU quota |
| `LUNARWING_MT_WORKLOAD_TASKS_MAX` | `2048` | Workload slice task cap |
| `LUNARWING_MT_BUILD_SLICE` | `lunarwing-build.slice` | Slice for operator-driven `build_tenant` cargo scopes |
| `LUNARWING_MT_BUILD_JOBS` | `$(nproc)` | Explicit `-j` passed to tenant cargo builds |
| `LUNARWING_MT_BUILD_MEMORY_HIGH` | `16G` | Build scope throttling threshold |
| `LUNARWING_MT_BUILD_MEMORY_MAX` | `24G` | Build scope hard memory cap |
| `LUNARWING_MT_DAEMON_MEMORY_HIGH` | `1536M` | Daemon unit throttling threshold |
| `LUNARWING_MT_DAEMON_MEMORY_MAX` | `2G` | Daemon unit hard memory cap |
| `LUNARWING_MT_DAEMON_TASKS_MAX` | `512` | Daemon unit task cap |

The workload/daemon caps exist so agent-spawned compiles are accounted and
bounded separately from the daemon (BUG-005). The daemon additionally reads
`LUNARWING_WORKLOAD_ISOLATION` (`auto`|`none`), `LUNARWING_WORKLOAD_SLICE`,
and `LUNARWING_WORKLOAD_MEMORY_MAX` from its own environment to control
transient-scope spawning (see `ic/src/tools/process.rs`).

### Port allocation

Each tenant gets a 10-port primary block from `/etc/lunarwing/ports.json`
(range 10000-19999), a mirrored 10-port extended block in 20000-29999
(`extended_base = base_port + 10000`), a two-port Kimi block in 30000-39999
(`kimi_base = base_port + 20000`), a two-port LunarVoice block in
40000-49999 (`voice_base = base_port + 30000`), a two-port OpenCode 2 block in
51000-51999 (`opencode2_base = base_port + 41000`), and a two-port LunarDepth
block in 52000-52999 (`lunardepth_base = base_port + 42000`). The host-global
`health_metrics` slot lives at 50000. The current registry schema is v19.
Schema v14 gave every DarkIRC-enabled tenant a unique, stable, non-secret
`darkirc_scope_id`; v15 added the voice block, v16 the health_metrics slot,
v17 the OpenCode 2 block, v18 the LunarDepth block, and v19 explicit disabled
vision mode for eligible tenants without a sidecar. mt-admin creates or
migrates these fields. See [Capacity and collision enforcement](#capacity-and-collision-enforcement)
for the default tenant limit and recovery steps.

Primary block:

| Offset | Service |
|--------|---------|
| +0 | Gateway (web UI) |
| +1 | HTTP webhook |
| +2 | XMPP bridge |
| +3 | PostgreSQL |
| +4 | TensorZero proxy |
| +5 | WeeChat |
| +6 | Orchestrator |
| +7 | Reserved legacy Nanocode WSS slot |
| +8 | Pebble WSS |
| +9 | WeeChat adapter |

Extended block:

| Offset | Service |
|--------|---------|
| ebase+0 | DarkIRC adapter |
| ebase+1 | DarkIRC IRC |
| ebase+2 | DarkIRC RPC |
| ebase+3 | Reserved legacy Nanocode health slot |
| ebase+4 | Pebble health |
| ebase+5 | LunarVision service |
| ebase+6 | LunarVision health |
| ebase+7 | OpenCode WSS |
| ebase+8 | OpenCode health |
| ebase+9 | Coordination admin API |

Kimi block:

| Offset | Service |
|--------|---------|
| kbase+0 | Kimi WSS |
| kbase+1 | Kimi health |

LunarVoice block:

| Offset | Service |
|--------|---------|
| vbase+0 | LunarVoice STT sidecar API |
| vbase+1 | LunarVoice health |

OpenCode 2 block:

| Offset | Service |
|--------|---------|
| obase+0 | OpenCode 2 worker WSS |
| obase+1 | OpenCode 2 worker health |

LunarDepth block:

| Offset | Service |
|--------|---------|
| lbase+0 | LunarDepth WSS |
| lbase+1 | LunarDepth health |

### Capacity and collision enforcement

The primary range has 1000 aligned 10-port blocks (bases 10000 through 19990),
but the effective capacity for the full default layout is **100 tenants**.
OpenCode 2 uses `base_port + 41000` in 51000-51999 and LunarDepth uses
`base_port + 42000` in 52000-52999. Since primary bases advance by 10, each
1000-port worker range can represent only 100 consecutive primary bases. At
tenant 100 (base 10990), the worker pairs are 51990/51991 and 52990/52991.
At tenant 101 (base 11000), they would become 52000/52001 and 53000/53001:
outside their configured ranges, with the OpenCode 2 pair overlapping tenant
1's LunarDepth pair. Ports for these workers are reserved even when the
worker is disabled.

`add-tenant` checks every port in all six blocks against its own range. It
skips slots with duplicate ports or conflicts with existing tenants or
`health_metrics_port`, then rechecks the staged allocation before publishing
it. If no slot fits, the registry stays unchanged. The listener probe after
allocation gives a non-fatal warning for processes outside the registry.

Both v18 migration paths (`mt-admin` and `ic/scripts/migrate-ports-v18.sh`)
require two integer LunarDepth ports within 1024–65535 and the effective
range. They reject collisions and a host metrics slot anywhere in that
range. The standalone script uses `LUNARDEPTH_RANGE_START` only when the
registry has no `lunardepth_range`.

**Recovery:** `remove-tenant` releases a retiring tenant's block. To grow
past 100 slots, widen **both** `opencode2_range` and `lunardepth_range`
in `/etc/lunarwing/ports.json` to at least 1002 ports each. Moving a range
at the same width leaves capacity unchanged. Keep the ranges disjoint and
clear of `health_metrics_port` and existing reservations. `mt-admin doctor`
reports duplicates. Existing tenants retain their assignments, so stop
affected tenants before repairing any conflicts. See
[Port blocks](MULTITENANCY-PRODUCTION.md#port-blocks) for sizing and recovery.
