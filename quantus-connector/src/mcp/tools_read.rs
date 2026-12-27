//! Single-venue read tool handlers (`get_capabilities`, `get_quote`, `get_order_book`, `get_balance`).
use qb_types::{
    time::{Clock, UtcInstant},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    core::{AvailableBalanceSemantics, ConnectorError, Scope, Venue},
    mcp::{
        capabilities::{filtered_venue_capabilities, parse_venue_str},
        policy::{
            authorize_read_scope, resolve_allowed_account_ref, McpPolicySnapshot, McpReadMode,
        },
        protocol::{format_utc_instant, tool_error_result, tool_ok_result, McpRpcError},
        tools_args::{
            build_instrument, build_scope, default_market_product, opt_str, parse_market,
            parse_product, req_str,
        },
        tools_dispatch::DispatchCtx,
    },
};

pub(crate) use crate::mcp::tools_serialize_meritz::call_get_order_book;

pub(crate) fn semantics_wire_str(semantics: AvailableBalanceSemantics) -> &'static str {
    match semantics {
        AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed => {
            "exchange_free_not_settlement_guaranteed"
        }
        AvailableBalanceSemantics::SettlementVerified => "settlement_verified",
    }
}

pub(crate) fn unknown_result(
    scope: &Scope,
    mode: McpReadMode,
    now: UtcInstant,
    reason: impl Into<String>,
) -> Value {
    status_error_result("unknown", scope, mode, now, reason)
}

pub(crate) fn unsupported_result(
    scope: &Scope,
    mode: McpReadMode,
    now: UtcInstant,
    reason: impl Into<String>,
) -> Value {
    status_error_result("unsupported", scope, mode, now, reason)
}

fn status_error_result(
    kind: &str,
    scope: &Scope,
    mode: McpReadMode,
    now: UtcInstant,
    reason: impl Into<String>,
) -> Value {
    tool_error_result(json!({
        "status": kind,
        "error_kind": kind,
        "reason": reason.into(),
        "venue": scope.venue.as_wire_str(),
        "market": scope.market.as_wire_str(),
        "product": scope.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "observed_at": format_utc_instant(now),
    }))
}

pub(crate) fn map_connector_err(
    scope: &Scope,
    mode: McpReadMode,
    now: UtcInstant,
    err: ConnectorError,
) -> Value {
    match err {
        ConnectorError::Unsupported { reason }
        | ConnectorError::InvalidConfig { reason }
        | ConnectorError::WriteDisabled { reason } => unsupported_result(scope, mode, now, reason),
        ConnectorError::ClockFailure => unknown_result(scope, mode, now, "clock_failure"),
    }
}

pub(crate) fn map_observed<T>(
    scope: &Scope,
    mode: McpReadMode,
    now: UtcInstant,
    res: Result<Observed<T>, ConnectorError>,
    to_json: impl FnOnce(T) -> Value,
) -> Value {
    match res {
        Ok(Observed::Known(val)) => tool_ok_result(to_json(val)),
        Ok(Observed::Unknown { reason }) => unknown_result(scope, mode, now, reason),
        Err(err) => map_connector_err(scope, mode, now, err),
    }
}

pub(crate) fn resolve_single_scope(
    args: &Map<String, Value>,
    policy: &McpPolicySnapshot,
    default_mode: McpReadMode,
    prefer_us_kis: bool,
    prefer_linear_bybit: bool,
) -> Result<(Scope, McpReadMode), McpRpcError> {
    let venue = parse_venue_str(req_str(args, "venue")?)?;
    let mode = McpReadMode::parse_optional(opt_str(args, "mode")?, default_mode)?;
    let account_ref =
        authorize_read_scope(policy, venue, opt_str(args, "account_ref")?, mode.to_mode())?;
    let (def_market, def_product) =
        default_market_product(venue, prefer_us_kis, prefer_linear_bybit);
    let market = match opt_str(args, "market")? {
        Some(raw) => parse_market(raw)?,
        None => def_market,
    };
    let product = match opt_str(args, "product")? {
        Some(raw) => parse_product(raw)?,
        None => def_product,
    };
    let scope = build_scope(
        venue,
        account_ref,
        market,
        product,
        mode,
        opt_str(args, "request_id")?,
    )?;
    Ok((scope, mode))
}

pub(crate) fn call_get_capabilities<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let mode = McpReadMode::parse_optional(opt_str(args, "mode")?, ctx.default_mode)?;
    if let Some(acct) = opt_str(args, "account_ref")? {
        drop(resolve_allowed_account_ref(ctx.policy, Some(acct))?);
    }
    let filter_venue = match opt_str(args, "venue")? {
        Some(raw) => Some(parse_venue_str(raw)?),
        None => None,
    };
    let snapshot = ctx.broker.capabilities();
    let venues: Vec<Value> =
        filtered_venue_capabilities(snapshot.venues, ctx.broker.adapter_flags(), filter_venue)
            .into_iter()
            .map(|entry| {
                let allowed = parse_venue_str(&entry.venue)
                    .is_ok_and(|v| ctx.policy.allowed_venues.contains(&v));
                json!({
                    "venue": entry.venue,
                    "configured": entry.configured,
                    "allowed_by_policy": allowed,
                    "read_only": entry.read_only,
                    "write_tools_registered": entry.write_tools_registered,
                    "markets": entry.markets,
                    "products": entry.products,
                    "capabilities": entry.capabilities,
                    "not_configured_reason": entry.not_configured_reason,
                })
            })
            .collect();
    Ok(tool_ok_result(json!({
        "status": "ok",
        "read_only": snapshot.read_only,
        "write_tools_registered": snapshot.write_tools_registered,
        "mode": mode.as_wire_str(),
        "policy_generation": ctx.policy.policy_generation,
        "observed_at": format_utc_instant(ctx.now),
        "venues": venues,
    })))
}

pub(crate) async fn call_get_quote<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let symbol = req_str(args, "symbol")?;
    let prefer_linear = symbol.contains(':');
    let (scope, mode) =
        resolve_single_scope(args, ctx.policy, ctx.default_mode, false, prefer_linear)?;
    let instrument = build_instrument(
        scope.venue,
        scope.market,
        scope.product,
        symbol,
        opt_str(args, "exchange")?,
        opt_str(args, "currency")?,
    )?;
    let res = ctx
        .broker
        .quote(&scope, &instrument, ctx.clock, ctx.deadline)
        .await;
    Ok(map_observed(&scope, mode, ctx.now, res, |quote| {
        json!({
            "status": "ok",
            "venue": quote.provider.as_wire_str(),
            "market": quote.market.as_wire_str(),
            "product": quote.product.as_wire_str(),
            "mode": mode.as_wire_str(),
            "symbol": quote.symbol,
            "price": quote.price.amount(),
            "currency": quote.price.currency().as_str(),
            "observed_at": format_utc_instant(quote.observed_at),
        })
    }))
}

pub(crate) async fn call_get_balance<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let (scope, mode) = resolve_single_scope(args, ctx.policy, ctx.default_mode, true, false)?;
    let observed = match (scope.venue, opt_str(args, "asset")?) {
        (Venue::Okx, Some(asset)) => {
            ctx.broker
                .okx_available_balance(&scope, asset, ctx.clock, ctx.deadline)
                .await
        }
        _ => ctx.broker.balances(&scope, ctx.clock, ctx.deadline).await,
    };
    Ok(map_observed(&scope, mode, ctx.now, observed, |snap| {
        let entries: Vec<Value> = snap
            .entries
            .iter()
            .map(|e| {
                json!({
                    "currency": e.asset.as_str(),
                    "free": e.free.amount(),
                    "locked": e.locked.amount(),
                })
            })
            .collect();
        json!({
            "status": "ok",
            "venue": snap.provider.as_wire_str(),
            "market": snap.market.as_wire_str(),
            "product": snap.product.as_wire_str(),
            "mode": mode.as_wire_str(),
            "semantics": semantics_wire_str(snap.available_semantics),
            "entries": entries,
            "observed_at": format_utc_instant(snap.observed_at),
        })
    }))
}
