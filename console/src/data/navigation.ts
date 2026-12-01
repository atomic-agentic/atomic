// SPDX-License-Identifier: Apache-2.0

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

export const primary = [
  item('overview', 'Overview'),
  item('decisions', 'Decisions'),
  item('graph', 'Work graph'),
  item('runs', 'Runs'),
  item('timeline', 'Timeline'),
];

export const secondary = [
  item('goals', 'Goals'),
  item('atoms', 'Atoms and workflows'),
  item('evals', 'Evals'),
  item('config', 'Configuration'),
];
