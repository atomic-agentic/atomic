// The shapes the atomic CLI prints with --json, so sample data can be swapped
// for a real source without touching the pages.
//
// RunRecord follows `atomic runs show <run> --json` (crates/atomic/src/show.rs)
// and Gate follows `atomic gates list --json` (crates/atomic-durable/src/gate.rs),
// both as read on atomic's main branch on 2026-11-25. Times are milliseconds
// since the Unix epoch.

/** `unfinished`, `succeeded`, `failed`, or another durable state in lower case. */
export type RunStatus = 'unfinished' | 'succeeded' | 'failed' | (string & {});

/** A principal serializes as a string such as `local:operator` or `group:release`. */
export type Principal = string;

export interface Usage {
  calls: number;
  input_tokens: number;
  output_tokens: number;
  micro_usd: number;
}

/** One time the run executed: from its start, or from its checkpoints. */
export interface Execution {
  attempt: number;
  started_at: number;
  /** Steps this execution ran itself. */
  ran: number;
  /** Steps it found checkpointed by an earlier execution. */
  replayed: number;
}

export interface StepRecord {
  position: number;
  name: string;
  /** The execution that recorded the step; null while it has none. */
  attempt: number | null;
  started_at: number | null;
  completed_at: number | null;
  output: unknown;
  error: string | null;
}

export interface Question {
  /** The JSON Schema an answer must fit. */
  answer: unknown;
  remember: boolean;
  default?: unknown;
}

export interface Decision {
  verdict: 'approve' | 'reject';
  by: Principal;
  comment: string | null;
  answer?: unknown;
  command: string;
  at: number;
}

type OnTimeout = 'reject' | 'default';

export type Resolution =
  | { decided: Decision }
  | { expired: { at: number; on_timeout: OnTimeout } }
  | { defaulted: { at: number; answer: unknown } };

export interface Gate {
  /** `<run>:<step>` */
  id: string;
  run: string;
  workflow: string;
  step: string;
  title: string;
  show: unknown;
  /** Evidence digests. */
  evidence: string[];
  /** SHA-256 over the title, what is shown and the evidence digests. */
  proposal: string;
  approvers: Principal[];
  tier: 'low' | 'high';
  opened_at: number;
  deadline: number | null;
  on_timeout: OnTimeout;
  question?: Question;
  resolution: Resolution | null;
}

export interface ThreadRecord {
  /** The publication checkpoint, such as `implement.publish` or `implement.review.0.publish`. */
  step: string;
  /** A Codex thread id, or a provider's response id for a lite atom. */
  thread: string;
  kind: 'codex' | 'lite' | 'exec' | null;
}

export interface RunRecord {
  run: string;
  workflow: string;
  status: RunStatus;
  error: string | null;
  /** The durable pipeline layout, such as `atomic.pipeline.10`. */
  layout: string;
  executor: string | null;
  input: unknown;
  output: unknown;
  attempts: Execution[];
  steps: StepRecord[];
  usage: Usage;
  gates: Gate[];
  threads: ThreadRecord[];
  graph?: { epic: string; epic_status: string; binding: string };
}
