//! Multi-venue target resolution and policy authorization for `compare_prices`/`aggregate_balance`.
use serde_json::{Map, Value};

use crate::{
    core::{Market, Product, ReadOnly, Venue},
    mcp::{
        capabilities::{parse_venue_str, ALL_VENUES},
        policy::McpPolicySnapshot,
        protocol::McpRpcError,
        tools_args::{default_market_product, opt_str, parse_market, parse_product, req_str},
    },
    Broker,
};

pub(crate) struct QuoteTarget {
    pub(crate) venue: Venue,
    pub(crate) symbol: String,
    pub(crate) market: Market,
    pub(crate) product: Product,
    pub(crate) currency: Option<String>,
    pub(crate) exchange: Option<String>,
}

pub(crate) struct BalanceTarget {
    pub(crate) venue: Venue,
    pub(crate) market: Market,
    pub(crate) product: Product,
}

pub(crate) fn resolve_quote_targets(
    broker: &Broker<ReadOnly>,
    args: &Map<String, Value>,
    policy: &McpPolicySnapshot,
) -> Result<Vec<QuoteTarget>, McpRpcError> {
    if let Some(Value::Array(raw_targets)) = args.get("targets") {
        return parse_explicit_quote_targets(raw_targets, policy);
    }
    let symbol = req_str(args, "symbol")?.to_owned();
    let venues = resolve_requested_venues(broker, args, policy, true)?;
    let req_market = opt_str(args, "market")?.map(parse_market).transpose()?;
    let req_product = opt_str(args, "product")?.map(parse_product).transpose()?;
    let req_currency = opt_str(args, "currency")?.map(str::to_owned);
    let req_exchange = opt_str(args, "exchange")?.map(str::to_owned);

    Ok(venues
        .into_iter()
        .map(|venue| {
            let (def_m, def_p) = default_market_product(venue, false, symbol.contains(':'));
            QuoteTarget {
                venue,
                symbol: symbol.clone(),
                market: req_market.unwrap_or(def_m),
                product: req_product.unwrap_or(def_p),
                currency: req_currency.clone(),
                exchange: req_exchange.clone(),
            }
        })
        .collect())
}

fn parse_explicit_quote_targets(
    raw_targets: &[Value],
    policy: &McpPolicySnapshot,
) -> Result<Vec<QuoteTarget>, McpRpcError> {
    if raw_targets.is_empty() {
        return Err(McpRpcError::invalid_params("mcp_empty_targets"));
    }
    let mut out = Vec::with_capacity(raw_targets.len());
    for item in raw_targets {
        let Some(obj) = item.as_object() else {
            return Err(McpRpcError::invalid_params("mcp_target_must_be_object"));
        };
        let venue = parse_venue_str(req_str(obj, "venue")?)?;
        if !policy.allowed_venues.contains(&venue) {
            return Err(McpRpcError::policy_rejected("mcp_venue_not_allowed"));
        }
        let symbol = req_str(obj, "symbol")?.to_owned();
        let (def_m, def_p) = default_market_product(venue, false, symbol.contains(':'));
        let market = opt_str(obj, "market")?
            .map(parse_market)
            .transpose()?
            .unwrap_or(def_m);
        let product = opt_str(obj, "product")?
            .map(parse_product)
            .transpose()?
            .unwrap_or(def_p);
        out.push(QuoteTarget {
            venue,
            symbol,
            market,
            product,
            currency: opt_str(obj, "currency")?.map(str::to_owned),
            exchange: opt_str(obj, "exchange")?.map(str::to_owned),
        });
    }
    Ok(out)
}

pub(crate) fn resolve_balance_targets(
    broker: &Broker<ReadOnly>,
    args: &Map<String, Value>,
    policy: &McpPolicySnapshot,
) -> Result<Vec<BalanceTarget>, McpRpcError> {
    if let Some(Value::Array(raw_targets)) = args.get("targets") {
        return parse_explicit_balance_targets(raw_targets, policy);
    }
    let venues = resolve_requested_venues(broker, args, policy, false)?;
    let req_market = opt_str(args, "market")?.map(parse_market).transpose()?;
    let req_product = opt_str(args, "product")?.map(parse_product).transpose()?;
    Ok(venues
        .into_iter()
        .map(|venue| {
            let (def_m, def_p) = default_market_product(venue, true, false);
            BalanceTarget {
                venue,
                market: req_market.unwrap_or(def_m),
                product: req_product.unwrap_or(def_p),
            }
        })
        .collect())
}

fn parse_explicit_balance_targets(
    raw_targets: &[Value],
    policy: &McpPolicySnapshot,
) -> Result<Vec<BalanceTarget>, McpRpcError> {
    if raw_targets.is_empty() {
        return Err(McpRpcError::invalid_params("mcp_empty_targets"));
    }
    let mut out = Vec::with_capacity(raw_targets.len());
    for item in raw_targets {
        let Some(obj) = item.as_object() else {
            return Err(McpRpcError::invalid_params("mcp_target_must_be_object"));
        };
        let venue = parse_venue_str(req_str(obj, "venue")?)?;
        if !policy.allowed_venues.contains(&venue) {
            return Err(McpRpcError::policy_rejected("mcp_venue_not_allowed"));
        }
        let (def_m, def_p) = default_market_product(venue, true, false);
        let market = opt_str(obj, "market")?
            .map(parse_market)
            .transpose()?
            .unwrap_or(def_m);
        let product = opt_str(obj, "product")?
            .map(parse_product)
            .transpose()?
            .unwrap_or(def_p);
        out.push(BalanceTarget {
            venue,
            market,
            product,
        });
    }
    Ok(out)
}

fn resolve_requested_venues(
    broker: &Broker<ReadOnly>,
    args: &Map<String, Value>,
    policy: &McpPolicySnapshot,
    quote_only_default: bool,
) -> Result<Vec<Venue>, McpRpcError> {
    if let Some(raw) = args.get("venues") {
        let Some(items) = raw.as_array() else {
            return Err(McpRpcError::invalid_params("mcp_venues_must_be_array"));
        };
        if items.is_empty() {
            return Err(McpRpcError::invalid_params("mcp_empty_venues"));
        }
        let mut venues = Vec::with_capacity(items.len());
        for item in items {
            let Some(name) = item.as_str() else {
                return Err(McpRpcError::invalid_params("mcp_invalid_venue"));
            };
            let venue = parse_venue_str(name)?;
            if !policy.allowed_venues.contains(&venue) {
                return Err(McpRpcError::policy_rejected("mcp_venue_not_allowed"));
            }
            venues.push(venue);
        }
        return Ok(venues);
    }

    let flags = broker.adapter_flags();
    let venues: Vec<Venue> = ALL_VENUES
        .into_iter()
        .filter(|venue| {
            policy.allowed_venues.contains(venue)
                && if quote_only_default {
                    flags.supports_quote(*venue)
                } else {
                    flags.is_configured(*venue)
                }
        })
        .collect();
    if venues.is_empty() {
        return Err(McpRpcError::policy_rejected(
            "mcp_no_allowed_configured_venues",
        ));
    }
    Ok(venues)
}
