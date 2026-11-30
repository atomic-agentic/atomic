import type { ReactNode } from "react";
import { Cancel, Result } from "../../src/renderer/elements.tsx";
import { ErrorBoundary } from "../../src/renderer/error_boundary.tsx";
import { signal } from "../../src/renderer/reads.ts";

function ThrowOnSignal(): ReactNode {
  if (signal("trigger").includes("throw")) throw new Error("commit spike boundary failure");
  return null;
}

export function CommitBoundary(): ReactNode {
  return (
    <ErrorBoundary fallback={<Result value="caught" />}>
      <Cancel scope="loser" />
      <ThrowOnSignal />
    </ErrorBoundary>
  );
}
