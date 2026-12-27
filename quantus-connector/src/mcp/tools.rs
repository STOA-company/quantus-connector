//! Read-only MCP tool registry (11 tools; zero write tools) and JSON Schema definitions.
use serde::Serialize;
use serde_json::{json, Value};

/// MCP `2025-03-26` tool safety annotations marking every registered tool strictly read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    pub read_only_hint: bool,
    pub destructive_hint: bool,
    pub idempotent_hint: bool,
    pub open_world_hint: bool,
}

/// Tool schema descriptor advertised by `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub annotations: McpToolAnnotations,
}

pub(crate) const REGISTERED_READ_TOOLS: [&str; 11] = [
    "get_capabilities",
    "get_quote",
    "get_order_book",
    "get_balance",
    "get_positions",
    "list_orders",
    "get_executions",
    "get_rules",
    "get_portfolio_summary",
    "compare_prices",
    "aggregate_balance",
];

pub(crate) fn is_registered_read_tool(name: &str) -> bool {
    REGISTERED_READ_TOOLS.contains(&name)
}

/// Returns the 11 strictly read-only MCP tool descriptors (0 write tools registered).
pub(crate) fn registered_tools() -> Vec<McpToolDescriptor> {
    let mut tools = single_venue_tools();
    tools.extend(multi_venue_tools());
    tools
}

fn single_venue_tools() -> Vec<McpToolDescriptor> {
    vec![
        tool_desc(
            "get_capabilities",
            "Inspect the 8-venue read-only capability matrix, configured adapters, and unsupported reasons.",
            schema(
                json!({
                    "venue": venue_prop(),
                    "account_ref": str_prop("Optional allowed policy account reference"),
                    "mode": mode_prop(),
                }),
                &[],
            ),
        ),
        tool_desc(
            "get_quote",
            "Query a single current price quote via Broker<ReadOnly>::quote.",
            quote_schema(),
        ),
        tool_desc(
            "get_order_book",
            "Query top-of-book bid/ask snapshot where supported by Broker<ReadOnly>.",
            quote_schema(),
        ),
        tool_desc(
            "get_balance",
            "Query account balances with explicit AvailableBalanceSemantics.",
            schema(
                json!({
                    "venue": venue_prop(),
                    "market": market_prop(),
                    "product": product_prop(),
                    "asset": str_prop("Optional single asset currency (e.g. USDT for OKX availBal)"),
                    "account_ref": str_prop("Allowed policy account reference"),
                    "mode": mode_prop(),
                    "request_id": str_prop("Optional request trace ID"),
                }),
                &["venue"],
            ),
        ),
        tool_desc(
            "get_positions",
            "Query open positions or holdings for a supported venue.",
            venue_symbol_schema("Optional symbol filter (required for GRVT perp state)"),
        ),
        tool_desc(
            "list_orders",
            "List open or daily orders for a supported venue.",
            order_list_schema(),
        ),
        tool_desc(
            "get_executions",
            "Query observed executions with explicit completeness and refusal semantics.",
            order_list_schema(),
        ),
        tool_desc(
            "get_rules",
            "Query venue account and margin rules where supported (OKX, Bybit).",
            venue_symbol_schema("Optional symbol"),
        ),
        tool_desc(
            "get_portfolio_summary",
            "Summarize balances, positions, and open orders without masking missing data.",
            schema(
                json!({
                    "venue": venue_prop(),
                    "market": market_prop(),
                    "product": product_prop(),
                    "account_ref": str_prop("Allowed policy account reference"),
                    "mode": mode_prop(),
                    "request_id": str_prop("Optional request trace ID"),
                }),
                &["venue"],
            ),
        ),
    ]
}

fn multi_venue_tools() -> Vec<McpToolDescriptor> {
    vec![
        tool_desc(
            "compare_prices",
            "Compare quotes across quote-capable venues within identical quote currency.",
            schema(
                json!({
                    "symbol": str_prop("Common symbol when using venues array"),
                    "venues": { "type": "array", "items": venue_prop() },
                    "targets": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "venue": venue_prop(),
                                "symbol": str_prop("Venue-specific symbol"),
                                "market": market_prop(),
                                "product": product_prop(),
                                "currency": str_prop("Quote currency"),
                                "exchange": str_prop("Exchange code"),
                            },
                            "required": ["venue", "symbol"],
                            "additionalProperties": false,
                        }
                    },
                    "market": market_prop(),
                    "product": product_prop(),
                    "currency": str_prop("Quote currency"),
                    "exchange": str_prop("Exchange code"),
                    "account_ref": str_prop("Allowed policy account reference"),
                    "mode": mode_prop(),
                    "request_id": str_prop("Optional request trace ID"),
                }),
                &[],
            ),
        ),
        tool_desc(
            "aggregate_balance",
            "Aggregate balances across venues separated by currency, venue, and AvailableBalanceSemantics.",
            schema(
                json!({
                    "venues": { "type": "array", "items": venue_prop() },
                    "targets": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "venue": venue_prop(),
                                "market": market_prop(),
                                "product": product_prop(),
                            },
                            "required": ["venue"],
                            "additionalProperties": false,
                        }
                    },
                    "market": market_prop(),
                    "product": product_prop(),
                    "account_ref": str_prop("Allowed policy account reference"),
                    "mode": mode_prop(),
                    "request_id": str_prop("Optional request trace ID"),
                }),
                &[],
            ),
        ),
    ]
}

fn quote_schema() -> Value {
    schema(
        json!({
            "venue": venue_prop(),
            "symbol": str_prop("Instrument symbol (e.g. 005930, BTC/USDT, BTC/USDT:USDT, BTC_USDT_Perp)"),
            "market": market_prop(),
            "product": product_prop(),
            "currency": str_prop("Quote currency code (e.g. KRW, USD, USDT)"),
            "exchange": str_prop("Exchange code (e.g. KRX, NASDAQ, BYBIT, GRVT)"),
            "account_ref": str_prop("Allowed policy account reference"),
            "mode": mode_prop(),
            "request_id": str_prop("Optional request trace ID"),
        }),
        &["venue", "symbol"],
    )
}

fn venue_symbol_schema(symbol_desc: &str) -> Value {
    schema(
        json!({
            "venue": venue_prop(),
            "market": market_prop(),
            "product": product_prop(),
            "symbol": str_prop(symbol_desc),
            "account_ref": str_prop("Allowed policy account reference"),
            "mode": mode_prop(),
            "request_id": str_prop("Optional request trace ID"),
        }),
        &["venue"],
    )
}

fn order_list_schema() -> Value {
    schema(
        json!({
            "venue": venue_prop(),
            "market": market_prop(),
            "product": product_prop(),
            "symbol": str_prop("Optional symbol filter"),
            "trade_date": str_prop("Optional YYYYMMDD trade date (KIS KR daily ledger)"),
            "account_ref": str_prop("Allowed policy account reference"),
            "mode": mode_prop(),
            "request_id": str_prop("Optional request trace ID"),
        }),
        &["venue"],
    )
}

fn tool_desc(name: &str, description: &str, input_schema: Value) -> McpToolDescriptor {
    McpToolDescriptor {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema,
        annotations: McpToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: false,
        },
    }
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn str_prop(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn venue_prop() -> Value {
    json!({
        "type": "string",
        "enum": [
            "dbfi", "binance", "okx", "kis", "grvt", "bybit", "kiwoom", "toss",
            "nh", "ls", "kb", "meritz"
        ]
    })
}

fn market_prop() -> Value {
    json!({ "type": "string", "enum": ["kr", "us", "global", "crypto"] })
}

fn product_prop() -> Value {
    json!({ "type": "string", "enum": ["stock", "spot", "linear", "linear_perp", "future", "option"] })
}

fn mode_prop() -> Value {
    json!({ "type": "string", "enum": ["demo", "paper"] })
}
