import { type ReactNode, useLayoutEffect } from "react";
import type { ErrorPayload, Json } from "../../src/host.ts";
import { Advance } from "../../src/renderer/advance.tsx";
import { Parallel, Sequence } from "../../src/renderer/containers.tsx";
import { Effect, Prompt, Result } from "../../src/renderer/elements.tsx";
import { step } from "../../src/renderer/reads.ts";
import { currentScope } from "../../src/renderer/runtime.ts";
import { Scope } from "../../src/renderer/scope.tsx";
import { useAgentState } from "../../src/renderer/state.ts";
import { encodeKey } from "../../src/keys.ts";
import { crashEffectTool } from "./crash_effect.tsx";

export type Observation =
  | { kind: "compute"; key: string; value: number }
  | { kind: "callback"; name: string }
  | { kind: "view"; output: Json };

export const expectedOutput = {
  scope: 7,
  child: 11,
  sequence: 15,
  work: 19,
  error: "Error: rejected 22",
  tail: 27,
  advance: 1,
  total: 98,
};

export async function observations(path: string, interrupted: boolean): Promise<Observation[]> {
  const lines = (await Deno.readTextFile(path)).split("\n");
  const incomplete = lines.pop();
  // SIGKILL can interrupt the write of the final audit line.
  if (!interrupted && incomplete !== "") throw new Error(`Incomplete audit line in ${path}`);
  return lines.map((line) => JSON.parse(line) as Observation);
}

function record(path: string | undefined, observation: Observation): void {
  if (path !== undefined) Deno.writeTextFileSync(path, JSON.stringify(observation) + "\n", { append: true });
}

interface Timing {
  auditPath?: string;
  readDelayMs?: number;
  finishDelayMs?: number;
}

function auditedStep(name: string, value: number, auditPath: string | undefined, delayMs: number): number {
  const key = encodeKey([...currentScope(), { name }]);
  return step(name, async () => {
    record(auditPath, { kind: "compute", key, value });
    // Widen the window between computing the value and its durable append.
    if (delayMs > 0) await new Promise((resolve) => setTimeout(resolve, delayMs));
    return value;
  });
}

interface WorkProps extends Timing {
  input: number;
  onDone?: (value: Json) => void;
}

function Work({ input, auditPath, readDelayMs = 0 }: WorkProps): ReactNode {
  const first = auditedStep("double", input * 2, auditPath, readDelayMs);
  const second = auditedStep("increment", first + 1, auditPath, readDelayMs);
  return <Result value={second} />;
}

function Broken({ auditPath, readDelayMs = 0 }: Timing & { onError?: (error: ErrorPayload) => void }): never {
  const value = auditedStep("double", 11 * 2, auditPath, readDelayMs);
  throw new Error(`rejected ${value}`);
}

type State = Omit<typeof expectedOutput, "total">;

function Finish({ total, timing }: { total: number; timing: Timing }): ReactNode {
  const value = auditedStep("total", total, timing.auditPath, timing.finishDelayMs ?? 0);
  return <Result value={value} />;
}

function View({ output, auditPath, observe }: {
  output: Json;
  auditPath?: string;
  observe?: () => void;
}): ReactNode {
  useLayoutEffect(() => {
    record(auditPath, { kind: "view", output });
    observe?.();
  });
  return (
    <>
      <Prompt>{JSON.stringify(output)}</Prompt>
      <Result value={output} />
    </>
  );
}

export function CrashWork({ observe, ...timing }: Timing & { observe?: () => void }): ReactNode {
  const [scope, setScope] = useAgentState<number>("scope", 0);
  const [child, setChild] = useAgentState<number>("child", 0);
  const [sequence, setSequence] = useAgentState<number>("sequence", 0);
  const [work, setWork] = useAgentState<number>("work", 0);
  const [error, setError] = useAgentState<string>("error", "");
  const [tail, setTail] = useAgentState<number>("tail", 0);
  const [advance, setAdvance] = useAgentState<number>("advance", 0);
  const [total, setTotal] = useAgentState<number>("total", 0);
  const state: State = { scope, child, sequence, work, error, tail, advance };
  const ready = Object.values(state).every(Boolean);
  const sum = scope + child + sequence + work + error.length + tail + advance;

  function add(name: keyof typeof expectedOutput, set: (update: (previous: number) => number) => void) {
    return (value: Json) => {
      if (typeof value !== "number") throw new TypeError(`Expected a number for ${name}`);
      record(timing.auditPath, { kind: "callback", name });
      set((previous) => previous + value);
    };
  }

  return (
    <>
      <Scope name="single" onDone={add("scope", setScope)}>
        <Work input={3} {...timing} />
      </Scope>
      <Sequence name="series" onDone={add("sequence", setSequence)}>
        <Work key="load" input={5} {...timing} onDone={add("child", setChild)} />
        <Work key="derive" input={7} {...timing} />
      </Sequence>
      <Parallel name="batch" limit={2}>
        <Work key="work" input={9} {...timing} onDone={add("work", setWork)} />
        <Broken
          key="broken"
          {...timing}
          onError={(failure) => {
            record(timing.auditPath, { kind: "callback", name: "error" });
            setError((previous) => previous + `${failure.name}: ${failure.message}`);
          }}
        />
        <Work key="tail" input={13} {...timing} onDone={add("tail", setTail)} />
      </Parallel>
      <Advance name="start" set={() => add("advance", setAdvance)(1)} />
      {ready && (
        <Scope name="finish" onDone={add("total", setTotal)}>
          <Finish total={sum} timing={timing} />
        </Scope>
      )}
      {total > 0 && <View output={{ ...state, total }} auditPath={timing.auditPath} observe={observe} />}
    </>
  );
}

export const effectResultValue = 5;

export function CrashEffectCallback({ auditPath }: { auditPath?: string }): ReactNode {
  const [result, setResult] = useAgentState<number>("result", 0);
  return (
    <>
      <Effect
        name="send"
        tool={crashEffectTool}
        input={effectResultValue}
        onResult={(outcome) => {
          if (outcome.status !== "done" || typeof outcome.value !== "number") {
            throw new Error("Expected a completed effect with a numeric result");
          }
          const value = outcome.value;
          record(auditPath, { kind: "callback", name: "result" });
          setResult((previous) => previous + value);
        }}
      />
      {result > 0 && <View output={{ result }} auditPath={auditPath} />}
    </>
  );
}
