import type { OrderStatus } from "../types/order";

const COLORS: Record<OrderStatus, string> = {
  pending: "gray",
  paid: "blue",
  shipped: "green",
  cancelled: "red",
};

export function StatusBadge({ status }: { status: OrderStatus }) {
  return <span style={{ color: COLORS[status] }}>{status}</span>;
}
