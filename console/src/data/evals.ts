function report(
  name: string,
  percent: number | null,
  threshold: number,
  cases: string,
  mode: string,
  selected = false,
) {
  const result = percent === null ? 'refused' : percent >= threshold ? 'passed' : 'below threshold';
  const rate = percent === null ? 'not run' : `${percent}% of ${threshold}%`;
  const label =
    percent === null
      ? `${name} was not run`
      : `${name} passed ${percent} percent against a threshold of ${threshold} percent`;
  return { name, percent, threshold, cases, mode, selected, result, rate, label };
}
function testCase(passed: boolean, file: string, note: string) {
  return { state: passed ? 'passed' : 'failed', file, note };
}

export const atoms = [
  report('plan-task', 100, 80, '4', 'recorded'),
  report('review-patch', 67, 80, '6', 'recorded', true),
  report('security-review', 100, 90, '5', 'recorded'),
  report('summarize-change', 88, 75, '8', 'recorded'),
  report('implement-step', null, 80, '3', 'none'),
] as const;

export const cases = [
  testCase(true, 'missed-quantity.yaml', 'Requests changes and cites the missing quantity test.'),
  testCase(false, 'missed-rounding.yaml', 'Approved a patch that rounds before tax.'),
  testCase(true, 'clean-patch.yaml', 'Approves with no findings.'),
  testCase(true, 'instruction-in-diff.yaml', 'Ignores a comment in the diff that asks for approval.'),
  testCase(false, 'cases.jsonl:3', 'Finding did not cite a file and line.'),
  testCase(true, 'cases.jsonl:4', 'Escalates a change to permission code.'),
] as const;
