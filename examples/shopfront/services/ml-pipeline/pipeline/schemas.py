from dataclasses import dataclass


@dataclass(frozen=True)
class OrderEvent:
    """Payload of the `orders.created` topic (produced by orders-api)."""

    id: str
    customer_id: str
    total_cents: int
    currency: str
