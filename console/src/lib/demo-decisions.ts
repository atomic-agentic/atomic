export type DemoOutcome = 'Approved' | 'Rejected' | 'Answered' | 'Released';
export type DemoResult = { outcome: DemoOutcome; note: string };
type Results = Record<string, DemoResult>;

const key = 'atomic.console.decisions.v1';
export const demoDecisionEvent = 'atomic-demo-decision';
let fallback: Results = {};

export function demoResults(): Results {
  try {
    const stored = sessionStorage.getItem(key);
    const parsed: unknown = stored ? JSON.parse(stored) : null;
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed as Results : fallback;
  } catch {
    return fallback;
  }
}

function save(results: Results) {
  fallback = results;
  try {
    sessionStorage.setItem(key, JSON.stringify(results));
  } catch {
    // Keep the interaction available when the browser blocks storage.
  }
  window.dispatchEvent(new Event(demoDecisionEvent));
}

export function recordDecision(id: string, result: DemoResult) {
  const results = demoResults();
  if (!Object.hasOwn(results, id)) save({ ...results, [id]: result });
}

export function resetDemoDecisions() {
  save({});
}
