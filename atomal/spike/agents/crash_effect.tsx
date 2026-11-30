import type { ReactNode } from "react";
import { Sequence } from "../../src/renderer/containers.tsx";
import { Effect, Prompt, Result } from "../../src/renderer/elements.tsx";
import { result, step } from "../../src/renderer/reads.ts";

export const crashEffectTool = { name: "sink", binding: "target" };
export const crashEffectSteps = ["collect", "check", "package", "publish", "notify"] as const;

export function CrashEffect({ input = "one" }: { input?: string }): ReactNode {
  const outcome = result("send");
  if (outcome === undefined) return <Effect name="send" tool={crashEffectTool} input={input} />;
  const { status, value } = outcome;
  const output = { status, ...(value === undefined ? {} : { value }) };
  return (
    <>
      <Prompt>{JSON.stringify(output)}</Prompt>
      <Result value={output} />
    </>
  );
}

function Finish({ delayMs }: { delayMs: number }): ReactNode {
  const effects = step("count", async () => {
    // Give the kill campaign time to finish even if all effects have settled.
    if (delayMs > 0) await new Promise((resolve) => setTimeout(resolve, delayMs));
    return crashEffectSteps.length;
  });
  return <Result value={{ effects }} />;
}

export function CrashEffectSequence({ finishDelayMs = 0 }: { finishDelayMs?: number }): ReactNode {
  return (
    <Sequence name="effects">
      {crashEffectSteps.map((name) => <CrashEffect key={name} input={name} />)}
      <Finish key="finish" delayMs={finishDelayMs} />
    </Sequence>
  );
}
