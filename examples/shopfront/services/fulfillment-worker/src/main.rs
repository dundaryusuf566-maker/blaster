mod events;
mod reserve;

use events::{OrderCreated, ORDERS_CREATED};

fn on_message(payload: &[u8]) -> anyhow::Result<()> {
    let evt: OrderCreated = serde_json::from_slice(payload)?;
    match reserve::decide(&evt) {
        reserve::Decision::Reserve => println!("reserving stock for {}", evt.id),
        reserve::Decision::HoldForReview => println!("holding {} for review", evt.id),
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let consumer = queue::Consumer::connect(std::env::var("BROKER_URL")?)?;
    consumer.subscribe(ORDERS_CREATED, on_message)
}
