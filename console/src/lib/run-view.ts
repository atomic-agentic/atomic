// Turns the runtime's records into the rows the pages draw. All wording that
// depends on a record's values lives here, not in the data.

import type { Gate, RunRecord, StepRecord } from './atomic.ts';
import type { PipelineStep, RunSummary } from '../data/run-record.ts';
import { clock, elapsed } from './format.ts';

export type MarkState = 'done' | 'changes' | 'open' | 'pending';
export type RunState = 'running' | 'gate' | 'parked' | 'ok' | 'failed';

const runLabels: Record<RunState, string> = {
  running: 'Running',
  gate: 'Waiting at a gate',
  parked: 'Parked on a cap',
  ok: 'Succeeded',
  failed: 'Failed',
};

export function runState(run: Pick<RunSummary, 'status' | 'waiting'>): { state: RunState; label: string } {
  const state: RunState =
    run.status === 'succeeded' ? 'ok'
    : run.status === 'failed' ? 'failed'
    : run.waiting === 'gate' ? 'gate'
    : run.waiting === 'park' ? 'parked'
    : 'running';
  return { state, label: runLabels[state] };
}

/** `local:operator` -> `operator` */
export function person(principal: string): string {
  return principal.includes(':') ? principal.slice(principal.indexOf(':') + 1) : principal;
}

export interface StepRow {
  pos: string;
  name: string;
  what: string;
  from: string;
  state: MarkState;
  outcome: string;
  time: string;
  sub?: boolean;
  current?: boolean;
}

interface Pipeline {
  steps: PipelineStep[];
  reviewers: string[];
}

function describe(step: PipelineStep): string {
  if (step.kind === 'gate') return `gate · tier ${step.tier}`;
  return [step.atom, `${step.atomKind} atom`, step.worktree ? 'worktree' : ''].filter(Boolean).join(' · ');
}

function took(record: StepRecord | undefined, now: number): string {
  if (!record || record.started_at === null) return '';
  return elapsed((record.completed_at ?? now) - record.started_at);
}

function field(output: unknown, key: string): unknown {
  return output && typeof output === 'object' ? (output as Record<string, unknown>)[key] : undefined;
}

const reviewPublication = /^review\.(\d+)(?:\.(\d+))?\.publish$/;

/** Show published reviews and the repair turns between them. */
function turnRow(record: StepRecord, step: string, records: StepRecord[], reviewers: string[], now: number): StepRow | undefined {
  const turn = record.name.slice(step.length + 1);
  const review = turn.match(reviewPublication);
  const selfReview = /^self_review\.\d+\.publish$/.test(turn);
  const repair = turn.match(/^repair\.(\d+)\.turn$/);
  if (!review && !selfReview && !repair) return;

  const author = records.find((candidate) => candidate.name === record.name.replace(/\.publish$/, '.turn'));
  const base = { pos: '', from: '', time: took(author ?? record, now), sub: true };
  const status = record.error !== null ? { state: 'changes', outcome: 'Failed' } as const
    : record.completed_at === null ? { state: 'pending', outcome: 'In progress' } as const : undefined;
  if (selfReview) {
    const items = field(record.output, 'items');
    const checked = items && typeof items === 'object' ? Object.keys(items).length : null;
    const outcome = checked === null ? 'Recorded' : `${checked} of 10 with evidence`;
    return { ...base, name: 'self-review', what: 'ten-item checklist', ...(status ?? { state: 'done', outcome }) };
  }
  if (repair) {
    return { ...base, name: `repair round ${repair[1]}`, what: 'author turn', ...(status ?? { state: 'done', outcome: 'Candidate replaced' }) };
  }
  if (!review) return;
  const [, round, slot] = review;
  const verdict = field(record.output, 'verdict');
  const findings = field(record.output, 'findings');
  const outcome = verdict === 'approve' ? 'Approved'
    : verdict === 'reject' ? 'Rejected'
    : verdict === 'escalate' ? 'Escalated'
    : verdict === 'request_changes' && Array.isArray(findings) ? `Changes requested, ${findings.length} ${findings.length === 1 ? 'finding' : 'findings'}`
    : verdict === 'request_changes' ? 'Changes requested'
    : 'Verdict unavailable';
  return {
    ...base,
    name: `review.${slot ?? round}`,
    what: reviewers[Number(slot ?? 0)] ?? 'reviewer',
    ...(status ?? { state: verdict === 'approve' ? 'done' : 'changes', outcome }),
  };
}

function gateRow(gate: Gate): Pick<StepRow, 'state' | 'outcome' | 'current'> {
  const { resolution } = gate;
  if (resolution && 'decided' in resolution) {
    const { decided } = resolution;
    const verb = decided.verdict === 'approve' ? 'Approved' : 'Rejected';
    return { state: decided.verdict === 'approve' ? 'done' : 'changes', outcome: `${verb} by ${person(decided.by)}` };
  }
  if (resolution && 'expired' in resolution) return { state: 'changes', outcome: 'Expired' };
  if (resolution && 'defaulted' in resolution) return { state: 'done', outcome: 'Default answer selected' };
  return { state: 'open', outcome: 'Waiting for the local operator', current: true };
}

function gateTime(gate: Gate, decision: StepRecord | undefined, now: number): string {
  const { resolution } = gate;
  const resolvedAt = resolution && ('decided' in resolution ? resolution.decided.at
    : 'expired' in resolution ? resolution.expired.at : resolution.defaulted.at);
  const finishedAt = resolvedAt === null ? now : Math.max(resolvedAt, decision?.completed_at ?? resolvedAt);
  return elapsed(Math.max(0, finishedAt - gate.opened_at));
}

/** The Steps table: one row per pipeline step, with an atom step's turns under it. */
export function stepRows(run: RunRecord, pipeline: Pipeline, now: number): StepRow[] {
  const latest = Math.max(0, ...run.attempts.map((attempt) => attempt.attempt));
  const origin = (record?: StepRecord) => {
    const attempt = record?.attempt;
    return attempt == null ? '' : attempt < latest ? 'from checkpoint' : `ran in execution ${attempt}`;
  };
  const rows: StepRow[] = [];
  for (const [index, step] of pipeline.steps.entries()) {
    const base = { pos: String(index + 1), name: step.id, what: describe(step) };
    const pending = { ...base, from: '', state: 'pending', outcome: 'Not started', time: '' } as const;
    if (step.kind === 'gate') {
      const gate = run.gates.find((candidate) => candidate.step === step.id);
      const opened = run.steps.find((record) => record.name === `${step.id}.gate`);
      const decision = run.steps.findLast((record) => record.name === `${step.id}.decision`);
      if (gate) {
        rows.push({ ...base, from: origin(opened), time: gateTime(gate, decision, now), ...gateRow(gate) });
      } else if (opened?.error != null) {
        rows.push({ ...base, from: origin(opened), time: took(opened, now), state: 'changes', outcome: 'Failed' });
      } else {
        rows.push(pending);
      }
      continue;
    }
    const records = run.steps.filter((record) => record.name.startsWith(`${step.id}.`));
    const author = records.find((record) => record.name === `${step.id}.turn`);
    const published = records.find((record) => record.name === `${step.id}.publish`);
    const commit = field(published?.output, 'commit');
    const record = published ?? author;
    if (record) {
      const failed = record.error !== null;
      const done = published != null && published.completed_at !== null;
      rows.push({
        ...base, from: origin(record), time: took(author ?? published, now),
        state: failed ? 'changes' : done ? 'done' : 'pending',
        outcome: failed ? 'Failed' : !done ? 'In progress' : typeof commit === 'string' ? `Candidate ${commit} published` : 'Published',
      });
    } else {
      rows.push(pending);
    }
    for (const child of records) {
      const row = turnRow(child, step.id, records, pipeline.reviewers, now);
      if (row) rows.push(row);
    }
  }
  return rows;
}

export interface ExecutionCard {
  title: string;
  note: string;
  current: boolean;
}

/** One card per execution, saying what it ran and what it reused. */
export function executionCards(run: RunRecord, pipeline: Pipeline): ExecutionCard[] {
  const checkpoints = pipeline.steps.map((step) =>
    run.steps.find((record) => record.name === `${step.id}.${step.kind === 'gate' ? 'gate' : 'publish'}`)
  );
  return run.attempts.map((attempt, index) => {
    const current = index === run.attempts.length - 1;
    const title = `Execution ${attempt.attempt} · ${clock(attempt.started_at)}` + (current && index > 0 ? ' · current' : '');
    const ran = checkpoints.filter((record) => record?.attempt === attempt.attempt).length;
    const replayed = checkpoints.filter((record) => record?.attempt != null && record.attempt < attempt.attempt).length;
    const note =
      replayed > 0
        ? `Found ${replayed} steps checkpointed and reused them. Ran the rest itself.`
        : current
          ? `Ran ${ran} steps.`
          : `Ran ${ran} steps, then the process was killed mid-step.`;
    return { title, note, current: current && index > 0 };
  });
}

/** The Recorded turns list: what each published turn left behind. */
export function threadRows(run: RunRecord): { step: string; kind: string; id: string }[] {
  return run.threads.map((thread) => {
    const step = thread.step.replace(/\.review\.(\d+)(?:\.(\d+))?\.publish$/, (_, round, slot) => `.review.${slot ?? round}`);
    return thread.kind === 'codex'
      ? { step, kind: 'codex · thread', id: `thread ${thread.thread}` }
      : { step, kind: `${thread.kind ?? 'recorded'} · last response`, id: thread.thread };
  });
}

/** The gate a run is waiting at, if any. */
export function openGate(run: RunRecord): Gate | undefined {
  return run.gates.find((gate) => gate.resolution === null);
}
