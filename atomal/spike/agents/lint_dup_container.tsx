import { Parallel } from "../../src/renderer/containers.tsx";
import { Result } from "../../src/renderer/elements.tsx";
import { ErrorBoundary } from "../../src/renderer/error_boundary.tsx";
import { Probe } from "./lint_dup_a.tsx";

export function DuplicateChildKeys() {
  return (
    <ErrorBoundary fallback={<Result value="refused" />}>
      <Parallel name="fanout">
        <Probe key="shared" name="first" />
        <Probe key="shared" name="second" />
      </Parallel>
    </ErrorBoundary>
  );
}
