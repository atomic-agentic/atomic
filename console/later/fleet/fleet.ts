function row(
  project: boolean,
  name: string,
  owner: string,
  profile: string,
  spend: string,
  pass: number,
  last: string,
  gates: string,
  costAlert = false,
) {
  return { project, name, owner, profile, spend, pass, last, gates, costAlert };
}

export const rows = [
  row(true, 'change-review', 'platform-team', 'dev', '$38.20', 94, '4m ago', '1'),
  row(false, 'plan-task', 'platform-team', 'dev', '$2.10', 100, '4m ago', '0'),
  row(false, 'implement-step', 'platform-team', 'dev', '$29.60', 92, '4m ago', '1'),
  row(false, 'review-patch', 'platform-team', 'dev', '$4.90', 67, '6m ago', '0'),
  row(false, 'security-review', 'security', 'dev', '$1.60', 100, '6m ago', '0'),
  row(true, 'support-desk', 'support-ops', 'prod', '$11.75', 88, '12m ago', '1'),
  row(false, 'label-ticket', 'support-ops', 'prod', '$1.15', 96, '12m ago', '0'),
  row(false, 'draft-reply', 'support-ops', 'prod', '$10.60', 84, '12m ago', '1'),
  row(true, 'order-reports', 'finance-eng', 'prod', '$19.40', 91, '9m ago', '0'),
  row(false, 'total-order', 'finance-eng', 'prod', '$0.00', 100, '9m ago', '0'),
  row(false, 'assess-order', 'finance-eng', 'prod', '$14.10', 86, '9m ago', '0', true),
  row(false, 'render-report', 'finance-eng', 'prod', '$5.30', 90, '1h ago', '0'),
] as const;
