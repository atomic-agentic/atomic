// The bead a pool test runs: `steps` reads in a row, each taking `stepMs`, then a root result.
// Each read reports when it starts computing, with the claim epoch it runs under, so a test can
// tell a recorded read that ran again from one that was cut off before it was recorded.

import type { ReactNode } from "react";
import { Result } from "../../src/renderer/elements.tsx";
import { step } from "../../src/renderer/reads.ts";
import { currentRuntime } from "../../src/renderer/runtime.ts";
import { Scope } from "../../src/renderer/scope.tsx";

export interface StepReport {
  bead: string;
  step: number;
  epoch: number;
}

export interface StepBeadProps {
  bead: string;
  steps: number;
  stepMs: number;
  report: (computing: StepReport) => void;
}

function Steps({ bead, steps, stepMs, report }: StepBeadProps): ReactNode {
  const { epoch } = currentRuntime();
  let total = 0;
  for (let n = 1; n <= steps; n++) {
    total += step(`s${n}`, async () => {
      report({ bead, step: n, epoch });
      await new Promise((resolve) => setTimeout(resolve, stepMs));
      return n;
    });
  }
  return <Result value={{ bead, total }} />;
}

export function StepBead(props: StepBeadProps): ReactNode {
  return (
    <Scope name="work">
      <Steps {...props} />
    </Scope>
  );
}
