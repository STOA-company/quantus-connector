//! Hyperliquid perpetual DEX adapter: `/info` reads, pure planner, EIP-712 + Msgpack signing,
//! fail-closed `/exchange` orders and cancels, and reconciliation. All feature flags default OFF.
pub mod account;
pub mod account_binding;
pub mod builder_terminal;
pub mod env;
pub mod errors;
pub mod exchange_wire;
pub mod exposure;
mod exposure_book;
mod exposure_math;
pub mod http;
mod http_json;
pub mod nonce;
pub mod order;
pub mod order_client;
mod order_client_cancel;
mod order_dispatch;
mod order_dispatch_cancel;
pub mod order_evidence;
pub mod order_fingerprint;
pub mod order_gate;
mod order_gate_rules;
pub mod order_plan;
mod order_plan_norm;
mod order_plan_types;
mod order_reply;
pub mod order_wire;
pub mod precision;
pub mod read;
mod read_broker;
mod read_evidence;
pub mod read_parse;
mod read_parse_exec;
mod read_parse_prim;
pub mod read_types;
pub mod reconcile;
mod reconcile_eval;
mod reconcile_fills;
pub mod signing;
pub mod signing_eip712;
pub mod signing_msgpack;
pub mod sub_builder;
pub mod testnet_approval;

#[cfg(test)]
mod env_guard_tests;
#[cfg(test)]
mod guard_tests;
#[cfg(test)]
mod signing_tests;

pub use env::HlConfig;
pub use read::HlAdapter;
