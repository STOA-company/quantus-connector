//! Cross-venue fail-closed invariants for Binance, Bybit, DigitalX, Upbit, Bithumb, and Korbit.
//!
//! Loopback mocks only: no live network, no real orders, synthetic credentials.
mod digitalx_tests;
mod global_reconcile_tests;
mod global_tests;
mod krw_error_tests;
mod krw_read_tests;
mod krw_reconcile_tests;
mod krw_write_tests;
mod support;
