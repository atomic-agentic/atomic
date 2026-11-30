import { Suspense } from "react";
import { Advance } from "../../src/renderer/advance.tsx";
import { Result } from "../../src/renderer/elements.tsx";
import { ErrorBoundary } from "../../src/renderer/error_boundary.tsx";
import { sleep } from "../../src/renderer/reads.ts";
import { Scope } from "../../src/renderer/scope.tsx";
import { useAgentState } from "../../src/renderer/state.ts";
import { Probe } from "./lint_dup_a.tsx";

function RetryDelay({ next }: { next: () => void }) {
  sleep("retry-gap", 50);
  return <Advance name="retry" set={next} />;
}

function Retry() {
  const [attempt, setAttempt] = useAgentState<1 | 2 | 3>("attempt", 1);
  if (attempt === 2) {
    // Commit with triage absent so its settled key is retired before mounting it again.
    return (
      <Suspense fallback={null}>
        <RetryDelay next={() => setAttempt(3)} />
      </Suspense>
    );
  }
  return (
    <Scope name="triage" onDone={() => setAttempt(2)}>
      <Probe name={attempt === 1 ? "first" : "second"} />
    </Scope>
  );
}

export function MissingAttempt() {
  return (
    <ErrorBoundary fallback={<Result value="refused" />}>
      <Retry />
    </ErrorBoundary>
  );
}
