//! Unified broker/exchange connector with compile-time read-only default safety.
//!
//! A write-capable handle has an order method, and this compiles:
//!
//! ```
//! use quantus_connector::{Broker, ConfirmedIntent, WriteCapable, WritePermit};
//! fn place(broker: &Broker<WriteCapable>, permit: WritePermit, intent: ConfirmedIntent) {
//!     let _ = broker.place_order(permit, intent);
//! }
//! ```
//!
//! Change only the type parameter to `ReadOnly` and it no longer compiles:
//!
//! ```compile_fail,E0599
//! use quantus_connector::{Broker, ConfirmedIntent, ReadOnly, WritePermit};
//! fn place(broker: &Broker<ReadOnly>, permit: WritePermit, intent: ConfirmedIntent) {
//!     let _ = broker.place_order(permit, intent);
//! }
//! ```
//!
//! Private adapter internals and raw transport implementations are not accessible outside this crate:
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::binance;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::bitget;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::bybit;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::grvt;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::hyperliquid;
//! ```
//!
//! ```compile_fail,E0432
//! use quantus_connector::HlHttpClient;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::kiwoom;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::toss;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::dbfi;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::nh;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::ls;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::kb;
//! ```
//!
//! ```compile_fail,E0603
//! use quantus_connector::adapters::meritz;
//! ```
mod adapters;
mod attribution;
mod broker;
mod broker_config;
mod broker_reads;
mod broker_reads_binance;
mod broker_reads_bitget;
mod broker_reads_bybit;
mod broker_reads_dbfi;
mod broker_reads_grvt;
mod broker_reads_hyperliquid;
mod broker_reads_kb;
mod broker_reads_kis;
mod broker_reads_kiwoom;
mod broker_reads_ls;
mod broker_reads_meritz;
mod broker_reads_nh;
mod broker_reads_okx;
mod broker_reads_toss;
mod cancel_ledger;
mod core;
mod core_helpers;
mod kis_maintenance;
mod krx_regular;
pub use kis_maintenance::{
    KisMaintenanceBlock, KisMaintenanceKind, KisMaintenancePolicy, KIS_MAINTENANCE_WINDOW,
};
pub use krx_regular::krx_regular_stock_check;
mod exports;
mod exports_bitget;
mod exports_global;
mod exports_hyperliquid;
mod exports_kb;
mod exports_krw;
mod exports_meritz;
mod krx;
pub mod mcp;
mod mock_origin;
mod order;
mod order_gate;
mod order_policy;
mod order_wire;
mod page;
mod read_pacer;
mod reconcile;
mod reconcile_eval;
mod rwa;
mod rwa_parse;
#[cfg(test)]
mod test_support;
mod us_session;

pub use crate::attribution::*;
pub use crate::broker::Broker;
pub use crate::exports::*;
pub use crate::exports_bitget::*;
pub use crate::exports_global::*;
pub use crate::exports_hyperliquid::*;
pub use crate::exports_kb::*;
pub use crate::exports_krw::*;
pub use crate::exports_meritz::*;
pub use crate::krx::validate_krx_regular_limit;
pub use crate::us_session::{
    check_us_session_order, classify_us_session, venue_supports_us_session, venue_us_sessions,
    UsSession, US_SESSION_CALENDAR_UNAVAILABLE, US_SESSION_CLOSED, US_SESSION_LIMIT_ONLY,
    US_SESSION_NOT_SUPPORTED,
};

/// Compiles the code blocks in both README files.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
#[doc = include_str!("../../README.ko.md")]
pub struct ReadmeDoctests;
