# Operations documentation

Maintained runbooks, release procedures, and current operational follow-ups live
in this directory. Start with the production guide and the host-specific tenant
guide; older point-in-time reports belong under [`history/`](history/README.md)
and must not be treated as current procedures.

## Start here

- [`MULTITENANCY-PRODUCTION.md`](MULTITENANCY-PRODUCTION.md) — production
  multi-tenant deployment and day-to-day lifecycle.
- [`TENANT-CONFIGURATION.md`](TENANT-CONFIGURATION.md) — per-tenant settings,
  environment, services, and ports.
- Host guides:
  [Gentoo/OpenRC](guide-for-spin-up-gentoo-tenants.md),
  [Arch/systemd](guide-for-spin-up-arch-tenants.md),
  [Fedora/systemd](guide-for-spin-up-fedora-tenants.md), and
  [Debian/Ubuntu/systemd](guide-for-spin-up-debian-ubuntu-tenants.md).

Tenant lifecycle and status operations must go through
`ic/scripts/lunarwing-mt-admin.sh`; do not probe tenant units with bare
system-bus `systemctl` or duplicate OpenRC lifecycle logic in wrappers.

## Deployment, migration, and recovery

- [`MT-MACHINE-MIGRATION.md`](MT-MACHINE-MIGRATION.md) — move a multi-tenant
  installation to another host.
- [`TROUBLESHOOTING-HALF-BROKEN-TENANT-UPGRADE.md`](TROUBLESHOOTING-HALF-BROKEN-TENANT-UPGRADE.md)
  — diagnose and recover a tenant whose sandboxed shell dies after an upgrade
  because `lunarwing-sandbox:latest` is missing from every image store
  (WI#240/WI#238, WI#229 class).
- [`MT-LEGACY-UPGRADE-NOTES.md`](MT-LEGACY-UPGRADE-NOTES.md) and
  [`TENANT-RENAME-MIGRATION-1.1.9.md`](TENANT-RENAME-MIGRATION-1.1.9.md) —
  legacy upgrade paths and rename compatibility.
- [`GITLAB_CONTAINER_REGISTRY.md`](GITLAB_CONTAINER_REGISTRY.md) — registry and
  worker-image operations; [`REGISTRY_PUSH_499.md`](REGISTRY_PUSH_499.md)
  covers the host-side 60-second timeout on large uploads and the recommended
  edge settings.
- [`CI_ARTIFACT_RETENTION.md`](CI_ARTIFACT_RETENTION.md) — job artifact and job
  log retention, the project settings that back it, and the 10 GiB storage
  ceiling.
- [`GITHOOKS_HOW_TO.md`](GITHOOKS_HOW_TO.md) and
  [`RELEASE_COMMANDS.md`](RELEASE_COMMANDS.md) — repository and release
  operations.

## Harnesses and verification

- [`HARNESS-SINGLE-TENANT.md`](HARNESS-SINGLE-TENANT.md)
- [`MULTITENANCY-HARNESS.md`](MULTITENANCY-HARNESS.md)
- [`SSH-HARNESS-SETUP.md`](SSH-HARNESS-SETUP.md)
- [`PRE-RELEASE-TESTING.md`](PRE-RELEASE-TESTING.md)
- [`TEST-SCRIPTS-STATUS.md`](TEST-SCRIPTS-STATUS.md)
- Historical [1.1.9 upgrade acceptance](history/TEST-PLAN-UPGRADED-TENANT-1.1.9.md)

## Component operations

- [PostgreSQL version inventory](POSTGRESQL-VERSION-INVENTORY.md) — which
  version each surface uses, the 15 daemon floor versus the 16.16 tenant
  security floor, and the per-host check commands. Security background:
  [2026-11-12 CVE audit](POSTGRESQL-2026-11-12-CVE-AUDIT.md).
- [pgvector 1.0 assessment](PGVECTOR-1.0-ASSESSMENT.md) — what the 1.0.0
  extension release changes, why LunarWing does not need to adopt it now,
  and the bookworm-versus-trixie image caveat for a future reviewed digest
  (WI#1121).
- [Nanocode removal and migration](NANOCODE-REMOVAL.md)
- [Predelegated subtree cgroups](PREDELEGATED_SUBTREE_CGROUPS.md)

- Workers: [`WORKER-CONTAINERS.md`](WORKER-CONTAINERS.md),
  [`PEBBLE-WORKER.md`](PEBBLE-WORKER.md), and
  [`PEBBLE-SUBMODULE.md`](PEBBLE-SUBMODULE.md).
- DarkIRC: [`DARKIRC-MULTITENANT.md`](DARKIRC-MULTITENANT.md) and
  [`DARKIRC-KEYEXCHANGE-STATUS.md`](DARKIRC-KEYEXCHANGE-STATUS.md).
- WeeChat: [`WEECHAT-SERVICES.md`](WEECHAT-SERVICES.md).
- XMPP: [`XMPP_TRANSFERS.md`](XMPP_TRANSFERS.md),
  [`XMPP_KNOWN_ISSUES.md`](XMPP_KNOWN_ISSUES.md), and
  the resolved [body-limit review](history/XMPP_MESSAGE_BODY_LIMIT_SECURITY_REVIEW.md).
- MCP: [`MCP_OVERALL_STATUS.md`](MCP_OVERALL_STATUS.md) and
  [`MCP_ADDITIONS.md`](MCP_ADDITIONS.md).
- SSH: [`SSH_KEY_LOG_EXPOSURE_KAGEHO.md`](SSH_KEY_LOG_EXPOSURE_KAGEHO.md)
  (key-upload log-leak finding, fix, and rotation guidance).

## Planning and active ledgers

- [`SELF_IMPROVEMENT_OPTIMIZATION_WI793.md`](SELF_IMPROVEMENT_OPTIMIZATION_WI793.md)
  — static audit of the Engine V2 learning loop: verified overlay/orchestrator
  versioning defects, skill/capability boundary proposals, evidence and
  evaluation gates, and a prioritized acceptance-test backlog (WI#793).
- [`WI920_MSRV_MIGRATION_SCOPE.md`](WI920_MSRV_MIGRATION_SCOPE.md) —
  dependency candidates that fit Rust 1.96.1 after the v2.2.3.0 sweep, with
  separate review gates for Wasmtime, rig-core, and HTML converter upgrades.
  Its 1.96.1 floor is superseded by the plan below once those pins are
  approved; its per-dependency gates stay valid.
- [`../plans/RUST_TOOLCHAIN_1_101_MIGRATION_PLAN.md`](../plans/RUST_TOOLCHAIN_1_101_MIGRATION_PLAN.md)
  — WI#1356 plan for the 2.2.8.0 Rust 1.96.1 → 1.101.0 compiler and MSRV bump:
  recommended pins, full surface inventory, verified compatibility evidence
  (including a blocking Clippy failure), validation matrix, and an ordered
  implementation and rollback plan. Planning only; no pin is changed.
- Release work is assigned through **work items**, not a goals file. The
  `AGENT_GOALS_*.md` checklist was retired on 2026-11-16
  (`4473ae365`); [`AGENT_GOALS_2.2.0.0.md`](AGENT_GOALS_2.2.0.0.md) is kept
  as history only. Check the open work items labelled for the release, their
  assignees, and their notes before opening an MR.
- **Development cycle: v2.2.7.0** (`ic/Cargo.toml` declares daemon version
  `2.2.7`, bumped by WI#1304). The 2026-12-13 crate security audit for WI#1156 is
  [`v2.2.5.0_CARGO_DENY_AUDIT.md`](https://git.lunarwing.org/lunarwing/lunarwing2/-/blob/a7dae1e7efcd33dc72daceea461ba2cd4cb8e7d3/docs/ops/v2.2.5.0_CARGO_DENY_AUDIT.md)
  ([!3263](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3263));
  the v2.2.6.0 sweep follow-up audit is
  [`v2.2.6.0_CARGO_DENY_AUDIT.md`](v2.2.6.0_CARGO_DENY_AUDIT.md)
  ([WI #1227](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1227)).
  The maintainer-chosen codename and its release-notes
  text for v2.2.5.0 are recorded in
  [`v2.2.5.0_CODENAME.md`](v2.2.5.0_CODENAME.md) (WI#1160); the v2.2.6.0
  codename (WI#1232) and release notes (WI#1229) are closed and published.
- **Published releases as of 2026-12-29: v2.2.6.1** (tag `8e0a44fe2`, commit
  `190e979fa`, cut 2026-12-29) and **v2.2.6.0** (tag `1ca02222c`, commit
  `e5dd40cc0`, also cut 2026-12-29). The
  [v2.2.6.1 release notes](https://git.lunarwing.org/lunarwing/lunarwing2/-/releases/v2.2.6.1)
  explain the `zbus` security fix, why both the daemon and XMPP bridge need a
  rebuild and restart, and the risk of rolling back to v2.2.6.0. For the base
  release, see the [v2.2.6.0 Yamabiko (山彦) release notes](../releases/RELEASE-v2.2.6.0.md).
  These releases follow v2.2.5.1 (tag
  `084732319`, commit `bee7c73b4`, cut 2026-12-19), which immediately follows
  v2.2.5.0 (tag `d236a1e2c`, commit `ae394c0f4`, also cut 2026-12-19). See the
  [v2.2.5.1 release notes](../releases/RELEASE-v2.2.5.1.md),
  the [v2.2.5.0 release notes](../releases/RELEASE-v2.2.5.0.md), and
  [`v2.2.5.0_CARGO_DENY_AUDIT.md`](v2.2.5.0_CARGO_DENY_AUDIT.md) (dependency
  advisory audit and accepted-findings dispositions, WI#1156). Older release
  v2.2.4.1 is in
  [its release notes](../releases/RELEASE-v2.2.4.1.md) with
  [`v2.2.4.0_CARGO_DENY_AUDIT.md`](v2.2.4.0_CARGO_DENY_AUDIT.md) (WI#1027) and
  [`v2.2.4.0_WI1112_P521_KEY_ROTATION_DECISION.md`](v2.2.4.0_WI1112_P521_KEY_ROTATION_DECISION.md)
  (companion decision record).
- Historical release evidence, retained for provenance and **not** current
  procedure: [`v2.1.6.0_CARGO_DENY_AUDIT.md`](v2.1.6.0_CARGO_DENY_AUDIT.md)
  (dependency advisory audit and accepted-findings dispositions),
  [`v2.1.6.0_OPEN_WORK_ITEMS_STATUS.md`](v2.1.6.0_OPEN_WORK_ITEMS_STATUS.md)
  (open work-item audit with per-item repository disposition, sorted by
  release label), and the release before it:
  [`v2.1.5.0_CARGO_DENY_AUDIT.md`](v2.1.5.0_CARGO_DENY_AUDIT.md),
  [`v2.1.5.0_OPEN_WORK_ITEMS_STATUS.md`](v2.1.5.0_OPEN_WORK_ITEMS_STATUS.md).
  Each describes the tree it audited, not the current one.
- [`ROADMAP_2027.md`](ROADMAP_2027.md) and
  [`RELEASE_CADENCE.md`](RELEASE_CADENCE.md) define forward planning.
- [`SUNBURST_BUG_LIST.md`](SUNBURST_BUG_LIST.md),
  [`COORDINATION_FIXES.md`](COORDINATION_FIXES.md), and
  [`UI_FIX_SUGGESTIONS.md`](UI_FIX_SUGGESTIONS.md) retain unresolved or
  deployment-verification follow-ups alongside their completed findings.

## Archive boundary

Completed release evidence, superseded roadmaps, review snapshots, and old
checklists are in [`history/`](history/README.md). Archived release notes live
in [`../releases/`](../releases/). Do not add new raw CI transcripts, assistant
session output, or one-line placeholders; use the CI job or Git history as the
source of record. Previously committed, cited excerpts in the archive are
retained only as historical evidence.
