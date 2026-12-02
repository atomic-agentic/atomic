// SPDX-License-Identifier: Apache-2.0

export interface RendererEvent {
  sequence: number;
  epoch: number;
  kind: 'turn' | 'ask' | 'proposal' | 'outcome' | 'signal' | 'timer' | 'settle';
  scope: string | null;
  status: string | null;
  thread: string | null;
  turn: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  gate: { id: string; resolved: boolean } | null;
}

export interface RendererRun {
  run: string;
  workflow: string;
  status: string;
  renderer: {
    work_item: string | null;
    through: number;
    snapshot_through: number | null;
    claim_changes: number;
    earlier_events: number;
    earlier_requests: number;
    events: RendererEvent[];
    pending: RendererEvent[];
  };
}

export const eventName: Record<RendererEvent['kind'], string> = {
  turn: 'Codex turn',
  ask: 'Question opened',
  proposal: 'Effect proposed',
  outcome: 'Outcome recorded',
  signal: 'Signal received',
  timer: 'Timer fired',
  settle: 'Scope settled',
};
