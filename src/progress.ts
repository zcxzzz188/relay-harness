import type { LiveStepRun, ProcessEvent } from "./types";

export type LiveProgress = [string, { elapsed: number } | { event: ProcessEvent }];

export function applyProgress(runs: LiveStepRun[], [id, change]: LiveProgress): LiveStepRun[] {
  const index = runs.findIndex(run => run.run_id === id);
  if (index < 0) return runs;
  const run = runs[index];
  const next = runs.slice();
  if ("elapsed" in change) {
    next[index] = { ...run, elapsed_secs: change.elapsed };
  } else {
    const events = run.events.slice();
    const pos = events.findIndex(event => event.id === change.event.id);
    events[pos < 0 ? events.length : pos] = change.event;
    next[index] = { ...run, events };
  }
  return next;
}
