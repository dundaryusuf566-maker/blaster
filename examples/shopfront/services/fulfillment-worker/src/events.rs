use serde::Deserialize;

pub const ORDERS_CREATED: &str = "orders.created";

/// Local view of the `orders.created` payload. The worker renames the field
/// in Rust but keeps the wire name through serde.
#[derive(Debug, Deserialize)]
pub struct OrderCreated {
    pub id: String,
    #[serde(rename = "total_cents")]
    pub amount_cents: i64,
    pub status: String,
}
