// The Run screen's trace sample: spans as the runtime exports them over OTLP,
// placed on the run's timeline by share. The run record itself is in
// run-record.ts.

function span(
  name: string,
  depth: number,
  startPercent: number,
  durationPercent: number,
  kind: 'run' | 'agent' | 'chat' | 'gate',
) {
  return {
    name,
    depth,
    startPercent,
    durationPercent,
    kind,
    label: `${name}, ${durationPercent} percent of the run`,
  };
}

export const spans = [
  span('invoke_workflow change-request', 0, 0, 100, 'run'),
  span('invoke_agent plan-task', 1, 0, 4, 'agent'),
  span('chat <model>', 2, 1, 3, 'chat'),
  span('atomic.gate approve-plan', 1, 4, 12, 'gate'),
  span('invoke_agent implement-step', 1, 34, 28, 'agent'),
  span('chat <model>', 2, 35, 26, 'chat'),
  span('invoke_agent review-patch', 1, 62, 5, 'agent'),
  span('atomic.gate accept', 1, 68, 32, 'gate'),
] as const;
