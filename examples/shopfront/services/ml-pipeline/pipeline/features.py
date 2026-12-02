from .schemas import OrderEvent

FX_TO_USD = {"USD": 1.0, "EUR": 1.08, "TRY": 0.029}


def basket_value_usd(evt: OrderEvent) -> float:
    return evt.total_cents / 100 * FX_TO_USD.get(evt.currency, 1.0)


def customer_key(evt: OrderEvent) -> str:
    return f"cust:{evt.customer_id}"
