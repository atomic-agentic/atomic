// SPDX-License-Identifier: Apache-2.0

import type { Screen } from './data/navigation.ts';

export const routes = {
  '/': { screen: 'overview', title: 'Overview' },
  '/runs/': { screen: 'runs', title: 'Runs' },
  '/decisions/': { screen: 'decisions', title: 'Decisions' },
  '/decisions/history/': { screen: 'decisions', title: 'Decision history' },
  '/graph/': { screen: 'graph', title: 'Work graph' },
  '/goals/': { screen: 'goals', title: 'Goals' },
  '/atoms/': { screen: 'atoms', title: 'Atoms and workflows' },
  '/evals/': { screen: 'evals', title: 'Evals' },
  '/config/': { screen: 'config', title: 'Configuration' },
  '/timeline/': { screen: 'timeline', title: 'Timeline' },
} as const satisfies Record<string, { screen: Screen; title: string }>;

export type Route = keyof typeof routes;

export function isRoute(path: string): path is Route {
  return Object.hasOwn(routes, path);
}
