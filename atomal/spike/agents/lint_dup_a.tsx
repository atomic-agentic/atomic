import { Result } from "../../src/renderer/elements.tsx";
import { ErrorBoundary } from "../../src/renderer/error_boundary.tsx";
import { step } from "../../src/renderer/reads.ts";
import { Scope } from "../../src/renderer/scope.tsx";

export function Probe({ name }: { name: string }) {
  const value = step(name, () => Promise.resolve(name));
  return <Result value={value} />;
}

export function DuplicateScopes() {
  return (
    <ErrorBoundary fallback={<Result value="refused" />}>
      <Scope name="shared">
        <Probe name="first" />
      </Scope>
      <Scope name="shared">
        <Probe name="second" />
      </Scope>
    </ErrorBoundary>
  );
}
