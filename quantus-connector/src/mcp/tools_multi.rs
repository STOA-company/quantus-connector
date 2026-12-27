//! Multi-venue read tools (`compare_prices` and `aggregate_balance`) preserving currency,
//! `AvailableBalanceSemantics`, and explicit `unknown`/`unsupported` failure attribution.
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use crate::{
    core::ReadOnly,
    mcp::{
        policy::{resolve_allowed_account_ref, McpReadMode},
        protocol::{format_utc_instant, tool_error_result, tool_ok_result, McpRpcError},
        tools_args::{build_instrument, build_scope, opt_str},
        tools_dispatch::DispatchCtx,
        tools_multi_buckets::{
            accumulate_bucket, classify_err, format_ccy_semantics_totals, format_per_venue_buckets,
            format_spreads, overall_status, record_unconfirmed, update_spread, BalanceBucket,
            CurrencySpread,
        },
        tools_multi_targets::{
            resolve_balance_targets, resolve_quote_targets, BalanceTarget, QuoteTarget,
        },
        tools_read::semantics_wire_str,
    },
    Broker,
};

#[derive(Default)]
struct MultiCounters {
    ok: usize,
    unknown: usize,
    unsupported: usize,
}

struct MultiRunCtx<'a, C: Clock + ?Sized> {
    broker: &'a Broker<ReadOnly>,
    account_ref: &'a str,
    mode: McpReadMode,
    req_id: Option<&'a str>,
    clock: &'a C,
    deadline: Deadline,
}

struct BalanceState {
    per_venue: BTreeMap<(String, String, String), BalanceBucket>,
    by_ccy_sem: BTreeMap<(String, String), BalanceBucket>,
    venue_results: Vec<Value>,
    unconfirmed: Vec<Value>,
    counts: MultiCounters,
}

impl BalanceState {
    fn with_capacity(cap: usize) -> Self {
        Self {
            per_venue: BTreeMap::new(),
            by_ccy_sem: BTreeMap::new(),
            venue_results: Vec::with_capacity(cap),
            unconfirmed: Vec::new(),
            counts: MultiCounters::default(),
        }
    }
}

pub(crate) async fn call_compare_prices<C: Clock + ?Sized>(
    dispatch: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let mode = McpReadMode::parse_optional(opt_str(args, "mode")?, dispatch.default_mode)?;
    let account_ref = resolve_allowed_account_ref(dispatch.policy, opt_str(args, "account_ref")?)?;
    let ctx = MultiRunCtx {
        broker: dispatch.broker,
        account_ref: &account_ref,
        mode,
        req_id: opt_str(args, "request_id")?,
        clock: dispatch.clock,
        deadline: dispatch.deadline,
    };
    let targets = resolve_quote_targets(dispatch.broker, args, dispatch.policy)?;
    let mut results = Vec::with_capacity(targets.len());
    let mut spreads: BTreeMap<String, CurrencySpread> = BTreeMap::new();
    let mut counts = MultiCounters::default();

    for target in targets {
        results.push(query_quote_target(&ctx, &target, &mut spreads, &mut counts).await?);
    }

    let payload = json!({
        "status": overall_status(counts.ok, counts.unknown, counts.unsupported),
        "mode": mode.as_wire_str(),
        "observed_at": format_utc_instant(dispatch.now),
        "quoted_count": counts.ok,
        "unknown_count": counts.unknown,
        "unsupported_count": counts.unsupported,
        "comparisons_by_currency": format_spreads(spreads),
        "results": results,
    });
    if counts.ok == 0 {
        Ok(tool_error_result(payload))
    } else {
        Ok(tool_ok_result(payload))
    }
}

async fn query_quote_target<C: Clock + ?Sized>(
    ctx: &MultiRunCtx<'_, C>,
    target: &QuoteTarget,
    spreads: &mut BTreeMap<String, CurrencySpread>,
    counts: &mut MultiCounters,
) -> Result<Value, McpRpcError> {
    let scope = build_scope(
        target.venue,
        ctx.account_ref.to_owned(),
        target.market,
        target.product,
        ctx.mode,
        ctx.req_id,
    )?;
    let instrument = build_instrument(
        target.venue,
        target.market,
        target.product,
        &target.symbol,
        target.exchange.as_deref(),
        target.currency.as_deref(),
    )?;
    match ctx
        .broker
        .quote(&scope, &instrument, ctx.clock, ctx.deadline)
        .await
    {
        Ok(Observed::Known(quote)) => {
            counts.ok += 1;
            let ccy = quote.price.currency().as_str().to_owned();
            let price_str = quote.price.amount();
            if let Ok(dec) = Decimal::from_str_exact(&price_str) {
                update_spread(spreads, &ccy, dec, quote.provider.as_wire_str());
            }
            Ok(json!({
                "venue": quote.provider.as_wire_str(),
                "market": quote.market.as_wire_str(),
                "product": quote.product.as_wire_str(),
                "mode": ctx.mode.as_wire_str(),
                "symbol": quote.symbol,
                "status": "ok",
                "price": price_str,
                "currency": ccy,
                "observed_at": format_utc_instant(quote.observed_at),
            }))
        }
        Ok(Observed::Unknown { reason }) => {
            counts.unknown += 1;
            Ok(quote_failure_row(target, ctx.mode, "unknown", reason))
        }
        Err(err) => {
            let (kind, reason) = classify_err(err);
            if kind == "unknown" {
                counts.unknown += 1;
            } else {
                counts.unsupported += 1;
            }
            Ok(quote_failure_row(target, ctx.mode, kind, reason))
        }
    }
}

fn quote_failure_row(
    target: &QuoteTarget,
    mode: McpReadMode,
    status: &str,
    reason: String,
) -> Value {
    json!({
        "venue": target.venue.as_wire_str(),
        "market": target.market.as_wire_str(),
        "product": target.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "symbol": target.symbol,
        "status": status,
        "reason": reason,
    })
}

pub(crate) async fn call_aggregate_balance<C: Clock + ?Sized>(
    dispatch: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let mode = McpReadMode::parse_optional(opt_str(args, "mode")?, dispatch.default_mode)?;
    let account_ref = resolve_allowed_account_ref(dispatch.policy, opt_str(args, "account_ref")?)?;
    let ctx = MultiRunCtx {
        broker: dispatch.broker,
        account_ref: &account_ref,
        mode,
        req_id: opt_str(args, "request_id")?,
        clock: dispatch.clock,
        deadline: dispatch.deadline,
    };
    let targets = resolve_balance_targets(dispatch.broker, args, dispatch.policy)?;
    let mut state = BalanceState::with_capacity(targets.len());

    for target in targets {
        query_balance_target(&ctx, &target, &mut state).await?;
    }

    let buckets = format_per_venue_buckets(state.per_venue)?;
    let totals = format_ccy_semantics_totals(state.by_ccy_sem, state.counts.unknown > 0)?;
    let status = overall_status(
        state.counts.ok,
        state.counts.unknown,
        state.counts.unsupported,
    );
    let payload = json!({
        "status": status,
        "mode": mode.as_wire_str(),
        "observed_at": format_utc_instant(dispatch.now),
        "cross_currency_summed": false,
        "confirmed_venue_count": state.counts.ok,
        "unconfirmed_venue_count": state.unconfirmed.len(),
        "buckets": buckets,
        "by_currency_and_semantics": totals,
        "venue_results": state.venue_results,
        "unconfirmed_venues": state.unconfirmed,
    });
    if state.counts.ok == 0 {
        Ok(tool_error_result(payload))
    } else {
        Ok(tool_ok_result(payload))
    }
}

async fn query_balance_target<C: Clock + ?Sized>(
    ctx: &MultiRunCtx<'_, C>,
    target: &BalanceTarget,
    state: &mut BalanceState,
) -> Result<(), McpRpcError> {
    let scope = build_scope(
        target.venue,
        ctx.account_ref.to_owned(),
        target.market,
        target.product,
        ctx.mode,
        ctx.req_id,
    )?;
    match ctx.broker.balances(&scope, ctx.clock, ctx.deadline).await {
        Ok(Observed::Known(snap)) => {
            state.counts.ok += 1;
            let venue_name = snap.provider.as_wire_str().to_owned();
            let sem_str = semantics_wire_str(snap.available_semantics).to_owned();
            let mut entries_json = Vec::with_capacity(snap.entries.len());
            for entry in &snap.entries {
                let ccy = entry.asset.as_str().to_owned();
                entries_json.push(json!({
                    "currency": ccy,
                    "free": entry.free.amount(),
                    "locked": entry.locked.amount(),
                }));
                accumulate_bucket(
                    &mut state.per_venue,
                    (ccy.clone(), venue_name.clone(), sem_str.clone()),
                    &entry.asset,
                    &entry.free,
                    &entry.locked,
                    &venue_name,
                )?;
                accumulate_bucket(
                    &mut state.by_ccy_sem,
                    (ccy, sem_str.clone()),
                    &entry.asset,
                    &entry.free,
                    &entry.locked,
                    &venue_name,
                )?;
            }
            state.venue_results.push(json!({
                "venue": venue_name,
                "market": snap.market.as_wire_str(),
                "product": snap.product.as_wire_str(),
                "mode": ctx.mode.as_wire_str(),
                "status": "ok",
                "semantics": sem_str,
                "observed_at": format_utc_instant(snap.observed_at),
                "entries": entries_json,
            }));
        }
        Ok(Observed::Unknown { reason }) => {
            state.counts.unknown += 1;
            record_unconfirmed(
                &mut state.venue_results,
                &mut state.unconfirmed,
                target,
                ctx.mode,
                "unknown",
                reason,
            );
        }
        Err(err) => {
            let (kind, reason) = classify_err(err);
            if kind == "unknown" {
                state.counts.unknown += 1;
            } else {
                state.counts.unsupported += 1;
            }
            record_unconfirmed(
                &mut state.venue_results,
                &mut state.unconfirmed,
                target,
                ctx.mode,
                kind,
                reason,
            );
        }
    }
    Ok(())
}
