# Release Notes for LunarWing v2.2.4.0

## Codename: Saki-yomi (先読み) — "Foresight."

**FIRST DRAFT COPY**

> The move not yet made,<br>
> read three moves past the board's edge —<br>
> the hand arrives first. 先読み

*A clan endures by what it sees coming.*

Shinobi endured, Kuran built the connections and the clan house, and Metsuke
set the inspector within it. But an inspector who watches only the present
learns the shape of a failure after it has already landed.

**Saki-yomi is that foresight: the move read before it is played, the failure
named while it is still only a likelihood.**
This release is shaped by that discipline. The clan's own instruments learn
to say only what they can prove. An escalation page that reaches no one names
itself instead of failing silently. A post-smoke probe lets the harness check
a test tenant after traffic, not only before it. Worker health listeners
default to loopback,
and an SSH-agent socket is paired with a client that a built-image gate can
actually execute. Installed extensions gain a history of their own, rather
than borrowing the identity of the daemon beside them.

Beyond the watch, key exchange becomes an explicit policy, vulnerable pins
are replaced in the affected lockfiles, and the checks that promise to see a
failure are given negative controls that prove they can refuse one.

**Draft status — 2026-12-13, third pass.** This is a first draft, not a
release or a declaration that protected release gates passed. Claims and pins
below are checked against development head
`89aa9bd55f1c5f4b3bf64e879f75c32c3d39aa22`, covering changes reachable since
`v2.2.3.0`, including the `v2.2.3.1` patch. The first pass pinned
`cc88266942801bb114e5bb471ed809d8c89f7dd9`, the second
`284e2a4a200b957c2ec1a55f9336bcf9eb3d83f5`; [WI #1140][wi1140],
[WI #1141][wi1141], [WI #1142][wi1142], [WI #1143][wi1143] and
[WI #1145][wi1145] landed after the first pin, and [WI #1146][wi1146],
[WI #1147][wi1147] and [WI #1150][wi1150] after the second. All are described
below.
**Release date: not yet set.** Recheck the final tree, worker publication
evidence and advisory state before tagging; the pre-tag secret-history
baseline has since been re-refreshed and measured clean, so what remains is
the tag pipeline's own `secret-history` job rather than an unpinned baseline.
The codename and artistic starting point come from the maintainer's decision
and the later block on [WI #1056][wi1056]; [WI #1029][wi1029] tracked the
first draft, [WI #1139][wi1139] the first update,
[WI #1144](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1144)
the second pass, and
[WI #1149](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1149)
this third one.

## Highlights

- **Read the connection before trusting the policy.** SSH, outbound TLS and
  PostgreSQL TLS now have explicit `hybrid-first`, `hybrid-required` and
  `classical-only` key-exchange policies. Negotiated algorithm telemetry and
  wire-proof tests distinguish a hybrid session from a classical fallback.
  This is hybrid key establishment, not a conversion of authentication,
  OMEMO or every tunnel to post-quantum cryptography.
  ([WI #1051](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1051),
  [!3052][mr3052], [!3068][mr3068];
  [WI #1052](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1052),
  [!3036][mr3036];
  [WI #1053](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1053),
  [!3053][mr3053].)
- **An installed extension is no longer presumed current because the daemon
  is current.** Build provenance, independent registry-baseline checks,
  explicit verification and an opt-in periodic refresh detect stale WASM
  artifacts between daemon releases. Forward upgrades require a successful
  WASM build; failure recovery deliberately preserves the previous working
  artifacts if rebuilding fails.
  ([WI #1085](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1085),
  [!3099][mr3099], [!3113][mr3113], [!3165][mr3165], [!3179][mr3179],
  [!3190][mr3190];
  [WI #1137](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1137),
  [!3209][mr3209].)
- **Worker exposure checks reach the built image, and a routable health bind
  is refused at startup.** Health listeners default to loopback on all five
  worker lanes. The SSH-agent socket matrix is an allowlist, socket-enabled
  runtime images must provide a usable SSH client, and protected candidate jobs
  include a built-image SSH probe and a negative control. Pebble now installs
  the client its task socket already required. The Pebble exposure gate no
  longer reads source alone: it scans the environment surfaces that can
  republish the unauthenticated listener, pins the resolver's default rather
  than one fallback literal, and `bind_addr` fails closed at startup unless
  `HEALTH_BIND_HOST_ALLOW_ROUTABLE=1`. The refusal is applied to the resolved
  address, so a routable default cannot return past it. These are lane-scoped
  drift checks, not a boundary against a compromised agent.
  ([WI #1089](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1089),
  [!3098][mr3098];
  [WI #1097](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1097),
  [!3158][mr3158], [!3180][mr3180], [!3196][mr3196], [!3206][mr3206];
  [WI #1120](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1120),
  [!3182][mr3182];
  [WI #1127](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1127),
  [!3195][mr3195];
  [WI #1128](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1128),
  [!3187][mr3187];
  [WI #1131](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1131),
  [!3204][mr3204];
  [WI #1143][wi1143], [!3222][mr3222];
  [WI #1145][wi1145], [!3228][mr3228].)
- **Operational health reports become more actionable, and a read-only probe
  can no longer end the process.** Missing paging configuration is visible,
  disabled vision is not a permanent critical, XMPP health no longer requires a
  separately installed `nc`, and the new `postsmoke-probe` command lets an
  operator or harness check health after exercising the tenant rather than
  reuse a pre-workload result. The ports-registry v19 vision probe no longer
  aborts mt-admin when a rootless tenant has no OS account: read-only container
  predicates answer through a contained call, and the containment now reaches
  the OpenRC sidecar-asset renderers, `stop_tenant_vision` and `stop_worker` as
  well as the systemd twins. A provably account-less tenant is recorded
  `vision.mode=disabled` instead of pinning the registry at v18 on every
  subcommand — but only when its former identity is **also** proven idle. A gone
  account is not proof that the workloads are gone, and a sidecar of the former
  uid can outlive `userdel` and keep serving OCR, so the account half alone no
  longer silences a live service: a tenant whose former identity cannot be
  proven idle keeps the conservative answer. An account that merely fails to
  resolve still counts as present.
  ([WI #1133](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1133),
  [!3201][mr3201];
  [WI #1134](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1134),
  [!3203][mr3203];
  [WI #1135](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1135),
  [!3210][mr3210];
  [WI #1136](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1136),
  [!3202][mr3202];
  [WI #1142][wi1142], [!3223][mr3223];
  [WI #1146][wi1146], [!3235][mr3235];
  [WI #1147][wi1147], [!3234][mr3234].)

## Security fixes

### Key exchange and evidence

`LUNARWING_SSH_KEX_POLICY`, `LUNARWING_TLS_KEX_POLICY` and
`LUNARWING_DB_TLS_KEX_POLICY` select the same three policy names for separate
paths. `hybrid-first` is the default and permits a classical fallback;
`hybrid-required` rejects classical-only negotiation; `classical-only` is
the migration escape hatch. SSH also checks rekeys. Algorithm names are
recorded without key material. The HTTPS path uses the local reqwest patch
and the rig observer to expose the negotiated TLS group rather than infer it
from configured preferences.

The outbound policy is activated after bootstrap environment loading and
before client creation. A conflicting process provider is fatal when a
recognized policy was explicitly requested; otherwise it warns. Startup
policy diagnostics are retained until tracing is installed. PostgreSQL has
its own connector policy, independent of the outbound HTTP setting. The CI
wire-proof lanes cover SSH, TLS/reqwest and PostgreSQL; the PostgreSQL proof
requires its test server rather than silently claiming success without it.
([WI #1073](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1073),
[!3082][mr3082];
[WI #1074](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1074),
[!3062][mr3062];
[WI #1083](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1083),
[!3092][mr3092];
[WI #1090](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1090),
[!3090][mr3090];
[WI #1092](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1092),
[!3101][mr3101].)

`ssh_git` now accounts for the installed OpenSSH client's supported KEX names
instead of sending an unsupported ML-KEM name to every older client. See
the client-version matrix before selecting `hybrid-required`.
([WI #1070](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1070),
[!3057][mr3057].)

**Rosenpass is upstream-deprecated.** NetBird deprecated it in v0.82.0 and a
replacement is expected. The sandbox sidecar has opt-in
`SANDBOX_TUNNEL_NETBIRD_ROSENPASS` and
`SANDBOX_TUNNEL_NETBIRD_ROSENPASS_PERMISSIVE` settings; both default off in
code. The fleet decision is permissive enablement where configured, not a
new mandatory mesh policy. Both settings survive tenant environment
re-rendering. Expect a migration; the gateway's host NetBird enrollment is
a separate path.
([WI #1064](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1064),
[!3037][mr3037];
[WI #1065](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1065),
[!3046][mr3046]; [decision record](docs/ops/WI1064_ROSENPASS_SCOPE.md).)

### Untrusted extension records and runtime configuration

- **Tenant-writable artifact records no longer authorize root path reads or
  writes.** Publication uses root-private staging followed by the tenant-side
  atomic writer, after an ownership handoff using the tenant's actual primary
  group. Parent permissions are normalized without adding write bits, and
  publication failures fail the install. Verification treats the record as
  untrusted: it constrains artifact and registry paths, reconciles disk contents,
  and opens artifacts and the record through contained, non-blocking
  descriptors. A FIFO flip must not wedge verification or the health tick.
  ([WI #1099](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1099),
  [!3139][mr3139], [!3148][mr3148];
  [WI #1100](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1100),
  [!3153][mr3153];
  [WI #1113](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1113),
  [!3164][mr3164];
  [WI #1115](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1115),
  [!3163][mr3163];
  [WI #1116](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1116),
  [!3162][mr3162];
  [WI #1125](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1125),
  [!3181][mr3181].)
- **OpenCode 2 endpoint drift is detected, not prevented.** The launchers
  replace planted config/endpoint-record paths before writing. `/config`
  compares the effective endpoint with the rendered record, treats unreadable
  or unresolved documents as failures, reads JSONC with the supported upstream
  syntax, and follows the reviewed discovery order. An explicit null no
  longer masquerades as inheritance. Threaded health serving keeps one
  blocked config request from monopolizing liveness. This does not make the
  task-owned configuration immutable or turn the endpoint into an egress
  boundary.
  ([WI #1039](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1039),
  [!3021][mr3021];
  [WI #1042](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1042),
  [!3024][mr3024];
  [WI #1046](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1046),
  [!3047][mr3047];
  [WI #1047](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1047),
  [!3034][mr3034];
  [WI #1071](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1071),
  [!3074][mr3074];
  [WI #1072](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1072),
  [!3058][mr3058];
  [WI #1084](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1084),
  [!3085][mr3085];
  [WI #1088](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1088),
  [!3093][mr3093].)

### Worker exposure gate and untrusted worker revisions

- **Pebble's exposure gate no longer passes a republishable image.** The gate
  introduced by WI #1131 read source text only, so an image environment that
  set `HEALTH_BIND_HOST` to a routable address satisfied every assertion while
  republishing the unauthenticated health listener on the tenant's L2-switched
  egress network, which never enters the per-tenant forward chain. The gate
  now scans the Dockerfile, compose file, `.env.example` and every
  `entrypoint*.sh` launcher, strips comments before scanning so documenting
  the opt-in is not itself a failure, and pins the resolver's default rather
  than a single fallback literal — closing a routable default synthesized as a
  constructor, a legacy `ENV NAME value` space form and a newly added launcher.
  `bind_addr` applies the loopback check to the resolved address through
  `checked_bind_addr`, so an early return cannot bypass the refusal. This
  covers the tenant-writable `pebble.env` that no lane-scoped assert can read.
  ([WI #1143][wi1143], [!3222][mr3222];
  [WI #1145][wi1145], [!3228][mr3228].)
- **A tenant revision without the verifier is archived, not refused.**
  `_archive_worker_source` named the opencode2 out-of-band verifier
  unconditionally, while the verifier only exists from `v2.1.7.0` and the lane
  directory from `v2.1.2.0`. A tenant in `v2.1.2.0`–`v2.1.6.0` therefore died at
  `git archive` (rc=128) with a message blaming the operator checkout. Both
  optional paths are now probed at the tenant revision; such a revision has no
  verifier to run, so the out-of-band check is skipped with a WARNING that an
  unverified image is being promoted. Upgrade to `v2.1.7.0` or newer and
  rebuild to get the check back.
  ([WI #1140][wi1140], [!3229][mr3229].)

### Dependencies and supply-chain gates

- Wasmtime and WASI are pinned to **48.0.11**, with the matching cache patch
  and ban floors, replacing the affected 48.0.10 line. The dated crate audit
  covers the fourteen-advisory batch; it is not evidence for future registry
  or advisory state.
  ([WI #1048](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1048),
  [!3028][mr3028];
  [WI #1027](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1027),
  [!3029][mr3029]; [audit](docs/ops/v2.2.4.0_CARGO_DENY_AUDIT.md).)
- `serde_json` is **1.0.157**, the Serde family **1.0.230**, `ecdsa`
  **0.17.1**, and `p521` **0.14.1** at this draft head. The affected lockfiles
  and vendor tree move together. The P-521 upgrade closes the vulnerable
  pairing underlying RUSTSEC-2026-0662. The repository assessment found no
  LunarWing-held long-prehash signer requiring rotation, but this does not
  clear keys used by out-of-tree tools: follow the advisory if deterministic
  signing used a prehash of 66 bytes or more on the affected versions, or
  that use cannot be ruled out.
  ([WI #1087](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1087),
  [!3087][mr3087];
  [WI #1108](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1108),
  [commit fb0154111](https://git.lunarwing.org/lunarwing/lunarwing2/-/commit/fb0154111);
  [WI #1112](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1112),
  [!3159][mr3159];
  [rotation decision](docs/ops/v2.2.4.0_WI1112_P521_KEY_ROTATION_DECISION.md).)
- The generic sandbox now shares the **20261205T023315Z** Debian snapshot
  with all five worker Dockerfiles. CI checks that sixth pin and its
  monotonic floor. An explicit sandbox snapshot override warns on stderr
  without corrupting the captured build argument or input digest.
  ([WI #1040](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1040),
  [!3027][mr3027];
  [WI #1062](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1062),
  [!3050][mr3050];
  [WI #1076](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1076),
  [!3067][mr3067].)
- A failed advisory-database fetch can fall back once to a cached database
  in the satellite sweep, with that evidence labelled as cached rather than
  current. Actual findings remain failures.
  ([WI #1044](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1044),
  [!3042][mr3042].)

## Room and group conversations

The previous release's explicit room stamps, group-scoped prompts,
private-context exclusions, approval gates and tool-result image filtering
remain the baseline. They are not new 2.2.4.0 features. In particular, an
extension-artifact refresh or worker upgrade does not replace a custom
channel's obligation to mark shared messages correctly. See the
[v2.2.3.0 room contract](docs/releases/RELEASE-v2.2.3.0.md#room-and-group-conversations)
and the carried-forward privacy limitations below.

## Agent runtime and turn handling

- Terminal broken tools are named and announced rather than repeatedly
  counted as actionable repairs. Repair attempts are charged, terminal
  warnings are visible, and recovery followed by a new failure clears the
  old manual-alert suppression so repair can run again.
  ([WI #1043](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1043),
  [!3025][mr3025];
  [WI #1063](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1063),
  [!3049][mr3049].)
- Routine dispatch re-probes sandbox availability rather than trusting the
  boot-time snapshot indefinitely; repeated routine failures escalate.
  Mission notification evidence follows delivery rather than preceding a
  failed channel broadcast.
  ([WI #1045](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1045),
  [!3026][mr3026];
  [WI #1060](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1060),
  [!3048][mr3048].)
- Test-channel snapshots use synchronous locks instead of `try_lock().expect()`;
  interrupt-ingress tests no longer use fragile wall-clock assertions. SSH
  test-channel drains retain data that arrives after exit status. Integration
  tests now reap an aborted throwaway PostgreSQL server and bound terminal
  response waits with diagnostics. The LunarDepth task-runner cancellation test
  synchronizes on the upstream `connection` event — a deterministic observable
  for the runner's acceptance state — instead of aborting after a fixed 25 ms,
  which reddened the lane's candidate build and cascaded into four master jobs
  on a loaded runner.
  ([WI #1037](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1037),
  [!3017][mr3017];
  [WI #1061](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1061),
  [!3039][mr3039];
  [WI #1067](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1067),
  [!3051][mr3051];
  [WI #1098](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1098),
  [!3112][mr3112];
  [WI #1109](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1109),
  [!3160][mr3160], [!3176][mr3176];
  [WI #1141][wi1141], [!3225][mr3225].)
- The mt-admin shell harness pins `stop_tenant_vision` on its own property
  again. Hoisting the account-gone guard above every runtime call made the
  disabled-tenant path legitimately ask the runtime — `tenant_rootless_account_gone`
  calls `ensure_container_runtime` — while the case still asserted that no
  `ensure-runtime` call is ever recorded, an assertion that encoded the
  pre-hoist ordering. That reddened `shell-harnesses` on every pipeline rather
  than one MR, because the failure sat in merged code. The case now stubs the
  guard's account probe to "present" so the assertion keeps testing what it was
  written for — a tenant with nothing to tear down must not touch the runtime —
  instead of being deleted.
  ([WI #1150][wi1150], [!3238][mr3238].)

## Tools, extensions and computer use

- The GitLab WASM tool returns bounded raw-byte file windows instead of
  allocating an entire large encoded source file until Wasmtime traps.
  Its registry pin is now `0.1.24` after subsequent lock-driven bumps; the
  bounded-file change first landed at `0.1.22`.
  ([WI #1049](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1049),
  [!3033][mr3033].)
- Capability sidecars can again declare the documented `hooks` key. Registry
  and source-capability versions, including `wit_version`, are cross-checked.
  Startup stale-build auditing runs off the boot path, accounts for suffixed
  registry names, and reports non-semver comparisons as unverifiable rather
  than pretending they were compared.
  ([WI #1033](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1033),
  [!3014][mr3014];
  [WI #1077](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1077),
  [!3080][mr3080], [!3091][mr3091], [!3097][mr3097], [!3107][mr3107];
  [WI #1094](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1094),
  [!3106][mr3106];
  [WI #1096](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1096),
  [!3108][mr3108].)
- Refresh provenance distinguishes a successful build from cached or
  installed-only bytes. Exact registry identity and versionless or missing
  sidecars cannot silently disable the baseline check; missing/corrupt
  records do not suppress an independent sweep of installed `.wasm` files.
  ([WI #1103](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1103),
  [!3123][mr3123];
  [WI #1105](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1105),
  [!3134][mr3134];
  [WI #1106](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1106),
  [!3130][mr3130];
  [WI #1114](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1114),
  [!3174][mr3174];
  [WI #1117](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1117),
  [!3178][mr3178];
  [WI #1130](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1130),
  [!3197][mr3197].)
- Computer-use input waiting on a human approval can refresh a frame that
  was valid when issued but expired during the wait. The connector captures
  the same output and area again, rechecks the coordinates and sends the
  pending input only if the pixel grid still matches. A resized or rescaled
  output is refused. This removes an extra model turn, not the need to
  inspect the action's result.
  ([WI #1041](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1041),
  [!3043](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3043).)

## Worker containers and external lanes

Kimi Code moves to **2.9.0** and OpenCode 2 to **v2.4.4**. The worker record
documents reviewed source anchors, local image builds and the Kimi real-CLI
hook proof. These are distinct from final protected candidate publication,
scan and promotion. The v2.4.4 Console-policy evaluation remains
**INCONCLUSIVE** because the Console instruction control was not observed;
it is not a certified pass.
([WI #1031](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1031),
[!3018][mr3018]; [worker record](docs/ops/WORKER-CONTAINERS.md).)

Worker Quadlets are staged and committed as a task-first pair, with orphan
bridge repair that leaves a live managed bridge alone. LunarDepth's route
validator is resolved from the operator checkout rather than a tenant-root
override. The SSH preflight checks the selected target revision before
building candidates, so an older target that cannot satisfy the operator's
SSH requirement is refused before stopping the tenant; use the documented
target-checkout workflow for that case.
([WI #1034](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1034),
[!3016][mr3016];
[WI #1095](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1095),
[!3111][mr3111];
[WI #1138](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1138),
[!3211][mr3211].)

### Worker/upstream pins at the draft head

These are the checked-in pins, not claims about the newest upstream version
or the images currently deployed on a tenant.

| Worker | Pin |
|---|---|
| Kimi Code | `2.9.0`, pinned by `kimi-cli/package-lock.json` |
| OpenCode v1 | `v1.19.6` — `f4e363c8295fa90a03dddc451882fffe8fbce357` |
| OpenCode 2 | `v2.4.4` — `5b84793faccfc258d866080ae3d9bdc3586c6ae9` |
| Pebble | `2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b` |
| LunarDepth | `30dd277ec10e23ef628b43742e9607f3b44989d5` (`0.2.1-alpha.1` in the worker record) |
| Shared Debian snapshot | `20261205T023315Z`, including the generic sandbox |
| Node / Bun / LunarDepth pnpm | `22.23.4` / `1.4.4` / `11.7.0` |

## Operations and tenant lifecycle

- **XMPP starts verify identity, not just a path.** A surviving bridge is
  compared with the on-disk executable by device/inode and checked against
  the expected authenticated build identity. A provably stale managed bridge
  is repaired and confirmed before stack startup; post-start verification
  still stops the daemon if the bridge cannot be verified. This is not a
  claim that the affected production-tenant upgrade has been demonstrated.
  ([WI #1091](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1091),
  [!3109][mr3109], [!3149][mr3149].)
- **Health distinguishes intent from failure.** The notification component
  distinguishes disabled paging from a missing Gotify token, and self-heal
  exposes a dead escalation tier. The vision registry can record
  `vision.mode=disabled` for a tenant with no sidecar (ports-registry v19).
  XMPP health uses its authenticated probe without an `nc -z` dependency.
  The `postsmoke-probe` reports inconclusive results separately rather than
  treating them as successful health evidence. See the WIs and MRs in
  Highlights for these changes.
- **A read-only predicate can no longer end mt-admin.** `_ctr` calls `die`,
  which is a bare `exit 1`, so a predicate that only asks a question could
  terminate the process instead of returning an answer. Because
  `ports_registry_init` runs on every subcommand, one registry tenant with no
  OS account made every command — including the `remove-tenant` that would fix
  it — exit 1 before doing anything, and the registry never advanced past v18.
  Read-only container predicates now answer through `_ctr_probe` /
  `_ctr_inspect_probe`, which run their call in a subshell; the same
  containment covers the `status`, worker-status, worker-failure-log and
  systemd sidecar-asset predicates. Use the probe helpers for any new
  read-only `_ctr` call site.
  ([WI #1142][wi1142], [!3223][mr3223];
  [worker record](docs/ops/WORKER-CONTAINERS.md).)
- **The containment reached the OpenRC twins, and `stop_tenant_vision` asks
  its account guard first.** WI #1142 converted the systemd sidecar-asset
  renderers only, so both OpenRC renderers still called `_ctr_inspect` directly
  and `render-units <tenant>` — the documented repair path — died mid-render on
  a rootless tenant whose account is gone and whose vision/voice unit files are
  absent. `stop_tenant_vision` carried the same defect, and more sharply: the
  v19 migration records `vision.mode=disabled` for precisely that tenant, so
  the migration's own output short-circuited into the dying call and
  `remove-tenant` died on its first lane. All three call sites now use
  `_ctr_inspect_probe`, and `stop_tenant_vision` runs its account-gone guard
  before its first runtime call instead of after it. The probe discards stderr,
  so a predicate that cannot reach a broken runtime now reads as "no container"
  and skips the assets rather than rendering them: the right answer for a
  predicate that only asks a question, and the reason lanes that must not lose a
  container keep the direct call on purpose.
  ([WI #1146][wi1146], [!3235][mr3235];
  [worker record](docs/ops/WORKER-CONTAINERS.md).)
- **A gone account is no longer recorded as a silent monitoring loss.** The v19
  vision predicate short-circuited on `tenant_rootless_account_gone` alone,
  which proves only that the *account* is gone, not that the tenant's workloads
  are. A container of the former uid — or of its subordinate range — can outlive
  `userdel` and keep serving OCR, while `disabled` is permanent: the health
  pipeline drops the tenant from its targets and `start_tenant_vision`
  short-circuits, so a live sidecar lost coverage for good with no alarm. The
  predicate now pairs the account proof with `tenant_former_identity_idle`, the
  same pairing the stop and removal lanes already require. An identity that
  cannot be proven idle — a live former-uid process, a missing or malformed
  identity record, an unreadable process table or cgroup tree — falls through
  to the conservative container-store leg and stays probed.
  ([WI #1147][wi1147], [!3234][mr3234];
  [tenant configuration](docs/ops/TENANT-CONFIGURATION.md).)
- **PostgreSQL images are kept deliberate.** Dev compose and the XMPP harness
  are pinned to the reviewed tenant pgvector image rather than the drifting
  `pg16` tag. CI reads the effective postgres service when checking that pin.
  Image refresh detects a Debian base change and refuses the silent
  collation-risk upgrade path. The pgvector 1.0 document is an assessment,
  not an adoption or a database migration.
  ([WI #1122](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1122),
  [!3170][mr3170];
  [WI #1124](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1124),
  [!3175][mr3175];
  [WI #1126](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1126),
  [!3186][mr3186];
  [assessment](docs/ops/PGVECTOR-1.0-ASSESSMENT.md).)

## Documentation

The cycle refreshes channel and tool guides and adds the cryptographic
inventory, extension-artifact refresh runbook, P-521 rotation decision,
pgvector assessment and worker pin review. The approval-keypad proposal now
distinguishes an accepted approval submission from the eventual gate result
and corrects the pending-gates polling-cost explanation; it is not a shipped
hardware bridge.
([WI #1030](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1030),
[!3011](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3011);
[WI #1118](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1118),
[!3167][mr3167];
[WI #1119](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1119),
[!3171][mr3171].)

## Compatibility

| Area | Draft v2.2.4.0 tree |
|---|---|
| Core and owned packages | Eleven release-guard manifests at `2.2.4`; Rust 2024 for core, MSRV `1.96.1` |
| WASM runtime | Wasmtime/WASI `48.0.11`; matching `wasmtime-internal-cache` path patch and ban floors |
| HTTP / TLS / SSH | reqwest `0.13.5` (path patch), modern rustls `0.23.48`, russh `0.65.4` |
| Other selected locked pins | `ecdsa 0.17.1`, `p521 0.14.1`, Serde `1.0.230`, serde_json `1.0.157` |
| Held dependencies | rig-core `0.40.0`, html-to-markdown-rs `3.19.1` |
| Channel registry | darkirc `0.1.21`, multica `0.1.27`, weechat `0.2.22`, xmpp `0.1.30` |
| Tool registry | cavepony-tool `0.4.18`, gitlab `0.1.24`, gotify `0.1.12`, llm-context `0.1.16`, multica-bridge `0.1.18`, ssh `0.1.14`, vision-analyze `0.2.11`, voice-transcribe `0.1.15`, web-search `0.2.17` |
| Advisory policy | **15** entries in `[advisories].ignore` at the draft head; `yanked = "deny"`, `unsound = "all"` |
| Database | No SQL migration file changed since `v2.2.3.0`; PostgreSQL TLS connector changes are separate from the schema |
| Worker and sandbox inputs | See the worker/upstream table above; no floating upstream-version claim |

The acceptance-count discrepancy raised in WI #1029 has a dated answer: the
December 5 audit correctly counted **14**, not 18. The later PostgreSQL TLS
work added `RUSTSEC-2025-0134` (`rustls-pemfile`), bringing the current TOML
list to **15**. Do not reuse the earlier count as a tag-time verdict.

The crate sweep and vendor refresh are recorded in
[WI #1026](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1026)
([!3009][mr3009]). The version guard now enrolls all eleven shipped package
manifests, including the documented patch-ahead exception for multica.
([WI #1036](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1036),
[!3019][mr3019].)

## Upgrade Notes

1. **Rebuild the daemon, XMPP bridge and enabled WASM extensions.** Registry
   pins identify separately installed artifacts, not the daemon running next
   to them. Use `ic/scripts/lunarwing-mt-admin.sh verify-extensions <tenant>`
   and, where needed, `refresh-extensions <tenant>`. The successful forward
   upgrade path requires WASM; the failure-recovery path is deliberately
   non-strict and may restore the previous binary and artifacts. Read the
   upgrade's own result: a healthy restored tenant does not prove the upgrade
   landed. See [the refresh guide](docs/guides/EXTENSION-ARTIFACT-REFRESH.md).
2. **Rebuild worker images through protected candidate, scan and promotion
   gates.** Local builds and the pins in this draft are not publication
   evidence. Check health from inside the container's loopback context;
   unauthenticated worker health listeners no longer default to all
   interfaces. A target too old for the operator's SSH gate is rejected
   before worker candidate creation; do not bypass that rejection by tagging
   an unverified image.
3. **Choose KEX policy deliberately.** `hybrid-first` permits older peers;
   `hybrid-required` can break connectivity to a classical-only server.
   Review `ssh_git`'s OpenSSH version prerequisites and the independent
   PostgreSQL TLS setting. An explicit outbound policy conflicting with an
   already installed provider stops startup rather than leaving it inert.
   See [the crypto inventory](docs/security/crypto-inventory.md).
4. **Review P-521 signing keys used outside this repository.** The code
   assessment does not establish an external key's signing history. Apply
   [the rotation decision](docs/ops/v2.2.4.0_WI1112_P521_KEY_ROTATION_DECISION.md)
   to your inventory rather than assuming that a library update repairs an
   already exposed key.
5. **Enable periodic extension rebuilds only if wanted.**
   `HEALTH_EXTENSION_ARTIFACT_REFRESH=true` enables the maintenance step;
   `HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS` defaults to `604800`
   (seven days). Detection runs independently of the rebuild rate limit.
   Inspect failures; refresh errors do not abort the whole maintenance tick.
6. **Review host health configuration.** An intentionally disabled paging
   tier differs from a blank Gotify token. A tenant without a managed vision
   sidecar needs the disabled vision mode, not an unreachable default probe.
   Do not interpret a pre-smoke probe as post-workload health evidence.
7. **Do not publish a Pebble health listener without the explicit opt-in.**
   `bind_addr` exits 1 on a non-loopback address unless
   `HEALTH_BIND_HOST_ALLOW_ROUTABLE=1`; the refusal now applies to the
   resolved address, so a routable default cannot return past it. The lane
   asserts are source- and lane-scoped checks: a tenant's own `pebble.env` is
   outside every assert, which is why the runtime refusal is the layer that
   matters.
8. **Check the tenant revision before an opencode2 worker build.** A tenant in
   `v2.1.2.0`–`v2.1.6.0` has the lane directory but no out-of-band verifier, so
   its build skips that check and prints a WARNING that an unverified image is
   being promoted. Upgrade the tenant to `v2.1.7.0` or newer and rebuild to
   restore the check.
9. **Re-check any tenant the v19 migration already recorded `disabled`.** The
   idle-proof pairing in WI #1147 governs what `ports_migrate_v19` *writes*,
   and the migration only writes a mode that is absent, so a tenant recorded
   `vision.mode=disabled` by the earlier account-only predicate is not
   re-evaluated and stays out of the health target list. If such a tenant's
   former uid may still have been running a sidecar, confirm that directly
   before trusting the registry, and set the mode by hand if the record is
   wrong. See
   [the tenant configuration record](docs/ops/TENANT-CONFIGURATION.md).

## Known Limitations

This draft carries **16** limitations. It updates, rather than silently
repeats, the previous release's list.

1. **NetBird custom DNS remains unsupported.** The NetBird sandbox provider
   refuses `SANDBOX_TUNNEL_DNS`; use supported overlay nameserver groups.
2. **Harness redaction remains bounded and best-effort.** Encodings,
   fragments and unmarked truncation are not comprehensively covered. Worker
   isolation remains per task container, not per job sharing its UID.
3. **Wingtip's own socket transport remains future work.** The daemon socket
   protocol does not mean the terminal client has acquired the M4 socket and
   reconnect implementation.
4. **SSH authentication remains classical and policy is path-specific.**
   Hybrid KEX does not make Ed25519/ECDSA authentication post-quantum.
   Worker OpenSSH host-key policy is not the shared russh client policy.
5. **Harness job permissions still depend on launch umask.** Use the shipped
   restrictive service configuration; a hand-started daemon can create more
   broadly readable job directories.
6. **The shell Git preflight is not a general shell security boundary.**
   Unlike the old release's credential-free-only limitation, host-held HTTP
   credentials and per-remote writes are present in this tree. Their
   smart-HTTP proxy enforcement is not available inside opaque HTTPS
   CONNECT. Use forge permissions and branch protection; do not mistake
   command-text checks for repository authorization.
7. **Capability manifests still do not configure external worker containers.**
   Worker credentials and egress remain under mt-admin's per-tenant policy.
8. **Runtime estimates remain heuristic and in-memory.** A restart loses
   learned timing; no production cost baseline or SLA is established here.
9. **Computer-use live acceptance is narrower than its automated coverage.**
   The previous release's human-supervised Sway/wlr pass is not a new portal
   backend certification. The portal and additional interaction cases still
    need the live checklist. Expired-frame refresh preserves the pixel-grid
    check, not the semantic identity of what is under a coordinate; inspect
    the resulting screenshot after an action.
10. **Room silence is still a prompt instruction.** `NO_REPLY` handling does
    not suppress other model output merely because it should have stayed
    silent. Existing shared-conversation privacy gates remain required.
11. **OpenCode 2 Console withholding remains inconclusive at v2.4.4.** The
    December 4 evaluation observed four controls but not the Console
    instruction notice. Source review is not a substitute for that missing
    control; final bump acceptance must name this evidence gap.
12. **Held dependencies and standing advisory acceptances remain.** rig-core
    is still `0.40.0`, html-to-markdown-rs `3.19.1`, and the opt-in libSQL
    legacy TLS chain is not cleared. The default-graph guard and standing
    acceptance record remain part of the release gate.
13. **Not every transport has hybrid KEX proof.** OMEMO remains classical;
    gateway NetBird is a separate host-client path; Traefik/ACME termination
    is deployment-owned. Rosenpass is deprecated and optional. XMPP inherits
    the process TLS provider but has no per-connection negotiated-KEX row.
14. **Provenance and health are evidence, not attestation.** Tenant-owned
    records are validated but cannot prove arbitrary external builds.
    Config drift checks are detectors, not endpoint enforcement. A successful
    rollback can be healthy without completing an upgrade. Protected worker
    publication, affected-tenant upgrade proof and the `secret-history` job on
    the tag pipeline must be checked at the release head, not inferred from
    this draft.
15. **Worker exposure asserts are lane-scoped and do not bound a compromised
    agent.** The Pebble gate reads the lane's own sources and environment
    surfaces; the production bind value arrives in a tenant-writable
    `pebble.env` that no assert can read, so the startup refusal is the layer
    that covers it. An opencode2 tenant in `v2.1.2.0`–`v2.1.6.0` is promoted
    without the out-of-band verifier and is warned, not blocked. The egress
    allowlist remains the only boundary.
16. **The v19 `disabled` verdict is not re-derived once written, and the
    containment trade-off is real.** `ports_migrate_v19` writes a mode only when
    it is absent, so a tenant recorded `vision.mode=disabled` before WI #1147
    keeps that record even if its former identity was never proven idle; the
    registry is the health pipeline's only input, so a wrongly recorded tenant
    stays unprobed until an operator corrects it. Separately, `_ctr_probe`
    discards stderr by design: a predicate that cannot reach a broken runtime
    reads as "no container", which is the right answer for a question and the
    wrong one for a lane that must not lose a container. Lanes that cannot
    tolerate that keep the direct `_ctr` call on purpose.

### Carried-forward cuts and deferred work

The [v2.2.2.0 notes](docs/releases/RELEASE-v2.2.2.0.md) and
[v2.2.3.0 notes](docs/releases/RELEASE-v2.2.3.0.md) remain the historical
record; this draft does not reannounce their room-privacy, desktop-connector
or earlier guard work as new. The v2.2.3.1 patch refreshed only the
secret-history baseline, not functionality.

The earlier limits on Git credentials/writes are superseded by the current
manifest and proxy implementation, but HTTPS operation enforcement and
arbitrary shell authorization are still not promised. The held rig-core and
HTML-to-Markdown upgrades, Wingtip socket transport and the wider desktop
acceptance scope are not silently promoted into this release. The pgvector
1.0 assessment and approval-keypad bridge proposal are documentation, not
newly deployed capabilities.

In particular, the proposed AARCH64 acceptance ([WI #1058][wi1058]), pairing
approve-rate-limit repair ([WI #1068][wi1068]), broader agent coordination
and computer-use expansion are not claimed here. These belong to follow-up
work, not to the codename's promises. The [secret-history refresh, WI
#1057][wi1057] has landed and measured clean at this head; release publication
is still pending.

## Contributors

The `v2.2.3.0..284e2a4a2` history records contributions under these author
names: **cmcsun on Libera Chat, lunarwingorg, SweetieBot (autonomous), Rarity
(autonomous), Applejack (autonomous), crucible / Crucible, Paseo Lunarwing,
Baud and LunarWing**. This is an author-history acknowledgement, not an
independent count of people or a claim that every account is human.

<!-- Evidence links: MR numbers are taken from merge commits reachable at the draft head. -->
[wi1029]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1029
[wi1056]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1056#note_30053
[wi1057]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1057
[wi1058]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1058
[wi1068]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1068
[wi1139]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1139
[wi1140]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1140
[wi1141]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1141
[wi1142]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1142
[wi1143]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1143
[wi1145]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1145
[wi1146]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1146
[wi1147]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1147
[wi1150]: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1150
[mr3009]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3009
[mr3014]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3014
[mr3016]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3016
[mr3017]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3017
[mr3018]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3018
[mr3019]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3019
[mr3021]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3021
[mr3024]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3024
[mr3025]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3025
[mr3026]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3026
[mr3027]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3027
[mr3028]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3028
[mr3029]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3029
[mr3033]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3033
[mr3034]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3034
[mr3036]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3036
[mr3037]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3037
[mr3039]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3039
[mr3042]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3042
[mr3043]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3043
[mr3046]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3046
[mr3047]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3047
[mr3048]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3048
[mr3049]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3049
[mr3050]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3050
[mr3051]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3051
[mr3052]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3052
[mr3053]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3053
[mr3057]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3057
[mr3058]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3058
[mr3062]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3062
[mr3067]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3067
[mr3068]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3068
[mr3074]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3074
[mr3080]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3080
[mr3082]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3082
[mr3085]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3085
[mr3087]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3087
[mr3090]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3090
[mr3091]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3091
[mr3092]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3092
[mr3093]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3093
[mr3097]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3097
[mr3098]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3098
[mr3099]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3099
[mr3101]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3101
[mr3106]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3106
[mr3107]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3107
[mr3108]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3108
[mr3109]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3109
[mr3111]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3111
[mr3112]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3112
[mr3113]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3113
[mr3123]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3123
[mr3130]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3130
[mr3134]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3134
[mr3139]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3139
[mr3148]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3148
[mr3149]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3149
[mr3153]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3153
[mr3158]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3158
[mr3159]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3159
[mr3160]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3160
[mr3162]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3162
[mr3163]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3163
[mr3164]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3164
[mr3165]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3165
[mr3167]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3167
[mr3170]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3170
[mr3171]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3171
[mr3174]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3174
[mr3175]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3175
[mr3176]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3176
[mr3178]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3178
[mr3179]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3179
[mr3180]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3180
[mr3181]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3181
[mr3182]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3182
[mr3186]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3186
[mr3187]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3187
[mr3190]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3190
[mr3195]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3195
[mr3196]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3196
[mr3197]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3197
[mr3201]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3201
[mr3202]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3202
[mr3203]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3203
[mr3204]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3204
[mr3206]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3206
[mr3209]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3209
[mr3210]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3210
[mr3211]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3211
[mr3222]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3222
[mr3223]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3223
[mr3225]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3225
[mr3228]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3228
[mr3229]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3229
[mr3234]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3234
[mr3235]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3235
[mr3238]: https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3238
