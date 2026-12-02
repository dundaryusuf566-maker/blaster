import type { Order } from "../types/order";

export function CustomerLink({ order }: { order: Order }) {
  return <a href={`/customers/${order.customerId}`}>Customer</a>;
}
