// A worker pool: a dispatcher with no journal of its own. It lists the beads this worker can run
// (ready ones, and the ones it already holds) and renders a `<Claim>` for at most `limit` of them,
// held beads first, so a bead it holds keeps its place until it closes.

import type { ReactNode } from "react";
import { Claim } from "../../src/renderer/claim.tsx";
import { useWork, type WorkItem } from "../../src/renderer/work.ts";

export interface WorkerPoolProps {
  limit: number;
  /** The lease for each claim, in milliseconds. */
  ttlMs: number;
  /** What runs in a held bead's root. */
  bead: (id: string) => ReactNode;
}

function heldFirst(work: WorkItem[]): WorkItem[] {
  return [...work.filter((b) => b.held), ...work.filter((b) => !b.held)];
}

export function WorkerPool({ limit, ttlMs, bead }: WorkerPoolProps): ReactNode {
  const work = heldFirst(useWork()).slice(0, limit);
  return (
    <>
      {work.map((b) => (
        <Claim key={b.id} bead={b.id} ttl={ttlMs}>
          {bead(b.id)}
        </Claim>
      ))}
    </>
  );
}
