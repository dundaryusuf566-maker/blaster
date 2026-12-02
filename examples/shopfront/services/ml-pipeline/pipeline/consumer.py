import json

from .features import basket_value_usd, customer_key
from .schemas import OrderEvent

TOPIC = "orders.created"


def handle(raw: bytes, sink) -> None:
    evt = OrderEvent(**json.loads(raw))
    sink.write(customer_key(evt), {"basket_usd": basket_value_usd(evt)})


def run(consumer, sink) -> None:
    consumer.subscribe([TOPIC])
    for msg in consumer:
        handle(msg.value, sink)
