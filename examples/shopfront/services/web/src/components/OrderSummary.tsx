import { useEffect, useState } from "react";
import { fetchOrder } from "../api/orders";
import { formatMoney } from "../lib/money";
import type { Order } from "../types/order";
import { StatusBadge } from "./StatusBadge";

export function OrderSummary({ orderId }: { orderId: string }) {
  const [order, setOrder] = useState<Order | null>(null);
  useEffect(() => {
    fetchOrder(orderId).then(setOrder);
  }, [orderId]);

  if (!order) return <p>Loading…</p>;
  return (
    <section>
      <h2>Order {order.id}</h2>
      <p>Total: {formatMoney(order.total_cents, order.currency)}</p>
      <StatusBadge status={order.status} />
    </section>
  );
}
