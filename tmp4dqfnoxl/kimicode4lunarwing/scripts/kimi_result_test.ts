import assert from "node:assert/strict"
import { test } from "node:test"
import {
  composeKimiFailure,
  extractAssistantText,
  kimiErrorMessage,
  kimiModelCoordinates,
  stripLogPathLines,
} from "./kimi_result.js"

test("extractAssistantText returns the last non-empty assistant message", () => {
  const messages = [
    { role: "assistant", content: "thinking..." },
    { role: "tool", content: "result" },
    { role: "assistant", content: "final answer" },
  ]
  assert.equal(extractAssistantText(messages as never), "final answer")
})

test("extractAssistantText falls back to all assistant text when no single non-empty", () => {
  const messages = [{ role: "assistant", content: "partial" }]
  assert.equal(extractAssistantText(messages as never), "partial")
})

test("extractAssistantText returns empty for no assistant messages", () => {
  const messages = [{ role: "tool", content: "only tool" }]
  assert.equal(extractAssistantText(messages as never), "")
})

test("kimiErrorMessage extracts message from Error", () => {
  assert.equal(kimiErrorMessage(new Error("boom")), "boom")
})

test("kimiErrorMessage extracts message from object", () => {
  assert.equal(kimiErrorMessage({ message: "fail" }), "fail")
})

test("kimiErrorMessage returns generic for null", () => {
  assert.equal(kimiErrorMessage(null), "Unknown kimi error")
})

/** The stderr shape the 3/3 tenant failure produced (WI#1279). */
const PROMPT_TURN_FAILURE = [
  "error: failed to run prompt: Prompt turn ended with reason: failed",
  "See log: /home/kimi/.kimi-code/logs/kimi-code.log",
  "",
].join("\n")

test("composeKimiFailure names the exit code, the CLI's own words and the endpoint (WI#1279)", () => {
  const text = composeKimiFailure(
    1,
    PROMPT_TURN_FAILURE,
    "tensorzero/FrontierCODEK",
    "https://llm.example.org/openai/v1",
  )
  assert.equal(
    text,
    "kimi exited with code 1; " +
      "CLI: error: failed to run prompt: Prompt turn ended with reason: failed; " +
      "configured model alias=tensorzero/FrontierCODEK; configured endpoint=https://llm.example.org/openai/v1",
  )
})

test("composeKimiFailure drops the log path the daemon cannot open (WI#1279)", () => {
  const text = composeKimiFailure(1, PROMPT_TURN_FAILURE, "m", "https://llm.example.org/v1")
  assert.ok(!text.includes("kimi-code.log"))
  assert.ok(!text.includes("See log"))
  assert.ok(text.includes("Prompt turn ended with reason: failed"))
})

test("composeKimiFailure keeps a log line that only mentions a log in words (WI#1279)", () => {
  const text = composeKimiFailure(1, "failed: see the run log for details", "m", undefined)
  assert.match(text, /CLI: failed: see the run log for details; configured model alias=m$/)
})

test("composeKimiFailure strips endpoint userinfo, query and fragment (WI#1279)", () => {
  const text = composeKimiFailure(
    1,
    "boom",
    "m",
    "https://user:sekret@llm.example.org:8443/openai/v1?api_key=leak#frag",
  )
  assert.doesNotMatch(text, /user|sekret|api_key|leak|frag/)
  assert.match(text, /configured endpoint=https:\/\/llm\.example\.org:8443\/openai\/v1$/)
})

for (const [reason, baseUrl] of [
  ["invalid port", "https://llm.example.org:invalid?region=west#main"],
  ["unsupported scheme", "ftp://llm.example.org?region=west#main"],
  ["missing scheme", "user:label@llm.example.org/openai/v1?region=west#main"],
]) {
  test(`composeKimiFailure omits endpoint text for ${reason} (WI#1279)`, () => {
    const text = composeKimiFailure(1, "boom", "m", baseUrl)
    assert.doesNotMatch(text, /endpoint=|llm\.example\.org|region|west|main|user:label/)
    assert.match(text, /CLI: boom/)
  })
}

test("composeKimiFailure reports unknown coordinates when there is no config (WI#1279)", () => {
  assert.equal(
    composeKimiFailure(2, "", undefined, undefined),
    "kimi exited with code 2; configured model alias=unknown",
  )
  assert.equal(
    composeKimiFailure(null, "   \n", "  ", "   "),
    "kimi exited with code unknown; configured model alias=unknown",
  )
})

test("composeKimiFailure bounds the stderr it carries (WI#1279)", () => {
  const text = composeKimiFailure(1, "x".repeat(70_000) + "FINAL-ERROR", "m", undefined)
  assert.ok(text.includes("FINAL-ERROR"))
  assert.ok(Buffer.byteLength(text) < 4_096)
})

test("composeKimiFailure bounds configuration fields as well as stderr (WI#1279)", () => {
  const text = composeKimiFailure(
    1,
    "x".repeat(70_000) + "FINAL-ERROR",
    "界".repeat(10_000),
    "https://llm.example.org/" + "a".repeat(10_000),
  )
  assert.ok(text.includes("FINAL-ERROR"))
  assert.match(text, /configured model alias=unknown$/)
  assert.ok(Buffer.byteLength(text) < 4_096)
})

test("stripLogPathLines keeps every other line (WI#1279)", () => {
  assert.equal(stripLogPathLines("first\nSee log: /home/kimi/.kimi-code/logs/kimi-code.log\nlast"), "first\nlast")
  assert.equal(stripLogPathLines("logs at ~/.kimi-code/logs/kimi-code.log\n"), "")
})

test("kimiModelCoordinates retains only the configured alias and sanitized provider endpoint (WI#1279)", () => {
  const config = [
    '# comment with a "quoted" hash',
    'default_model = "tensorzero/FrontierCODEK"',
    "",
    "[providers.tensorzero]",
    'type = "openai"',
    'base_url = "https://user:label@llm.example.org/openai/v1?region=west#main"',
    'api_key = "omit-this-setting"',
    "",
    '[models."tensorzero/FrontierCODEK"]',
    'provider = "tensorzero"',
    'model = "tensorzero::function_name::FrontierCODEK"',
  ].join("\n")
  assert.deepEqual(kimiModelCoordinates(config), {
    model: "tensorzero/FrontierCODEK",
    baseUrl: "https://llm.example.org/openai/v1",
  })
})

test("kimiModelCoordinates prefers a model's own base_url (WI#1279)", () => {
  const config = [
    'default_model = "tenant/model"',
    "[providers.p]",
    'base_url = "https://provider.example.org/v1"',
    '[models."tenant/model"]',
    'provider = "p"',
    'base_url = "https://model.example.org/v1"',
  ].join("\n")
  assert.deepEqual(kimiModelCoordinates(config), {
    model: "tenant/model",
    baseUrl: "https://model.example.org/v1",
  })
  const invalid = config.replace("model.example.org/v1", "model.example.org:invalid?region=west#main")
  assert.deepEqual(kimiModelCoordinates(invalid), { model: "tenant/model" })
})

test("kimiModelCoordinates yields nothing rather than guessing (WI#1279)", () => {
  assert.deepEqual(kimiModelCoordinates(undefined), {})
  assert.deepEqual(kimiModelCoordinates('[providers.p]\nbase_url = "https://x.example.org/v1"\n'), {})
})

console.log("kimi result self-check passed")
