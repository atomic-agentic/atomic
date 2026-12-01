"use server";

import type { ReactNode } from "react";
import { run } from "@atomic/tsx";
import { readInput } from "../lib/pickupOrder";
import { ShiftBrief, PickupBrief } from "./agents/pickup";

export async function draftAction(_previous: ReactNode, form: FormData): Promise<ReactNode> {
  let input;
  try {
    input = readInput(form.get("orderId"), form.get("note"));
  } catch {
    return <p role="alert">Choose a pickup and enter a note of 1–240 characters.</p>;
  }

  try {
    const { output, turns, toolCalls } = await run(
      <PickupBrief order={input.order} note={input.note} />,
      { schema: ShiftBrief },
    );

    return (
      <>
        <h2>Shift brief</h2>
        <p>{output.draft}</p>
        <blockquote>{output.evidence}</blockquote>
        <small>
          {turns} agent turn(s) · {toolCalls} inventory read(s)
        </small>
      </>
    );
  } catch (error) {
    console.error("Pickup draft failed", error);
    return (
      <p role="alert">
        {error instanceof Error ? error.message : "The agent could not prepare this brief."}
      </p>
    );
  }
}
