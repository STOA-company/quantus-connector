//! Synthetic broker order wire request and response envelopes.
use serde::{Deserialize, Serialize};

use crate::order::{OrderSide, OrderType, TimeInForce};

/// Wire JSON request body for synthetic order submission over `POST /api/v1/orders`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderWireRequest {
    pub client_order_id: String,
    pub account_id: String,
    pub venue: String,
    pub market: String,
    pub product: String,
    pub mode: String,
    pub instrument_id: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub quantity: String,
    pub price: String,
    pub currency: String,
    pub time_in_force: TimeInForce,
    pub generation: u64,
}

/// Wire JSON response body returned by the broker order endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderWireResponse {
    pub status: String,
    pub vendor_id: Option<String>,
    pub client_order_id: Option<String>,
    pub accepted_qty: Option<String>,
    pub reason: Option<String>,
}
