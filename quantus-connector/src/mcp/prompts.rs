//! Read-only MCP prompts (`market_analysis`, `portfolio_review`, `arbitrage_scan`).
use serde::Serialize;
use serde_json::{json, Value};

use crate::mcp::{policy::reject_forbidden_argument_keys, protocol::McpRpcError};

/// Optional argument specification advertised by `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpPromptArgument {
    pub name: String,
    pub description: String,
    pub required: bool,
}

/// Prompt metadata entry returned by `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpPromptDescriptor {
    pub name: String,
    pub description: String,
    pub arguments: Vec<McpPromptArgument>,
}

/// Returns the 3 read-only prompts.
pub(crate) fn registered_prompts() -> Vec<McpPromptDescriptor> {
    vec![
        McpPromptDescriptor {
            name: "market_analysis".to_owned(),
            description: "Analyze quote, order book, and venue rules using read-only MCP tools."
                .to_owned(),
            arguments: vec![
                arg("symbol", "Instrument symbol (e.g. 005930 or BTC/USDT)", false),
                arg("venue", "Target venue from the 8-venue capability matrix", false),
                arg("market", "Market scope: kr, us, or global", false),
            ],
        },
        McpPromptDescriptor {
            name: "portfolio_review".to_owned(),
            description:
                "Review balances, positions, and open orders without mixing currencies or settlement semantics."
                    .to_owned(),
            arguments: vec![
                arg("account_ref", "Allowed policy account reference", false),
                arg("venues", "Comma-separated subset of policy-allowed venues", false),
            ],
        },
        McpPromptDescriptor {
            name: "arbitrage_scan".to_owned(),
            description:
                "Compare live quotes across quote-capable venues within identical quote currency."
                    .to_owned(),
            arguments: vec![
                arg("symbol", "Instrument symbol to compare across venues", false),
                arg("venues", "Comma-separated venues to compare", false),
            ],
        },
    ]
}

fn arg(name: &str, description: &str, required: bool) -> McpPromptArgument {
    McpPromptArgument {
        name: name.to_owned(),
        description: description.to_owned(),
        required,
    }
}

/// Renders one of the 3 read-only prompts with explicit scope boundaries and read-only tool workflow.
pub(crate) fn render_prompt(name: &str, arguments: Option<&Value>) -> Result<Value, McpRpcError> {
    if let Some(args) = arguments {
        if !args.is_object() {
            return Err(McpRpcError::invalid_params(
                "mcp_prompt_arguments_must_be_object",
            ));
        }
        reject_forbidden_argument_keys(args)?;
    }
    let symbol = opt_arg(arguments, "symbol").unwrap_or("<symbol>");
    let venue = opt_arg(arguments, "venue").unwrap_or("<venue>");
    let market = opt_arg(arguments, "market").unwrap_or("<kr|us|global>");
    let account_ref = opt_arg(arguments, "account_ref").unwrap_or("<allowed_account_ref>");
    let venues = opt_arg(arguments, "venues").unwrap_or("configured policy-allowed venues");

    let (description, prompt_text) = match name {
        "market_analysis" => (
            "Read-only market analysis workflow combining capability check, quote, order book, and rules.",
            format!(
                "You are operating in a strictly READ-ONLY MCP session (write_tools_registered=0; order placement/cancellation is unavailable).\n\
                 Scope: venue={venue}, market={market}, symbol={symbol}.\n\
                 1. Call `get_capabilities` first to confirm which of the 8 venues (dbfi, binance, okx, kis, grvt, bybit, kiwoom, toss) support `get_quote`, `get_order_book`, and `get_rules` for this market/product.\n\
                 2. Call `get_quote` (and `get_order_book` where supported, e.g. kiwoom; `get_rules` where supported, e.g. okx/bybit).\n\
                 3. Report venue, market, product, mode, currency, and observed_at verbatim. Never replace `unknown` or `unsupported` results with zero."
            ),
        ),
        "portfolio_review" => (
            "Read-only cross-venue portfolio review preserving currency and AvailableBalanceSemantics boundaries.",
            format!(
                "You are operating in a strictly READ-ONLY MCP session (write_tools_registered=0; no write operations exist).\n\
                 Scope: account_ref={account_ref}, venues={venues}.\n\
                 1. Call `get_capabilities` to inspect configured venues and unsupported operations.\n\
                 2. Call `aggregate_balance` to gather balances separated by (currency, venue, AvailableBalanceSemantics) without summing distinct currencies.\n\
                 3. Call `get_portfolio_summary`, `get_positions`, `list_orders`, and `get_executions` only for supported venue/product pairs.\n\
                 4. Flag every `unknown` or unconfirmed venue explicitly; never present missing data as zero balance or empty holdings."
            ),
        ),
        "arbitrage_scan" => (
            "Read-only cross-venue quote spread scan restricted to quote-capable venues in the same currency.",
            format!(
                "You are operating in a strictly READ-ONLY MCP session (write_tools_registered=0; analysis only, never submit orders).\n\
                 Scope: symbol={symbol}, venues={venues}.\n\
                 1. Call `get_capabilities` to verify quote-capable configured venues (dbfi, binance, kis KR, kiwoom, toss, bybit, grvt; okx quote unsupported).\n\
                 2. Call `compare_prices` for the target venues and inspect per-currency min/max/spread.\n\
                 3. Report every `unknown` or `unsupported` venue with its explicit refusal reason; never treat errors as a 0 price."
            ),
        ),
        _ => return Err(McpRpcError::invalid_params("mcp_unknown_prompt")),
    };

    Ok(json!({
        "description": description,
        "messages": [
            {
                "role": "user",
                "content": {
                    "type": "text",
                    "text": prompt_text,
                }
            }
        ]
    }))
}

fn opt_arg<'a>(arguments: Option<&'a Value>, key: &str) -> Option<&'a str> {
    arguments
        .and_then(Value::as_object)
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}
