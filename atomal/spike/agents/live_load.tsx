import { type ReactNode, Suspense } from "react";
import { Result } from "../../src/renderer/elements.tsx";
import { step } from "../../src/renderer/reads.ts";

function RecordResult({ index }: { index: number }): null {
  step("result", () => Promise.resolve(index), { id: index });
  return null;
}

export function LoadAgent({ count }: { count: number }): ReactNode {
  return (
    <Suspense fallback={null}>
      {Array.from({ length: count }, (_, index) => <RecordResult key={index} index={index} />)}
      <Result value={count} />
    </Suspense>
  );
}
