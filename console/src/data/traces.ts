function trace(
  workflow: string,
  run: string,
  duration: string,
  spans: string,
  state: 'error' | 'stopped' | 'open' | 'ok',
  attempt = 1,
) {
  return { id: `${run}-${attempt}`, workflow, run, duration, spans, state, attempt };
}
function span(
  name: string,
  depth: number,
  startPercent: number,
  durationPercent: number,
  time: string,
  kind: 'error' | 'agent' | 'chat',
  selected = false,
) {
  return { name, depth, startPercent, durationPercent, time, kind, selected, label: `${name}, ${time}` };
}

export const traces = [
  trace('order-report', 'run-0b6cd3f8', '3m 41s', '7', 'error', 3),
  trace('change-request', 'run-7f3a9c21', '21m 07s', '12', 'open', 2),
  trace('change-request', 'run-7f3a9c21', '1m 12s', '4', 'stopped'),
  trace('classify-note', 'run-9e730b15', '0m 04s', '3', 'ok'),
  trace('support-draft', 'run-51be07d4', '6m 30s', '5', 'open'),
  trace('change-request', 'run-2ad1f6e0', '9m 48s', '8', 'open'),
] as const;

export const spans = [
  span('invoke_workflow order-report', 0, 0, 100, '3m 41s', 'error'),
  span('invoke_agent total-order', 1, 0, 6, '0m 13s', 'agent'),
  span('invoke_agent assess-order', 1, 6, 74, '2m 44s', 'error'),
  span('chat <model>', 2, 7, 30, '1m 06s', 'chat'),
  span('chat <model>', 2, 38, 28, '1m 02s', 'chat'),
  span('chat <model>', 2, 67, 12, '0m 26s', 'error', true),
  span('invoke_agent render-report', 1, 80, 0, 'not run', 'agent'),
] as const;

export const attrs = [
  { k: 'gen_ai.provider.name', v: 'openai_compatible' },
  { k: 'gen_ai.request.model', v: '[MODEL ID]' },
  { k: 'gen_ai.usage.input_tokens', v: '18,204' },
  { k: 'gen_ai.usage.output_tokens', v: '0' },
  { k: 'atomic.step', v: 'assess' },
  { k: 'error.type', v: 'atomic.model_call' },
  { k: 'http.response.status_code', v: '429' },
  { k: 'error.message', v: '429 Too Many Requests: rate_limit_error' },
] as const;

export type Trace = (typeof traces)[number];

const examples: Record<string, ReturnType<typeof span>[]> = {
  'run-7f3a9c21-2': [
    span('invoke_workflow change-request', 0, 0, 100, '21m 07s', 'agent'),
    span('invoke_agent implement-step', 1, 0, 29, '6m 02s', 'agent'),
    span('chat <model>', 2, 1, 25, '5m 16s', 'chat'),
    span('invoke_agent review-patch', 1, 29, 5, '1m 31s', 'agent'),
    span('atomic.gate accept', 1, 43, 57, '12m 06s', 'agent', true),
  ],
  'run-7f3a9c21-1': [
    span('invoke_workflow change-request', 0, 0, 100, '1m 12s', 'agent'),
    span('invoke_agent plan-task', 1, 2, 25, '0m 18s', 'agent'),
    span('chat <model>', 2, 4, 20, '0m 14s', 'chat'),
    span('atomic.stopped', 1, 98, 2, '0m 01s', 'agent', true),
  ],
  'run-9e730b15-1': [
    span('invoke_workflow classify-note', 0, 0, 100, '0m 04s', 'agent'),
    span('invoke_agent classify-note', 1, 0, 100, '0m 04s', 'agent'),
    span('chat <model>', 2, 12, 78, '0m 03s', 'chat', true),
  ],
  'run-51be07d4-1': [
    span('invoke_workflow support-draft', 0, 0, 100, '6m 30s', 'agent'),
    span('invoke_agent label-ticket', 1, 0, 3, '0m 07s', 'agent'),
    span('chat <model>', 2, 1, 2, '0m 05s', 'chat'),
    span('atomic.question ask-tone', 1, 4, 96, '6m 15s', 'agent', true),
  ],
  'run-2ad1f6e0-1': [
    span('invoke_workflow change-request', 0, 0, 100, '9m 48s', 'agent'),
    span('invoke_agent plan-task', 1, 0, 4, '0m 21s', 'agent'),
    span('atomic.gate approve-plan', 1, 4, 13, '1m 14s', 'agent'),
    span('invoke_agent implement-step', 1, 17, 83, '8m 09s', 'agent', true),
    span('chat <model>', 2, 18, 80, '7m 50s', 'chat'),
  ],
};

export function spansFor(trace: Trace) {
  return trace.state === 'error' ? spans : (examples[trace.id] ?? []);
}
