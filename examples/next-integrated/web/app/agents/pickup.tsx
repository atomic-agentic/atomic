// Declarative Atomic TSX agent — plain `.tsx`, zero `defineAgent`, zero `useAgentState`
// plumbing, zero `*.agent.tsx` extension, zero Webpack hacks.

import { z } from "zod";
import { Agent, Output, Session, Stable, Tool, Untrusted } from "@atomic/tsx";
import { needsSecondPick, type Order } from "../../lib/pickupOrder";

export const ShiftBrief = z
  .object({
    draft: z.string().trim().min(1).max(600),
    evidence: z.string().min(1).max(240),
  })
  .strict();

export type ShiftBriefOutput = z.infer<typeof ShiftBrief>;

export function PickupBrief({
  order,
  note,
  lookupInventory = async () => ({ onHand: 3 }),
}: {
  order: Order;
  note: string;
  lookupInventory?: () => Promise<{ onHand: number }>;
}) {
  return (
    <Agent name="pickup-brief" maxTurns={3}>
      <Stable>
        Write a shift brief for the incoming pickup desk associate.
        Quote the associate note verbatim in `evidence`, and never mark a pickup ready.
      </Stable>

      <Session>
        <Untrusted source="pickup">
          {{ orderId: order.id, ordered: order.ordered, picked: order.picked, note }}
        </Untrusted>
      </Session>

      {needsSecondPick(order) && (
        <Tool
          name="check_inventory"
          description="Check on-hand reel stock count in store inventory"
          schema={z.object({})}
          execute={lookupInventory}
        />
      )}

      <Output
        schema={ShiftBrief}
        validate={(out) =>
          note.includes(out.evidence) || "Evidence must quote the associate note verbatim."
        }
      />
    </Agent>
  );
}
