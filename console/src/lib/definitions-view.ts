// SPDX-License-Identifier: Apache-2.0
//
// The Atoms and workflows screen's records, as the console's read API gives
// them: `GET /api/v0/definitions`, in the shape `atomic definitions --json`
// prints, loaded as `atomic check` loads the project, with no module run.
// Everything here is text the page shows as text.

/** What an atom may do, from its frontmatter; variables by name only. */
export interface Permissions {
  sandbox: string | null;
  approvals: string | null;
  network: string[] | null;
  effects: { external?: string } | null;
  command: string[] | null;
  env: string[];
}

export interface AtomDefinition {
  name: string;
  kind: string;
  description: string;
  file: string;
  version: string;
  input: string;
  output: string;
  permissions: Permissions;
}

export interface WorkflowStep {
  id: string;
  /** The step as its workflow file wrote it. */
  definition: Record<string, unknown>;
}

export interface WorkflowDefinition {
  name: string;
  file: string;
  version: string;
  steps: WorkflowStep[];
}

export interface Definitions {
  atoms: AtomDefinition[];
  workflows: WorkflowDefinition[];
}

/** An atom's permissions as labelled facts, each said even when unset. */
export function permissionFacts(atom: AtomDefinition): [string, string][] {
  const p = atom.permissions;
  return [
    ['Sandbox', p.sandbox ?? 'the default for its kind'],
    ['Approvals', p.approvals ?? 'the default for its kind'],
    ['Network', p.network && p.network.length > 0 ? p.network.join(', ') : 'no hosts'],
    ['External effects', p.effects?.external ?? 'none declared'],
    ...(p.command ? ([['Command', p.command.join(' ')]] as [string, string][]) : []),
    ['Environment', p.env.length > 0 ? `${p.env.join(', ')} (names only)` : 'none set'],
  ];
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : JSON.stringify(value);
}

/** A step's kind and what it runs, as its workflow file says it. */
export function stepView(step: WorkflowStep): { kind: 'Atom' | 'Gate' | 'Step'; detail: string } {
  const d = step.definition;
  const after = Array.isArray(d.after) && d.after.length > 0 ? ` · after ${d.after.map(text).join(', ')}` : '';
  if (typeof d.atom === 'string') {
    const review = d.review && typeof d.review === 'object' ? (d.review as Record<string, unknown>).reviewer : undefined;
    const reviewed = typeof review === 'string' ? ` · reviewed by ${review}` : '';
    const worktree = d.worktree === true ? ' · in a worktree' : '';
    return { kind: 'Atom', detail: `${d.atom}${reviewed}${worktree}${after}` };
  }
  if (d.gate && typeof d.gate === 'object') {
    const title = (d.gate as Record<string, unknown>).title;
    return { kind: 'Gate', detail: `${title === undefined ? 'a gate' : text(title)}${after}` };
  }
  return { kind: 'Step', detail: `${Object.keys(d).join(', ')}${after}` };
}
