// The smallest agent the harness runs: two steps around a durable sleep, settled into the root.

import type { ReactNode } from "react";
import { Result } from "../../src/renderer/elements.tsx";
import { sleep, step } from "../../src/renderer/reads.ts";
import { Scope } from "../../src/renderer/scope.tsx";

function Body({ pauseMs }: { pauseMs: number }): ReactNode {
  const first = step("first", () => Promise.resolve(1));
  sleep("pause", pauseMs);
  const second = step("second", () => Promise.resolve(first + 1));
  return <Result value={{ first, second }} />;
}

export function Smoke({ pauseMs }: { pauseMs: number }): ReactNode {
  return (
    <Scope name="main">
      <Body pauseMs={pauseMs} />
    </Scope>
  );
}
