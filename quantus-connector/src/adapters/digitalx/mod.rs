//! Private DigitalX Open API v2 spot adapter module.
//!
//! Contract gaps (kept fail-closed):
//! - `DigitalXAuthType::Ed25519` returns `ConnectorError::Unsupported`.
//! - Live production market catalog and HTTP 400 sandbox auth-code parity are unverified vs prod.
//! - Order amendment is unsupported (`DigitalXOrderClient::SUPPORTS_AMEND == false`).
pub(crate) mod auth;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_dispatch;
pub(crate) mod order_gate;
pub(crate) mod parse;
pub(crate) mod parse_market;
pub(crate) mod read;
pub(crate) mod reconcile_eval;
pub(crate) mod types;

#[cfg(test)]
pub(crate) mod test_ledger;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_write;
