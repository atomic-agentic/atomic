// Sample data in the runtime's own shapes (see ../lib/atomic.ts). Replace these
// exports with what `atomic runs show --json` and `atomic gates list --json`
// return and the Overview, Run and Decisions screens follow.

import type { Gate, RunRecord, RunStatus, StepRecord, Usage } from '../lib/atomic.ts';

const at = (time: string) => Date.parse(`2026-11-25T${time}Z`);

/** The moment the sample is "read", so durations and deadlines are stable. */
export const now = at('14:32:28');

const HOUR = 3_600_000;

/** What the run pinned when it started: its steps and their limits. */
export interface PipelineStep {
  id: string;
  kind: 'atom' | 'gate';
  /** An atom step's atom and its kind, or nothing for a gate. */
  atom?: string;
  atomKind?: 'codex' | 'lite' | 'exec';
  worktree?: boolean;
  tier?: 'low' | 'high';
}
export const pipeline = {
  name: 'change-request',
  fixtureRev: 'a41c9e2',
  budget: { cost_usd: 5, tokens: 400_000, minutes: 45 },
  steps: [
    { id: 'plan', kind: 'atom', atom: 'plan-task', atomKind: 'lite' },
    { id: 'approve-plan', kind: 'gate', tier: 'low' },
    { id: 'implement', kind: 'atom', atom: 'implement-step', atomKind: 'codex', worktree: true },
    { id: 'accept', kind: 'gate', tier: 'high' },
    { id: 'summarize', kind: 'atom', atom: 'summarize-change', atomKind: 'lite' },
  ] satisfies PipelineStep[],
  /** The reviewer atoms of `implement`, by review slot. */
  reviewers: ['review-patch', 'security-review'],
};

export const acceptGate = {
  id: 'run-7f3a9c21:accept',
  run: 'run-7f3a9c21',
  workflow: 'change-request',
  step: 'accept',
  title: 'Accept the change to pricing.py',
  show: {
    summary: 'Apply the quantity discount before tax, and cover it with a test. One file changed, one test added.',
    patch: [
      { kind: 'file', text: 'pricing.py' },
      { kind: 'removed', text: '- total = unit_price * quantity * (1 + tax)' },
      { kind: 'added', text: '+ subtotal = unit_price * quantity' },
      { kind: 'added', text: '+ subtotal -= quantity_discount(subtotal, quantity)' },
      { kind: 'added', text: '+ total = subtotal * (1 + tax)' },
      { kind: 'file', text: 'tests/test_pricing.py' },
      { kind: 'added', text: '+ def test_discount_applies_before_tax(): ...' },
    ] as const,
    checks: ['review.0 approved', 'review.1 approved', 'trial merge passed'],
  },
  evidence: [
    'sha256:a07e51c2d9f04b1e8c63a5571f02e94d7b8830cc41de5a9027f6b1c38e4d6b3d',
    'sha256:1f9c44e86a2d07b3c5e918f40d27ab6193ce5d7048b2f1a6e03c97d5814b0a71',
    'sha256:d2b86a05f71c3e9480ad26b5c0e7f1394d68a2b7153ce09f84a6d1b03275c94e',
  ],
  proposal: 'sha256:4c1d09b7e35a82f6019bd47c5e0a36f8d1279b4ce6508a3f7d92c1b4e9a2f310',
  approvers: ['local:operator'],
  tier: 'high',
  opened_at: at('14:20:22'),
  deadline: at('14:20:22') + 24 * HOUR,
  on_timeout: 'reject',
  resolution: null,
} satisfies Gate;

/** What each evidence digest of the accept gate is, in order. */
export const acceptEvidenceLabels = ['Candidate patch, commit 9be4f1a', 'Verdict, review.0', 'Verdict, review.1'];

const planGate = {
  id: 'run-7f3a9c21:approve-plan',
  run: 'run-7f3a9c21',
  workflow: 'change-request',
  step: 'approve-plan',
  title: 'Approve the plan for pricing.py',
  show: {},
  evidence: [],
  proposal: 'sha256:8be2f6410c97d35a1e04b7f2936cd58a07e1b4f9d26c3058a71ebd4f60c92a17',
  approvers: ['local:operator'],
  tier: 'low',
  opened_at: at('14:02:31'),
  deadline: at('14:02:31') + 24 * HOUR,
  on_timeout: 'reject',
  resolution: {
    decided: { verdict: 'approve', by: 'local:operator', comment: null, command: 'cmd-01', at: at('14:04:00') },
  },
} satisfies Gate;

export const questionGate = {
  id: 'run-51be07d4:ask-tone',
  run: 'run-51be07d4',
  workflow: 'support-draft',
  step: 'ask-tone',
  title: 'Which tone should the refund reply take?',
  show: {},
  evidence: [],
  proposal: 'sha256:0d47a1c95e3b82f7604c19ad5b7e20f3981c6d45a2e7b03f16d8c4a59e71b2c6',
  approvers: ['local:operator'],
  tier: 'low',
  opened_at: at('14:12:28'),
  deadline: now + 100 * 60_000,
  on_timeout: 'default',
  question: { answer: { enum: ['apology-first', 'neutral', 'firm'] }, remember: true, default: 'neutral' },
  resolution: null,
} satisfies Gate;

const digestGate: Gate = {
  id: 'run-3a9cd012:send-digest',
  run: 'run-3a9cd012',
  workflow: 'weekly-digest',
  step: 'send-digest',
  title: 'Send the weekly digest',
  show: null,
  evidence: [],
  proposal: 'sha256:40451ec45f1b8c54b210da2a5c2acd90ce9f5f85edc46139ef76bd145d84a301',
  approvers: ['local:operator'],
  tier: 'low',
  opened_at: at('11:24:00'),
  deadline: null,
  on_timeout: 'reject',
  resolution: {
    decided: { verdict: 'reject', by: 'local:operator', comment: null, command: 'cmd-02', at: at('11:27:00') },
  },
};

// The sample provides the channel separately from the CLI's decision record.
export const decisionHistory: { gate: Gate; channel: string }[] = [
  { gate: planGate, channel: 'terminal' },
  { gate: digestGate, channel: 'console' },
];

/**
 * A run parked on a budget cap. `atomic parks list` has no JSON output yet, so
 * this shape is the console's own.
 */
export const park = {
  run: 'run-c09e44aa',
  workflow: 'order-report',
  step: 'assess',
  scope: 'tokens' as const,
  used: 200_000,
  cap: 200_000,
  parked_at: now - 9 * 60_000,
};

function checkpoint(
  name: string,
  attempt: number,
  start: string,
  end: string | null,
  output: unknown = null,
): Omit<StepRecord, 'position'> {
  return { name, attempt, started_at: at(start), completed_at: end === null ? null : at(end), output, error: null };
}

const steps: StepRecord[] = [
  checkpoint('plan.turn', 1, '14:02:13', '14:02:31'),
  checkpoint('plan.publish', 1, '14:02:31', '14:02:31', { steps: 3 }),
  checkpoint('approve-plan.gate', 1, '14:02:31', '14:02:31', { ...planGate, resolution: null }),
  checkpoint('approve-plan.decision', 1, '14:05:12', '14:05:12', { Resolved: planGate.resolution }),
  checkpoint('implement.turn', 2, '14:09:41', '14:15:43'),
  checkpoint('implement.self_review.0.turn', 2, '14:15:43', '14:16:27'),
  checkpoint('implement.self_review.0.publish', 2, '14:16:27', '14:16:27', {
    items: {
      1: 'Quantity discount applied first.', 2: 'Tax uses the adjusted subtotal.',
      3: 'Existing pricing inputs retained.', 4: 'Regression case added.',
      5: 'No new dependencies.', 6: 'The patch touches only pricing and its test.',
      7: 'The discount helper is reused.', 8: 'Existing behavior is covered by the suite.',
      9: 'N/A: the patch adds no allow or refuse decisions.', 10: 'N/A: no host controls were selected.',
    },
    decisions: [],
    controls: [],
  }),
  checkpoint('implement.review.0.0.turn', 2, '14:16:27', '14:17:19'),
  checkpoint('implement.review.0.0.publish', 2, '14:17:19', '14:17:19', {
    verdict: 'request_changes', findings: ['Cover a discounted order.', 'Assert the order of tax and discount.'],
  }),
  checkpoint('implement.repair.1.turn', 2, '14:17:19', '14:18:56'),
  checkpoint('implement.review.1.0.turn', 2, '14:18:56', '14:19:35'),
  checkpoint('implement.review.1.0.publish', 2, '14:19:35', '14:19:35', { verdict: 'approve', findings: [] }),
  checkpoint('implement.review.1.1.turn', 2, '14:19:35', '14:20:22'),
  checkpoint('implement.review.1.1.publish', 2, '14:20:22', '14:20:22', { verdict: 'approve', findings: [] }),
  checkpoint('implement.publish', 2, '14:20:22', '14:20:22', { commit: '9be4f1a' }),
  checkpoint('accept.gate', 2, '14:20:22', '14:20:22', acceptGate),
].map((record, index) => ({ ...record, position: index + 1 }));

export const run: RunRecord = {
  run: 'run-7f3a9c21',
  workflow: 'change-request',
  status: 'unfinished',
  error: null,
  layout: 'atomic.pipeline.10',
  executor: 'local',
  input: { task: '[TASK TEXT]' },
  output: null,
  attempts: ['14:02:11', '14:09:40'].map((start, index) => ({
    attempt: index + 1,
    started_at: at(start),
    ran: steps.filter((step) => step.attempt === index + 1).length,
    replayed: steps.filter((step) => step.attempt !== null && step.attempt < index + 1).length,
  })),
  steps,
  usage: { calls: 9, input_tokens: 84_210, output_tokens: 12_480, micro_usd: 1_370_000 },
  gates: [planGate, acceptGate],
  threads: [
    { step: 'plan.publish', thread: 'resp_[PROVIDER RESPONSE ID]', kind: 'lite' },
    { step: 'implement.publish', thread: '019aa3c2-6d1e-7b40-9f2e-4c8f1a7d2e55', kind: 'codex' },
    { step: 'implement.review.1.0.publish', thread: '019aa3c9-11b7-7c02-8a61-0d3e5b9f6a10', kind: 'codex' },
    { step: 'implement.review.1.1.publish', thread: '019aa3cb-80f4-7e19-b3d5-72a04c1e8f93', kind: 'codex' },
  ],
};

/** What the Overview lists for a run: the top of its record. */
export interface RunSummary {
  run: string;
  workflow: string;
  status: RunStatus;
  executions: number;
  usage: Usage;
  /** What an unfinished run waits on, from the gate store and the park list. */
  waiting?: 'gate' | 'park';
}
const summary = (
  id: string,
  workflow: string,
  status: RunStatus,
  executions: number,
  tokens: number,
  micro_usd: number,
  waiting?: 'gate' | 'park',
): RunSummary => ({ run: id, workflow, status, executions, usage: { calls: 0, input_tokens: tokens, output_tokens: 0, micro_usd }, waiting });

export const runs: RunSummary[] = [
  { run: run.run, workflow: run.workflow, status: run.status, executions: run.attempts.length, usage: run.usage, waiting: 'gate' },
  summary('run-51be07d4', 'support-draft', 'unfinished', 1, 8_412, 60_000, 'gate'),
  summary('run-c09e44aa', 'order-report', 'unfinished', 1, 200_000, 2_100_000, 'park'),
  summary('run-2ad1f6e0', 'change-request', 'unfinished', 1, 41_930, 580_000),
  summary('run-9e730b15', 'classify-note', 'succeeded', 1, 1_204, 10_000),
  summary('run-0b6cd3f8', 'order-report', 'failed', 3, 57_118, 740_000),
];
