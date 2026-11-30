import type { ReactNode } from "react";
import { Result } from "../../src/renderer/elements.tsx";
import { sleep, step } from "../../src/renderer/reads.ts";
import { Scope } from "../../src/renderer/scope.tsx";

export const TEN_MINUTES_MS = 600_000;

function Sleep(): ReactNode {
  sleep("wait", TEN_MINUTES_MS);
  return <Result value="awake" />;
}

export function Waiting(): ReactNode {
  return (
    <Scope name="sleeping">
      <Sleep />
    </Scope>
  );
}

export function Progress(): ReactNode {
  const first = step("first", () => Promise.resolve(1));
  const second = step("second", () => Promise.resolve(first + 1));
  const third = step("third", () => Promise.resolve(second + 1));
  return <Result value={third} />;
}

export function SiblingScopes(): ReactNode {
  return (
    <>
      <Waiting />
      <Scope name="working" onDone={() => {}}>
        <Progress />
      </Scope>
    </>
  );
}
