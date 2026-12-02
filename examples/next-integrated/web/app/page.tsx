import Link from "next/link";
import { orders } from "../lib/pickupOrder";
import { PickupForm } from "./form";

export default async function Page({
  searchParams,
}: {
  searchParams: Promise<{ pickup?: string }>;
}) {
  const { pickup } = await searchParams;
  const order = orders.find((item) => item.id === pickup) ?? orders[0];

  return (
    <main>
      <h1>Pickup desk</h1>
      <nav aria-label="Choose pickup">
        {orders.map((item) => (
          <Link key={item.id} href={`/?pickup=${item.id}`}>
            {item.id}
          </Link>
        ))}
      </nav>
      <h2>Pickup {order.id}</h2>
      <PickupForm key={order.id} order={order} />
    </main>
  );
}
