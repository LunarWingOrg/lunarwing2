# Self-Hosted NetBird Tunnel

LunarWing can publish its local HTTP or gateway port through NetBird Reverse
Proxy by managing an ephemeral `netbird expose` process. NetBird management,
proxy infrastructure, peer enrollment, and daemon lifecycle remain
operator-managed.

This integration targets self-hosted NetBird. It does not require NetBird Cloud
or a LunarWing-side management API token.

Use a separate peer and setup key for the opt-in sandbox sidecar.
[Sandbox tunnel networking](SANDBOX_TUNNEL_NETWORKING.md)

## Scope

LunarWing performs these actions:

- Waits for `netbird status --check startup` to report a ready peer.
- Starts `netbird expose <port> --protocol http` with the configured name
  prefix and optional custom domain.
- Reads the public HTTPS URL from the child process and retains the child
  for this daemon run. It does not automatically relaunch a failed child.
- Sends `SIGTERM` during normal shutdown so NetBird removes the service.
- On Linux, asks the kernel to send `SIGTERM` to the expose process if
  LunarWing exits unexpectedly.

LunarWing does not perform these actions:

- Install or start the NetBird daemon.
- Run `netbird up` or `netbird down`.
- Store a NetBird setup key or management token.
- Create proxy clusters, DNS records, or account permissions.

## NetBird Prerequisites

Use a current self-hosted NetBird release where both commands work:

```bash
netbird status --check startup
netbird expose --help
```

Post-quantum key exchange is configured on the host's own client, not from
here: `netbird expose` rides an already-enrolled peer and LunarWing never runs
`netbird up` on this path. Enable ML-KEM (`--enable-pq-mlkem`, NetBird 0.85.0,
experimental) or the deprecated Rosenpass in the host client configuration if
wanted — see the
[sandbox tunnel guide](SANDBOX_TUNNEL_NETWORKING.md#post-quantum-key-exchange).
The sandbox sidecar is different: it *does* run `netbird up` inside its own
container and carries `SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM` (or the older
`SANDBOX_TUNNEL_NETBIRD_ROSENPASS`) for exactly that.

The gateway logs `peer_quantum="unknown"` for the exposure. `netbird expose`
returns a public URL without identifying the peer that carries it. Even one
connected host peer is insufficient to identify the exposure's peer.

At startup LunarWing records the enrolled host's local `rosenpass`, `mlkem`,
`mlkem_strict` and `wireguard_psk` settings, using `unknown` for unavailable
observations. Only PSK presence is logged. When `netbird status --json`
includes `peers.details`, a separate summary counts all connected host peers
before exposure: `established`, `not_established` and `unknown`. A peer with
`quantumResistance=false` may still be waiting for a key under strict mode.
Missing or non-boolean results count as `unknown`.

Set up Reverse Proxy, DNS, certificates and Peer Expose for a dedicated peer
group using the upstream instructions for your deployed NetBird version:

- [NetBird Reverse Proxy](https://docs.netbird.io/manage/reverse-proxy)
- [Expose from CLI](https://docs.netbird.io/manage/reverse-proxy/expose-from-cli)
- [Enable Reverse Proxy on an existing self-hosted deployment](https://docs.netbird.io/selfhosted/migration/enable-reverse-proxy)

## Enroll Host

Install NetBird using distribution-appropriate packaging. Run its daemon under
host init system. Both systemd and OpenRC are supported operational models;
LunarWing never calls either init system directly.

Enroll host outside LunarWing:

```bash
umask 077
${EDITOR:-vi} /root/netbird-setup-key    # one line: the setup key
netbird up \
  --management-url https://netbird.example.com \
  --setup-key-file /root/netbird-setup-key
rm -f /root/netbird-setup-key
```

Protect the setup key as a secret. Do not place it in LunarWing settings or service
environment. **Do not pass it as a command-line argument:** unless `/proc` is
mounted with a suitable `hidepid` setting, process arguments are visible in the
process list to every local account. Use the file-based flow above instead.
Check `netbird up --help` for `--setup-key-file` support in your installed
version. Confirm peer readiness:

```bash
netbird status --check startup
```

Restrict Peer Expose permission to the dedicated peer group instead of
granting it network-wide.

## Migrating from Removed Managed Providers

LunarWing no longer manages Cloudflare Tunnel, ngrok, or Tailscale tunnel
processes. Choose NetBird, a custom command, or an externally managed static
`TUNNEL_URL`. Database migration V24 scrubs old provider-specific settings and
credentials. Follow [TUNNEL_PROVIDER_MIGRATION.md](TUNNEL_PROVIDER_MIGRATION.md)
before upgrading production webhook deployments.

## Configure LunarWing

Minimum configuration:

```env
TUNNEL_PROVIDER=netbird
TUNNEL_NETBIRD_NAME_PREFIX=lunarwing
```

For stable production callback and OAuth URLs, configure and verify a custom
domain in NetBird, then set:

```env
TUNNEL_NETBIRD_CUSTOM_DOMAIN=lunarwing.example.com
```

Without custom domain, NetBird creates a generated cluster-domain URL. It can
change after LunarWing restarts.

Name prefix must contain 1-32 lowercase letters, digits, or hyphens. It must
start and end with a letter or digit.

Static `TUNNEL_URL` takes precedence over managed provider settings. The managed
tunnel selects the configured HTTP channel first, then the gateway; when neither
is configured it targets port 8080.

## Listener Requirements

`netbird expose` forwards to IPv4 loopback on selected port. LunarWing listener
must bind one of these hosts:

- `127.0.0.1`
- `localhost`
- `0.0.0.0`

Specific non-loopback binds and IPv6-only binds are rejected because NetBird
cannot reach them through current expose CLI target semantics.

## Security

NetBird expose URLs are public unless NetBird-layer authentication is added.
LunarWing does not add NetBird PIN, password, or SSO flags because those methods
break machine webhooks and OAuth callbacks.

Keep LunarWing route authentication enabled:

- Set `HTTP_WEBHOOK_SECRET` for HTTP webhooks.
- Set `GATEWAY_AUTH_TOKEN` for stable gateway authentication. Gateway generates
  a random token when omitted, but explicit persistent value is better for a
  remotely exposed service.
- Keep CORS, origin validation, body limits, and rate limits enabled.
- Do not trust arbitrary `X-Forwarded-For` headers.

Normal shutdown sends `SIGTERM` and waits seven seconds before force-killing.
On Linux, kernel parent-death signaling also sends `SIGTERM` if LunarWing exits
without running shutdown cleanup. Host crashes, power loss, or `SIGKILL` can
still leave NetBird's last published session reachable until NetBird expires
it; treat that lease duration as deployment-specific rather than relying on a
fixed TTL. Route authentication remains required during this window. A custom
domain can remain reserved until session expiry, so an immediate crash restart
may need to wait before exposing same domain again.

## Verify

Run diagnostics:

```bash
lunarwing doctor
```

With CLI enabled and no `--message`, the interactive boot screen reports
provider `netbird` plus the HTTPS URL. Shipped services and managed tenants set
`CLI_ENABLED=false` and do not print that screen; use debug startup logs to see
the reported URL. For gateway exposure, check unauthenticated `GET /api/health`
for reachability and use authenticated `GET /api/gateway/status` to confirm
access. For webhook exposure, test a webhook with its configured secret.
Stop LunarWing, then verify NetBird removes the ephemeral service.

Common failures:

| Failure | Check |
|---|---|
| `netbird` not found | Service `PATH` includes NetBird client binary |
| Peer not ready | Daemon running and connected to self-hosted management URL |
| `netbird expose` unavailable | Upgrade NetBird client and self-hosted stack |
| Permission denied | Peer Expose enabled and peer belongs to allowed group |
| No cluster domain | Proxy instance connected and proxy domain/DNS configured |
| Certificate pending/failed | Wildcard DNS, Traefik TLS passthrough, ACME ports |
| Public URL returns connection error | LunarWing listener uses supported bind host and expected port |
