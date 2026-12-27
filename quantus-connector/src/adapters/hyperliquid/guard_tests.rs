//! Offline (no network) proofs that the planner and catalog fail closed: 1x isolated hard cap,
//! catalog-only instrument resolution, delisted rows, duplicate indices, and exact expiry.
use std::collections::BTreeMap;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use time::OffsetDateTime;

use crate::adapters::hyperliquid::{
    account::HlPerpCatalog,
    env::HlEnv,
    errors::{HlError, HlErrorKind},
    order_plan::{
        hl_plan_rebalance_orders, HlCoinPriceRef, HlMarginMode, HlPlanInput, HlTargetWeight,
    },
    read_parse::hl_parse_meta_and_asset_ctxs,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const NOW_SECS: i64 = 1_763_769_600;
const ORIGIN: &str = "https://api.hyperliquid-testnet.xyz";
const ORIGIN_OTHER: &str = "https://api.hyperliquid.xyz";

fn dec(raw: &str) -> TestResult<Decimal> {
    Ok(Decimal::from_str_exact(raw)?)
}

fn at_nanos(nanos_after_now: i128) -> TestResult<UtcInstant> {
    let base = i128::from(NOW_SECS) * 1_000_000_000;
    let odt = OffsetDateTime::from_unix_timestamp_nanos(base + nanos_after_now)?;
    Ok(UtcInstant::from_offset(odt)?)
}

/// Real-shape `/info metaAndAssetCtxs` reply for six sample perpetual contracts.
fn meta_fixture() -> Value {
    json!([
        { "universe": [
            { "name": "BTC", "szDecimals": 5, "maxLeverage": 40, "onlyIsolated": false },
            { "name": "ETH", "szDecimals": 4, "maxLeverage": 25, "onlyIsolated": false },
            { "name": "SOL", "szDecimals": 2, "maxLeverage": 20, "onlyIsolated": false },
            { "name": "BNB", "szDecimals": 3, "maxLeverage": 10, "onlyIsolated": false },
            { "name": "DOGE", "szDecimals": 0, "maxLeverage": 10, "onlyIsolated": false },
            { "name": "XRP", "szDecimals": 0, "maxLeverage": 20, "onlyIsolated": false }
        ] },
        [
            { "markPx": "47625.5", "midPx": "47625.0", "oraclePx": "47624.8", "funding": "0.0000125", "openInterest": "2500.5", "dayNtlVlm": "500000000" },
            { "markPx": "2540.2", "midPx": "2540.0", "oraclePx": "2540.1", "funding": "0.0000100", "openInterest": "12000.0", "dayNtlVlm": "300000000" },
            { "markPx": "142.55", "midPx": "142.50", "oraclePx": "142.52", "funding": "0.0000150", "openInterest": "80000.0", "dayNtlVlm": "120000000" },
            { "markPx": "580.4", "midPx": "580.3", "oraclePx": "580.35", "funding": "0.0000080", "openInterest": "9000.0", "dayNtlVlm": "45000000" },
            { "markPx": "0.1425", "midPx": "0.14245", "oraclePx": "0.14248", "funding": "0.0000200", "openInterest": "90000000", "dayNtlVlm": "60000000" },
            { "markPx": "1.125", "midPx": "1.1248", "oraclePx": "1.1249", "funding": "0.0000110", "openInterest": "45000000", "dayNtlVlm": "95000000" }
        ]
    ])
}

fn catalog_from(raw: &Value) -> TestResult<HlPerpCatalog> {
    let snap = hl_parse_meta_and_asset_ctxs(HlEnv::Testnet, raw, at_nanos(0)?)?;
    Ok(HlPerpCatalog::from_adapter_universe(ORIGIN, &snap)?)
}

fn plan_input<'a>(
    catalog: &'a HlPerpCatalog,
    equity: &str,
    target: (&str, &str),
) -> TestResult<HlPlanInput<'a>> {
    let mut prices = BTreeMap::new();
    for (coin, bid, ask) in [("BTC", "50000", "50000"), ("ETH", "2000", "2000")] {
        prices.insert(
            coin.to_owned(),
            HlCoinPriceRef {
                bid: dec(bid)?,
                ask: dec(ask)?,
            },
        );
    }
    Ok(HlPlanInput {
        env: HlEnv::Testnet,
        account_id: "acct-hl-01".to_owned(),
        equity_usd: dec(equity)?,
        max_gross_leverage: Decimal::ONE,
        margin_mode: HlMarginMode::Isolated,
        slippage_bps: Some(0),
        open_orders_notional_usd: Decimal::ZERO,
        observed_at: at_nanos(0)?,
        attach_builder: false,
        catalog,
        expected_origin: ORIGIN.to_owned(),
        now: at_nanos(0)?,
        prices,
        current_positions: BTreeMap::new(),
        targets: vec![HlTargetWeight {
            coin: target.0.to_owned(),
            target_weight: dec(target.1)?,
        }],
    })
}

fn reason_of<T>(res: Result<T, HlError>) -> Option<String> {
    res.err().map(|e| e.reason)
}

#[test]
fn max_gross_leverage_above_one_is_rejected_including_review_counterexample() -> TestResult {
    let catalog = catalog_from(&meta_fixture())?;
    // Review counterexample: equity 1,000, BTC 50,000, target 1.2, zero slippage, cap 2 used to
    // plan 0.024 BTC (1,200 notional).
    let mut over = plan_input(&catalog, "1000", ("BTC", "1.2"))?;
    over.max_gross_leverage = dec("2")?;
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&over)).as_deref(),
        Some("hl_plan_max_leverage_above_1x")
    );
    let mut barely = plan_input(&catalog, "1000", ("BTC", "0.5"))?;
    barely.max_gross_leverage = dec("1.0000000001")?;
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&barely)).as_deref(),
        Some("hl_plan_max_leverage_above_1x")
    );
    // Even at the 1x cap the 1.2x target is refused: no leg is produced.
    let at_cap = plan_input(&catalog, "1000", ("BTC", "1.2"))?;
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&at_cap)).as_deref(),
        Some("hl_plan_target_gross_exceeds_max")
    );
    // Exactly 1x is still allowed.
    let ok = hl_plan_rebalance_orders(&plan_input(&catalog, "1000", ("BTC", "1"))?)?;
    assert_eq!(ok.orders.len(), 1);
    Ok(())
}

#[test]
fn non_isolated_margin_mode_is_rejected() -> TestResult {
    let catalog = catalog_from(&meta_fixture())?;
    let mut cross = plan_input(&catalog, "1000", ("BTC", "0.5"))?;
    cross.margin_mode = HlMarginMode::Cross;
    let res = hl_plan_rebalance_orders(&cross);
    let err = res.err().ok_or("expected error")?;
    assert_eq!(err.kind, HlErrorKind::LeverageLimitExceeded);
    assert_eq!(err.reason, "hl_plan_margin_mode_not_isolated");
    Ok(())
}

#[test]
fn planner_rejects_stale_future_wrong_env_and_wrong_origin_catalog() -> TestResult {
    let catalog = catalog_from(&meta_fixture())?;
    let mut stale = plan_input(&catalog, "1000", ("BTC", "0.5"))?;
    stale.now = at_nanos(300_000_000_001)?;
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&stale)).as_deref(),
        Some("hl_catalog_stale")
    );
    let mut future = plan_input(&catalog, "1000", ("BTC", "0.5"))?;
    future.now = at_nanos(-1)?;
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&future)).as_deref(),
        Some("hl_catalog_timestamp_in_future")
    );
    let mut wrong_env = plan_input(&catalog, "1000", ("BTC", "0.5"))?;
    wrong_env.env = HlEnv::Mainnet;
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&wrong_env)).as_deref(),
        Some("hl_catalog_env_mismatch")
    );
    let mut wrong_origin = plan_input(&catalog, "1000", ("BTC", "0.5"))?;
    wrong_origin.expected_origin = ORIGIN_OTHER.to_owned();
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&wrong_origin)).as_deref(),
        Some("hl_catalog_origin_mismatch")
    );
    let unknown = plan_input(&catalog, "1000", ("PEPE", "0.5"))?;
    assert_eq!(
        hl_plan_rebalance_orders(&unknown).err().map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );
    Ok(())
}

#[test]
fn duplicate_asset_index_cannot_become_a_catalog() -> TestResult {
    // BTC and ETH both claiming asset_index 0 (single injected fault on the ETH row).
    let mut snap = hl_parse_meta_and_asset_ctxs(HlEnv::Testnet, &meta_fixture(), at_nanos(0)?)?;
    let eth = snap.entries.get_mut(1).ok_or("missing ETH row")?;
    eth.spec.asset_index = 0;
    assert_eq!(
        reason_of(HlPerpCatalog::from_adapter_universe(ORIGIN, &snap)).as_deref(),
        Some("hl_catalog_ordinal_mismatch")
    );
    Ok(())
}

#[test]
fn delisted_row_keeps_original_indices_but_is_never_resolved_or_planned() -> TestResult {
    let mut raw = meta_fixture();
    let eth_row = raw.pointer_mut("/0/universe/1").ok_or("no row")?;
    eth_row["isDelisted"] = json!(true);
    let snap = hl_parse_meta_and_asset_ctxs(HlEnv::Testnet, &raw, at_nanos(0)?)?;
    let indices: Vec<u32> = snap.entries.iter().map(|e| e.spec.asset_index).collect();
    assert_eq!(indices, [0, 1, 2, 3, 4, 5]);
    let delisted: Vec<bool> = snap.entries.iter().map(|e| e.is_delisted).collect();
    assert_eq!(delisted, [false, true, false, false, false, false]);
    let catalog = catalog_from(&raw)?;
    assert_eq!(catalog.resolve_verified("SOL")?.asset_index, 2);
    assert_eq!(catalog.resolve_verified("XRP")?.asset_index, 5);
    assert!(catalog.is_delisted("ETH")?);
    assert!(!catalog.is_delisted("BTC")?);
    assert_eq!(
        reason_of(catalog.resolve_verified("ETH")).as_deref(),
        Some("hl_catalog_delisted_coin")
    );
    let eth_plan = plan_input(&catalog, "1000", ("ETH", "0.5"))?;
    assert_eq!(
        reason_of(hl_plan_rebalance_orders(&eth_plan)).as_deref(),
        Some("hl_catalog_delisted_coin")
    );
    let btc_plan = hl_plan_rebalance_orders(&plan_input(&catalog, "1000", ("BTC", "0.5"))?)?;
    assert_eq!(btc_plan.orders.len(), 1);

    let mut malformed = meta_fixture();
    let bad_row = malformed.pointer_mut("/0/universe/1").ok_or("no row")?;
    bad_row["isDelisted"] = json!("yes");
    assert!(hl_parse_meta_and_asset_ctxs(HlEnv::Testnet, &malformed, at_nanos(0)?).is_err());
    Ok(())
}

#[test]
fn delisted_coin_rejects_orders_but_stays_cancellable() -> TestResult {
    let mut raw = meta_fixture();
    raw.pointer_mut("/0/universe/1").ok_or("no row")?["isDelisted"] = json!(true);
    let catalog = catalog_from(&raw)?;
    let eth = catalog.resolve_coin("ETH")?.clone();
    assert_eq!(
        reason_of(catalog.verify_order_spec("ETH", &eth)).as_deref(),
        Some("hl_catalog_delisted_coin")
    );
    assert_eq!(catalog.verify_cancel_target("ETH", "ETH", 1)?.coin, "ETH");
    let btc = catalog.resolve_coin("BTC")?.clone();
    assert_eq!(catalog.verify_order_spec("BTC", &btc)?.asset_index, 0);
    Ok(())
}

#[test]
fn catalog_expiry_is_an_exact_instant_not_whole_seconds() -> TestResult {
    let catalog = catalog_from(&meta_fixture())?;
    let check = |nanos: i128| -> TestResult<Option<String>> {
        let now = at_nanos(nanos)?;
        let res = catalog.verify_fresh_for_origin(HlEnv::Testnet, ORIGIN, now);
        Ok(reason_of(res))
    };
    let limit: i128 = 300_000_000_000;
    assert_eq!(check(limit)?, None, "exactly max age is still fresh");
    assert_eq!(check(limit + 1)?.as_deref(), Some("hl_catalog_stale"));
    assert_eq!(
        check(300_999_000_000)?.as_deref(),
        Some("hl_catalog_stale"),
        "300.999s must not be truncated to 300s"
    );
    assert_eq!(check(0)?, None);
    let future = check(-1)?;
    assert_eq!(future.as_deref(), Some("hl_catalog_timestamp_in_future"));
    Ok(())
}
