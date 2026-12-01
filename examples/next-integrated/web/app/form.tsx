"use client";

import { useActionState, useState } from "react";
import { needsSecondPick, type Order } from "../lib/pickupOrder";
import { draftAction } from "./actions";

export function PickupForm({ order }: { order: Order }) {
  const [state, submit, pending] = useActionState(draftAction, null);
  const [note, setNote] = useState<string>(order.note);

  return (
    <>
      <p>
        {order.picked} of {order.ordered} reels picked.{" "}
        {needsSecondPick(order) ? "A second pick is needed." : "Pick complete."}
      </p>
      <form action={submit}>
        <input type="hidden" name="orderId" value={order.id} />
        <label htmlFor="note">Associate note</label>
        <textarea
          id="note"
          name="note"
          rows={3}
          value={note}
          onChange={(event) => setNote(event.target.value)}
          maxLength={240}
          required
        />
        <button type="submit" disabled={pending}>
          {pending ? "Preparing brief…" : "Draft brief"}
        </button>
      </form>
      <section aria-live="polite">{state}</section>
    </>
  );
}
