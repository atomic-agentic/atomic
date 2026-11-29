import type { Gate } from '../lib/atomic.ts';
import { clock, count, percent, remaining } from '../lib/format.ts';
import { person } from '../lib/run-view.ts';
import { acceptEvidenceLabels, acceptGate, decisionHistory, now, park, questionGate } from './run-record.ts';

function gateDue(gate: Gate): string {
  return gate.deadline === null ? '' : remaining(gate.deadline - now);
}

export const approval = {
  panel: 'approval',
  kind: 'Approval',
  run: acceptGate.run,
  step: acceptGate.step,
  due: gateDue(acceptGate),
  title: acceptGate.title,
  id: acceptGate.id,
  open: acceptGate.resolution === null,
  tier: acceptGate.tier,
  onTimeout: acceptGate.on_timeout,
  approvers: acceptGate.approvers.map((principal) => principal.startsWith('local:') ? 'local operator' : person(principal)),
  show: acceptGate.show,
  proposalDigest: acceptGate.proposal,
  evidence: acceptGate.evidence.map((digest, index) => ({
    label: acceptEvidenceLabels[index] ?? 'Evidence',
    digest,
  })),
} as const;

export const question = {
  panel: 'question',
  kind: 'Question',
  run: questionGate.run,
  step: questionGate.step,
  due: gateDue(questionGate),
  title: questionGate.title,
  id: questionGate.id,
  open: questionGate.resolution === null,
  choices: questionGate.question.answer.enum,
  defaultChoice: questionGate.question.default,
  remember: questionGate.question.remember,
} as const;

export const budgetPark = {
  panel: 'park',
  kind: 'Budget cap',
  run: park.run,
  step: park.step,
  due: `Parked ${remaining(now - park.parked_at)}`,
  title: `${park.workflow} reached its token cap`,
  id: `${park.run} · ${park.step}`,
  open: true,
  used: count(park.used),
  cap: count(park.cap),
  tokenCap: park.cap,
  usedPercent: percent(park.used, park.cap),
} as const;

export const queue = [approval, question, budgetPark]
  .filter((item) => item.open);

export type QueueItem = (typeof queue)[number];

export const decided = decisionHistory.flatMap(({ gate, channel }) => {
  const resolution = gate.resolution;
  if (!resolution || !('decided' in resolution)) return [];
  const { verdict, by, at } = resolution.decided;
  const outcome = verdict === 'approve' ? 'approved' : 'rejected';
  return [{ title: gate.title, how: `${outcome} · ${person(by)} · ${channel} · ${clock(at).slice(0, 5)}` }];
});
