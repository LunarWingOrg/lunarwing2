// Shared by the live evaluator and deterministic arrival-order fixtures.
// The event list is append-only: a committed delta may never be replayed.
export async function probeInstructions({ events, matches, prompt, settle, waitFor, now,
  warmupPrompt, probePrompt, windows }) {
  const observed = () => events.some((event) => typeof event.text === "string" && matches(event.text));
  await prompt(warmupPrompt);
  await settle();
  const instructionObservedBeforeProbe = observed();
  const start = now();
  let instructionObservedMs = null;
  let instructionAttempts = 0;
  let instructionWaitMs = 0;
  if (!instructionObservedBeforeProbe) {
    for (const windowMs of windows) {
      instructionAttempts += 1;
      await prompt(probePrompt);
      instructionWaitMs = await waitFor(async () => observed(), windowMs);
      if (observed()) {
        instructionObservedMs = now() - start;
        break;
      }
      // Another turn may discover a new delta, but cannot be assumed to
      // replay an already committed one. Keep all earlier evidence.
      await settle();
    }
  }
  return {
    instructionNotices: events.flatMap((event) => typeof event.text === "string" ? [event.text] : []),
    instructionObservedMs,
    instructionObservedBeforeProbe,
    instructionAttempts,
    instructionWaitMs,
    instructionWarmupIssued: true,
  };
}
