import type { StepRow } from '../lib/run-view.ts';
import { run } from './run-record.ts';

const step = (name: string, what: string, state: StepRow['state'], outcome: string, time = ''): StepRow =>
  ({ name, what, state, outcome, time, pos: '', from: '' });

type RunDetail = {
  started: string;
  steps: StepRow[];
  failure?: string;
};

export const runDetails: Record<string, RunDetail> = {
  [run.run]: { started: '14:02', steps: [] },
  'run-51be07d4': {
    started: '14:10',
    steps: [
      step('label', 'label-ticket · lite', 'done', 'Refund request classified', '0:07'),
      step('ask-tone', 'Question', 'open', 'Waiting for an answer', '20:00'),
      step('draft', 'draft-reply · lite', 'pending', 'Not started'),
    ],
  },
  'run-c09e44aa': {
    started: '14:20',
    steps: [
      step('total', 'total-order · exec', 'done', 'Totals calculated', '0:13'),
      step('assess', 'assess-order · codex', 'open', 'Parked on the token cap'),
      step('render', 'render-report · lite', 'pending', 'Not started'),
    ],
  },
  'run-2ad1f6e0': {
    started: '14:22',
    steps: [
      step('plan', 'plan-task · lite', 'done', 'Published', '0:21'),
      step('approve-plan', 'Gate', 'done', 'Approved by operator', '1:14'),
      step('implement', 'implement-step · codex', 'open', 'Working in a worktree'),
      step('accept', 'Gate', 'pending', 'Not started'),
      step('summarize', 'summarize-change · lite', 'pending', 'Not started'),
    ],
  },
  'run-9e730b15': {
    started: '14:30',
    steps: [step('classify', 'classify-note · lite', 'done', 'Classification published', '0:04')],
  },
  'run-0b6cd3f8': {
    started: '13:55',
    failure: '429 Too Many Requests: rate_limit_error',
    steps: [
      step('total', 'total-order · exec', 'done', 'Totals calculated', '0:13'),
      step('assess', 'assess-order · codex', 'changes', 'Model provider rate limit', '2:44'),
      step('render', 'render-report · lite', 'pending', 'Not started'),
    ],
  },
};
