# WeeChat Services for Multi-Tenant Deployments

How WeeChat IRC access is managed as init services in LunarWing multi-tenant deployments. Each tenant runs a WeeChat instance in a tmux session plus a Python WebSocket adapter that bridges WeeChat's relay API to an HTTP endpoint polled by the LunarWing WASM channel.

For general multi-tenant setup, see [`MULTITENANCY-PRODUCTION.md`](MULTITENANCY-PRODUCTION.md).

## Architecture

```
WASM channel (poll) ──GET──► ws_adapter.py (port base+9)
                              │
                              ▼
                          WebSocket
                              │
                              ▼
                         WeeChat relay (port base+5, 127.0.0.1)

WASM channel (send) ──POST──► WeeChat relay (direct)
```

Three components participate when WeeChat is enabled (the default):

| Component | Process | Description |
|-----------|---------|-------------|
| WeeChat | `weechat` in tmux | IRC client, runs relay API on `127.0.0.1:<base+5>` |
| WS adapter | `ws_adapter.py` | Bridges WeeChat's WebSocket relay to a local HTTP API |
| WASM channel | `weechat_relay_channel` | Polls the adapter every 3s; sends directly to the relay |

The adapter script lives at `lunarwing_weechat_wss/weechat_relay/ws_adapter.py` in the source repo.

## Service Dependency Chain

```text
lunarwing-weechat-<name> → lunarwing-weechat-adapter-<name>
                                      ↓
                              lunarwing-<name>
```

The adapter has a hard dependency on the WeeChat backend. The main daemon is
ordered after and wants both services when `enable_weechat=true`, but they remain
optional sidecars: a failed WeeChat start does not become a hard daemon
requirement. mt-admin renders the corresponding systemd `Requires=`/`After=` or
OpenRC `need`/`before` relationships.

## Port Allocation

WeeChat uses two ports from each tenant's 10-port block (allocated from `/etc/lunarwing/ports.json`):

| Offset | Port name | Service |
|--------|-----------|---------|
| +5 | `weechat` | WeeChat relay API |
| +9 | `weechat_adapter` | WS adapter HTTP endpoint |

Example: a tenant with base port `10050` gets WeeChat relay on `10055` and adapter on `10059`.

Both ports bind to `127.0.0.1` only.

## Environment Variables

The following are written to `lunarwing.env` by the MT admin script:

| Variable | Value | Consumed by | Description |
|----------|-------|-------------|-------------|
| `RELAY_URL` | `http://127.0.0.1:<base+5>` | adapter **+ WASM channel** | WeeChat relay endpoint |
| `WS_ADAPTER_URL` | `http://127.0.0.1:<base+9>` | WASM channel | Full adapter URL the in-process WASM channel polls |
| `RELAY_PASSWORD` | auto-generated 32-char token | adapter + WeeChat **+ WASM channel** | Shared secret; the WASM authenticates to the adapter with it |
| `ADAPTER_PORT` | `<base+9>` | adapter | Bare HTTP port the standalone adapter listens on |
| `WEECHAT_ADAPTER_PORT` | `<base+9>` | adapter | Alias of `ADAPTER_PORT` |

`RELAY_PASSWORD` is generated per tenant during `add-tenant` and must match the password configured inside WeeChat (see [WeeChat Relay Setup](#weechat-relay-setup)). On fresh tenants the automatic bootstrap writes the password as the literal `${env:RELAY_PASSWORD}` expression into `relay.conf` and provides the resolved value through a dedicated `env/weechat.env` file (mode `0600`).

> **Per-tenant ports & the in-process WASM channel.** The LunarWing daemon
> (which hosts the WeeChat WASM channel in-process) sources `relay_url`,
> `ws_adapter_url`, and `relay_password` from `RELAY_URL`, `WS_ADAPTER_URL`, and
> `RELAY_PASSWORD` at startup. A non-empty managed `RELAY_PASSWORD` takes
> precedence over `weechat_relay_password` in the per-owner secrets store, so
> `rotate-relay-password` cannot leave the WASM channel using the previous
> password after WeeChat and the adapter restart. The store remains the fallback
> for deployments without the managed environment variable. Without the URL
> variables the channel falls back to the hardcoded `:9001`/`:6681` defaults and
> silently fails for every tenant whose ports differ. See the archived
> `WEECHAT-MULTITENANT-PORT-BUG.md` in `docs/internal/history/archive/ops/`.
> Existing tenants need `WS_ADAPTER_URL` backfilled — run `mt-admin patch-env <name>`.

## Generated Service Units

### Systemd (user-level)

Units are installed to `~/.config/systemd/user/` per tenant.

**`lunarwing-weechat-<name>.service`**

```ini
[Unit]
Description=WeeChat IRC client (<name>)
After=network.target

[Service]
Type=forking
ExecStart=/usr/bin/tmux -L weechat-<name> new-session -d -s weechat '<repo>/ic/scripts/lunarwing-weechat-start.sh --weechat-bin /usr/bin/weechat --weechat-home /home/<name>/.config/weechat'
ExecStop=<repo>/ic/scripts/lunarwing-weechat-stop.sh --weechat-home /home/<name>/.config/weechat --tmux-socket weechat-<name> --session weechat
TimeoutStopSec=30
EnvironmentFile=<env_dir>/weechat.env
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

Uses `Type=forking` because tmux daemonizes after creating the session.

`ExecStop` writes the exact FIFO record `*/upgrade -quit`, causing WeeChat to
save open buffers, lines, connections, and session state into `*.upgrade` files.
The stop helper ignores FIFOs outside the target tmux pane's live process tree
and bounds the write so an unread pipe cannot hang shutdown. Missing FIFO,
failed write, or a graceful-exit timeout falls back to `tmux kill-session`;
failure to terminate the session is reported as an error. `TimeoutStopSec=30`
bounds the whole stop path.

`ExecStart` runs `lunarwing-weechat-start.sh`. It adds WeeChat's `--upgrade`
flag when `weechat.upgrade` exists, consuming the saved session and reopening
its buffers. With no saved session, it starts normally. This startup half is
required: `/upgrade -quit` alone only writes state for a later `--upgrade` run.

Automatic bootstrap sets `weechat.look.save_layout_on_exit buffers`, preserving
buffer ordering as a fallback. Layout saving alone does not reopen buffers or
restore their lines.

Existing tenants must run `lunarwing-mt-admin.sh render-units <name>` after
upgrading, before relying on `restart-tenant`, so installed units reference both
helpers.

**`lunarwing-weechat-adapter-<name>.service`**

```ini
[Unit]
Description=LunarWing WeeChat WS adapter (<name>)
After=network.target lunarwing-weechat-<name>.service
Requires=lunarwing-weechat-<name>.service
PartOf=lunarwing-<name>.service

[Service]
Type=simple
WorkingDirectory=<repo>/lunarwing_weechat_wss/weechat_relay
EnvironmentFile=<env_dir>/lunarwing.env
ExecStart=/usr/bin/python3 <repo>/lunarwing_weechat_wss/weechat_relay/ws_adapter.py
Restart=on-failure
RestartSec=5
NoNewPrivileges=true

[Install]
WantedBy=default.target
```

The `PartOf=lunarwing-<name>.service` means stopping the main daemon also stops the adapter.

**Main daemon unit** (`lunarwing-<name>.service`) includes WeeChat services in its dependency list:

```ini
After=... lunarwing-weechat-<name>.service lunarwing-weechat-adapter-<name>.service
Wants=... lunarwing-weechat-<name>.service lunarwing-weechat-adapter-<name>.service
```

### OpenRC (system-level)

Init scripts are installed to `/etc/init.d/` with conf.d files in `/etc/conf.d/`.

**`/etc/init.d/lunarwing-weechat-<name>`**

Runs WeeChat in a tmux session via `start-stop-daemon`. The `start()` function
loads `env/weechat.env` (containing only `RELAY_PASSWORD`) after dropping
privileges, then runs `lunarwing-weechat-start.sh` so saved upgrade state is
restored. `stop()` runs `lunarwing-weechat-stop.sh` under the tenant UID, which
can access the UID-scoped tmux socket and FIFO. Its bounded graceful path and
destructive fallback match systemd behavior. Configurable via conf.d variables:
`weechat_user`, `weechat_group`, `weechat_home`, `weechat_env_file`,
`weechat_start_helper`, and `weechat_stop_helper`.

Dependency wiring:

```
depend() {
    need net
    use dns
    after firewall
    before lunarwing-weechat-adapter-<name> lunarwing-<name>
}
```

**`/etc/init.d/lunarwing-weechat-adapter-<name>`**

Uses `supervise-daemon` with automatic respawn (`respawn_delay=5`, `respawn_max=5`, `respawn_period=60`). Reads env from the tenant's `lunarwing.env`. Logs to `<log_dir>/weechat-adapter.log` and `<log_dir>/weechat-adapter.err`.

Dependency wiring:

```
depend() {
    need net lunarwing-weechat-<name>
    use dns
    after firewall lunarwing-weechat-<name>
    before lunarwing-<name>
}
```

**Conf.d for the main daemon** (`/etc/conf.d/lunarwing-<name>`) always includes
the XMPP bridge and conditionally includes enabled sidecars:

```text
lunarwing_rc_need="xmpp-bridge-<name> [proxy when enabled] [weechat + adapter when enabled] [darkirc adapter when enabled]"
```

The generated value contains real unit names, not the bracketed annotations
above.

## WeeChat Relay Setup

### Automatic bootstrap (fresh tenants)

During `add-tenant`, after tenant environment files are written but before service rendering and startup, the MT admin script attempts a one-shot WeeChat relay bootstrap. This generates a complete relay configuration by invoking the `weechat` binary as the tenant user with a minimal, secret-safe command sequence:

```bash
--run-command '/set relay.network.password "\${env:RELAY_PASSWORD}"'
--run-command '/set relay.network.allow_empty_password off'
--run-command '/set relay.network.ipv6 off'
--run-command '/set relay.network.bind_address "127.0.0.1"'
--run-command '/relay add api <registry_weechat_port>'
--run-command '/save'
--run-command '/quit'
```

Key properties of the automatic bootstrap:

- **Secret-safe:** The relay password is stored as the literal expression `${env:RELAY_PASSWORD}` in `relay.conf`. The resolved password is passed only via environment inheritance — never as a positional argument, in a command string, in a systemd unit value, in log output, or in the generated WeeChat configuration.
- **Loopback-only:** IPv6 relay mode is disabled before binding to `127.0.0.1`, avoiding WeeChat's invalid-IPv6-bind rejection without widening the listener.
- **Preserve-and-fail:** If the target `~/.config/weechat` directory already contains any content, the bootstrap fails without modifying the existing configuration. The explicit recovery command also refuses to overwrite existing content.
- **Non-fatal:** If the automatic bootstrap fails for any reason, base tenant provisioning continues. A prominent warning is printed showing the exact recovery command.
- **Dedicated minimal env:** The WeeChat process receives only `RELAY_PASSWORD` through a dedicated, tenant-owned `env/weechat.env` file (mode `0600`). The full tenant `lunarwing.env` is never loaded into the WeeChat process, preventing unrelated DB, LLM, XMPP, and gateway secrets from being exposed.

When bootstrap succeeds, a fresh tenant receives a working relay without manual interaction; otherwise use the printed recovery command.

### Disabling relay bootstrap: `--no-weechat-bootstrap`

By default, `add-tenant` and `add-tenants` run the full WeeChat relay bootstrap. Pass `--no-weechat-bootstrap` to skip the WeeChat command execution and `relay.conf` generation:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant <name> --no-weechat-bootstrap
```

What the flag does:

- **No WeeChat process is started.** The one-shot `weechat --run-command` invocation is skipped entirely.
- **No `relay.conf` is generated.** The tenant's `~/.config/weechat` directory is not created or populated.
- **Minimal `weechat.env` is still written.** The tenant's existing `RELAY_PASSWORD` from `lunarwing.env` is copied into the dedicated `env/weechat.env` file (mode `0600`, tenant-owned). This lets the rendered WeeChat service start without loading the full `lunarwing.env`.
- **Services are still rendered.** The systemd user unit (`lunarwing-weechat-<name>.service`) or OpenRC init script (`/etc/init.d/lunarwing-weechat-<name>`) is generated and installed as usual. When the service starts, WeeChat launches but has no relay configured.
- **Base provisioning continues.** SSH, health, database, workspace, and all other tenant setup proceeds normally.

The `add-tenant` summary line reports one of three WeeChat relay states:

| Summary line | Meaning |
|---|---|
| `weechat relay:    configured` | Automatic bootstrap succeeded. `relay.conf` exists and is validated. |
| `weechat relay:    needs recovery` | Bootstrap failed. WeeChat will start but the relay is not configured. Run `configure-weechat-relay` (see below). |
| `weechat relay:    disabled (--no-weechat-bootstrap)` | Opt-out succeeded. `weechat.env` written, no relay config generated. Run `configure-weechat-relay` to add a relay later. |

If the minimal credential env could not be written (for example, `RELAY_PASSWORD` is absent from `lunarwing.env`), the summary shows `disabled (credential env setup failed)` and a warning is printed.

### Disabling or re-enabling the WeeChat services

`--no-weechat-bootstrap` does **not** disable WeeChat lifecycle. To turn the
backend and adapter off intentionally, use the init-agnostic lifecycle command:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh disable-weechat <name>
```

The command first stops both units and removes their boot persistence, then sets
`enable_weechat=false` in `/etc/lunarwing/ports.json` and re-renders the tenant
without WeeChat dependencies. `start-tenant` leaves them off, and host health
reports the intentionally disabled roles as `skipped` instead of restarting
them. It fails without masking health if stop/disable or reconciliation fails.

Restore the units, boot persistence, and processes with:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh enable-weechat <name>
```

The absent registry flag defaults to enabled for tenants created before this
gate.

#### Recovering an opted-out tenant

To generate the relay configuration after a tenant was created with `--no-weechat-bootstrap`, run the explicit recovery command and then verify with preflight:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-weechat-relay <name>
sudo ic/scripts/lunarwing-weechat-preflight.sh <name>
```

`configure-weechat-relay` generates `relay.conf` using the same secret-safe one-shot WeeChat invocation as the automatic bootstrap. It refuses any existing non-empty `~/.config/weechat` without mutation. After it succeeds, restart the WeeChat service so the relay loads the new configuration:

```bash
# systemd
sudo -u <name> XDG_RUNTIME_DIR=/run/user/$(id -u <name>) \
  systemctl --user restart lunarwing-weechat-<name>.service

# OpenRC
rc-service lunarwing-weechat-<name> restart
```

#### Propagation across provisioning surfaces

The opt-out is wired through every new-tenant path. Kawarimi import does not expose it.

| Surface | Field or flag | Default |
|---|---|---|
| `add-tenant` / `add-tenants` (shell) | `--no-weechat-bootstrap` | Disabled (bootstrap runs) |
| Python onboarding CLI (`lunarwing_mt_onboard`) | `TenantConfig.no_weechat_bootstrap` | `False` (bootstrap runs) |
| Browser provision wizard (`lunarwing_mt_onboard_web`) | Checkbox: "Automatically configure WeeChat relay" | Checked (bootstrap runs) |
| OpenRC bulk provisioner (`lunarwing-mt-provision-openrc.sh`) | `ENABLE_WEECHAT_BOOTSTRAP=true` | `true` (bootstrap runs) |
| Kawarimi import (`import-tenant.sh`) | Not exposed | Normal bootstrap applies |

The Python CLI prompts "Automatically configure the WeeChat relay?" (default yes) and shows the choice in its summary table. The browser wizard defaults the checkbox to checked; unchecking it sets `no_weechat_bootstrap: true` in the provision request. The OpenRC bulk provisioner forwards `--no-weechat-bootstrap` to `add-tenants` when `ENABLE_WEECHAT_BOOTSTRAP` is set to `false`.

### Explicit recovery: `configure-weechat-relay`

If the automatic bootstrap failed or was skipped before creating configuration, an operator can generate the missing relay configuration explicitly:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-weechat-relay <tenant>
```

This command:

- Validates the tenant, environment file, and registry-derived WeeChat port.
- **Refuses any existing non-empty `~/.config/weechat` content** without mutation. This is a safety guarantee — existing configurations are never overwritten.
- Generates the relay configuration into a same-filesystem temporary directory beside the target, validates it, and atomically renames it into place.
- Writes the dedicated `env/weechat.env` file with only `RELAY_PASSWORD`, owned by the tenant user with mode `0600`.
- On success, reports `configured`; on conflict or failure, exits nonzero without modifying the target.

Rerunning the command on an already-configured tenant is safe (it will refuse the existing config and report the conflict) but is not necessary.

If preflight reports that an existing non-empty configuration has IPv6 enabled or missing, preserve the configuration and repair it inside the tenant's running WeeChat session:

```text
/set relay.network.ipv6 off
/save
```

The option change rebinds configured relays immediately; rerun `lunarwing-weechat-preflight.sh <tenant>` afterward.

### Manual relay setup (recovery only)

If both the automatic bootstrap and the explicit recovery command are unavailable or have failed, the relay can be configured manually inside WeeChat as a last resort. Attach to the tmux session and run:

```bash
/set relay.network.password "<RELAY_PASSWORD>"
/set relay.network.allow_empty_password off
/set relay.network.ipv6 off
/set relay.network.bind_address "127.0.0.1"
/relay add api <weechat_port>
/save
```

Replace `<weechat_port>` with the tenant's allocated relay port (base+5). The `RELAY_PASSWORD` value comes from `env/weechat.env` (or `lunarwing.env` on older tenants).

> **Warning:** Manual relay setup bypasses the preserve-and-fail guarantee. Do not use it on a tenant that already has a configured relay unless you intend to overwrite the existing configuration.

### Dedicated WeeChat environment file

The WeeChat service reads `RELAY_PASSWORD` from a dedicated file at `<env_dir>/weechat.env` (mode `0600`, owned by the tenant user). This file contains only:

```bash
RELAY_PASSWORD=<generated-token>
```

The systemd user unit loads this file with `EnvironmentFile=`. OpenRC starts
WeeChat through the root-owned env launcher after `start-stop-daemon --user`
drops privileges, so no root hook opens the tenant-controlled file. The adapter
and daemon continue to receive credentials from `lunarwing.env`; OpenRC loads
those files through the same post-drop launcher rather than shell-sourcing them
as root. On both inits, a final relay launcher reloads `RELAY_PASSWORD` under
the start barrier described below. For WeeChat it runs **inside the tmux pane**,
after the server forks, so an older tmux environment cannot supply a stale password.

### Rotate a relay password

```bash
sudo ic/scripts/lunarwing-mt-admin.sh rotate-relay-password <tenant>
```

This requires an enabled WeeChat relay with a validated `relay.conf` using
the literal `${env:RELAY_PASSWORD}` expression and matching existing passwords
in `lunarwing.env` and `weechat.env`. **Existing tenants must first run
`mt-admin render-units <tenant>` from the updated checkout.** Rendering installs
the root-owned `/usr/local/libexec/lunarwing-relay-env-exec` helper and wires all
three consumers on systemd and OpenRC. Rotation refuses old deployed units;
on systemd it checks the user manager's effective `ExecStart` (so a missing
daemon-reload is also detected).

The command holds the tenant lifecycle lock and an exclusive lock on the stable
`<env_dir>/.relay-start.lock` inode **before stopping consumers**. Each service
launcher takes a short shared lock, checks `<env_dir>/.relay-rotation-blocked`,
reloads its password, and releases the lock on exec. Thus starts already
admitted are covered by the subsequent stop; operator starts, self-heal restarts,
and supervisor respawns during rotation fail before running a consumer. The
lock is not inherited by long-lived workloads. This also avoids using an
environment that systemd read before rotation began.

Rotation stops all three services (including pending starts), writes both
credentials, releases the start barrier, then restores services that were
running beforehand. Restore resets systemd start-limit failures and exhausted
OpenRC supervisors. Expect a brief interruption. It does not perform a live
WeeChat `/set` or pass the password in an external program's arguments.
The `env/` directory is mode `0700` and owned by the host tenant account.
Podman sandboxed tool processes cannot access it, but a host process running
as that account can. The two credential updates and tenant-owned env patches
therefore read/write under the tenant UID, then atomically rename; root must
not reopen a temporary filename inside the tenant-writable directory. This
protects the host root/tenant boundary, not just the container sandbox.
Tenant-owned capability files under `state/` use the same privilege-drop
pattern; their parent directories may be readable but must not be writable by
other users.
The tenant-side atomic writer commits whatever bytes reach its stdin, so
fallible producers (jq rewrites, tenant-side reads) must stage their complete
result in root-private storage and check the producer's exit status first;
only then is the staged file handed to the tenant-side commit. A failed
producer therefore leaves the previous file byte-for-byte intact.

On a failed write it restores both old credentials before releasing the barrier.
If rollback fails, or rotation is killed, the persistent
`.relay-rotation-blocked` directory keeps starts blocked even after the lock
holder exits or the host reboots. To recover, reconcile both env passwords
(retaining mode `0600` and tenant ownership), then rerun
`rotate-relay-password <tenant>`. A successful retry removes the marker; use
`start-tenant <tenant>` if the interrupted operation left the tenant stopped.
Rendering preserves both the lock inode and any recovery marker. Keep the
guarded units/helper installed through recovery: downgrading to older units
would bypass the block.

Check `mt-admin status <tenant>` and run WeeChat preflight after rotation.

Regression checks: `ic/scripts/tests/test-rotate-relay-password.sh` exercises
both init transports, the real self-heal restart dispatch, failed writes,
SIGKILL, recovery, and rejected symlink destinations. It also runs the
real-process Python start-barrier tests.
`ic/scripts/tests/test-mt-admin-tenant-capability-writers.sh` covers the
related tenant-owned capability-file rewrites, including producer-failure
containment (a failing jq or tenant-side read must not publish a partial
replacement).
For isolated real WeeChat authentication and save/restart coverage, run
`RUN_LIVE_RELAY_ROTATION=1 bash ic/scripts/tests/test-relay-password-live.sh`
as an unprivileged user with WeeChat and tmux installed.

### Preflight checks

`ic/scripts/lunarwing-weechat-preflight.sh` is a read-only diagnostic that checks the generated relay configuration and minimal env without sourcing either file. It validates:

- `relay.conf` contains the literal `${env:RELAY_PASSWORD}` expression (never the resolved value), loopback bind, `[api]` section, and the registry-derived port.
- `env/weechat.env` exists and contains the password assignment.
- Adapter and capability checks are preserved from earlier versions.

Preflight reports the password only as `set (<N> chars)` or `missing` — it never prints the value. Absent relay config or missing minimal env are classified as FAIL with explicit recovery guidance.

For the other services' env-vs-registry port checks (gateway, HTTP, XMPP bridge, proxy, darkirc, vision/voice, worker WSS/health, Quadlet `PublishPort`s), run the generalized drift verifier `ic/scripts/lunarwing-port-drift-preflight.sh` (WI#509) — the WeeChat relay credential checks stay here.

## DM Access Control (`dm_policy`)

WeeChat's `dm_policy` defaults to `pairing`: an unpaired IRC sender receives pairing instructions and does **not** execute under owner scope. This matches the capabilities/setup prompt and the audit-corrected code default.

| `dm_policy` | Behavior |
|-------------|----------|
| `pairing` (default) | Only senders approved via `lunarwing pairing approve weechat <CODE>` or the gateway API may DM the agent. Each new sender gets pairing instructions on their first message. |
| `allowlist` | Only nicks/hostmasks in the configured `allow_from` list (plus any approved pairing codes) may DM. |
| `open` | Any IRC sender may DM the agent. **Caution:** with no configured owner actor, accepted senders execute under the instance owner's scope and inherit owner workspace/secrets. |

An unknown `dm_policy` string (typo, stale value) **fails closed** — the sender is rejected with a warning rather than treated as `open`. This prevents an accidental typo from granting open DMs.

To intentionally enable open DMs, set `"dm_policy":"open"` explicitly in the adapter config (`weechat_local_config.json`) or the DB `setup_fields` row. Existing persisted operator choices are preserved on upgrade — the new `pairing` default only applies when no stored value exists.

To approve a sender manually:

```bash
# Via CLI (source env first on MT hosts)
sudo -u <name> bash -c '
  set -a
  source /home/<name>/lunarwing/env/lunarwing.env
  set +a
  lunarwing pairing approve weechat <CODE>
'

# Or via gateway API
curl -sf -X POST http://127.0.0.1:<gateway_port>/api/pairing/weechat/approve \
  -H "Authorization: Bearer <GATEWAY_AUTH_TOKEN>" \
  -H "Content-Type: application/json" \
  -d '{"code":"<CODE>"}'
```

Note: With `ENGINE_V2=false`, the legacy path also honors `dm_policy`, so this setting protects both routing modes uniformly.

## Proactive Message Targets

The message tool and other direct proactive calls must use WeeChat's full, network-qualified
buffer name as the target:

```text
irc.libera.#lunarwing  # group channel
irc.libera.alice       # DM/query
```

Bare values such as `alice` or `#lunarwing` are rejected because the same nick or channel can
exist on multiple IRC networks. Proactive WeeChat attachments are currently unsupported and
return an error without sending partial content.

This explicit-target behavior does not change the persisted 1.1.2 owner-ID model. Automated
owner-scoped mission routing remains deferred; configure direct calls with a full target instead
of relying on the most recent IRC sender.

## Manual Operations

### Attach to WeeChat

Each tenant's WeeChat runs in a named tmux socket:

```bash
# As the tenant user
tmux -L weechat-<name> attach -t weechat

# As root
sudo -u <name> tmux -L weechat-<name> attach -t weechat
```

Detach with `Ctrl-b d` (standard tmux detach).

### Check service status

Systemd:
```bash
# As root (for any tenant)
sudo -u <name> XDG_RUNTIME_DIR=/run/user/$(id -u <name>) \
  systemctl --user status lunarwing-weechat-<name>.service \
                          lunarwing-weechat-adapter-<name>.service

# As the tenant user
systemctl --user status lunarwing-weechat-<name>.service
systemctl --user status lunarwing-weechat-adapter-<name>.service
```

OpenRC:
```bash
rc-service lunarwing-weechat-<name> status
rc-service lunarwing-weechat-adapter-<name> status
```

### View logs

Systemd:
```bash
sudo -u <name> XDG_RUNTIME_DIR=/run/user/$(id -u <name>) \
  journalctl --user -u lunarwing-weechat-<name>.service -f

sudo -u <name> XDG_RUNTIME_DIR=/run/user/$(id -u <name>) \
  journalctl --user -u lunarwing-weechat-adapter-<name>.service -f
```

OpenRC:
```bash
tail -f /home/<name>/lunarwing/logs/weechat.log
tail -f /home/<name>/lunarwing/logs/weechat-adapter.log
```

### Restart services

Restart WeeChat and the adapter together (the dependency chain handles ordering):

Systemd:
```bash
sudo -u <name> XDG_RUNTIME_DIR=/run/user/$(id -u <name>) \
  systemctl --user restart lunarwing-weechat-<name>.service
```

OpenRC:
```bash
rc-service lunarwing-weechat-<name> restart
rc-service lunarwing-weechat-adapter-<name> restart
```

## Adding WeeChat to an Existing Tenant

If a tenant was created before WeeChat services were added, re-render units and add the environment variables. The relay configuration can then be generated with `configure-weechat-relay`.

### 1. Add env vars to `lunarwing.env`

```bash
# Get the tenant's WeeChat ports
sudo ic/scripts/lunarwing-mt-admin.sh status <name>

# Edit the env file (as the tenant user or root)
# Add these lines:
RELAY_URL=http://127.0.0.1:<weechat_port>
RELAY_PASSWORD=<generate-a-token>
ADAPTER_PORT=<weechat_adapter_port>
WEECHAT_ADAPTER_PORT=<weechat_adapter_port>
WS_ADAPTER_URL=http://127.0.0.1:<weechat_adapter_port>
```

> `RELAY_URL`, `WS_ADAPTER_URL`, and `RELAY_PASSWORD` are what the in-process
> WASM channel reads — omitting `WS_ADAPTER_URL` makes the channel poll the
> hardcoded `:6681` default. `mt-admin patch-env <name>` adds `WS_ADAPTER_URL`
> (and `RELAY_URL` if missing) idempotently.

Generate a relay password:

```bash
openssl rand -hex 16
```

### 2. Create WeeChat config directory

```bash
sudo -u <name> mkdir -p /home/<name>/.config/weechat
```

### 3. Re-render service units

```bash
# Stop the tenant first
sudo ic/scripts/lunarwing-mt-admin.sh stop-tenant <name>

# Re-render (regenerates all units including WeeChat)
sudo ic/scripts/lunarwing-mt-admin.sh render-units <name>

# Reload and start
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant <name>
```

### 4. Configure the WeeChat relay

Run the explicit recovery command to generate the relay configuration:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-weechat-relay <name>
```

This uses the supported WeeChat command interface, preserves any existing config (refusing non-empty targets), and stores the password as the literal `${env:RELAY_PASSWORD}` expression. See [Explicit recovery: `configure-weechat-relay`](#explicit-recovery-configure-weechat-relay) for details.

## Troubleshooting

### Adapter fails to connect to WeeChat relay

**Symptom**: Adapter logs show connection refused or timeout errors.

1. Verify WeeChat is running: `tmux -L weechat-<name> list-sessions`
2. Verify the relay is configured inside WeeChat: attach and run `/relay list`
3. Confirm the relay port matches `RELAY_URL` in `lunarwing.env`
4. Confirm `relay.network.bind_address` is `127.0.0.1` (not `0.0.0.0` or empty)

### WeeChat relay not configured

**Symptom**: WeeChat is running but the adapter cannot authenticate.

On fresh tenants the relay is configured automatically during `add-tenant`. If the automatic bootstrap failed or was skipped, run the recovery command:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-weechat-relay <name>
```

If that also fails, fall back to manual relay setup inside WeeChat (see [Manual relay setup (recovery only)](#manual-relay-setup-recovery-only)).

### tmux session died

**Symptom**: `tmux -L weechat-<name> list-sessions` returns "no server running" or "no sessions".

Restart the WeeChat service:

```bash
# Systemd
sudo -u <name> XDG_RUNTIME_DIR=/run/user/$(id -u <name>) \
  systemctl --user restart lunarwing-weechat-<name>.service

# OpenRC
rc-service lunarwing-weechat-<name> restart
```

If the tmux socket file is stale (exists but no server), remove it first:

```bash
rm -f /tmp/tmux-$(id -u <name>)/weechat-<name>
```

### WASM channel reports no messages

**Symptom**: LunarWing is running but not receiving IRC messages.

1. Check the adapter is running and healthy (see [Check service status](#check-service-status))
2. Verify `WEECHAT_ADAPTER_PORT` is set in `lunarwing.env`
3. Confirm the `weechat_relay_channel` WASM module is installed in the tenant's `state/channels/` directory
4. Check the daemon logs for WASM channel load errors

### Password mismatch

**Symptom**: Adapter connects but authentication fails.

The `RELAY_PASSWORD` in `lunarwing.env` must match `weechat.env`, and
`relay.conf` must retain `${env:RELAY_PASSWORD}` rather than plaintext.
Check this without printing either credential via the WeeChat preflight. For
an existing mismatch, stop both services and repair both env files before
starting them; use `rotate-relay-password` for subsequent managed rotations.
Attach to WeeChat to verify the expression:

```
/set relay.network.password
```

Never paste the secret into the session or a command-line argument.

### Relay rejects the credential on every send (WI#1187)

**Symptom on older builds**: the daemon log repeats `WASM on_broadcast returned error` /
`Failed to broadcast routine notification to weechat` on every routine
broadcast, with the relay answering `HTTP 401: {"error":"Invalid password"}`.

This is a *permanent* failure for the current credential, not a transient
outage, so the daemon no longer retries it at the routine cadence:

- Each chunk's status is classified **before** aggregation, so a mixed batch
  (for example one `204` among two `401`s) logs the failed chunk positions and
  categories. Partial delivery still returns success to prevent replaying
  accepted chunks. A fully delivered batch stays quiet. Diagnostics include
  the numeric HTTP status for each failed position and omit the relay body.
- A 401 is only diagnosed as a password mismatch when the relay body carries
  the documented `{"error":"Invalid password"}` condition. Other 401 causes
  and 403 (insufficient permissions) get their own `auth_rejected` category —
  actionable, but not automatically a password problem.
- The routine forwarder distinguishes the two failure shapes from the
  wrapper: a **live** credential rejection and a **skip of an already-parked**
  channel both use `AuthFailed`. The skip carries the `delivery is parked`
  marker, so the first logs the rotation command at error severity while every
  hourly skip of the park stays quiet at debug. A partial delivery parks a
  rejected credential but remains successful, preventing a whole-message
  fallback to other channels. Both reason fragments are owned by the wrapper
  and shared with the forwarder, so the classifier cannot drift from the
  message it matches.
- The first credential rejection parks outgoing broadcasts. After three consecutive
  credential-rejected sends the daemon escalates once at `error` severity and
  marks the channel unhealthy (`sending rejected by the relay; the configured
  credential does not match and needs rotation`, visible through `health_check`
  and the gateway channel-health endpoint). Send health is tracked as its own
  dimension, so a clean poll can never erase it and a clean send never erases
  a poll failure.
- A parked broadcast does not call the guest and is logged at debug, not
  error: the routine ticker cannot re-enter the rejected send every hour, and
  the hourly routine log does not fill up with the same line. The one-shot
  operator alert owns the escalation. The park re-probes after six hours, or
  immediately when the credential is updated. A successful reply without a
  credential rejection also clears the park.
- Only one broadcast can reserve the six-hour probe. Any *inconclusive*
  probe result — not only the reserved-probe case: an HTTP 503, a transport
  failure, a guest trap or a reply timeout — breaks the rejection streak and
  defers the next probe, because none of them is another confirmed password
  mismatch nor evidence that an escalated problem is fixed. An inconclusive
  probe does not prove recovery: a previously escalated alert remains active
  until a clean delivery or rotation. Skipped attempts and typing updates do
  not count as probes.
- A send result that lands after a credential rotation is checked against the
  revision it was dispatched with: a delayed rejection cannot re-park the new
  credential and a delayed success cannot clear a newer failure. Within one
  credential revision, a result applies only if its dispatch sequence is
  newer than the last applied result. In-order rejections both count even
  when the second request was already in flight. The tradeoff is
  deliberate — two rejections finishing in reverse dispatch order count once,
  and a late older rejection cannot undo a newer delivery — because the
  alternative (applying every out-of-order result) lets a stale callback
  re-park a credential that already recovered.

Operator recovery — confirm the installed build first, then verify the
credential privately, without printing it:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh verify-extensions <tenant>
sudo ic/scripts/lunarwing-weechat-preflight.sh <tenant>
```

Check the `weechat` row of `verify-extensions` before touching the credential.
An older channel may lack send-side rejection handling. The check compares
the installed component with its install record and checks build provenance
and the capabilities sidecar. Neither `LAGGING` nor `DRIFT` alone proves the
WASM bytes changed. The installer can also strip a freshly built component,
so a raw hash difference from CI alone is not a reason to rebuild.

Follow the reason and action printed for that row. For example, a different
recorded commit or missing rebuild evidence can give `LAGGING` and call for
`refresh-extensions <tenant>`. A missing capabilities sidecar gives `DRIFT`
and calls for `install-wasm <tenant>`. Run the indicated `lunarwing-mt-admin.sh`
action and repeat `verify-extensions` before checking relay acceptance.

Preflight proves *local configuration* drift (the `weechat.env` and
`lunarwing.env` values disagree); a pass does not establish that the running
relay accepts the active credential. If the files agree, confirm the relay
side privately in WeeChat and rotate with `rotate-relay-password`, then send
one controlled message to confirm recovery — a parked channel resumes on its
own once the credential changes. Record only the build, the UTC time, the
outcome and the channel health; never the credential or the relay's response
body.

### CLI pairing approve fails with "no pairing file"

**Symptom**: `lunarwing pairing approve weechat <CODE>` returns `Invalid channel: no pairing file`, even though the pairing request is visible via IRC and the gateway API works.

The CLI resolves the pairing store from `LUNARWING_BASE_DIR`. In multi-tenant deployments this is set per-tenant in `lunarwing.env` (typically `/home/<name>/lunarwing/state`), but it is not exported into the tenant user's shell environment. Running `sudo -u <name> lunarwing pairing approve ...` without that variable causes the CLI to look in the wrong directory.

Either source the env file first, or pass `LUNARWING_BASE_DIR` explicitly:

```bash
# Option A: pass the variable inline
sudo -u <name> LUNARWING_BASE_DIR=/home/<name>/lunarwing/state \
  lunarwing pairing approve weechat <CODE>

# Option B: source the env file
sudo -u <name> bash -c '
  set -a
  source /home/<name>/lunarwing/env/lunarwing.env
  set +a
  lunarwing pairing approve weechat <CODE>
'
```

Alternatively, use the gateway API (no env vars needed):

```bash
curl -sf -X POST http://127.0.0.1:<gateway_port>/api/pairing/weechat/approve \
  -H "Authorization: Bearer <GATEWAY_AUTH_TOKEN>" \
  -H "Content-Type: application/json" \
  -d '{"code":"<CODE>"}'
```
