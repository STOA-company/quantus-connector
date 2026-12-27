//! Strict MCP tool argument parsers and scope/instrument constructors.
use qb_types::Currency;
use serde_json::{Map, Value};

use crate::{
    core::{is_clean_text, AssetClass, Instrument, Market, Product, Scope, Venue},
    mcp::{policy::McpReadMode, protocol::McpRpcError},
};

pub(crate) fn opt_str<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, McpRpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(McpRpcError::invalid_params(format!(
            "mcp_expected_string:{key}"
        ))),
    }
}

pub(crate) fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, McpRpcError> {
    let Some(text) = opt_str(args, key)? else {
        return Err(McpRpcError::invalid_params(format!(
            "mcp_missing_param:{key}"
        )));
    };
    if !is_clean_text(text) {
        return Err(McpRpcError::invalid_params(format!(
            "mcp_invalid_param:{key}"
        )));
    }
    Ok(text)
}

pub(crate) fn parse_market(raw: &str) -> Result<Market, McpRpcError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "kr" => Ok(Market::Kr),
        "us" => Ok(Market::Us),
        "crypto" | "global" => Ok(Market::Crypto),
        _ => Err(McpRpcError::invalid_params("mcp_invalid_market")),
    }
}

pub(crate) fn parse_product(raw: &str) -> Result<Product, McpRpcError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "spot" | "stock" => Ok(Product::Spot),
        "linear" | "linear_perp" | "perp" => Ok(Product::Linear),
        "future" => Ok(Product::Future),
        "option" => Ok(Product::Option),
        _ => Err(McpRpcError::invalid_params("mcp_invalid_product")),
    }
}

pub(crate) fn default_market_product(
    venue: Venue,
    prefer_us_kis: bool,
    prefer_linear_bybit: bool,
) -> (Market, Product) {
    match venue {
        Venue::Dbfi
        | Venue::Kiwoom
        | Venue::Toss
        | Venue::Nh
        | Venue::Ls
        | Venue::Kb
        | Venue::Meritz => (Market::Kr, Product::Spot),
        Venue::Kis if prefer_us_kis => (Market::Us, Product::Spot),
        Venue::Kis => (Market::Kr, Product::Spot),
        Venue::Binance | Venue::Okx => (Market::Crypto, Product::Spot),
        Venue::Bitget | Venue::Bybit if prefer_linear_bybit => (Market::Crypto, Product::Linear),
        Venue::Bitget | Venue::Bybit => (Market::Crypto, Product::Spot),
        Venue::Grvt | Venue::Hyperliquid => (Market::Crypto, Product::Linear),
    }
}

pub(crate) fn build_scope(
    venue: Venue,
    account_ref: String,
    market: Market,
    product: Product,
    mode: McpReadMode,
    request_id: Option<&str>,
) -> Result<Scope, McpRpcError> {
    let req_id = match request_id {
        Some(raw) => {
            if !is_clean_text(raw) {
                return Err(McpRpcError::invalid_params("mcp_invalid_request_id"));
            }
            raw.to_owned()
        }
        None => format!("mcp-{}", venue.as_wire_str()),
    };
    Ok(Scope {
        venue,
        account_ref,
        market,
        product,
        mode: mode.to_mode(),
        request_id: req_id,
    })
}

pub(crate) fn build_instrument(
    venue: Venue,
    market: Market,
    product: Product,
    symbol: &str,
    exchange: Option<&str>,
    currency: Option<&str>,
) -> Result<Instrument, McpRpcError> {
    let asset_class = match market {
        Market::Kr | Market::Us => AssetClass::Equity,
        Market::Crypto => AssetClass::Crypto,
    };
    let resolved_exchange = match exchange {
        Some(ex) => {
            if !is_clean_text(ex) {
                return Err(McpRpcError::invalid_params("mcp_invalid_exchange"));
            }
            ex.to_owned()
        }
        None => default_exchange(venue, market).to_owned(),
    };
    let resolved_ccy_str = match currency {
        Some(ccy) => ccy.to_owned(),
        None => infer_currency(market, symbol).to_owned(),
    };
    let ccy = Currency::new(resolved_ccy_str)
        .map_err(|_| McpRpcError::invalid_params("mcp_invalid_currency"))?;
    Ok(Instrument {
        asset_class,
        product,
        market,
        symbol: symbol.to_owned(),
        exchange: resolved_exchange,
        currency: ccy,
    })
}

fn default_exchange(venue: Venue, market: Market) -> &'static str {
    match (venue, market) {
        (
            Venue::Dbfi
            | Venue::Kis
            | Venue::Kiwoom
            | Venue::Toss
            | Venue::Nh
            | Venue::Ls
            | Venue::Kb
            | Venue::Meritz,
            Market::Kr,
        ) => "KRX",
        (
            Venue::Dbfi
            | Venue::Kis
            | Venue::Kiwoom
            | Venue::Toss
            | Venue::Nh
            | Venue::Ls
            | Venue::Kb
            | Venue::Meritz,
            Market::Us,
        ) => "NASDAQ",
        (Venue::Bitget, _) => "BITGET",
        (Venue::Bybit, _) => "BYBIT",
        (Venue::Binance, _) => "BINANCE",
        (Venue::Okx, _) => "OKX",
        (Venue::Grvt, _) => "GRVT",
        (Venue::Hyperliquid, _) => "HYPERLIQUID",
        (
            Venue::Dbfi
            | Venue::Kis
            | Venue::Kiwoom
            | Venue::Toss
            | Venue::Nh
            | Venue::Ls
            | Venue::Kb
            | Venue::Meritz,
            Market::Crypto,
        ) => "CRYPTO",
    }
}

fn infer_currency(market: Market, symbol: &str) -> &str {
    match market {
        Market::Kr => "KRW",
        Market::Us => "USD",
        Market::Crypto => {
            if let Some((_, quote_part)) = symbol.split_once('/') {
                match quote_part.split_once(':') {
                    Some((q, _)) if !q.is_empty() => q,
                    _ if !quote_part.is_empty() => quote_part,
                    _ => "USDT",
                }
            } else {
                "USDT"
            }
        }
    }
}
