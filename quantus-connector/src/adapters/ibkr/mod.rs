//! Private IBKR read-only option adapter + pure-Rust TWS rules.
//!
//! Write/order execution is strictly absent and fail-closed (`ibkr_write_blocked`).
//! See [`tws_rules`] for exact decimal validation of TWS orders.
pub(crate) mod client;
pub(crate) mod env;
pub(crate) mod http;
pub(crate) mod parse;
pub(crate) mod tws_rules;
pub(crate) mod types;

#[cfg(test)]
mod tests;
