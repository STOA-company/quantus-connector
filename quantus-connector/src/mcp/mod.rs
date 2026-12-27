//! Unified read-only JSON-RPC 2.0 MCP server and 8-venue capability matrix.
//!
//! `McpServer` holds exclusively a private `Broker<ReadOnly>` and an explicit [`McpPolicyPort`].
//! Write methods and internal adapter internals are structurally unreachable:
//!
//! ```compile_fail,E0599
//! use quantus_connector::{McpServer, StaticMcpPolicy};
//! fn forbidden_place(server: &McpServer<StaticMcpPolicy>) {
//!     let _ = server.place_order();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! use quantus_connector::{McpServer, StaticMcpPolicy};
//! fn forbidden_cancel(server: &McpServer<StaticMcpPolicy>) {
//!     let _ = server.cancel_order();
//! }
//! ```
//!
//! ```compile_fail,E0616
//! use quantus_connector::{McpServer, StaticMcpPolicy};
//! fn forbidden_broker_access(server: &McpServer<StaticMcpPolicy>) {
//!     let _ = &server.broker;
//! }
//! ```
//!
//! ```compile_fail,E0609
//! use quantus_connector::{McpServer, StaticMcpPolicy};
//! fn forbidden_adapters_access(server: &McpServer<StaticMcpPolicy>) {
//!     let _ = &server.adapters;
//! }
//! ```
//!
//! ```compile_fail,E0308
//! use quantus_connector::{McpServer, Mode, StaticMcpPolicy};
//! fn forbidden_live_mode_injection(server: McpServer<StaticMcpPolicy>) -> McpServer<StaticMcpPolicy> {
//!     server.with_default_mode(Mode::Live)
//! }
//! ```
//!
//! ```compile_fail,E0599
//! use quantus_connector::McpReadMode;
//! fn forbidden_live_read_mode() -> McpReadMode {
//!     McpReadMode::Live
//! }
//! ```
mod capabilities;
mod capabilities_crypto;
mod capabilities_equity;
mod capabilities_ls;
mod capabilities_meritz;
mod capabilities_venues;
mod grvt_terminal;
mod grvt_terminal_args;
mod grvt_terminal_dispatch;
mod hl_terminal;
mod hl_terminal_args;
mod hl_terminal_dispatch;
mod policy;
mod prompts;
mod protocol;
mod server;
mod tools;
mod tools_args;
mod tools_dispatch;
mod tools_multi;
mod tools_multi_buckets;
mod tools_multi_targets;
mod tools_orders;
mod tools_portfolio;
mod tools_positions;
mod tools_read;
mod tools_read_rules;
mod tools_serialize;
mod tools_serialize_ls;
mod tools_serialize_meritz;

pub(crate) use capabilities::BrokerAdapterFlags;
pub use capabilities::{
    CapabilitiesSnapshot, MarketProductCapability, UnsupportedOperation, VenueCapabilities,
};
pub use grvt_terminal::{
    grvt_terminal_tools, GrvtTerminalMcpServer, GrvtTerminalOrderGate, GRVT_ALLOW_REAL_ORDERS_ENV,
};
pub use hl_terminal::{
    registered_hl_terminal_tools, HlTerminalMcpConfig, HlTerminalMcpServer, HlTerminalOrderGate,
    HL_TERMINAL_TOOLS,
};
pub use policy::{
    McpPolicyError, McpPolicyPort, McpPolicySnapshot, McpReadMode, StaticMcpPolicy,
    FORBIDDEN_ARGUMENT_KEYS,
};
pub use prompts::{McpPromptArgument, McpPromptDescriptor};
pub use protocol::{McpRpcError, JSONRPC_VERSION, MCP_PROTOCOL_VERSION};
pub use server::McpServer;
pub use tools::{McpToolAnnotations, McpToolDescriptor};
