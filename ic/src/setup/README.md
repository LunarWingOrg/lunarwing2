# Setup / Onboarding Specification

This document is the authoritative specification for LunarWing's onboarding
wizard. Any code change to `src/setup/` **must** keep this document in sync.
If a future contributor or coding agent modifies setup behavior, update this
file first, then adjust the code to match.

---

## Entry Points

```
lunarwing onboard [--skip-auth] [--channels-only] [--provider-only] [--quick]
```

Explicit invocation. Loads `.env` files, runs the wizard, exits.

```
lunarwing          (first run, no database configured)
```

Auto-detection via `check_onboard_needed()` in `main.rs`. Skips onboarding
when `ONBOARD_COMPLETED` env var is set (written to `~/.lunarwing/.env` by
the wizard). Otherwise triggers when no database is configured:
- `DATABASE_URL` env var is set
- `LIBSQL_PATH` env var is set
- `~/.lunarwing/lunarwing.db` exists on disk

Auto-triggered onboarding uses **quick mode** by default.

`config.toml` is loaded later during normal config resolution, but it does
**not** by itself suppress first-run onboarding. Fresh instances still need the
bootstrap `.env` / database setup that the wizard creates.

The `--no-onboard` CLI flag suppresses auto-detection. Generated Linux
systemd-user and OpenRC services pass `--no-onboard` before `run`, matching the
committed production templates and mt-admin units. These daemon paths never
start the interactive first-run wizard; run `lunarwing onboard` explicitly when
interactive setup is required.

## Multi-tenant provisioning (separate from the wizard)

`ic/scripts/lunarwing-mt-admin.sh add-tenant` provisions managed tenants
without going through `lunarwing onboard`. For **new** tenants, its env writer
defaults `SANDBOX_RUNTIME=podman`, `SANDBOX_IMAGE=lunarwing-sandbox:latest`,
and `SANDBOX_AUTO_PULL=false`; mt-admin builds the image in the admin container
store and distributes it to rootless tenant stores. `start-tenant` reconciles
that image before daemon startup so a failed distribution can be retried after
`build-sandbox-image`. Existing tenants are not changed by `upgrade-tenant`;
see `docs/ops/WORKER-CONTAINERS.md` for manual opt-in and recovery.

PostgreSQL is the default, including for tenants with no `database_backend`
in the port registry. `add-tenant` and `add-tenants` accept
`--database-backend libsql-local` at allocation. In that case mt-admin sets
`DATABASE_BACKEND=libsql`, `LIBSQL_PATH=<state dir>/lunarwing.db` and
`LUNARWING_MT_DATABASE_BACKEND=libsql-local`, and omits `DATABASE_URL`.
The daemon owns the file. OpenRC skips the PostgreSQL service and supervisor;
systemd user units have no PostgreSQL Quadlet dependency.

The repository's `lunarwing_mt_onboard` CLI and web frontend verify the gateway,
daemon, PostgreSQL, and selected workers after provisioning. The PostgreSQL
check is skipped only for an explicit `PostgreSQL: n/a (database_backend=libsql-local; …)`
status. A missing database line fails verification. Container checks
use mt-admin's runtime-backed status lines on both systemd user managers and
OpenRC, so active daemon units cannot hide a broken Podman store or missing
worker. A selected worker fails verification if mt-admin reports a missing
WSS port allocation or a dead listener, even if its container is running.
Unselected workers are not required. Verification failure fails the onboarding
job/CLI exit.

LunarDepth is selectable in the multi-tenant CLI and web wizard. It requires an
explicit OpenAI-compatible API root, a complete function model ID, and a
per-tenant API key. Provisioning passes the key to mt-admin through its
key-file option. Saved CLI plans omit the key. On resume, re-enter it or pass
`--lunardepth-api-key-file`.

Managed OpenCode and OpenCode 2 worker entries include
`supports_credentials = false` (WI#474, !1943 ON-1). Config reconciliation also
sets it on existing entries; reload by restarting the tenant daemon through
mt-admin. `create_job` then refuses non-empty grants before secret lookup or
decryption. Other workers retain the default `true`. Unmanaged or renamed
OpenCode entries require the same explicit flag; the worker-side rejection alone
still receives plaintext grants. See `docs/ops/WORKER-CONTAINERS.md`.

---

## Startup Sequence (main.rs)

```
1. Load .env files before starting the Tokio runtime (all commands)
2. Start runtime, parse CLI args; if Command::Onboard → run wizard, exit
3. If Command::Run or no command:
   a. Read bootstrap configuration
   b. check_onboard_needed() → run wizard if needed
   c. Config::from_env()     → build config from env vars
   d. Create SessionManager  → load session token
   e. ensure_authenticated() → validate session (LunarWing Cloud only)
   f. ... rest of agent startup
```

**Critical ordering:** `.env` files must be loaded (step 1) before
`Config::from_env()` (step 3c) because bootstrap vars like
`DATABASE_BACKEND` live in `~/.lunarwing/.env`.

Dotenv loading initially happens before the Tokio runtime is started. Runtime
config loads import newly added keys from the working-directory and instance
dotenv files into the thread-safe runtime overlay (WI#310), including bootstrap
keys just written by an in-process quick wizard. Process env is never mutated.
Existing process values and runtime overrides are retained: reload picks up new
keys, not edits to already-loaded values. Working-directory dotenv wins over
instance dotenv for new keys; restart to apply edits/removals of loaded values.
Both outrank the injected-secrets layer. Bootstrap
consumers (wizard, onboarding detection, status and doctor) use the same layers.
Backend autodetection considers process env, runtime overrides and injected
secrets; only if all are unset and `<base_dir>/ironclaw.db` exists does it select
libSQL. Empty backend values count as unset, consistently with config resolution.
Quick-mode provider fast paths, provider-key menu markers, and embeddings
availability use those same three layers rather than reading only the process
environment.

---

## Quick Mode

Quick mode (`--quick` flag, or auto-triggered on first run) provides a
near-instant onboarding experience by auto-defaulting everything except
the LLM provider and model selection.

```
auto_setup_database()    → libsql at ~/.lunarwing/lunarwing.db (zero prompts)
auto_setup_security()    → keychain or env var (zero prompts)
Step 1/2: Inference Provider  ← only interactive step
Step 2/2: Model Selection     ← only interactive step
       ↓
   save_and_summarize()      → includes tip to run `lunarwing onboard`
```

**`auto_setup_database()`:** Uses existing env vars if set (`DATABASE_URL`
for postgres, `LIBSQL_PATH` for libsql) without prompting. Otherwise
defaults to libsql at `~/.lunarwing/lunarwing.db`, creates the database,
and runs migrations silently. Falls back to interactive mode only when
just the postgres feature is compiled and no `DATABASE_URL` is set.

**`auto_setup_security()`:** Checks for existing `SECRETS_MASTER_KEY`
env var or OS keychain key. On macOS it still prefers the OS keychain. On
Linux/other it now defaults to an env-backed key in the selected instance
`.env`, reusing and copying an existing keychain key there when one already
exists. Zero prompts except unavoidable macOS keychain dialogs.

**`.env` preservation (fix for #751):** `write_bootstrap_env()` now uses
`upsert_bootstrap_vars()` instead of `save_bootstrap_env()`, preserving
user-added variables like `HTTP_HOST` across re-onboarding.

**Fresh-instance defaults:** On first onboarding against a new
base directory (`LUNARWING_BASE_DIR`, or legacy `IRONCLAW_BASE_DIR`), the wizard seeds:
- `config.toml`
- `workspace-template/*.md` (including `SOUL.md`, `IDENTITY.md`, `AGENTS.md`)

The runtime automatically imports `workspace-template/*.md` on first boot when
`WORKSPACE_IMPORT_DIR` is not set. This gives fresh installs an editable,
on-disk default persona and memory template.

Normal startup now also ensures those files exist when they are missing, even
if onboarding is skipped via `ONBOARD_COMPLETED=true`, `--no-onboard`, or a
service/harness launch path.

Config precedence still applies after seeding:
`env vars > config.toml > database > defaults`.
That means service env files, `.env`, or wrapper scripts can still override the
seeded `selected_model`, `openai_compatible_base_url`, or other TOML values.

`AGENT_AUTO_APPROVE_TOOLS` is the canonical approval setting. The legacy
`AUTO_APPROVE_TOOLS` alias is accepted at the same precedence layers and emits a
name-only migration warning; the canonical spelling wins within a layer. Engine
V2 consumes the resolved `AgentConfig::auto_approve_tools`, including DB-backed
defaults. Unknown `AGENT_*` / `AUTO_APPROVE_*` keys emit a name-only warning.
For multi-tenant onboarding, mt-admin renders only the canonical key (default
`false`); a legacy-only tenant env value is migrated on re-render without
overriding an existing canonical value. New tenant XMPP defaults are
`<tenant>@xmpp.localhost` for the agent and `user@xmpp.localhost` for its DM
allowlist; mt-admin flags and stored tenant settings take precedence.
See [approval behavior](../../../docs/guides/ENABLING_DEV_TOOLS.md#3-keep-or-change-approval-behavior)
for the restrictions that global auto-approval does not bypass.

mt-admin also renders `ENGINE_V2_STREAM_REASONING=false` for new tenants and
preserves an existing opt-in on env re-render. This gateway-only live reasoning
setting is documented in [tenant configuration](../../../docs/ops/TENANT-CONFIGURATION.md#live-provider-reasoning-wi546),
including the restriction on shared gateways with unscoped routine turns.

**Seed source locations in the repo:**
- Runtime config template: `deploy/config.toml`
- Workspace seed templates: `deploy/workspace-template/*.md`

**Seed destination inside an instance:**
- `$LUNARWING_BASE_DIR/config.toml`
- `$LUNARWING_BASE_DIR/workspace-template/`

That means `SOUL.md`, `IDENTITY.md`, `TOOLS.md`, `MEMORY.md`,
`USER.md`, `AGENTS.md`, `HEARTBEAT.md`, and `README.md` all come from
`deploy/workspace-template/` and can be edited per instance after seeding.
`BOOTSTRAP.md` is not part of the on-disk template — the runtime seeds it
from built-in defaults (`src/workspace/seeds/BOOTSTRAP.md`) on first boot of
a truly fresh workspace, and the agent clears it once onboarding completes.

The full 9-step wizard remains available via `lunarwing onboard`.

After a successful full or quick onboarding run, the wizard offers optional
background-service installation when the resolved identity is permitted:
- macOS: launchd
- Linux with systemd: user unit under `~/.config/systemd/user/`
- Linux with OpenRC: system service under `/etc/init.d/` (requires root; the
  wizard prints the exact `sudo` command when needed)

Every installer refuses a root daemon before writing service files unless
`LUNARWING_ALLOW_ROOT_SERVICE=1` is explicitly set. systemd and launchd run the
daemon as the invoking user, so run their installers as the intended service
account without `sudo`; a direct-root invocation is refused.

The wizard does not offer an installation that these checks would refuse.
Instead it prints one line that says no background service is offered, the
installer's reason, and the way out: run as the intended service account, or set
`LUNARWING_ALLOW_ROOT_SERVICE=1`. `lunarwing service install` reports the same
reason when run directly.

OpenRC installation derives the daemon's runtime user from `SUDO_USER`, then
`USER`, and resolves that account's actual primary group. Run the installer
through `sudo` from the intended non-root service account. A uid-0 runtime
identity or primary gid 0 requires the same explicit opt-in. Only that root
refusal is reported as "not offering"; an unknown service user or an
unresolvable primary group is a real error, and the wizard prints the lookup
error rather than skipping the service step silently.

What the wizard prints in place of an offer:

| Case | Line |
|---|---|
| The installer would refuse a root daemon: systemd or launchd run as root, or on OpenRC a runtime identity named `root`, with uid 0 or with primary gid 0, each without the opt-in | `Not offering to install a background service: <the installer's reason>` |
| The check itself failed: on OpenRC the service user does not exist or cannot be looked up, or its primary group cannot be resolved; `LUNARWING_SERVICE_MANAGER` holds an unsupported value; or the path of the running executable cannot be resolved for the OpenRC `sudo` hint | `Could not check whether a background service can be installed: <the error>` |
| The host has no supported service manager (a Linux host without systemd and without OpenRC, such as most containers), or the platform is neither macOS nor Linux | nothing |

On a host without a supported service manager there is nothing to offer, so
the wizard stays quiet and only writes a debug log line. `lunarwing service
install` and `lunarwing doctor` still report that case ("Could not detect a
supported Linux service manager…"). Setting `LUNARWING_SERVICE_MANAGER` on such
a host selects a manager and brings the offer back.

The watchdog installer follows the same service-manager split:

```bash
sudo scripts/install-lunarwing-watchdog.sh
```

- `systemd`: installs `lunarwing-watchdog.timer`
- `OpenRC`: installs `lunarwing-watchdog-openrc` plus either an hourly hook or
  a managed root `fcrontab` entry

On OpenRC, the default `auto` mode avoids interfering with an existing
`cronie`/`crond`/`dcron` hourly setup. It only falls back to `fcron` when no
cron-hourly daemon is already present. Override with:

```bash
sudo LUNARWING_WATCHDOG_SCHEDULER=fcron scripts/install-lunarwing-watchdog.sh
sudo LUNARWING_WATCHDOG_SCHEDULER=hourly scripts/install-lunarwing-watchdog.sh
```

For non-interactive prep, use:

```bash
scripts/setup-instance.sh --database postgres --database-url 'postgres://user:pass@host:5432/db' \
  --llm-base-url 'http://127.0.0.1:3002/v1'
```

Since WI#402 the script carries no built-in LLM endpoint default: `--llm-base-url`
is required, and a run without it exits with guidance before any file is written.

The setup script can also preseed the most common runtime identity and secrets
values:

```bash
scripts/setup-instance.sh \
  --base-dir /srv/lunarwing \
  --database postgres \
  --database-url 'postgres://user:pass@host:5432/db' \
  --llm-base-url 'http://127.0.0.1:3002/v1' \
  --agent-name lunarwing \
  --gateway-token 'replace-me-gateway-token' \
  --secrets-master-key '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'
```

What each option writes:
- `--agent-name` → `[agent].name` in `config.toml`
- `--gateway-token` → `GATEWAY_AUTH_TOKEN` in `.env`
- `--secrets-master-key` → `SECRETS_MASTER_KEY` in `.env`

Use the env-backed master key when you want secret-management helpers and the
encrypted secrets store to work without relying on the OS keychain. The value
must be a 64-character hex string.

On Linux/non-macOS, fresh onboarding now defaults to this env-backed mode and
writes `SECRETS_MASTER_KEY` to the selected instance `.env` automatically.
macOS retains the keychain-first behavior.

---

## The 9-Step Wizard

### Overview

```
Step 1: Database Connection
Step 2: Security (master key)
Step 3: Inference Provider          ← skipped if --skip-auth
Step 4: Model Selection
Step 5: Embeddings
Step 6: Channel Configuration
Step 7: Extensions (tools)
Step 8: Docker Sandbox
Step 9: Background Tasks (heartbeat)
       ↓
   save_and_summarize()
```

`--channels-only` mode runs only Step 6, skipping everything else.

On Linux, sandbox networking defaults to `proxy-enforced` in v2.2.0.0
(WI#537), including configs with only `[[sandbox.external_workers]]` and new
mt-admin tenant envs. The container keeps `--network none`; standard web access
passes only through the local Unix relay to the public-only, DNS-pinned default
allowlist documented in
[`NETWORK_SECURITY.md` §5](../NETWORK_SECURITY.md#5-sandbox-http-proxy). Other
platforms default to `none` because the relay is unsupported. Existing explicit
`none`, `proxy-enforced`, `tunnel`, or `proxy` env/DB/TOML settings retain
precedence, and mt-admin preserves them on re-render. Select `none` to disable
egress. The Linux default requires a local runtime and a Python-3-equipped
image; the managed sandbox image includes the full Python development suite.
Enforced mode installs no credential mappings. Legacy `proxy` remains advisory
and is never a default.

**Personal onboarding** happens conversationally during the user's first direct
interaction with the running assistant (not during the wizard). The
`## First-Run Bootstrap` block in `src/workspace/mod.rs` injects onboarding
instructions from `BOOTSTRAP.md` into direct/main system prompts on first run;
group and room prompts never receive the ritual. Once the agent writes a profile
via `memory_write` and deletes `BOOTSTRAP.md`, the block stops injecting.

Writing `context/profile.json` also refreshes USER.md: the generated summary
lands inside the delimited `profile-sync` section, which group prompts strip.
Routine prompts (for example `PROFILE_EVOLUTION_ROUTINE_PROMPT`) must not write
USER.md free-form summaries outside that section — the group-prompt filter only
recognizes delimited sections and the known whole-file generated formats
(WI#978).

---

### Step 1: Database Connection

**Module:** `wizard.rs` → `step_database()`

**Goal:** Select backend, establish connection, run migrations.

**Init delegation:** Backend-specific connection logic lives in `src/db/mod.rs`
(`connect_without_migrations()`), not in the wizard. The wizard calls
`test_database_connection()` which delegates to the db module factory. Feature-flag
branching (`#[cfg(feature = ...)]`) is confined to `src/db/mod.rs`. PostgreSQL
validation (version >= 15, pgvector) is handled by `validate_postgres()` in
`src/db/mod.rs`.

**Decision tree:**

```
Both features compiled?
├─ Yes → DATABASE_BACKEND env var set?
│  ├─ Yes → use that backend
│  └─ No  → interactive selection (PostgreSQL vs libSQL)
├─ Only postgres feature → prompt for DATABASE_URL, test connection
└─ Only libsql feature  → prompt for path, test connection
```

**PostgreSQL path:**
1. Check `DATABASE_URL` from env or settings
2. Test connection via `connect_without_migrations()` (validates version, pgvector)
3. Optionally run migrations

**libSQL path:**
1. Offer local path (default: `~/.lunarwing/lunarwing.db`)
2. Optional Turso cloud sync (URL + auth token) — only offered in builds with
   the non-default `libsql-remote-replica` cargo feature (WI#331); without
   the feature the prompt is skipped, and a Turso URL arriving via
   `LIBSQL_URL` fails the connection test closed (no silent local fallback)
3. `test_database_connection_libsql()` delegates to
   `LibSqlBackend::from_config_parts()`, sharing startup's validation. A URL
   without an auth token fails in every build before opening a local file;
   a token without a URL remains a local-only configuration. Remote-config
   errors warn that removing the URL can make an existing replica diverge.
4. Always run migrations (idempotent CREATE IF NOT EXISTS)

**Invariant:** After Step 1, `self.db` is `Some(Arc<dyn Database>)`.
This is required for settings persistence in `save_and_summarize()`.

---

### Step 2: Security (Master Key)

**Module:** `wizard.rs` → `step_security()`

**Goal:** Configure encryption for API tokens and secrets.

**Decision tree:**

```
SECRETS_MASTER_KEY env var set?
├─ Yes → use env var, done
└─ No  → try get_master_key() from OS keychain
   ├─ Ok(bytes) → cache in self.secrets_crypto, ask "use existing?"
   │  ├─ Yes → done (keychain)
   │  └─ No  → clear cache, fall through to options
   └─ Err   → fall through to options
              ├─ OS Keychain: generate + store + build SecretsCrypto
              ├─ Env variable: generate + print export command
              └─ Skip: disable secrets features
```

**CRITICAL CAVEAT: macOS Keychain Dialogs**

On macOS, `security_framework::get_generic_password()` can trigger TWO
system dialogs:
1. "Enter your password to unlock the keychain" (keychain locked)
2. "Allow lunarwing to access this keychain item" (per-app authorization)

This is OS-level behavior we cannot prevent. To minimize pain:

- **Use `get_master_key()` not `has_master_key()`** in step 2. Both call
  the same underlying API, but `get_master_key()` returns the key bytes
  so we can cache them. `has_master_key()` throws them away, forcing a
  second keychain access later.

- **Build `SecretsCrypto` eagerly.** When the keychain key is retrieved,
  immediately construct `SecretsCrypto` and store in `self.secrets_crypto`.
  Later calls to `init_secrets_context()` check this field first, avoiding
  redundant keychain probes.

- **Never probe the keychain in read-only commands** (e.g., `lunarwing status`).
  The status command reports "env not set (keychain may be configured)"
  rather than triggering system dialogs.

**Invariant:** After Step 2, `self.secrets_crypto` is `Some` if the user
chose Keychain or generated a new key. It may be `None` if the user chose
env-var mode or skipped secrets.

---

### Step 3: Inference Provider

**Module:** `wizard.rs` → `step_inference_provider()`

**Goal:** Choose LLM backend and authenticate.

**Providers:**

| Provider | Auth Method | Secret Name | Env Var |
|----------|-------------|-------------|---------|
| LunarWing Cloud Chat | Browser OAuth or session token | - | `LUNARWING_CLOUD_SESSION_TOKEN` |
| LunarWing Cloud API | API key | `llm_lunarwing_cloud_api_key` | `LUNARWING_CLOUD_API_KEY` |
| Anthropic | API key | `llm_anthropic_api_key` | `ANTHROPIC_API_KEY` |
| Ollama | None | - | - |
| OpenRouter | API key | `llm_openrouter_api_key` | `OPENROUTER_API_KEY` |
| OpenAI-compatible | Optional API key | `llm_compatible_api_key` | `LLM_API_KEY` |
| AWS Bedrock | AWS credentials (IAM, SSO, instance roles) | - | - |

**OpenRouter** is a standalone registry provider (`providers.json` id `"openrouter"`)
with its own secret name and env var. It is **not** stored as `openai_compatible`.

**OpenRouter** (`setup.kind = "api_key"` in `providers.json`):
- Standalone provider with base URL `https://openrouter.ai/api/v1`
- Delegates to `setup_api_key_provider()` with display name "OpenRouter"
- API key is required (`api_key_required: true`)
- Default model: `openai/gpt-4o`

**API-key providers** (`setup_api_key_provider`):
1. Check env var → if set, ask to reuse, persist to secrets store
2. Otherwise prompt for key entry via `secret_input()`
3. Store encrypted in secrets via `init_secrets_context()`
4. **Cache key in `self.llm_api_key`** for model fetching in Step 4
5. Preserve `selected_model` on a same-backend re-run; clear it only when
   switching to a different backend

**LunarWing Cloud** (`setup_lunarwing_cloud`):
- Calls `session_manager.ensure_authenticated()` which shows the auth menu:
  - Options 1-2 (GitHub/Google): browser OAuth → **LunarWing Cloud Chat** mode
    (Responses API at `private.lunarwing.org`, session token auth)
  - Option 4: LunarWing Cloud API key → **LunarWing Cloud API** mode
    (Chat Completions API at `lunarwing.org`, API key auth)
- **LunarWing Cloud Chat** path: session token saved to `~/.lunarwing/session.json`.
  Hosting providers can set `LUNARWING_CLOUD_SESSION_TOKEN` env var directly (takes
  precedence over file-based tokens).
- **LunarWing Cloud API** path: `LUNARWING_CLOUD_API_KEY` saved to `~/.lunarwing/.env`
  (bootstrap) and encrypted secrets store (`llm_lunarwing_cloud_api_key`).
  `LlmConfig::resolve()` auto-selects `ChatCompletions` mode when the
  API key is present.

**`self.llm_api_key` caching:** The wizard caches the API key as
`Option<SecretString>` so that Step 4 (model fetching) and Step 5
(embeddings) can use it without re-reading from the secrets store or
mutating environment variables.

---

### Step 4: Model Selection

**Module:** `wizard.rs` → `step_model_selection()`

**Goal:** Choose which model to use.

**Flow:**
1. If model already set → offer to keep it
2. Fetch models from provider API (5-second timeout)
3. On timeout or error → use static fallback list
4. Present list + "Custom model ID" escape hatch
5. Store in `self.settings.selected_model`

**Model fetchers pass the cached API key explicitly:**
```rust
let cached = self.llm_api_key.as_ref().map(|k| k.expose_secret().to_string());
let models = fetch_anthropic_models(cached.as_deref()).await;
```

This avoids mutating environment variables. The fetcher checks the explicit
key first, then falls back to the standard env var.

---

### Step 5: Embeddings

**Module:** `wizard.rs` → `step_embeddings()`

**Goal:** Configure semantic search for workspace memory.

**Flow:**
1. Ask "Enable semantic search?" (default: yes)
2. Detect available providers:
   - LunarWing Cloud: if backend is `lunarwing_cloud` OR valid session exists
   - OpenAI: if `OPENAI_API_KEY` is in env
3. If both available → let user choose
4. If only one → use it
5. If neither → disable embeddings

**Default model:** `text-embedding-3-small` (for both providers)

---

### Step 6: Channel Configuration

**Module:** `wizard.rs` → `step_channels()`, delegating to `channels.rs`

**Goal:** Enable input channels (TUI, HTTP, XMPP, etc.).

**Sub-steps:**

```
6a. Tunnel setup (if webhook channels needed)
6b. Discover WASM channels from ~/.lunarwing/channels/
6c. Build channel options: discovered + bundled + registry catalog
6d. Multi-select: CLI/TUI, HTTP, all available channels
6e. Install missing bundled channels (copy WASM binaries)
6f. Install missing registry channels (download artifacts, fallback to source build)
6g. Initialize SecretsContext (for token storage)
6h. Setup HTTP webhook (if selected)
6i. Setup each WASM channel (secrets, setup fields, owner binding)
```

**Channel sources** (priority order for installation):
1. Already installed in `~/.lunarwing/channels/`
2. Bundled channels (pre-compiled in `channels-src/`)
3. Registry channels (`registry/channels/*.json`, download-first with source fallback)

**Tunnel setup** (`setup_tunnel`):
- Options: NetBird Reverse Proxy, custom command, static HTTPS URL
- Validates HTTPS requirement
- Managed provider config is stored in `self.settings.tunnel`; runtime URL is populated after launch
- NetBird assumes an operator-enrolled peer and never stores setup keys or runs `netbird up/down`
- Self-hosted NetBird requirements are documented in `docs/guides/NETBIRD_TUNNEL.md`
- Managed Cloudflare, ngrok, and Tailscale providers were removed; migration and credential cleanup are documented in `docs/guides/TUNNEL_PROVIDER_MIGRATION.md`

**WASM channel setup** (`setup_wasm_channel`):
- Reads `capabilities.json` for `setup.required_secrets`
- Reads `capabilities.json` for `setup.required_fields`
- For each secret: check existing, prompt or auto-generate, validate regex
- For each field: prompt for the value, validate required/non-empty rules,
  and persist as members of the single `extensions.<channel>.setup_fields` object.
  For Multica, save both `multica_url` and `workspace_id` for hot activation.
  The bundled channel can fill missing fields from the tenant's `MULTICA_URL`
  and `MULTICA_WORKSPACE_ID` at startup only. Saved fields take precedence.
- A field's declared `setting_path` is written only when it is permitted for the
  **installed** channel name (`extensions.<installed-name>.*` or an approved
  global setting), matching the read policy used at startup and hot activation
  (`extensions::setup_setting_policy`). A path outside that namespace is never
  read and never written; the missing-field diagnostic says the declaration
  needs correcting instead of naming it as an input (WI#1207).
- Save each secret via `SecretsContext`
- Returns `restart_required` if any configured field declares it
- Before startup or hot activation, the host also validates the resolved config
  against every non-optional field. Null, blank, and absent values are rejected
  before `start()`; the named failure appears in extension status and the
  gateway's separate `channel_config_errors` map instead of leaving the channel
  apparently active. Config errors do not mark runtime `channel_health`
  unhealthy or trigger watchdog restarts. Runtime/guest startup details remain
  in daemon logs; health and listings show only `channel failed to start; see
  daemon logs` for those failures.

**Bridge-backed WASM channels**:
- A WASM channel can act as a local adapter instead of owning the protocol
  session directly
- XMPP now uses this model: `xmpp.wasm` is installed like other channels, and
  it talks to a user-run local `xmpp-bridge` process over loopback HTTP
- Set `LUNARWING_OMEMO_KEX_POLICY` in the bridge process environment. For
  managed tenants mt-admin preserves an explicit policy in `xmpp-bridge.env`
  across re-renders. See [OMEMO key-establishment policy](../../bridges/xmpp-bridge/README.md#omemo-key-establishment-policy).
- Channel setup fields are used for non-secret bridge/runtime config such as
  `bridge_url`, `xmpp_jid`, policy flags, and persistence directories
- A no-database install cannot persist the native-XMPP migration's `XMPP_JID`
  value as `extensions.xmpp.setup_fields`. Such an install must provide a
  settings store; otherwise installable-XMPP validation rejects startup and
  names `xmpp_jid` instead of silently starting with incomplete config.

**XMPP special case** (`setup_xmpp`):
- Validates bot token via XMPP `getMe` API
- Owner binding: polls `getUpdates` for 120s to capture sender's user ID
- Optional webhook secret generation

**SecretsContext creation** (`init_secrets_context`):
1. Check `self.secrets_crypto` (set in Step 2) → use if available
2. Else try `SECRETS_MASTER_KEY` env var
3. Else try `get_master_key()` from keychain (only in `channels_only` mode)
4. Create secrets store using `self.db` (`Arc<dyn Database>`)

---

### Step 7: Extensions (Tools)

**Module:** `wizard.rs` → `step_extensions()`

**Goal:** Install WASM tools from the extension registry.

**Flow:**
1. Load `RegistryCatalog` from `registry/` directory
2. If registry not found, print info and skip
3. List all tool manifests from the catalog
4. Discover already-installed tools in `~/.lunarwing/tools/`
5. Multi-select: show all registry tools with display name, auth method,
   and description. Pre-check tools tagged `"default"` and already installed.
6. For each selected tool not yet installed, install via
   `RegistryInstaller::install_with_source_fallback()` (download-first,
   fallback to source build)
7. Print consolidated auth hints (deduplicated by provider, e.g. one hint
   for all Google tools sharing `google_oauth_token`)

**Registry lookup** (`load_registry_catalog`):
Searches for `registry/` directory in order:
1. Current working directory
2. Next to the executable
3. `CARGO_MANIFEST_DIR` (compile-time, dev builds)

---

### Step 8: Heartbeat

**Module:** `wizard.rs` → `step_heartbeat()`

**Goal:** Configure periodic background execution.

**Flow:**
1. Ask "Enable heartbeat?" (default: no)
2. If yes: interval in minutes (default: 30), notification channel
3. Store in `self.settings.heartbeat`

---

## Settings Persistence

### Two-Layer Architecture

Settings are persisted in two places:

**Layer 1: `~/.lunarwing/.env`** (bootstrap vars)

Contains only the settings needed BEFORE database connection. Written by
`save_bootstrap_env()` in `bootstrap.rs`.

```env
DATABASE_BACKEND="libsql"
LIBSQL_PATH="/Users/name/.lunarwing/lunarwing.db"
SECRETS_MASTER_KEY="..."   # only if env key source selected
ONBOARD_COMPLETED="true"
```

Or for PostgreSQL:
```env
DATABASE_BACKEND="postgres"
DATABASE_URL="postgres://user:pass@localhost/lunarwing"
SECRETS_MASTER_KEY="..."
ONBOARD_COMPLETED="true"
```

**Why separate?** Chicken-and-egg: you need `DATABASE_BACKEND` to know
which database to connect to, and `SECRETS_MASTER_KEY` to decrypt the
secrets store — neither can be stored in the database. LLM settings
(`LLM_BACKEND`, base URLs, model names) are persisted to the DB via
`persist_settings()` and loaded after connection. API keys are stored
encrypted in the secrets DB.

**Layer 2: Database settings table** (everything else)

All other settings are stored as key-value pairs in the `settings` table,
keyed by `(user_id, key)`. Written by `set_all_settings()`.

`lunarwing config list|get|set|reset` (and `init`) read and write the same
`user_id` scope the daemon reads: the owner id resolved by
`Config::from_env()` (`LUNARWING_OWNER_ID` > `settings.owner_id` >
`default`). On a tenant that is the tenant id, so the rows the CLI touches
are the rows the daemon loads. Each command names the scope it used.

Settings are serialized via `Settings::to_db_map()` as dotted paths:
```
database_backend = "libsql"
llm_backend = "lunarwing_cloud"
selected_model = "anthropic/claude-sonnet-4-5"
embeddings.enabled = "true"
embeddings.provider = "lunarwing_cloud"
channels.http_enabled = "true"
heartbeat.enabled = "true"
heartbeat.interval_secs = "300"
```

### Incremental Persistence

Settings are persisted **after every successful step**, not just at the end.
This prevents data loss if a later step fails (e.g., the user enters an
API key in step 3 but step 5 crashes — they won't need to re-enter it).

**`persist_after_step()`** is called after each step in `run()` and:
1. Writes bootstrap vars to `~/.lunarwing/.env` via `write_bootstrap_env()`
2. Writes all current settings to the database via `persist_settings()`
3. Silently ignores errors (e.g., if called before Step 1 establishes a DB)

**`try_load_existing_settings()`** is called after Step 1 establishes a
database connection. It loads any previously saved settings from the
database using `get_all_settings("default")` → `Settings::from_db_map()`
→ `merge_from()`. This recovers progress from prior partial wizard runs.

**Ordering after Step 1 is critical:**

```
step_database()                        → sets DB fields in self.settings
let step1 = self.settings.clone()      → snapshot Step 1 choices
try_load_existing_settings()           → merge DB values into self.settings
self.settings.merge_from(&step1)       → re-apply Step 1 (fresh wins over stale)
persist_after_step()                   → save merged state
```

This ordering ensures:
- Prior progress (steps 2-7 from a previous partial run) is recovered
- Fresh Step 1 choices override stale DB values (not the reverse)
- The first DB persist doesn't clobber prior settings with defaults

### save_and_summarize()

Final step of the wizard:

```
1. Mark onboard_completed = true
2. Call persist_settings() for final write (idempotent — ensures
   onboard_completed flag is saved)
3. Call write_bootstrap_env() for final .env write (idempotent)
4. Print configuration summary
```

Bootstrap vars written to `~/.lunarwing/.env` (only true chicken-and-egg vars
that are needed before the DB is connected):
- `DATABASE_BACKEND` (always)
- `DATABASE_URL` (if postgres)
- `LIBSQL_PATH` (if libsql)
- `LIBSQL_URL` (if turso sync — only offered/tested in builds with the
  non-default `libsql-remote-replica` cargo feature; WI#331)
- `SECRETS_MASTER_KEY` (if env key source selected in Step 2)
- `ONBOARD_COMPLETED` (always, "true")
- Signal channel vars: `SIGNAL_HTTP_URL`, `SIGNAL_ACCOUNT`, etc. (channel init
  may precede DB)

LLM settings (`LLM_BACKEND`, `LLM_BASE_URL`, model, API keys) are persisted
to the DB via `persist_settings()` and loaded by `Config::from_db_with_toml()`
after connection. API keys are stored encrypted in the secrets DB and injected
via `inject_llm_keys_from_secrets()`.

**Invariant:** Both Layer 1 and Layer 2 must be written. If the database
write fails, the wizard returns an error and the `.env` file is not written.

### Legacy Migration

`bootstrap.rs` handles one-time upgrades from older config formats:
- `bootstrap.json` → extracts `DATABASE_URL`, writes `.env`, renames to `.migrated`
- `settings.json` → migrated to database via `migrate_disk_to_db()`

---

## Settings Struct

**Module:** `settings.rs`

```rust
pub struct Settings {
    // Meta
    pub onboard_completed: bool,

    // Step 1: Database
    pub database_backend: Option<String>,    // "postgres" | "libsql"
    pub database_url: Option<String>,
    pub libsql_path: Option<String>,
    pub libsql_url: Option<String>,

    // Step 2: Security
    pub secrets_master_key_source: KeySource, // Keychain | Env | None

    // Step 3: Inference
    pub llm_backend: Option<String>,         // "lunarwing_cloud" | "ollama" | "openai_compatible"
    pub ollama_base_url: Option<String>,
    pub openai_compatible_base_url: Option<String>,

    // Step 4: Model
    pub selected_model: Option<String>,

    // Step 5: Embeddings
    pub embeddings: EmbeddingsSettings,      // enabled, provider, model

    // Step 6: Channels
    pub tunnel: TunnelSettings,              // provider, public_url, provider options
    pub channels: ChannelSettings,           // http config, xmpp owner, etc.

    // Step 7: Heartbeat
    pub heartbeat: HeartbeatSettings,        // enabled, interval, notify

    // Advanced (not in wizard, set via `lunarwing config set`)
    pub agent: AgentSettings,
    pub wasm: WasmSettings,
    pub sandbox: SandboxSettings,
    pub safety: SafetySettings,
    pub builder: BuilderSettings,
}
```

**KeySource enum:** `Keychain | Env | None`

---

## Secrets Flow

### SecretsContext

Thin wrapper for setup-time secret operations:

```rust
pub struct SecretsContext {
    store: Arc<dyn SecretsStore>,
    user_id: String,
}
```

Created by `init_secrets_context()` which:
1. Gets `SecretsCrypto` from `self.secrets_crypto` or loads from keychain/env
2. Creates the appropriate backend store:
   - If both features compiled: respects `self.settings.database_backend`
   - Tries selected backend first, falls back to the other
3. Returns `SecretsContext` wrapping the store

### Secret Storage

Secrets are encrypted with AES-256-GCM using the master key, then stored
in the database `secrets` table. The wizard writes secrets like:

```
xmpp_password    → encrypted bot token
xmpp_webhook_secret → encrypted webhook HMAC secret
llm_anthropic_api_key → encrypted API key
```

---

## Prompt Utilities

**Module:** `prompts.rs`

| Function | Description |
|----------|-------------|
| `select_one(label, options)` | Numbered single-choice menu |
| `select_many(label, options, defaults)` | Checkbox multi-select (raw terminal mode) |
| `input(label)` | Single line text input |
| `optional_input(label, hint)` | Text input that can be empty |
| `secret_input(label)` | Hidden input (shows `*` per char), returns `SecretString` |
| `confirm(label, default)` | `[Y/n]` or `[y/N]` prompt |
| `print_header(text)` | Bold section header with underline |
| `print_step(n, total, text)` | `[1/7] Step Name` |
| `print_success(text)` | Green `✓` prefix (ANSI color), message in default color |
| `print_error(text)` | Red `✗` prefix (ANSI color), message in default color |
| `print_info(text)` | Blue `ℹ` prefix (ANSI color), message in default color |

`select_many` uses `crossterm` raw mode for arrow key navigation.
Must properly restore terminal state on all exit paths.

---

## Platform Caveats

### macOS Keychain

- `get_generic_password()` triggers system dialogs (unlock + authorize)
- Two dialogs per call is normal, not a bug
- Cache the result after first access to avoid repeat prompts
- Never probe keychain in read-only commands (`status`, `--help`)
- Service name: `"lunarwing"`, account: `"master_key"`

### Linux Secret Service

- Uses GNOME Keyring or KWallet via `secret-service` crate (v6, which carries
  `zbus` 6 — the RUSTSEC-2026-0724 patched line, WI#1282)
- May need `gnome-keyring` daemon running
- Collection unlock may prompt for password

### Remote Server Authentication

On remote/VPS servers, the browser-based OAuth flow for LunarWing Cloud may not
work because `http://127.0.0.1:9876` is unreachable from the user's
local browser.

**Solutions:**

1. **LunarWing Cloud API key (option 4 in auth menu):** Get an API key
   from `https://lunarwing.org` and paste it into the terminal. No
   local listener is needed. The key is saved to `~/.lunarwing/.env`
   and the encrypted secrets store. Uses the OpenAI-compatible
   ChatCompletions API mode.

2. **Custom callback URL:** Set `LUNARWING_OAUTH_CALLBACK_URL` to a
   publicly accessible URL (legacy `IRONCLAW_OAUTH_CALLBACK_URL` still works),
   for example via SSH tunnel or reverse proxy, that
   forwards to port 9876 on the server:
   ```bash
   export LUNARWING_OAUTH_CALLBACK_URL=https://myserver.example.com:9876
   ```

The `callback_url()` function in `oauth_defaults.rs` checks this env var
and falls back to `http://127.0.0.1:{OAUTH_CALLBACK_PORT}`.

### URL Passwords

- `#` is common in URL-encoded passwords (`%23` decoded)
- `.env` values must be double-quoted to preserve `#`
- Display masked: `postgres://user:****@host/db`

### XMPP API

- Bot token format: `123456:ABC-DEF...`
- Token goes in URL path: `https://xmpp.example.test/bot{TOKEN}/method`
- Webhook secret header: `X-XMPP-Bot-Api-Secret-Token`
- Owner binding polls `getUpdates` (must delete webhook first)

---

## Optional Local Audio Transcription

Interactive setup does not enable LunarVoice. Multi-tenant provisioning reserves
`voice_service`/`voice_health` ports, but production lifecycle is explicit:

```bash
# Copy model-manifest.example.json and replace hashes from a trusted source.
sudo ic/scripts/lunarwing-mt-admin.sh install-voice <tenant> \
  --model-manifest /secure/path/model-manifest.json
sudo ic/scripts/lunarwing-mt-admin.sh configure-voice <tenant> \
  --stt-engine whisper --stt-model whisper-tiny --enable-vad --enable-tts
sudo ic/scripts/lunarwing-mt-admin.sh activate-voice <tenant>
```

`install-voice` installs the shared image, optional SHA-256-verified models, and
a mode-`0600` tenant configuration without starting anything. `configure-voice`
validates managed values and reconciles an active sidecar transactionally.
`activate-voice` requires verified, non-symlinked STT artifacts, starts the
sidecar through the detected systemd-user/OpenRC path, requires both `/health`
and `/ready`, and then restarts the LunarWing daemon if it is running. A failed
activation restores the previous transcription provider and removes the failed
runtime. The legacy `enable-voice` name is an alias.

`deactivate-voice` stops and deregisters the sidecar and restores the
`TRANSCRIPTION_ENABLED`, `TRANSCRIPTION_PROVIDER`, and `TRANSCRIPTION_MODEL`
values captured before activation. `remove-voice` additionally deletes the
tenant container, unit, protected `voice.env`, and daemon-side voice credentials;
shared verified models and the image remain for other tenants. See
`projects/voice-sidecar/README.md` for the complete config surface and
operational checks.

Relevant bootstrap environment:

| Variable | Purpose |
|----------|---------|
| `TRANSCRIPTION_ENABLED` | Enables existing inbound audio middleware |
| `TRANSCRIPTION_PROVIDER` | Set to `lunarvoice` while the local sidecar is active |
| `TRANSCRIPTION_MODEL` | Loaded sidecar model name, default `whisper-tiny` |
| `VOICE_SERVICE_URL` | Loopback API URL from the tenant ports registry |
| `VOICE_AUTH_TOKEN` | Dedicated per-tenant bearer token; never log or expose it |

---

## Testing

Tests live in `mod tests {}` at the bottom of each file.

**What to test when modifying setup:**

- Settings round-trip: `to_db_map()` then `from_db_map()` preserves values
- Bootstrap `.env`: dotenvy can parse what `save_bootstrap_env()` writes
- Model fetchers: static fallback works when API is unreachable
- Channel discovery: handles missing dir, invalid JSON, deduplication
- Prompt functions: not tested (interactive I/O), but ensure error paths
  don't panic

**Run setup tests:**
```bash
cargo test --lib -- setup
cargo test --lib -- bootstrap
```

---

## Modification Checklist

When changing the onboarding flow:

1. Update this README first with the intended behavior change
2. If adding a new wizard step:
   - Add to the step enum in `run()`, adjust `total_steps`
   - Add corresponding settings fields to `Settings`
   - Add `to_db_map` / `from_db_map` serialization
   - If the setting is needed before DB connection, add to `save_bootstrap_env()`
3. If adding a new provider or channel:
   - Add to the selection menu in the appropriate step
   - Add authentication flow (API key or OAuth)
   - Add model fetcher with static fallback + 5s timeout
4. If touching keychain:
   - Cache the result, never call `get_master_key()` twice
   - Test on macOS (dialog behavior differs from Linux)
5. If touching secrets:
   - Ensure `init_secrets_context()` respects the selected database backend
   - Test with both postgres and libsql features
6. Run the full shipping checklist:
   ```bash
   cargo fmt
   cargo clippy --all --benches --tests --examples --all-features -- -D warnings
   cargo test --lib -- setup bootstrap
   ```
7. Test a fresh onboarding: `rm -rf ~/.lunarwing && cargo run`
