// An in-memory effect ledger for the examples, with approval gates and per-run intent caps.

import {
  type AnswerRequest,
  type EffectDeclarations,
  type EffectStage,
  type HoldRequest,
  type HoldResult,
  HostError,
  type Json,
  type Key,
  type OutcomePayload,
  type ProposeRequest,
  type ProposeResult,
  type ReadRequest,
  type ReadResult,
} from "../../host.ts";
import { encodeKey } from "../../keys.ts";
import { canonical } from "../host_config.ts";
import { ExampleHost, type ExampleHostOptions } from "./example_host.ts";

interface Options extends ExampleHostOptions {
  effects: EffectDeclarations;
  policy?: (req: ProposeRequest) => "allow" | "ask";
}

interface EffectRow {
  request: ProposeRequest;
  operationId: string;
  inputHash: string;
  binding: string;
  stage: EffectStage;
  gate?: { id: string; answer?: AnswerRequest["status"] };
}

function result(status: "new" | "existing", row: EffectRow): ProposeResult {
  return {
    status,
    stage: row.stage,
    operationId: row.operationId,
    ...(row.gate === undefined ? {} : { gateId: row.gate.id }),
  };
}

export class GatedExampleHost extends ExampleHost {
  readonly lands: string[] = [];
  readonly #rows = new Map<string, EffectRow>();
  readonly #gates = new Map<string, EffectRow>();
  readonly #intents = new Map<string, number>();
  readonly #effects: EffectDeclarations;
  readonly #policy: Options["policy"];

  constructor(options: Options) {
    super(options);
    this.#effects = structuredClone(options.effects);
    this.#policy = options.policy;

    const read = this.read;
    this.read = async (req: ReadRequest): Promise<ReadResult> => {
      if (req.connector !== "named" || (req.name !== "git.diff" && req.name !== "git.tree")) {
        return await read(req);
      }
      this.record("read", req);
      return { connector: "named", value: req.name === "git.tree" ? this.git.main : this.#diff() };
    };
  }

  #diff(): Json {
    const base = this.git.files(this.git.base);
    const head = this.git.files(this.git.main);
    const paths = [...new Set([...Object.keys(base), ...Object.keys(head)])].sort();
    return {
      text: paths.filter((path) => base[path] !== head[path]).map((path) =>
        [path, `- ${base[path] ?? ""}`, `+ ${head[path] ?? ""}`].join("\n")
      ).join("\n"),
    };
  }

  #address({ journal, epoch, key }: Pick<ProposeRequest, "journal" | "epoch" | "key">): string {
    if (epoch !== this.epochOf(journal)) {
      throw new HostError("stale-epoch", `epoch ${epoch} is not current on ${journal}`);
    }
    const text = encodeKey(key);
    if (key[0].name !== journal) throw new HostError("invalid", "Effect key belongs to another journal");
    return JSON.stringify([journal, text]);
  }

  override stage = (key: Key): EffectStage | undefined => {
    return this.#rows.get(JSON.stringify([key[0].name, encodeKey(key)]))?.stage;
  };

  override async propose(req: ProposeRequest): Promise<ProposeResult> {
    this.record("propose", req);
    const address = this.#address(req);
    if (req.approval !== undefined && req.approval !== "always") {
      throw new HostError("invalid", "Invalid effect approval mode");
    }
    const inputHash = canonical(req.input);
    const binding = canonical(req.tool.binding);
    const previous = this.#rows.get(address);
    if (previous !== undefined) {
      const tool = previous.request.tool;
      if (previous.inputHash === inputHash && tool.name === req.tool.name && previous.binding === binding) {
        return result("existing", previous);
      }
      return {
        status: "conflict",
        recorded: { tool: structuredClone(tool), inputHash: previous.inputHash },
        inputHash,
      };
    }

    const row: EffectRow = {
      request: structuredClone(req),
      operationId: `op-${this.#rows.size + 1}`,
      inputHash,
      binding,
      stage: "proposed",
    };
    this.#rows.set(address, row);
    this.hostAppend(req.journal, {
      key: req.key,
      kind: "proposal",
      payload: { tool: { ...req.tool }, inputHash, operationId: row.operationId },
    });
    const reason = this.#refusal(row);
    if (reason !== undefined) {
      this.#finish(row, "refused", { status: "refused", reason });
    } else if (this.#requiresApproval(req)) {
      row.gate = { id: `effect-gate-${row.operationId}` };
      row.stage = "gated";
      this.#gates.set(row.gate.id, row);
    } else {
      this.#dispatch(row);
    }
    return result("new", row);
  }

  #requiresApproval(req: ProposeRequest): boolean {
    if (req.approval === "always") return true;
    if (this.#policy === undefined) return false;
    try {
      return this.#policy(structuredClone(req)) !== "allow";
    } catch {
      return true;
    }
  }

  override async hold(req: HoldRequest): Promise<HoldResult> {
    // Preserve the base class's handling of Ask requests.
    if (this.askHeld(req.key) !== undefined) return await super.hold(req);
    this.record("hold", req);
    const row = this.#rows.get(this.#address(req));
    if (row === undefined) throw new HostError("not-found", "no proposal under this key");
    if (req.held && row.stage === "gated") row.stage = "held";
    if (!req.held && row.stage === "held") {
      row.stage = "gated";
      this.#applyAnswer(row);
    }
    return { stage: row.stage };
  }

  async answer({ gateId, status, by }: AnswerRequest): Promise<void> {
    if ((status !== "done" && status !== "declined") || typeof by !== "string" || by.length === 0) {
      throw new HostError("invalid", "An answer requires a valid status and operator");
    }
    const row = this.#gates.get(gateId);
    if (!row?.gate) throw new HostError("not-found", `Unknown gate: ${gateId}`);
    if (row.gate.answer !== undefined) {
      throw new HostError("invalid", `Gate has already been answered: ${gateId}`);
    }
    row.gate.answer = status;
    if (row.stage === "gated") this.#applyAnswer(row);
  }

  #applyAnswer(row: EffectRow): void {
    if (row.gate?.answer === "done") this.#dispatch(row);
    if (row.gate?.answer === "declined") this.#finish(row, "done", { status: "declined" });
  }

  #intentKey({ request: { journal, tool } }: EffectRow): string {
    return JSON.stringify([journal, tool.name]);
  }

  #refusal(row: EffectRow): string | undefined {
    const { tool, approvedBy } = row.request;
    const cap = Object.hasOwn(this.#effects, tool.name) ? this.#effects[tool.name] : undefined;
    if (!cap) return `Effect is not declared: ${tool.name}`;
    if (tool.name !== "git.merge" && tool.name !== "git.land") {
      return `Effect tool is unavailable: ${tool.name}`;
    }
    if (approvedBy !== undefined) return "Approval does not match the effect";
    if (cap.max === undefined) return undefined;
    if (!Number.isSafeInteger(cap.max) || cap.max < 0) return "Invalid max cap";
    if ((this.#intents.get(this.#intentKey(row)) ?? 0) >= cap.max) return "Effect max cap reached";
  }

  #dispatch(row: EffectRow): void {
    const reason = this.#refusal(row);
    if (reason !== undefined) {
      this.#finish(row, "refused", { status: "refused", reason });
      return;
    }
    const intent = this.#intentKey(row);
    this.#intents.set(intent, (this.#intents.get(intent) ?? 0) + 1);
    row.stage = "dispatched";
    const { operationId, request: { tool, input } } = row;
    this.sink.deliveries.set(operationId, (this.sink.deliveries.get(operationId) ?? 0) + 1);
    try {
      const value = tool.name === "git.merge" ? this.#merge(operationId, input) : this.#land(input);
      this.#finish(row, "done", { status: "done", value });
    } catch (error) {
      this.#finish(row, "failed", { status: "failed", reason: String(error) });
    }
  }

  #merge(operationId: string, input: Json): Json {
    const commits = input && typeof input === "object" && !Array.isArray(input) ? input.commits : undefined;
    if (!Array.isArray(commits) || !commits.every((commit) => typeof commit === "string")) {
      throw new Error("git.merge needs a list of commits");
    }
    // Check the batch before applying a patch. The proposal identifies immutable commits.
    for (const commit of commits) this.git.files(commit);
    commits.forEach((commit, index) => {
      const worktree = `${operationId}-merge-${index}`;
      this.git.checkout(worktree, commit);
      this.sink.merged.push(this.git.merge(worktree));
    });
    return { commit: this.git.main };
  }

  #land(input: Json): Json {
    const tree = input && typeof input === "object" && !Array.isArray(input) ? input.tree : undefined;
    if (tree !== this.git.main) throw new Error("git.land tree does not match the approved tree");
    this.lands.push(tree);
    return { sha: tree };
  }

  #finish(row: EffectRow, stage: EffectStage, outcome: Omit<OutcomePayload, "outcomeId">): void {
    row.stage = stage;
    const { journal, key } = row.request;
    this.hostAppend(journal, {
      key,
      kind: "outcome",
      payload: { ...outcome, outcomeId: `outcome-${row.operationId}` },
    });
  }
}
