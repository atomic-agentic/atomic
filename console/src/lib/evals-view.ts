// SPDX-License-Identifier: Apache-2.0
//
// The Evals screen's records, as the console's read API gives them:
// `GET /api/v0/evals`, in the shape `atomic evals list --json` prints, the
// reports `atomic eval` kept, the newest first. A case's output is what a
// model wrote: everything here is text the page shows as text.

export interface CaseResult {
  id: string;
  passed: boolean;
  failures: string[];
  output: unknown;
}

export interface Report {
  atom: string;
  revision: string | null;
  cases: CaseResult[];
  pass_rate: number;
  threshold: number;
  scorers: { name: string; passed: boolean; reason: string | null }[];
  not_scored: string[];
  passed: boolean;
  failures: string[];
}

export interface KeptReport {
  id: string;
  eval: string;
  at: number;
  atom: string;
  revision: string | null;
  source: string;
  passed: boolean;
  pass_rate: number;
  threshold: number;
  report: Report;
}

export interface KeptReports {
  reports: KeptReport[];
  unreadable: string[];
}

/** Each atom's newest report, with how many it has kept: failing atoms first, then by name. */
export function latestByAtom(kept: KeptReports): { latest: KeptReport; kept: number }[] {
  const byAtom = new Map<string, { latest: KeptReport; kept: number }>();
  // The list is the newest first: an atom's first is its latest.
  for (const report of kept.reports) {
    const seen = byAtom.get(report.atom);
    if (seen) seen.kept += 1;
    else byAtom.set(report.atom, { latest: report, kept: 1 });
  }
  return [...byAtom.values()].sort(
    (a, b) => Number(a.latest.passed) - Number(b.latest.passed) || a.latest.atom.localeCompare(b.latest.atom),
  );
}

/** A share as a whole percentage, never rounded up to a pass. */
export function percent(share: number): number {
  return Math.floor(share * 100 + 1e-9);
}

/** What a report's numbers say. */
export function rateText(report: KeptReport): string {
  const passed = report.report.cases.filter((c) => c.passed).length;
  return `${passed} of ${report.report.cases.length} cases passed · ${percent(report.pass_rate)}% · ${percent(report.threshold)}% required`;
}

/** Where a report's answers came from, and its revision. */
export function provenanceText(report: KeptReport): string {
  const from = report.source === 'recorded' ? 'replayed from recordings' : report.source === 'recording' ? 'live, recorded' : report.source === 'live' ? 'live' : report.source;
  return report.revision === null ? from : `${from} · revision ${report.revision}`;
}

/** A report's cases, the failed first, each in the order it ran. */
export function casesInOrder(report: Report): CaseResult[] {
  return [...report.cases.filter((c) => !c.passed), ...report.cases.filter((c) => c.passed)];
}
