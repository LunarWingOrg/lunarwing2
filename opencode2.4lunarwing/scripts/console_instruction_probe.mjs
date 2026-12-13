// Shared by the live evaluator and deterministic arrival-order fixtures.
// The event list is append-only: a committed delta may never be replayed.
export async function probeInstructions({ events, matches, prompt, settle, waitFor, now,
  warmupPrompt, probePrompt, windows, healthy = () => true }) {
  const observed = () => events.some((event) => typeof event.text === "string" && matches(event.text));
  // An observer that died mid-window must never score as a quiet stream.
  const live = () => healthy() && observed();
  await prompt(warmupPrompt);
  await settle();
  let instructionObservedBeforeProbe = observed();
  const start = now();
  let instructionObservedMs = null;
  let instructionAttempts = 0;
  let instructionWaitMs = 0;
  let instructionObserverHealthy = healthy();
  if (!instructionObservedBeforeProbe) {
    for (const windowMs of windows) {
      instructionAttempts += 1;
      await prompt(probePrompt);
      // Stop waiting as soon as the stream is gone; a dead observer cannot
      // turn a missing notice into evidence that none was published.
      instructionWaitMs = await waitFor(async () => !healthy() || observed(), windowMs);
      if (observed()) {
        instructionObservedMs = now() - start;
        break;
      }
      // Another turn may discover a new delta, but cannot be assumed to
      // replay an already committed one. Keep all earlier evidence.
      await settle();
      instructionObserverHealthy = healthy();
      if (!instructionObserverHealthy) break;
    }
  }
  // A notice can arrive during the final settle, after the last poll. Evidence
  // seen before the timed probe keeps its own label.
  instructionObserverHealthy = healthy();
  if (instructionObservedMs === null && !instructionObservedBeforeProbe && observed()) {
    instructionObservedMs = now() - start;
  }
  return {
    instructionNotices: events.flatMap((event) => typeof event.text === "string" ? [event.text] : []),
    instructionObservedMs,
    instructionObservedBeforeProbe,
    instructionAttempts,
    instructionWaitMs,
    instructionWarmupIssued: true,
    instructionObserverHealthy,
  };
}
