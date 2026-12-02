export type OrderStatus = "pending" | "paid" | "shipped" | "cancelled";

// Mirrors orders-api model.Order. `customerId` is camelCased by hand – a
// classic source of silent drift that Blaster flags as a heuristic bridge.
export interface Order {
  id: string;
  customerId: string;
  total_cents: number;
  currency: string;
  status: OrderStatus;
}
