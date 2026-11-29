export const samples = [9, 9, 8, 8, 6, 7, 5, 5, 4, 4, 3, 3, 2, 2] as const;

export const wakes = [
  {
    when: 'today 09:00',
    outcome: 'no_action',
    reason: 'Both failing tests already have open items, cr-21 and cr-22.',
  },
  {
    when: 'Nov 24 16:12',
    outcome: 'acted',
    reason: 'CI failed on main. Planned cr-22: fix the JPY rounding test.',
  },
  { when: 'Nov 24 09:00', outcome: 'no_action', reason: 'Nothing new since the last sample.' },
  {
    when: 'Nov 23 11:40',
    outcome: 'acted',
    reason: 'CI failed on main. Planned cr-21: stabilise the flaky export test.',
  },
] as const;

export const children = [
  { id: 'cr-22', title: 'Fix the JPY rounding test', state: 'claimed' },
  { id: 'cr-21', title: 'Stabilise the flaky export test', state: 'ready' },
  { id: 'cr-19', title: 'Pin the timezone in date tests', state: 'closed' },
  { id: 'cr-18', title: 'Replace sleeps with a fake clock', state: 'closed' },
] as const;

export const feedback = [
  {
    kind: 'gate rejection',
    when: 'Nov 22',
    text: 'Do not skip or delete a failing test to make the suite pass.',
  },
  { kind: 'answer', when: 'Nov 21', text: 'Retries are acceptable for network tests only.' },
  { kind: 'steering', when: 'Nov 20', text: 'Prefer a fake clock over longer timeouts.' },
  {
    kind: 'note',
    when: 'Nov 18',
    text: 'The export tests are owned by the reports team; ask before large rewrites.',
  },
] as const;

export const ignores = [
  { key: 'ci:test_legacy_import', until: 'Ignored until Dec 15. The module is being removed.' },
  { key: 'candidate:rewrite-test-runner', until: 'Ignored until Jan 1. Rejected as out of scope.' },
] as const;
