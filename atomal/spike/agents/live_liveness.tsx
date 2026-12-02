import type { ReactNode } from "react";
import { Result } from "../../src/renderer/elements.tsx";
import { shell, sleep, step } from "../../src/renderer/reads.ts";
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

export const TEST_COMMAND = ["test-suite"];
export const TEST_TIMEOUT_MS = 600_000;

function LongTestRun(): ReactNode {
  const report = shell(TEST_COMMAND, { name: "test-run", timeoutMs: TEST_TIMEOUT_MS });
  return <Result value={report} />;
}

export function ShellSiblings({ startSibling }: { startSibling: boolean }): ReactNode {
  return (
    <>
      <Scope name="test" onDone={() => {}}>
        <LongTestRun />
      </Scope>
      {startSibling && (
        <Scope name="working" onDone={() => {}}>
          <Progress />
        </Scope>
      )}
    </>
  );
}
