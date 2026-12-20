# Multi-tenant Nanocode image distribution was too large

> **Status: CLOSED BY RETIREMENT (2026-07-31).** Nanocode source, image builds,
> and runtime startup are removed. Existing images and stopped containers remain
> available for operator-controlled backup or cleanup.

The following record describes F11 on 2026-07-28, before retirement. At
that point the build and healthcheck issues from the 1.1.4 systemd pass were
fixed, but the large image still had to be copied into each tenant store.

## Finding

The historical systemd pass recorded a roughly 6 GB Nanocode image. Per-tenant
`save | load` distribution was slow and disk-heavy and could fail under disk
pressure; a retry succeeded in the original validation.

## Evidence before retirement (2026-07-28)

- `_ensure_tenant_image` distributed images with `save | load` and warned
  that large images could take minutes (`ic/scripts/lunarwing-mt-admin.sh:625-668`).
- `start_tenant_nanocode` called that helper before starting the worker
  (`ic/scripts/lunarwing-mt-admin.sh:3764-3783`).
- The image Dockerfile installed a broad runtime/toolchain package set
  (`lunarcode4lunarwing/Dockerfile:70-116`).

The 6 GB measurement depended on the host and image version. The proposals
to slim the runtime image or use a shared additional image store lapsed with
Nanocode retirement.

## Related fixes, now closed

The same 1.1.4 report's F1-F10 and F12 findings are resolved in the current
scripts: fully-qualified image defaults, non-fatal readiness handling, init
gating, resumable tenant setup, and `--format docker`/Quadlet fixes. They are
historical context, not duplicate open bugs.

## Verification record

The line references describe the 2026-07-28 inspection. The retirement
commit (`0c796b13a`) closed F11. The import parser still rejects the retired
flag at `39fac98a1` (`ic/scripts/import-tenant.sh:152`). No image build or
container run was needed for this check.
