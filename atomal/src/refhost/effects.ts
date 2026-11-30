// The effect ledger and operator gates share the journal's write transactions.

import { setTimeout as delay } from "node:timers/promises";
import { canonicalJson, inputHash } from "../canonical.ts";
import {
  type EffectCap,
  type EffectStage,
  type EffectTool,
  HostError,
  type Json,
  type OutcomePayload,
  type ProposeResult,
  type ToolRef,
} from "../host.ts";
import type { HostModule, JournalState } from "./context.ts";

interface Fingerprint {
  tool_name: string;
  binding: string;
  input_hash: string;
}

interface EffectRow extends Fingerprint {
  journal: string;
  key: string;
  scope: string;
  input: string;
  operation_id: string;
  gate_id: string | null;
  stage: EffectStage;
  held_from: "proposed" | "gated" | null;
  intent_epoch: number | null;
  dispatch_epoch: number | null;
  dispatcher: string | null;
  outcome_id: string | null;
}

interface GateRow {
  gate_id: string;
  kind: "ask" | "effect";
  journal: string;
  key: string;
  tool_name: string | null;
  binding: string | null;
  input_hash: string | null;
  question: string | null;
  recipient: string | null;
  timeout_ms: number | null;
  deadline: number | null;
  status: "done" | "declined" | "timeout" | null;
}

type Outcome = Omit<OutcomePayload, "outcomeId">;
type DeliveryOutcome = Outcome & { status: "done" | "failed" | "unknown" };
const dayMs = 24 * 60 * 60 * 1000;

function json(value: Json, label: string): string {
  try {
    return canonicalJson(value);
  } catch (error) {
    if (error instanceof TypeError) throw new HostError("invalid", `${label} must be JSON`);
    throw error;
  }
}

async function identify(tool: ToolRef, input: string): Promise<Fingerprint> {
  if (typeof tool?.name !== "string" || tool.name.length === 0) {
    throw new HostError("invalid", "An effect tool requires a name");
  }
  const tool_name = canonicalJson(tool.name);
  const binding = json(tool.binding, "Tool binding");
  return { tool_name, binding, input_hash: await inputHash(JSON.parse(input)) };
}

function toolRef({ tool_name, binding }: Fingerprint): ToolRef {
  return { name: JSON.parse(tool_name), binding: JSON.parse(binding) };
}

function covers(gate: GateRow, effect: Fingerprint): boolean {
  return gate.tool_name === effect.tool_name && gate.binding === effect.binding &&
    gate.input_hash === effect.input_hash;
}

function proposed(status: "new" | "existing", effect: EffectRow): ProposeResult {
  return {
    status,
    stage: effect.stage,
    operationId: effect.operation_id,
    ...(effect.gate_id === null ? {} : { gateId: effect.gate_id }),
  };
}

function validLimit(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function declaredCap(state: JournalState, name: string): EffectCap | undefined {
  const declarations = state.bead.effects;
  return Object.hasOwn(declarations, name) ? declarations[name] : undefined;
}

function inputAmount(input: Json, field: string): number | undefined {
  if (input === null || typeof input !== "object" || Array.isArray(input) || !Object.hasOwn(input, field)) {
    return;
  }
  const value = input[field];
  if (validLimit(value)) return value;
}

type Total = NonNullable<EffectCap["total"]>;
type Charge = { amount: number; total: Total } | { amount: null; reason?: string };

function totalCharge(
  total: Total | undefined,
  input: Json,
  subject: string | undefined,
  now: number,
): Charge {
  if (total === undefined) return { amount: null };
  if (
    total === null || typeof total !== "object" || Array.isArray(total) || typeof total.field !== "string" ||
    (total.approveAbove !== undefined && !validLimit(total.approveAbove))
  ) return { amount: null, reason: "Invalid total approval threshold" };
  const limit = total.perSubject;
  if (limit !== undefined) {
    if (
      limit === null || typeof limit !== "object" || Array.isArray(limit) ||
      !validLimit(limit.approveAbove) ||
      !Number.isFinite(limit.windowMs) || limit.windowMs <= 0 || !Number.isFinite(now - limit.windowMs)
    ) return { amount: null, reason: "Invalid perSubject total approval threshold" };
    if (typeof subject !== "string") {
      return { amount: null, reason: "Effect perSubject total requires a bead subject" };
    }
  }
  const amount = inputAmount(input, total.field);
  if (amount === undefined) {
    return { amount: null, reason: `Effect total field must be a nonnegative safe integer: ${total.field}` };
  }
  return { amount, total };
}

function exceedsThreshold(
  rows: Iterable<Record<string, unknown>>,
  remaining: number,
  field: string,
): boolean {
  if (remaining < 0) return true;
  for (const { amount, input } of rows) {
    // Different beads may declare different fields, or no total at all.
    const previous = typeof input === "string" ? inputAmount(JSON.parse(input), field) : amount;
    // Unquantified history requires approval. Subtract to avoid overflowing the safe integer range.
    if (!validLimit(previous) || previous > remaining) return true;
    remaining -= previous;
  }
  return false;
}

function sendFailure(error: unknown): string {
  try {
    return String(error);
  } catch {
    return "Effect tool threw an error";
  }
}

// Dispatch writes may run after the proposal has been acknowledged. Retry transient SQLite
// contention without retrying the tool call or moving the dispatch fence outside its transaction.
async function dispatchWrite<T>(write: () => T): Promise<T> {
  const deadline = performance.now() + 5_000;
  while (true) {
    try {
      return write();
    } catch (error) {
      if (
        !(error instanceof HostError && error.code === "unavailable" &&
          /database is (locked|busy)/.test(error.message)) || performance.now() >= deadline
      ) throw error;
      await delay(5);
    }
  }
}

export const effectsModule: HostModule = {
  name: "effects",
  schema: `
    CREATE TABLE IF NOT EXISTS request_gates (
      gate_id TEXT PRIMARY KEY,
      kind TEXT NOT NULL CHECK (kind IN ('ask', 'effect')),
      journal TEXT NOT NULL REFERENCES journals(id),
      key TEXT NOT NULL,
      tool_name TEXT,
      binding TEXT,
      input_hash TEXT,
      question TEXT,
      recipient TEXT,
      timeout_ms REAL,
      deadline REAL,
      status TEXT CHECK (status IN ('done', 'declined', 'timeout')),
      answer TEXT,
      outcome_id TEXT UNIQUE,
      UNIQUE (journal, key, kind)
    );
    CREATE TABLE IF NOT EXISTS ask_holds (
      gate_id TEXT PRIMARY KEY REFERENCES request_gates(gate_id) ON DELETE CASCADE
    );
    CREATE TABLE IF NOT EXISTS effect_requests (
      journal TEXT NOT NULL REFERENCES journals(id),
      key TEXT NOT NULL,
      scope TEXT NOT NULL,
      subject TEXT,
      tool_name TEXT NOT NULL,
      binding TEXT NOT NULL,
      input_hash TEXT NOT NULL,
      input TEXT NOT NULL,
      amount INTEGER,
      operation_id TEXT NOT NULL UNIQUE,
      gate_id TEXT UNIQUE REFERENCES request_gates(gate_id),
      stage TEXT NOT NULL,
      held_from TEXT,
      held_at REAL,
      intent_at REAL,
      intent_epoch INTEGER,
      dispatch_epoch INTEGER,
      dispatcher TEXT,
      outcome_id TEXT UNIQUE,
      PRIMARY KEY (journal, key)
    );
    CREATE INDEX IF NOT EXISTS effect_bead_intents
      ON effect_requests(journal, tool_name, scope) WHERE intent_at IS NOT NULL;
    CREATE INDEX IF NOT EXISTS effect_subject_intents
      ON effect_requests(subject, tool_name, intent_at) WHERE intent_at IS NOT NULL;
  `,
  open(ctx) {
    const tools = new Map((ctx.options.tools ?? []).map((tool) => [canonicalJson(tool.name), tool]));
    const holdWithdrawMs = ctx.options.holdWithdrawMs ?? dayMs;
    if (!Number.isFinite(holdWithdrawMs) || holdWithdrawMs < 0) {
      throw new HostError("invalid", "Effect hold duration must be finite and nonnegative");
    }
    const jobs = new Set<Promise<void>>();
    let backgroundFailure: { error: unknown } | undefined;
    let activeTick: Promise<void> | undefined;

    const getEffect = ctx.db.prepare("SELECT * FROM effect_requests WHERE journal = ? AND key = ?");
    const getOperation = ctx.db.prepare("SELECT * FROM effect_requests WHERE operation_id = ?");
    const listEffects = ctx.db.prepare("SELECT * FROM effect_requests WHERE journal = ? ORDER BY rowid");
    const insertEffect = ctx.db.prepare(`
      INSERT INTO effect_requests
        (journal, key, scope, subject, tool_name, binding, input_hash, input, amount, operation_id, stage)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'proposed') RETURNING *
    `);
    const getGate = ctx.db.prepare("SELECT * FROM request_gates WHERE gate_id = ?");
    const getAsk = ctx.db.prepare(
      "SELECT * FROM request_gates WHERE journal = ? AND key = ? AND kind = 'ask'",
    );
    const holdAsk = ctx.db.prepare(
      "INSERT INTO ask_holds (gate_id) VALUES (?) ON CONFLICT (gate_id) DO NOTHING",
    );
    const resumeAsk = ctx.db.prepare("DELETE FROM ask_holds WHERE gate_id = ?");
    const getApproval = ctx.db.prepare(`
      SELECT * FROM request_gates WHERE journal = ? AND kind = 'ask' AND status = 'done' AND outcome_id = ?
    `);
    const insertGate = ctx.db.prepare(`
      INSERT INTO request_gates
        (gate_id, kind, journal, key, tool_name, binding, input_hash, question, recipient, timeout_ms, deadline)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    `);
    const attachGate = ctx.db.prepare(
      "UPDATE effect_requests SET stage = 'gated', gate_id = ? WHERE operation_id = ?",
    );
    const answerGate = ctx.db.prepare(`
      UPDATE request_gates SET status = ?, answer = ?, outcome_id = ? WHERE gate_id = ? AND status IS NULL
    `);
    const countBead = ctx.db.prepare(`
      SELECT count(*) AS total FROM effect_requests WHERE journal = ? AND tool_name = ? AND intent_at IS NOT NULL
    `);
    const countScope = ctx.db.prepare(`
      SELECT count(*) AS total FROM effect_requests
      WHERE journal = ? AND tool_name = ? AND scope = ? AND intent_at IS NOT NULL
    `);
    const countSubject = ctx.db.prepare(`
      SELECT count(*) AS total FROM effect_requests
      WHERE subject = ? AND tool_name = ? AND intent_at IS NOT NULL AND intent_at > ?
    `);
    const beadAmounts = ctx.db.prepare(`
      SELECT amount FROM effect_requests WHERE journal = ? AND tool_name = ? AND intent_at IS NOT NULL
    `);
    const subjectInputs = ctx.db.prepare(`
      SELECT input FROM effect_requests
      WHERE subject = ? AND tool_name = ? AND intent_at IS NOT NULL AND intent_at > ?
    `);
    const intent = ctx.db.prepare(`
      UPDATE effect_requests SET stage = 'intent', intent_at = ?, intent_epoch = ? WHERE operation_id = ?
    `);
    const dispatch = ctx.db.prepare(`
      UPDATE effect_requests SET stage = ?, dispatcher = ?, dispatch_epoch = ? WHERE operation_id = ?
    `);
    const finishEffect = ctx.db.prepare(`
      UPDATE effect_requests
      SET stage = ?, outcome_id = ?, held_at = NULL, held_from = NULL
      WHERE operation_id = ? AND outcome_id IS NULL
    `);
    const setHeld = ctx.db.prepare(`
      UPDATE effect_requests SET stage = 'held', held_from = stage, held_at = ? WHERE operation_id = ?
    `);
    const releaseHeld = ctx.db.prepare(`
      UPDATE effect_requests SET stage = held_from, held_from = NULL, held_at = NULL WHERE operation_id = ?
    `);
    const stale = ctx.db.prepare(`
      SELECT effect_requests.* FROM effect_requests JOIN journals ON journals.id = effect_requests.journal
      WHERE outcome_id IS NULL AND COALESCE(dispatch_epoch, intent_epoch) < journals.epoch
        AND dispatcher IS NOT ?
      ORDER BY effect_requests.rowid
    `);
    const expiredAsks = ctx.db.prepare(`
      SELECT * FROM request_gates WHERE kind = 'ask' AND status IS NULL AND deadline <= ?
    `);
    const expiredHolds = ctx.db.prepare(`
      SELECT * FROM effect_requests WHERE stage = 'held' AND held_at <= ?
    `);
    const isAskExpired = ctx.db.prepare(`
      SELECT 1 FROM request_gates WHERE gate_id = ? AND status IS NULL AND deadline <= ?
    `);
    const isHoldExpired = ctx.db.prepare(`
      SELECT 1 FROM effect_requests WHERE operation_id = ? AND stage = 'held' AND held_at <= ?
    `);

    function recordEffect(effect: EffectRow, stage: EffectStage, outcome: Outcome): EffectStage {
      const outcomeId = crypto.randomUUID();
      if (finishEffect.run(stage, outcomeId, effect.operation_id).changes === 1) {
        ctx.appendHostEntry(effect.journal, {
          key: ctx.decodeKey(effect.key),
          kind: "outcome",
          payload: { ...outcome, outcomeId },
        });
      }
      return stage;
    }

    function recordAsk(
      gate: GateRow,
      outcome: Outcome & { status: "done" | "declined" | "timeout" },
      storedAnswer = canonicalJson(outcome),
    ) {
      const outcomeId = crypto.randomUUID();
      if (answerGate.run(outcome.status, storedAnswer, outcomeId, gate.gate_id).changes !== 1) {
        throw new HostError("invalid", `Gate has already been answered: ${gate.gate_id}`);
      }
      resumeAsk.run(gate.gate_id);
      ctx.appendHostEntry(gate.journal, {
        key: ctx.decodeKey(gate.key),
        kind: "outcome",
        payload: { ...JSON.parse(storedAnswer), outcomeId },
      });
    }

    function refusal(state: JournalState, effect: EffectRow, now: number): string | undefined {
      const name = toolRef(effect).name;
      const cap = declaredCap(state, name);
      if (!cap || typeof cap !== "object" || Array.isArray(cap)) return `Effect is not declared: ${name}`;
      if (!tools.has(effect.tool_name)) return `Effect tool is unavailable: ${name}`;
      if (cap.max !== undefined) {
        if (!validLimit(cap.max)) return "Invalid max cap";
        const { total } = countBead.get(effect.journal, effect.tool_name) as { total: number };
        if (total >= cap.max) return "Effect max cap reached";
      }
      if (cap.perScope !== undefined) {
        if (!validLimit(cap.perScope)) return "Invalid perScope cap";
        const { total } = countScope.get(effect.journal, effect.tool_name, effect.scope) as { total: number };
        if (total >= cap.perScope) return "Effect perScope cap reached";
      }
      if (cap.perSubject !== undefined) {
        const subject = state.bead.subject;
        if (typeof subject !== "string") return "Effect perSubject cap requires a bead subject";
        const limit = cap.perSubject;
        if (
          !limit || !validLimit(limit.max) || !Number.isFinite(limit.windowMs) || limit.windowMs <= 0 ||
          !Number.isFinite(now - limit.windowMs)
        ) return "Invalid perSubject cap";
        const { total } = countSubject.get(
          canonicalJson(subject),
          effect.tool_name,
          now - limit.windowMs,
        ) as {
          total: number;
        };
        if (total >= limit.max) return "Effect perSubject cap reached";
      }
    }

    function exceedsTotal(
      effect: EffectRow,
      charge: Extract<Charge, { amount: number }>,
      subject: string | null,
      now: number,
    ): boolean {
      const { amount, total } = charge;
      const { approveAbove, field, perSubject } = total;
      if (
        approveAbove !== undefined &&
        exceedsThreshold(beadAmounts.iterate(effect.journal, effect.tool_name), approveAbove - amount, field)
      ) return true;
      return perSubject !== undefined && exceedsThreshold(
        subjectInputs.iterate(subject, effect.tool_name, now - perSubject.windowMs),
        perSubject.approveAbove - amount,
        field,
      );
    }

    function startIntent(effect: EffectRow, epoch: number, now: number): EffectStage {
      if (!Number.isFinite(now)) throw new HostError("invalid", "Effect intent time must be finite");
      intent.run(now, epoch, effect.operation_id);
      return "intent";
    }

    function approvedEffect(effect: EffectRow, status: "done" | "declined"): EffectStage {
      if (status === "declined") return recordEffect(effect, "done", { status });
      const state = ctx.journal(effect.journal);
      const now = ctx.now();
      const reason = state.status === "closed" ? "Journal is closed" : refusal(state, effect, now);
      if (reason !== undefined) return recordEffect(effect, "refused", { status: "refused", reason });
      return startIntent(effect, state.epoch, now);
    }

    async function send(effect: EffectRow, tool: EffectTool): Promise<DeliveryOutcome> {
      let outcome: DeliveryOutcome;
      try {
        const value = await tool.send(
          effect.operation_id,
          JSON.parse(effect.binding),
          JSON.parse(effect.input),
        );
        outcome = { status: "done", value: JSON.parse(canonicalJson(value)) };
      } catch (error) {
        outcome = { status: "failed", reason: sendFailure(error) };
      }
      ctx.failpoint("effect:after-send");
      return outcome;
    }

    async function reconcile(effect: EffectRow, tool: EffectTool | undefined): Promise<DeliveryOutcome> {
      try {
        const result = await tool?.reconcile?.(effect.operation_id, JSON.parse(effect.binding));
        if (result?.found === true) {
          const { value } = result;
          return {
            status: "done",
            ...(value === undefined ? {} : { value: JSON.parse(canonicalJson(value)) }),
          };
        }
      } catch {
        return { status: "unknown", reason: "Effect reconciliation failed" };
      }
      return { status: "unknown", reason: "Effect delivery could not be confirmed" };
    }

    async function resolve(operationId: string, recovery: boolean) {
      if (!recovery) ctx.failpoint("effect:after-intent");
      const delivery = await dispatchWrite(() => {
        const claimed = ctx.write(() => {
          const effect = getOperation.get(operationId) as EffectRow | undefined;
          if (!effect || effect.outcome_id !== null || effect.intent_epoch === null) return;
          const state = ctx.journal(effect.journal);
          const tool = tools.get(effect.tool_name);
          if (recovery) {
            if (
              (effect.dispatch_epoch ?? effect.intent_epoch) >= state.epoch ||
              effect.dispatcher === ctx.instance
            ) return;
          } else if (effect.stage !== "intent" || effect.intent_epoch !== state.epoch) {
            return;
          }
          const shouldSend = tool !== undefined && (!recovery || tool.dedupesById);
          dispatch.run(shouldSend ? "dispatched" : effect.stage, ctx.instance, state.epoch, operationId);
          return { effect, epoch: state.epoch, tool, shouldSend };
        }, { durable: true });
        if (!claimed) return;
        const { effect, epoch, tool, shouldSend } = claimed;
        // Start I/O immediately after committing the dispatch fence.
        const pending = shouldSend && tool ? send(effect, tool) : reconcile(effect, tool);
        return { effect, epoch, pending };
      });
      if (!delivery) return;
      const { effect, epoch, pending } = delivery;
      const outcome = await pending;
      await dispatchWrite(() =>
        ctx.write(() => {
          const current = getOperation.get(operationId) as EffectRow | undefined;
          if (current?.dispatcher === ctx.instance && current.dispatch_epoch === epoch) {
            recordEffect(effect, outcome.status, outcome);
          }
        })
      );
    }

    function startDispatch(operationId: string | undefined) {
      if (operationId === undefined) return;
      const job = Promise.resolve().then(() => resolve(operationId, false)).catch((error) => {
        backgroundFailure ??= { error };
      }).finally(() => jobs.delete(job));
      jobs.add(job);
    }

    async function tick() {
      const recover = ctx.read(() => stale.all(ctx.instance)) as unknown as EffectRow[];
      for (const { operation_id } of recover) await resolve(operation_id, true);

      const now = ctx.now();
      const cutoff = now - holdWithdrawMs;
      const [asks, holds] = ctx.read(() => [expiredAsks.all(now), expiredHolds.all(cutoff)]) as unknown as [
        GateRow[],
        EffectRow[],
      ];
      for (const gate of asks) {
        ctx.write(() => {
          if (isAskExpired.get(gate.gate_id, now)) recordAsk(gate, { status: "timeout" });
        });
      }
      for (const effect of holds) {
        ctx.write(() => {
          if (isHoldExpired.get(effect.operation_id, cutoff)) {
            recordEffect(effect, "withdrawn", { status: "withdrawn", reason: "Effect hold expired" });
          }
        });
      }
    }

    return {
      methods: {
        async propose({ journal, epoch, key, tool, input, approval, approvedBy }) {
          if (approval !== undefined && approval !== "always") {
            throw new HostError("invalid", "Invalid effect approval mode");
          }
          const storedKey = ctx.encodeKey(key, journal);
          const scope = storedKey.slice(0, Math.max(0, storedKey.lastIndexOf("/")));
          const storedInput = json(input, "Effect input");
          const match = await identify(tool, storedInput);
          const result = ctx.write((): ProposeResult => {
            const state = ctx.journal(journal);
            ctx.checkEpoch(state, epoch);
            const existing = getEffect.get(journal, storedKey) as EffectRow | undefined;
            if (existing) {
              if (
                existing.tool_name === match.tool_name && existing.binding === match.binding &&
                existing.input_hash === match.input_hash
              ) return proposed("existing", existing);
              return {
                status: "conflict",
                recorded: { tool: toolRef(existing), inputHash: existing.input_hash },
                inputHash: match.input_hash,
              };
            }

            const subject = typeof state.bead.subject === "string" ? canonicalJson(state.bead.subject) : null;
            const decodedTool = toolRef(match);
            const decodedInput: Json = JSON.parse(storedInput);
            const now = ctx.now();
            const charge = totalCharge(
              declaredCap(state, decodedTool.name)?.total,
              decodedInput,
              state.bead.subject,
              now,
            );
            const operationId = crypto.randomUUID();
            const effect = insertEffect.get(
              journal,
              storedKey,
              scope,
              subject,
              match.tool_name,
              match.binding,
              match.input_hash,
              storedInput,
              charge.amount,
              operationId,
            ) as unknown as EffectRow;
            ctx.appendHostEntry(journal, {
              key: ctx.decodeKey(storedKey),
              kind: "proposal",
              payload: { tool: { ...decodedTool }, inputHash: effect.input_hash, operationId },
            });

            let reason = refusal(state, effect, now) ?? (charge.amount === null ? charge.reason : undefined);
            if (reason === undefined && approvedBy !== undefined) {
              const ask = typeof approvedBy === "string"
                ? getApproval.get(journal, approvedBy) as GateRow | undefined
                : undefined;
              if (!ask || !covers(ask, effect)) reason = "Approval does not match the effect";
            }
            if (reason !== undefined) {
              effect.stage = recordEffect(effect, "refused", { status: "refused", reason });
            } else if (approvedBy === undefined && needsApproval()) {
              const gateId = crypto.randomUUID();
              insertGate.run(
                gateId,
                "effect",
                journal,
                storedKey,
                effect.tool_name,
                effect.binding,
                effect.input_hash,
                null,
                null,
                null,
                null,
              );
              attachGate.run(gateId, operationId);
              effect.gate_id = gateId;
              effect.stage = "gated";
            } else {
              effect.stage = startIntent(effect, epoch, now);
            }
            return proposed("new", effect);

            function needsApproval(): boolean {
              if (approval === "always") return true;
              if (charge.amount !== null && exceedsTotal(effect, charge, subject, now)) return true;
              const policy = ctx.options.policy;
              if (!policy) return false;
              try {
                return policy({
                  journal,
                  key: ctx.decodeKey(storedKey),
                  tool: decodedTool,
                  input: decodedInput,
                }) !== "allow";
              } catch {
                return true;
              }
            }
          });
          if (result.status === "new" && result.stage === "intent") startDispatch(result.operationId);
          return result;
        },

        async hold({ journal, key, epoch, held }) {
          if (typeof held !== "boolean") throw new HostError("invalid", "Effect hold flag must be boolean");
          const result = ctx.write(() => {
            ctx.checkEpoch(ctx.journal(journal), epoch);
            const storedKey = ctx.encodeKey(key, journal);
            const effect = getEffect.get(journal, storedKey) as EffectRow | undefined;
            if (!effect) {
              const ask = getAsk.get(journal, storedKey) as GateRow | undefined;
              if (!ask) throw new HostError("not-found", "Unknown request");
              // Detachment leaves the published operator gate and its deadline in force.
              if (ask.status !== null) return { stage: "done" as const };
              if (held) holdAsk.run(ask.gate_id);
              else resumeAsk.run(ask.gate_id);
              return { stage: held ? "held" as const : "gated" as const };
            }
            if (held && (effect.stage === "gated" || effect.stage === "proposed")) {
              const now = ctx.now();
              if (!Number.isFinite(now)) throw new HostError("invalid", "Effect hold time must be finite");
              setHeld.run(now, effect.operation_id);
              return { stage: "held" as const };
            }
            if (held || effect.stage !== "held" || effect.held_from === null) return { stage: effect.stage };

            releaseHeld.run(effect.operation_id);
            if (effect.gate_id !== null) {
              const gate = getGate.get(effect.gate_id) as GateRow | undefined;
              if (!gate || !covers(gate, effect)) {
                throw new HostError("invalid", "Effect gate does not match");
              }
              if (gate.status === "done" || gate.status === "declined") {
                const stage = approvedEffect(effect, gate.status);
                return { stage, operationId: stage === "intent" ? effect.operation_id : undefined };
              }
            }
            return { stage: effect.held_from };
          });
          startDispatch(result.operationId);
          return { stage: result.stage };
        },

        async ask({ journal, epoch, key, question, to, timeoutMs, about }) {
          const storedKey = ctx.encodeKey(key, journal);
          const storedQuestion = json(question, "Ask question");
          const recipient = to === undefined ? null : json(to, "Ask recipient");
          if (to !== undefined && typeof to !== "string") {
            throw new HostError("invalid", "Ask recipient must be a string");
          }
          if (timeoutMs !== undefined && (!Number.isFinite(timeoutMs) || timeoutMs < 0)) {
            throw new HostError("invalid", "Ask timeout must be finite and nonnegative");
          }
          if (about === null) throw new HostError("invalid", "Ask approval target is missing");
          const match = about === undefined
            ? undefined
            : await identify(about.tool, json(about.input, "Ask input"));
          return ctx.write(() => {
            ctx.checkEpoch(ctx.journal(journal), epoch);
            const existing = getAsk.get(journal, storedKey) as GateRow | undefined;
            if (existing) {
              const sameAbout = match === undefined ? existing.tool_name === null : covers(existing, match);
              const same = existing.question === storedQuestion && existing.recipient === recipient &&
                existing.timeout_ms === (timeoutMs ?? null) && sameAbout;
              return { status: same ? "existing" : "conflict", gateId: existing.gate_id };
            }

            const deadline = timeoutMs === undefined ? null : ctx.now() + timeoutMs;
            if (deadline !== null && !Number.isFinite(deadline)) {
              throw new HostError("invalid", "Ask deadline must be finite");
            }
            const gateId = crypto.randomUUID();
            insertGate.run(
              gateId,
              "ask",
              journal,
              storedKey,
              match?.tool_name ?? null,
              match?.binding ?? null,
              match?.input_hash ?? null,
              storedQuestion,
              recipient,
              timeoutMs ?? null,
              deadline,
            );
            ctx.appendHostEntry(journal, {
              key: ctx.decodeKey(storedKey),
              kind: "ask",
              payload: { gateId, question: JSON.parse(storedQuestion), ...(to === undefined ? {} : { to }) },
            });
            return { status: "new", gateId };
          });
        },

        async answer({ gateId, status, value, by }) {
          if ((status !== "done" && status !== "declined") || typeof by !== "string" || by.length === 0) {
            throw new HostError("invalid", "An answer requires a valid status and operator");
          }
          const outcome = { status, by, ...(value === undefined ? {} : { value }) };
          const storedAnswer = json(outcome, "Gate answer");
          const result = ctx.write(() => {
            const gate = getGate.get(gateId) as GateRow | undefined;
            if (!gate) throw new HostError("not-found", `Unknown gate: ${gateId}`);
            if (gate.status !== null) {
              throw new HostError("invalid", `Gate has already been answered: ${gateId}`);
            }

            if (gate.kind === "ask") {
              if (gate.deadline !== null) {
                const now = ctx.now();
                if (!Number.isFinite(now)) throw new HostError("invalid", "Ask answer time must be finite");
                if (gate.deadline <= now) {
                  recordAsk(gate, { status: "timeout" });
                  return { expired: true };
                }
              }
              if (gate.recipient !== null && gate.recipient !== canonicalJson(by)) {
                throw new HostError("invalid", `Operator is not the ask recipient: ${gateId}`);
              }
              recordAsk(gate, outcome, storedAnswer);
              return {};
            }

            const effect = getEffect.get(gate.journal, gate.key) as EffectRow | undefined;
            if (!effect || effect.gate_id !== gateId || !covers(gate, effect)) {
              throw new HostError("invalid", "Effect gate does not match");
            }
            if (effect.stage !== "gated" && effect.stage !== "held") {
              throw new HostError("invalid", `Effect gate is closed: ${gateId}`);
            }
            answerGate.run(status, storedAnswer, null, gateId);
            if (effect.stage === "held") return {};
            const stage = approvedEffect(effect, status);
            return { operationId: stage === "intent" ? effect.operation_id : undefined };
          }, { durable: true });
          if (result.expired) throw new HostError("invalid", `Ask deadline has passed: ${gateId}`);
          startDispatch(result.operationId);
        },

        async ledger(journal) {
          return ctx.read(() => {
            ctx.journal(journal);
            const rows = listEffects.all(journal) as unknown as EffectRow[];
            return rows.map((effect) => ({
              journal,
              key: ctx.decodeKey(effect.key),
              tool: toolRef(effect),
              inputHash: effect.input_hash,
              operationId: effect.operation_id,
              stage: effect.stage,
            }));
          });
        },
      },
      tick() {
        return activeTick ??= tick().finally(() => {
          activeTick = undefined;
        });
      },
      async drain() {
        while (jobs.size > 0) await Promise.all(jobs);
        if (backgroundFailure) throw backgroundFailure.error;
      },
    };
  },
};
