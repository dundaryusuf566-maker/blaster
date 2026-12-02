import type { Order } from "../types/order";

export async function fetchOrder(id: string): Promise<Order> {
  const res = await fetch(`/api/orders/${id}`);
  if (!res.ok) throw new Error(`order ${id}: ${res.status}`);
  return (await res.json()) as Order;
}

export async function createOrder(draft: Omit<Order, "id" | "status">): Promise<Order> {
  const res = await fetch("/api/orders", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(draft),
  });
  return (await res.json()) as Order;
}
