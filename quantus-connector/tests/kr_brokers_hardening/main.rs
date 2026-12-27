//! fail-closed regression suite shared by the eight KR stock-broker adapters
//! (`kis`, `nh`, `kiwoom`, `ls`, `kb`, `meritz`, `dbfi`, `toss`).
//!
//! Loopback mock servers and in-memory ledgers only. No live host is ever contacted.
#[path = "../common/pg_faithful_ledger.rs"]
mod pg_faithful_ledger;

mod configs;
mod dbfi_tests;
mod env;
mod kis_toss_tests;
mod ledger_fault_tests;
mod ls_kb_tests;
mod matrix_guard_tests;
mod matrix_payload_tests;
mod matrix_reconcile_tests;
mod meritz_tests;
mod nh_kiwoom_tests;
mod server;
mod write_guard_tests;
