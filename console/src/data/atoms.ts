function step(kind: 'Atom' | 'Gate', id: string, line1: string, line2: string) {
  return { kind, id, line1, line2 };
}
function atom(
  name: string,
  kind: string,
  sandbox: string,
  network: string,
  effects: string,
  selected = false,
) {
  return { name, kind, sandbox, network, effects, selected };
}

export const steps = [
  step('Atom', 'plan', 'plan-task · lite', 'read-only'),
  step('Gate', 'approve-plan', 'tier low · local operator', '24h, then reject'),
  step('Atom', 'implement', 'implement-step · codex', 'worktree · reviewed by 2'),
  step('Gate', 'accept', 'tier high · local operator', '24h, then reject'),
  step('Atom', 'summarize', 'summarize-change · lite', 'read-only'),
] as const;

export const atoms = [
  atom('plan-task', 'lite', 'none', 'model endpoint', 'none'),
  atom('implement-step', 'codex', 'workspace-write', 'none', 'none', true),
  atom('review-patch', 'codex', 'read-only', 'none', 'none'),
  atom('security-review', 'codex', 'read-only', 'none', 'none'),
  atom('summarize-change', 'lite', 'none', 'model endpoint', 'none'),
  atom('total-order', 'exec', 'confined command', 'none', 'read-only'),
] as const;
