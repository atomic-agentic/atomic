export type Screen =
  | 'overview'
  | 'runs'
  | 'decisions'
  | 'graph'
  | 'goals'
  | 'atoms'
  | 'evals'
  | 'config'
  | 'timeline';
function item(id: Screen, label: string) {
  return { id, label, href: id === 'overview' ? '/' : `/${id}/` };
}

export const groups = [
  {
    label: 'Supervise',
    items: [
      item('overview', 'Overview'),
      item('runs', 'Runs'),
      item('decisions', 'Decisions'),
      item('graph', 'Work graph'),
      item('goals', 'Goals'),
    ],
  },
  {
    label: 'Build',
    items: [item('atoms', 'Atoms and workflows'), item('evals', 'Evals'), item('config', 'Configuration')],
  },
  // Fleet, across projects, is not in this single-project console; its page
  // is kept in later/fleet/ and is not built.
  { label: 'Observe', items: [item('timeline', 'Timeline')] },
] as const;
