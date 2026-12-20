# Multi-tenant external-worker configuration

> **Status: PARTIAL (2026-12-20, `39fac98a1`).** Token persistence is fixed
> in source and round-trip tests. Generated routes can still include
> unselected Pebble and OpenCode workers at this revision
> ([WI#1257](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1257)).
> Authentication after a live daemon restart remains unverified.
>
> **Severity: Low.** Check worker selection and live authentication separately.

This tracks the current config round-trip finding. Historical Nanocode config
coverage moved to `history/MISSING-CONFIG-FOR-NANOCODE.md` after retirement.

Since v2.0.8.0 `ic/scripts/lunarwing-mt-admin.sh` is a thin composition root
that sources the numbered modules under `ic/scripts/mt-admin-lib/`; the
provisioning references below name the owning module.

## 1. Provisioning-time generation

**Status: PARTIAL.** The missing-route problem is fixed. The selection
mismatch documented in [WI#1257](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1257)
is present in this snapshot even though the tracker item has since closed.

`add-tenant` records worker selection in the ports registry
(`04-tenant-lifecycle.sh:600-603`, `03-ports-registry.sh:929`). Both
`add-tenant` (`04-tenant-lifecycle.sh:643-652`) and `patch-env`
(`06-env-generation.sh:3533-3542`) call `ensure_external_worker_config` for
Pebble, OpenCode, Kimi, OpenCode 2 and LunarDepth.

The writer checks `tenant_worker_enabled` only for Kimi, OpenCode 2 and
LunarDepth (`09-worker-config.sh:1178-1205`). A reserved port can therefore
produce a Pebble or OpenCode v1 route even when selection is off. The start
path checks the registry (`00-common.sh:841-846`, `04-tenant-lifecycle.sh:1567-1592`).
`ic/scripts/lunarwing-mt-admin.sh status <tenant>` reports selection
mismatches (`04-tenant-lifecycle.sh:2666-2669`, `09-worker-config.sh:378-410`).
A TOML block alone does not establish that a worker was started.

Example generated OpenCode v1 block (`09-worker-config.sh:1283-1295`;
default timeout in `ic/scripts/lunarwing-mt-admin.sh:123`):

```toml
[[sandbox.external_workers]]
name = "opencode"
url = "ws://127.0.0.1:<opencode_wss>/ws/agent"
auth_token = "<scoped WORKER_AUTH_TOKEN>"
timeout_ms = 3600000
supports_credentials = false
```

`resolve_worker_auth_token` prefers the tenant's scoped `WORKER_AUTH_TOKEN`.
If missing, it tries to generate and persist one. Only if provisioning fails
does it warn and fall back to `GATEWAY_AUTH_TOKEN`. Unsafe reads or an empty
fallback fail (`09-worker-config.sh:879-915`). The daemon route and worker
`AGENT_AUTH_TOKEN` use the same resolver. Existing routes also go through
credential migration (`:1231-1254`). The `supports_credentials` flag controls
per-task credential grants independently of bridge authentication
(`ic/src/tools/builtin/job.rs:475-482,1379`).

## 2. Auth-token loss on settings rewrites

**Status: FIXED in source and unit tests (live runtime re-check not yet run).**

`ExternalWorkerSettings.auth_token` is `Option<SecretString>` with
`#[serde(default, skip_serializing)]` (`ic/src/settings.rs:905-906`). The
settings writer previously serialized the whole struct and dropped the token.
Since commit `6904394` (2026-07-31), `Settings::save_toml` calls
`reinject_external_worker_tokens` before writing (`settings.rs:1418-1421`), which
re-inserts worker-level and endpoint-level `auth_token` values from the
in-memory settings into the serialized TOML tree (`settings.rs:1465-1538`).
Full-TOML writers such as `/model` (`ic/src/agent/commands.rs:980,991`),
profile persistence (`ic/src/tools/builtin/memory.rs:897`), CLI model
changes (`ic/src/cli/models.rs:143`), and `config init`
(`ic/src/cli/config.rs:283`) therefore no longer strip worker tokens, and
`ExternalWorkerConfig::resolve_from_settings` receives the token after reload
(`ic/src/config/sandbox.rs:845-877`).

`Settings::merge_from` also restores skipped worker and endpoint tokens after
its JSON merge, falling back to the base secrets when the overlay omits them
(`ic/src/settings.rs:1545-1602`), so in-memory configuration merges are covered
as well.

Round-trip tests now exist:
`toml_save_preserves_external_worker_auth_tokens`,
`toml_save_preserves_external_worker_endpoint_auth_tokens`, and
`toml_save_keeps_absent_external_worker_tokens_absent`
(`ic/src/settings.rs:2067-2173`), plus merge coverage at `:2175-2248`.

Before archiving, verify that the generated routes match the registry and
that a selected worker accepts an authenticated request after a settings
rewrite and daemon restart.

## Verification record

The August 2026 passes checked the writer and settings paths. On 2026-12-20
(`39fac98a1`), three harnesses under `ic/scripts/tests/` passed:

- `test-add-tenant-env-flags.sh:2061-2076` checked scoped-token resolution
  and provisioning.
- `test-worker-credential-capability.sh:13,27-40` checked the OpenCode grant
  flag with selection forced on.
- `test-mt-admin-worker-readiness.sh:273-274` checked mismatch reporting.

In a separate temporary fixture with all five workers unselected and ports
reserved, `ensure_external_worker_config` wrote only Pebble and OpenCode v1
routes. `worker_config_consistency` flagged both. The OpenCode block matched
the example above with fixture values substituted. No live daemon restart
or worker connection was attempted.
