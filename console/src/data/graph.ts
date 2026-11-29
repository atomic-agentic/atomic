function card(id: string, title: string, meta: string, selected = false) {
  return { id, title, meta, selected };
}

export const columns = [
  {
    label: 'Ready',
    count: '2',
    items: [
      card('cr-14', 'Reject negative quantities', 'No open blockers'),
      card('cr-16', 'Document the discount tiers', 'Due date passed today'),
    ],
  },
  {
    label: 'Claimed',
    count: '1',
    items: [card('cr-13', 'Round totals to the cent after tax', 'run-2ad1f6e0 · lease 4m', true)],
  },
  {
    label: 'Blocked',
    count: '1',
    items: [card('cr-15', 'Remove the legacy price table', 'Blocked by cr-13 and cr-14')],
  },
  {
    label: 'Closed',
    count: '3',
    items: [
      card('cr-11', 'Apply the quantity discount before tax', 'Commit 9be4f1a · verified'),
      card('cr-12', 'Add a currency field to orders', 'Commit 41c07de · verified'),
      card('cr-17', 'Rename unit_cost to unit_price', 'Outcome unknown · imported'),
    ],
  },
] as const;

export const criteria = [
  { kind: 'test', text: 'pytest tests/test_pricing.py', state: 'failed' },
  { kind: 'cel', text: 'output.files.size() <= 3', state: 'passed' },
  { kind: 'text', text: 'Totals match the finance spreadsheet for March', state: 'for reviewers' },
] as const;
