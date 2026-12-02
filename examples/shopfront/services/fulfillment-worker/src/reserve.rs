use crate::events::OrderCreated;

const MANUAL_REVIEW_THRESHOLD: i64 = 100_000;

pub enum Decision {
    Reserve,
    HoldForReview,
}

pub fn decide(evt: &OrderCreated) -> Decision {
    if evt.amount_cents > MANUAL_REVIEW_THRESHOLD {
        Decision::HoldForReview
    } else {
        Decision::Reserve
    }
}
