// Shared by the live evaluator and deterministic arrival-order fixtures.
// The event list is append-only: a committed delta may never be replayed.
export async function probeInstructions({ events, matches, prompt, settle, waitFor, now,
  warmupPrompt, probePrompt, windows, healthy = () => true }) {
  const observed = () => events.find((event) => typeof event.text === "string" && matches(event.text));
  await prompt(warmupPrompt);
  await settle();
  const instructionObservedBeforeProbe = Boolean(observed());
  const start = now();
  let instructionAttempts = 0;
  let instructionWaitMs = 0;
  if (!instructionObservedBeforeProbe) {
    for (const windowMs of windows) {
      instructionAttempts += 1;
      await prompt(probePrompt);
      // Stop waiting as soon as the stream is gone; a dead observer cannot
      // turn a missing notice into evidence that none was published.
      instructionWaitMs = await waitFor(async () => !healthy() || Boolean(observed()), windowMs);
      if (observed()) break;
      // Another turn may discover a new delta, but cannot be assumed to
      // replay an already committed one. Keep all earlier evidence.
      await settle();
      if (!healthy() || observed()) break;
    }
  }
  // The reader stays active through the remaining HTTP probes. Snapshot only
  // at shutdown, using the first match's arrival time, not the shutdown time.
  return () => {
    const match = observed();
    return {
      instructionNotices: events.flatMap((event) => typeof event.text === "string" ? [event.text] : []),
      instructionObservedMs: match && !instructionObservedBeforeProbe ? (match.receivedAt ?? now()) - start : null,
      instructionObservedBeforeProbe,
      instructionAttempts,
      instructionWaitMs,
      instructionWarmupIssued: true,
      instructionObserverHealthy: healthy(),
    };
  };
}
