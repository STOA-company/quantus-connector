//! Shared values for request processing.
mod identity;
pub mod money;

mod sensitive;
pub mod time;

pub use identity::{AccountId, IdempotencyKey, JobId, OrderIntentId, PaymentId, UserId};
pub use money::{Currency, Money, MoneyError, Price, Qty};
pub use sensitive::{Masked, Secret};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed<T> {
    Known(T),
    Unknown { reason: String },
}
