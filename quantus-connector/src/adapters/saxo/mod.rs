//! Private Saxo OpenAPI adapter (US, SG, FX).
//!
//! Unverified live/SIM requirements (see [`env::SAXO_UNVERIFIED_ASSUMPTIONS`]):
//! - Live SIM verification is pending.
//! - Interactive OAuth 2.0 authorization/PKCE flow is external; caller supplies bearer + refresh token.
//! - `/ref/v1/instruments` symbol discovery and `infoprices` quotes are unimplemented.
//! - All write/amend/cancel operations enforce loopback/mock origins and block `Mode::Live`.
pub(crate) mod auth;
pub(crate) mod cancel_dispatch;
pub(crate) mod env;
pub(crate) mod http;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_dispatch;
pub(crate) mod order_wire;
pub(crate) mod parse;
pub(crate) mod read;
pub(crate) mod reject_codes;
pub(crate) mod types;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_write;
