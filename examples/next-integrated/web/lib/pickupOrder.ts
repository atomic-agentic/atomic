export const orders = [
  { id: "CS-1042", ordered: 2, picked: 1, note: "One reel picked. Second reel missing." },
  { id: "CS-1043", ordered: 2, picked: 2, note: "Both reels picked and labeled." },
] as const;

export type Order = (typeof orders)[number];
export type Draft = { draft: string; evidence: string };

export function needsSecondPick(order: Order): boolean {
  return order.picked < order.ordered;
}

export function readInput(orderId: unknown, rawNote: unknown): { order: Order; note: string } {
  const order = orders.find((item) => item.id === orderId);
  const note = typeof rawNote === "string" ? rawNote.trim() : "";
  if (!order || !note || note.length > 240) {
    throw new Error("Choose a pickup and enter a note of 1–240 characters.");
  }
  return { order, note };
}
