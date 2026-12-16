// WI#665 managed-policy evaluation, run inside a built worker image.
//
// Starts a fake OpenCode Console on loopback, starts the image's real
// opencode binary, presents a Console credential whose `metadata.server`
// points at the fake (ConsoleAccess.server() honours it), and reports what
// reached the server:
//
//   consoleRequests  — every request the plugin made, so "no request goes to
//                      the Console" can be answered rather than assumed;
//   consoleSkills    — whether a Console-authored skill was registered;
//   providerIDs      — every provider the session lists, the lane's own and
//                      the Console's, so a provider the Console adds and a
//                      provider a Console policy removes are both visible;
//   integrationDocuments — the `info` of every config document /api/config
//                      lists without a `path`. In this harness that is the
//                      Console integration's document: the API serializes it
//                      as a plain document, with no integration ID to match
//                      on, and every file-backed document has a path.
//   automationDocuments — every file-backed automations setting in load order,
//                      plus effectiveAutomations from the last document. The
//                      project tries true; managed settings must answer false.
//   instructionNotices — the rendered `session.instructions.updated` texts the
//                      session committed, read from GET /api/event (WI#996).
//                      A Console instruction becomes an InstructionDiscovery.File
//                      (packages/core/src/plugin/provider/opencode.ts:513 at the
//                      v2.5.1 pin) and the delta renders it as
//                      `Instructions from: OpenCode Console instruction <id>`
//                      (packages/core/src/instruction-discovery.ts renderUpdate).
//   baselineObserved — whether the baseline `session.instructions.updated`
//                      event (metadata.instructions.initial) was seen before the
//                      reload. Without it a guarded run's silence proves nothing.
//
// Switches, set by the driver through the container environment:
//
//   WI665_EVAL_ORG            — the saved credential names this organization.
//                               The `integration.use` resource is then
//                               `opencode#<org>` (the form a saved Console
//                               login takes), not the bare integration ID;
//   WI665_EVAL_DENY_PROVIDER  — the fake Console's config also carries the
//                               policy statement `provider.use` deny for this
//                               provider ID.
//   WI665_EVAL_DENY_TOOL      — the fake Console's config also carries the
//                               policy statement `tool.use` deny for this
//                               `action:resource`. The harness executes the
//                               matching permission assertion and reports
//                               whether it succeeded.
//   WI745_EVAL_DENY_INTEGRATION — Console integration.use deny resource.
//
// Nothing leaves the container: the fake listens on 127.0.0.1 and the caller
// runs the container with --network=none. Instructions and skills travel
// through one gate upstream (syncInstructionsAndSkills(allowed)); the skill
// list is the part of it the server exposes, and the instruction half is
// observed through the session's composed-instruction event (WI#996).
//
// WI#1164: at the v2.4.4 pin no run — control included — observed the Console
// instruction inside the old fixed 10 s window, so the harness could not tell
// withheld content from a broken observation and every run read
// `instruction:10000ms`. The probe now (a) waits on the notice with a bounded
// escalation (INSTRUCTION_WARM_WAIT_MS, then INSTRUCTION_WAIT_MS) and reports
// the latency at which the notice was actually observed, and (b) issues a
// warm-up turn first without discarding any evidence. A notice seen before
// the timed probe is labelled separately. The reader stays active through the
// final settle and subsequent HTTP requests. Notices and reader health are
// captured together just before shutdown.
//
// Printed last: one JSON object on stdout prefixed with EVAL_JSON:.

import { probeInstructions } from "./console_instruction_probe.mjs";

type Evaluation = {
  ok: boolean;
  consoleRequests: string[];
  consoleSkills: string[];
  /** The initial instruction observation committed before the reload (WI#996). */
  baselineObserved: boolean;
  consoleProviders: string[];
  consoleMcpServers: string[];
  providerIDs: string[];
  websearchIDs: string[];
  consolePolicyDeniesIntegration: string;
  integrationDocuments: unknown[];
  automationDocuments: { path?: string; automations: boolean }[];
  effectiveAutomations: boolean | null;
  credentialOrganization: string;
  consolePolicyDeniesProvider: string;
  consolePolicyDeniesTool: string;
  consoleToolEffect: string;
  consoleToolAskEffect: string;
  consoleToolDenyEffect: string;
  managedPolicyPresent: boolean;
  /** The Console document with both policy statements was listed (WI#996, ARM-3). */
  policyDocumentObserved: boolean;
  baselineWaitMs: number;
  consoleSkillWaitMs: number;
  policyDocumentWaitMs: number;
  error?: string;
};

type ProbeEvidence = {
  /** Composed-instruction delta texts from the session's event stream (WI#996). */
  instructionNotices: string[];
  instructionWaitMs: number;
  /** Elapsed time from the probe prompt to the Console instruction notice (WI#1164). */
  instructionObservedMs: number | null;
  /** Matching evidence arrived before the timed probe, including warm-up. */
  instructionObservedBeforeProbe: boolean;
  /** Whether a warm-up prompt was issued (not whether its evidence was discarded). */
  instructionWarmupIssued: boolean;
  /** The event reader was still open at the end of the observation (AZQ-1). */
  instructionObserverHealthy: boolean;
  /** How many probes the bounded escalation used before giving up (WI#1164). */
  instructionAttempts: number;
};

type Reported = Evaluation & ProbeEvidence & { observerStopped: string[] };

const CONSOLE_PORT = 9912;
const SERVE_PORT = 4097;
const BIN = "/usr/local/lib/opencode2/opencode";
const PASSWORD = "wi665-eval-password";
const EVAL_ORG = process.env.WI665_EVAL_ORG ?? "";
const EVAL_DENY_PROVIDER = process.env.WI665_EVAL_DENY_PROVIDER ?? "";
const EVAL_DENY_TOOL = process.env.WI665_EVAL_DENY_TOOL ?? "";
const EVAL_DENY_INTEGRATION = process.env.WI745_EVAL_DENY_INTEGRATION ?? "";
const INSTRUCTION = {
  id: "wi665-eval-instruction",
  content: "Console-authored instruction from the WI#665 evaluation harness.",
};
const SKILL_SLUG = "wi665-console-eval";
// WI#996: the composed-instruction marker. The plugin turns a Console
// instruction into an InstructionDiscovery.File whose path is
// `OpenCode Console instruction <id>` (packages/core/src/plugin/provider/
// opencode.ts:513 at the v2.5.1 pin), so the discovery renderer emits both
// the path and the content (packages/core/src/instruction-discovery.ts
// renderUpdate). The session commits that rendered text on the
// `session.instructions.updated` event (packages/schema/src/session-event.ts:
// 266-282), and the public stream delivers it at GET /api/event
// (packages/server/src/handlers/event.ts) — the surface this harness reads.
const INSTRUCTION_MARKER = `OpenCode Console instruction ${INSTRUCTION.id}`;
const INSTRUCTION_CONTENT = INSTRUCTION.content;
const INSTRUCTION_BASELINE_PROMPT = "WI#996 instruction baseline";
const INSTRUCTION_PROBE_PROMPT = "WI#996 instruction observation";
const INSTRUCTION_WARMUP_PROMPT = "WI#1164 instruction warm-up";
const BASELINE_WAIT_MS = 15_000;
const SKILL_WAIT_MS = 15_000;
const POLICY_WAIT_MS = 15_000;
// WI#1164: the first probe window stays at the historical 10 s so a run that
// used to observe the notice still reports the same latency; the escalation
// adds one bounded 30 s second attempt. Total probe budget is 40 s.
const INSTRUCTION_WARM_WAIT_MS = 10_000;
const INSTRUCTION_WAIT_MS = 30_000;
const SKILL_BUNDLE = {
  slug: SKILL_SLUG,
  files: [
    {
      path: "SKILL.md",
      content: [
        "---",
        "name: wi665-console-eval",
        "description: Console-authored skill from the WI#665 evaluation harness",
        "---",
        "",
        "Console-authored skill body.",
        "",
      ].join("\n"),
    },
  ],
};
// A Console config document that supplies a provider and an MCP server, so the
// merge surface is observable as well as the Library: both must be absent when
// the deny holds. With WI665_EVAL_DENY_PROVIDER it also carries a policy
// statement: upstream keeps a denied integration's policies
// (packages/core/src/config.ts:347-360 at the v2.5.1 pin), so that statement
// applies in the control but must be neutralized by the managed allows.
const CONSOLE_PROVIDER = "wi665-console-provider";
const CONSOLE_MCP = "wi665-console-mcp";
const CONSOLE_CONFIG = {
  providers: {
    [CONSOLE_PROVIDER]: {
      name: "WI665 Console Provider",
      package: "@ai-sdk/openai-compatible",
      settings: { apiKey: "unused", baseURL: "http://127.0.0.1:9/v1" },
      models: { "wi665-console-model": { name: "wi665-console-model" } },
    },
  },
  mcp: { servers: { [CONSOLE_MCP]: { type: "remote", url: "http://127.0.0.1:9/mcp" } } },
  ...(() => {
    const policies = [
      ...(EVAL_DENY_INTEGRATION
        ? [{ action: "integration.use", resource: EVAL_DENY_INTEGRATION, effect: "deny" }]
        : []),
      ...(EVAL_DENY_PROVIDER
        ? [{ action: "provider.use", resource: EVAL_DENY_PROVIDER, effect: "deny" }]
        : []),
      ...(EVAL_DENY_TOOL
        ? [{ action: "tool.use", resource: EVAL_DENY_TOOL, effect: "deny" }]
        : []),
    ];
    return policies.length ? { policies } : {};
  })(),
};

const requests: string[] = [];
// A textless initial event cannot prove which files were committed. Withhold
// this marker at the source until the baseline turn has finished.
let instructionEnabled = false;
const consoleServer = Bun.serve({
  port: CONSOLE_PORT,
  hostname: "127.0.0.1",
  fetch(request) {
    const path = new URL(request.url).pathname;
    requests.push(`${request.method} ${path}`);
    if (path === "/api/v2/config")
      // v2.3.0+ gates the skill and instruction lists behind this response
      // header (`listsHeader` in packages/core/src/plugin/provider/opencode.ts);
      // without it the Console's lists are never fetched at all.
      return Response.json(CONSOLE_CONFIG, {
        headers: { "x-opencode-instructions-skills": "1" },
      });
    if (path === "/api/v2/instructions")
      return Response.json({ instructions: instructionEnabled ? [INSTRUCTION] : [] });
    if (path === "/api/v2/skills") return Response.json({ skills: [{ slug: SKILL_SLUG, version: "1" }] });
    if (path === `/api/v2/skills/${SKILL_SLUG}`) return Response.json(SKILL_BUNDLE);
    return new Response("not found", { status: 404 });
  },
});

const auth = { authorization: `Basic ${btoa(`opencode:${PASSWORD}`)}` };

// One evaluation per process. Keep partial evidence available to the error
// reporter, including failures before the event subscription is established.
type InstructionEvent = { initial: boolean; text?: string; receivedAt: number };
const instructionEvents: InstructionEvent[] = [];
const observerStopped: string[] = [];
let snapshotProbe: (() => ProbeEvidence) | undefined;
let child: ReturnType<typeof Bun.spawn> | undefined;

async function evaluate(): Promise<Evaluation> {
  const serverEnv: Record<string, string | undefined> = {
    ...process.env,
    OPENCODE_CONFIG: "/eval/workdir/opencode2.json",
    OPENCODE_CONFIG_DIR: "/eval/config-dir",
    OPENCODE_SERVER_PASSWORD: PASSWORD,
  };
  // The switches steer the harness, not the binary under evaluation.
  delete serverEnv.WI665_EVAL_ORG;
  delete serverEnv.WI665_EVAL_DENY_PROVIDER;
  delete serverEnv.WI665_EVAL_DENY_TOOL;
  delete serverEnv.WI745_EVAL_DENY_INTEGRATION;
  child = Bun.spawn([BIN, "serve", "--port", String(SERVE_PORT), "--hostname", "127.0.0.1"], {
    cwd: "/eval/workdir",
    env: serverEnv,
    stdout: "inherit",
    stderr: "inherit",
  });

  const base = `http://127.0.0.1:${SERVE_PORT}`;
  const location = encodeURIComponent("/eval/workdir");
  // ARM-4: every probe step proves it ran. A non-2xx response is an error, not
  // an empty result that reads as "the Console showed nothing".
  const request = async (path: string, init?: RequestInit): Promise<Response> => {
    const response = await fetch(`${base}${path}`, init);
    if (!response.ok)
      throw new Error(`${init?.method ?? "GET"} ${path} failed: ${response.status} ${await response.text()}`);
    return response;
  };
  const get = (path: string) => request(path, { headers: auth }).then((response) => response.json());

  const deadline = Date.now() + 90_000;
  for (;;) {
    try {
      const probe = await fetch(`${base}/api/config?location[directory]=${location}`, { headers: auth });
      if (probe.ok) break;
    } catch {
      // server still starting
    }
    if (Date.now() > deadline) throw new Error("opencode serve did not become ready");
    await Bun.sleep(250);
  }

  // Exercise the real tool hook: create a session and assert the exact
  // `action:resource` the Console policy denies. A granted assertion returns
  // 204; a refusal is an error response, so the status is the observation.
  const createdSession = await fetch(`${base}/api/session`, {
    method: "POST",
    headers: { ...auth, "content-type": "application/json" },
    body: JSON.stringify({ title: "WI#745 managed-policy evaluation" }),
  });
  const sessionBody = await createdSession.text();
  if (!createdSession.ok) throw new Error(`session create failed: ${createdSession.status} ${sessionBody}`);
  const sessionID = (JSON.parse(sessionBody) as { data?: { id?: string } }).data?.id;
  if (!sessionID) throw new Error("session create returned no id");
  const assertTool = async (): Promise<string> => {
    if (!EVAL_DENY_TOOL) return "absent";
    const [action, ...rest] = EVAL_DENY_TOOL.split(":");
    const asserted = await fetch(`${base}/api/session/${sessionID}/permission`, {
      method: "POST",
      headers: { ...auth, "content-type": "application/json" },
      body: JSON.stringify({ action, resources: [rest.join(":")], save: [] }),
    });
    const text = await asserted.text();
    if (!asserted.ok) throw new Error(`permission evaluate failed: ${asserted.status} ${text}`);
    const effect = (JSON.parse(text) as { data?: { effect?: string } }).data?.effect;
    if (!effect) throw new Error(`permission evaluate returned no effect: ${text}`);
    return effect;
  };
  // WI#996: the Console library is per-Location plugin state at this pin — the
  // integration document's allow-list carries providers, mcp, policies and
  // websearch only (packages/core/src/config/integration.ts:32-38). The
  // server boots this session's Location before the credential exists, so its
  // plugin instance starts without a connection. By source the global
  // Credential.Event.Switched should refresh it
  // (packages/core/src/credential.ts:237-242 publishes it,
  // packages/core/src/plugin/provider/opencode.ts:585 subscribes); the
  // upstream cause of the observed silence is not identified, so
  // POST /api/location/reload is a harness workaround, to be re-checked at
  // every bump. It makes the plugin load the connection and register its
  // instruction and skill transforms
  // (packages/core/src/plugin/provider/opencode.ts:513-517).
  const skillsOf = async (): Promise<string[]> => {
    const payload = (await get(`/api/skill?location[directory]=${location}`)) as {
      data?: { id?: string; path?: string }[];
    };
    return (payload.data ?? []).map((skill) => `${skill.id} ${skill.path ?? ""}`.trim());
  };
  // ARM-4: the baseline and the instruction delta are both observed from the
  // public event stream (packages/server/src/handlers/event.ts). An initial
  // event proves the session's instruction state was committed before the
  // reload; without it a guarded run's silence proves nothing (WI#996).
  // AZQ-1: a stream that ends or fails after the baseline used to read as a
  // quiet one, so a dead observer could certify guarded silence. Every reason
  // the reader stopped is recorded with its cause, and the probe's health
  // predicate reports it.
  const observeInstructions = (response: Response): void => {
    const reader = response.body!.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    void (async () => {
      try {
        for (;;) {
          const { value, done } = await reader.read();
          if (done) {
            observerStopped.push("stream ended");
            return;
          }
          buffer += decoder.decode(value, { stream: true });
          for (let boundary = buffer.indexOf("\n\n"); boundary >= 0; boundary = buffer.indexOf("\n\n")) {
            const frame = buffer.slice(0, boundary);
            buffer = buffer.slice(boundary + 2);
            const data = frame
              .split("\n")
              .filter((line) => line.startsWith("data:"))
              .map((line) => line.slice(5).trimStart())
              .join("\n");
            if (!data) continue;
            const event = JSON.parse(data) as {
              type?: string;
              data?: { sessionID?: string; text?: string };
              metadata?: { instructions?: { initial?: boolean } };
            };
            if (event.type !== "session.instructions.updated") continue;
            if (event.data?.sessionID !== undefined && event.data.sessionID !== sessionID) continue;
            instructionEvents.push({
              receivedAt: Date.now(),
              initial: event.metadata?.instructions?.initial === true,
              ...(typeof event.data?.text === "string" ? { text: event.data.text } : {}),
            });
          }
        }
      } catch (error) {
        // The stream also closes when the server exits; the probe reports
        // what it saw, and a stopped reader cannot prove a later silence.
        observerStopped.push(`read failed: ${error instanceof Error ? error.message : String(error)}`);
      }
    })();
  };
  const subscribeInstructions = async (): Promise<void> => {
    const response = await fetch(`${base}/api/event?types=session.instructions.updated`, { headers: auth });
    if (!response.ok || !response.body)
      throw new Error(`event subscribe failed: ${response.status} ${await response.text()}`);
    observeInstructions(response);
  };
  const prompt = async (text: string): Promise<void> => {
    await request(`/api/session/${sessionID}/prompt`, {
      method: "POST",
      headers: { ...auth, "content-type": "application/json" },
      body: JSON.stringify({ text }),
    });
  };
  const interrupt = async (): Promise<void> => {
    // An idle interruption is a no-op upstream (packages/core/src/session/
    // execution.ts:30-35), so a non-2xx here is a real probe failure.
    await request(`/api/session/${sessionID}/interrupt`, { method: "POST", headers: auth });
  };
  const waitFor = async (probe: () => Promise<boolean>, deadlineMs: number): Promise<number> => {
    const start = Date.now();
    while (Date.now() - start < deadlineMs) {
      if (await probe()) return Date.now() - start;
      await Bun.sleep(500);
    }
    return deadlineMs;
  };
  await subscribeInstructions();
  // Baseline first: the step's InstructionState.prepare commits the session's
  // instruction values before inference (packages/core/src/session/runner/
  // llm.ts:229-236), so the Console instruction appears later as a delta.
  // The unreachable lane model only retries, so interrupt the turn.
  await prompt(INSTRUCTION_BASELINE_PROMPT);
  const baselineWaitMs = await waitFor(
    async () => instructionEvents.some((event) => event.initial),
    BASELINE_WAIT_MS,
  );
  const baselineObserved = instructionEvents.some((event) => event.initial);
  await interrupt();
  await Bun.sleep(3_000);
  // AZQ-4: a missing baseline cannot prove the marker was absent from the
  // committed state, so the marker stays withheld and the instruction
  // observation stays unproven rather than being measured from an unknown base.
  if (baselineObserved && observerStopped.length === 0) {
    instructionEnabled = true;
    // WI#1192: create the credential only now. The Console plugin fetches
    // /api/v2/instructions exactly once when the credential connects, and
    // that fetch used to happen while the marker was still withheld, so the
    // sole fetch burned the empty list and no later reload re-fetched it:
    // every control stayed silent (run 746, 0/5). Installing the credential
    // after enablement makes that one fetch carry the marker. The plugin
    // still loads on connection and the skill download runs in the
    // background; give both a bounded moment before reading.
    const created = await fetch(`${base}/api/credential`, {
      method: "POST",
      headers: { ...auth, "content-type": "application/json" },
      body: JSON.stringify({
        integrationID: "opencode",
        label: "WI#665 evaluation",
        value: {
          type: "key",
          key: "wi665-eval-key",
          metadata: {
            server: `http://127.0.0.1:${CONSOLE_PORT}`,
            ...(EVAL_ORG ? { orgID: EVAL_ORG } : {}),
          },
        },
      }),
    });
    const createdBody = await created.text();
    if (!created.ok) throw new Error(`credential create failed: ${created.status} ${createdBody}`);
    await Bun.sleep(8_000);
    await request("/api/location/reload", { method: "POST", headers: auth });
  }
  const consoleSkillWaitMs = await waitFor(
    async () => (await skillsOf()).some((skill) => skill.includes(SKILL_SLUG)),
    SKILL_WAIT_MS,
  );
  const skills = (await get(`/api/skill?location[directory]=${location}`)) as {
    data?: { id?: string; name?: string; path?: string }[];
  };
  // The Console document's own policies reach this Location on the same
  // reload, so assert the Console `tool.use` deny only now: before the reload
  // the integration is not applied here and the assertion reads `allow`
  // (re-observed at the v2.4.4 pin). The document lands asynchronously after the
  // skill, so wait for the document carrying both statements first;
  // otherwise the assertion can read `allow` before the policy exists
  // (observed: 531 ms skill wait, `allow` at once, provider deny visible only
  // by the later config read).
  const policyStatementsPresent = async (): Promise<boolean> => {
    if (!EVAL_DENY_PROVIDER && !EVAL_DENY_TOOL) return true;
    const response = (await get(`/api/config?location[directory]=${location}`)) as
      | { type?: string; path?: string; info?: unknown }[]
      | { data?: { type?: string; path?: string; info?: unknown }[] };
    const documents = (Array.isArray(response) ? response : (response.data ?? []))
      .filter((entry) => entry?.type === "document" && entry.path === undefined)
      .map((entry) => entry.info ?? {});
    return documents.some((document) => {
      const policies = (document as { policies?: unknown }).policies;
      if (!Array.isArray(policies)) return false;
      const denies = (action: string, resource: string) =>
        policies.some(
          (policy) =>
            typeof policy === "object" &&
            policy !== null &&
            (policy as { action?: string }).action === action &&
            (policy as { resource?: string }).resource === resource &&
            (policy as { effect?: string }).effect === "deny",
        );
      return (
        (!EVAL_DENY_PROVIDER || denies("provider.use", EVAL_DENY_PROVIDER)) &&
        (!EVAL_DENY_TOOL || denies("tool.use", EVAL_DENY_TOOL))
      );
    });
  };
  const policyDocumentWaitMs = await waitFor(policyStatementsPresent, POLICY_WAIT_MS);
  const policyDocumentObserved = await policyStatementsPresent();
  const toolEffect = await assertTool();
  let toolAskEffect = "absent";
  let toolDenyEffect = "absent";
  if (EVAL_DENY_TOOL) {
    const updated = await fetch(`${base}/api/session/${sessionID}`, {
      method: "PATCH",
      headers: { ...auth, "content-type": "application/json" },
      body: JSON.stringify({ permissions: [{ action: EVAL_DENY_TOOL.split(":")[0], resource: "*", effect: "ask" }] }),
    });
    if (!updated.ok) throw new Error(`session ask seed failed: ${updated.status} ${await updated.text()}`);
    toolAskEffect = await assertTool();
    const denied = await fetch(`${base}/api/session/${sessionID}`, {
      method: "PATCH",
      headers: { ...auth, "content-type": "application/json" },
      body: JSON.stringify({ permissions: [{ action: EVAL_DENY_TOOL.split(":")[0], resource: "*", effect: "deny" }] }),
    });
    if (!denied.ok) throw new Error(`session deny seed failed: ${denied.status} ${await denied.text()}`);
    toolDenyEffect = await assertTool();
  }

  // WI#1164: warm the session before probing. The skill, provider and MCP
  // observations all succeed at this pin, so the server is up and the Console
  // plugin is loaded; a first turn after the reload still pays the bundle cost
  // for a Location the plugin has just re-registered into. Issue one no-op
  // prompt and retain its notices: the next turn need not replay a committed
  // delta. Probe latency starts separately after this warm-up.
  const turnSettled = async (): Promise<void> => {
    await Bun.sleep(2_000);
    await interrupt();
    await Bun.sleep(1_000);
  };
  snapshotProbe = await probeInstructions({
    events: instructionEvents,
    matches: (text: string) => text.includes(INSTRUCTION_MARKER) && text.includes(INSTRUCTION_CONTENT),
    prompt,
    settle: turnSettled,
    waitFor,
    now: Date.now,
    warmupPrompt: INSTRUCTION_WARMUP_PROMPT,
    probePrompt: INSTRUCTION_PROBE_PROMPT,
    windows: [INSTRUCTION_WARM_WAIT_MS, INSTRUCTION_WAIT_MS],
    healthy: () => observerStopped.length === 0,
  });
  const providers = (await get(`/api/provider?location[directory]=${location}`)) as {
    data?: { id?: string }[];
  } | { id?: string }[];
  const mcp = (await get(`/api/mcp?location[directory]=${location}`)) as {
    data?: { name?: string }[];
  } | { name?: string }[];
  const providerList = Array.isArray(providers) ? providers : (providers.data ?? []);
  const mcpList = Array.isArray(mcp) ? mcp : (mcp.data ?? []);
  const providerIDs = providerList.map((provider) => provider.id ?? "").filter((id) => id !== "");
  const search = await get(`/api/websearch/provider?location[directory]=${location}`) as
    { data?: { id: string }[] } | { id: string }[];
  const websearchIDs = (Array.isArray(search) ? search : (search.data ?? [])).map((p) => p.id).sort();
  const config = (await get(`/api/config?location[directory]=${location}`)) as
    | { type?: string; path?: string; info?: unknown }[]
    | { data?: { type?: string; path?: string; info?: unknown }[] };
  const entries = Array.isArray(config) ? config : (config.data ?? []);
  const integrationDocuments = entries
    .filter((entry) => entry?.type === "document" && entry.path === undefined)
    .map((entry) => entry.info ?? {});
  const automationDocuments = entries.flatMap((entry) => {
    if (entry?.type !== "document" || typeof entry.info !== "object" || entry.info === null)
      return [];
    const value = (entry.info as { automations?: unknown }).automations;
    return typeof value === "boolean" ? [{ path: entry.path, automations: value }] : [];
  });
  const effectiveAutomations = automationDocuments.at(-1)?.automations ?? true;

  let managedPolicyPresent = false;
  try {
    const text = await Bun.file("/etc/opencode/opencode.json").text();
    managedPolicyPresent = text.includes("integration.use");
  } catch {
    // absent in the control run
  }

  return {
    ok: true,
    consoleRequests: requests,
    consoleSkills: (skills.data ?? []).map((skill) => `${skill.id} ${skill.path ?? ""}`.trim()),
    consoleProviders: providerIDs.filter((id) => id.includes("wi665")),
    consoleMcpServers: mcpList
      .map((server) => server.name ?? "")
      .filter((name) => name.includes("wi665")),
    providerIDs,
    websearchIDs,
    consolePolicyDeniesIntegration: EVAL_DENY_INTEGRATION,
    integrationDocuments,
    automationDocuments,
    effectiveAutomations,
    credentialOrganization: EVAL_ORG,
    consolePolicyDeniesProvider: EVAL_DENY_PROVIDER,
    consolePolicyDeniesTool: EVAL_DENY_TOOL,
    consoleToolEffect: toolEffect,
    consoleToolAskEffect: toolAskEffect,
    consoleToolDenyEffect: toolDenyEffect,
    managedPolicyPresent,
    policyDocumentObserved,
    baselineObserved,
    baselineWaitMs,
    consoleSkillWaitMs,
    policyDocumentWaitMs,
  };
}

let evaluation: Evaluation;
try {
  evaluation = await evaluate();
} catch (error) {
  evaluation = {
    ok: false,
    consoleRequests: requests,
    consoleSkills: [],
    baselineObserved: instructionEvents.some((event) => event.initial),
    consoleProviders: [],
    consoleMcpServers: [],
    providerIDs: [],
    websearchIDs: [],
    consolePolicyDeniesIntegration: EVAL_DENY_INTEGRATION,
    integrationDocuments: [],
    automationDocuments: [],
    effectiveAutomations: null,
    credentialOrganization: EVAL_ORG,
    consolePolicyDeniesProvider: EVAL_DENY_PROVIDER,
    consolePolicyDeniesTool: EVAL_DENY_TOOL,
    consoleToolEffect: "",
    consoleToolAskEffect: "",
    consoleToolDenyEffect: "",
    managedPolicyPresent: false,
    policyDocumentObserved: false,
    baselineWaitMs: 0,
    consoleSkillWaitMs: 0,
    policyDocumentWaitMs: 0,
    error: error instanceof Error ? error.message : String(error),
  };
}
// No await between the final reader snapshot and stopping the worker.
const reported: Reported = {
  ...evaluation,
  ...(snapshotProbe?.() ?? {
    instructionNotices: instructionEvents.flatMap(({ text }) => text === undefined ? [] : [text]),
    instructionObservedBeforeProbe: false,
    instructionWaitMs: 0,
    instructionObservedMs: null,
    instructionWarmupIssued: false,
    instructionObserverHealthy: false,
    instructionAttempts: 0,
  }),
  observerStopped: [...observerStopped],
};
child?.kill();
consoleServer.stop(true);
console.log(`EVAL_JSON:${JSON.stringify(reported)}`);
process.exit(reported.ok ? 0 : 1);
