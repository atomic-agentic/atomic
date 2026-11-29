// The Overview's fleet sample. Its run list is in run-record.ts.

export const fleet = [
  {
    project: 'change-review',
    owner: 'platform-team',
    last: '4m ago',
    spend: '$38.20',
    pass: '94%',
    gates: '1',
  },
  {
    project: 'support-desk',
    owner: 'support-ops',
    last: '12m ago',
    spend: '$11.75',
    pass: '88%',
    gates: '1',
  },
  {
    project: 'order-reports',
    owner: 'finance-eng',
    last: '9m ago',
    spend: '$19.40',
    pass: '100%',
    gates: '0',
  },
] as const;
