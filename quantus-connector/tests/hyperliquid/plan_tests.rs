//! Pure planner and nonce tests: no network, no signer I/O, nothing is submitted.
use std::{collections::BTreeMap, sync::Arc};

use quantus_connector::{
    hl_plan_rebalance_orders, hl_reference_specs, hl_validate_perp_price, hl_validate_size,
    HlCoinPriceRef, HlEnv, HlErrorKind, HlGrouping, HlMarginMode, HlNoncePool, HlOrderTypeSpec,
    HlOrderWire, HlPerpCatalog, HlPlanInput, HlPlanReport, HlTargetWeight, HlTimeInForce,
    OrderSide, HL_DEFAULT_COINS,
};
use rust_decimal::Decimal;
use tokio::runtime::Builder;

use crate::{
    mock_server::{MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, instant_at, now_instant, sample_meta_and_ctxs_fixture, test_clock,
        TestResult, NOW_SECS, TEST_USER_ADDR, TEST_VAULT_ADDR,
    },
};

/// Genuine sealed catalog fetched (through the mock `/info` origin) from the real-shape fixture.
pub(crate) fn sample_catalog() -> TestResult<HlPerpCatalog> {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &test_clock()?)?;
    server.finish()?;
    Ok(catalog)
}

fn sample_prices() -> TestResult<BTreeMap<String, HlCoinPriceRef>> {
    let quotes = [
        ("BTC", "47624.5", "47625.5"),
        ("ETH", "2539.8", "2540.2"),
        ("SOL", "142.45", "142.55"),
        ("BNB", "580.2", "580.4"),
        ("DOGE", "0.1424", "0.1425"),
        ("XRP", "1.1245", "1.1255"),
    ];
    let mut map = BTreeMap::new();
    for (coin, bid, ask) in quotes {
        map.insert(
            coin.to_owned(),
            HlCoinPriceRef {
                bid: dec(bid)?,
                ask: dec(ask)?,
            },
        );
    }
    Ok(map)
}

pub(crate) fn weights(rows: &[(&str, &str)]) -> TestResult<Vec<HlTargetWeight>> {
    rows.iter()
        .map(|(coin, w)| -> TestResult<HlTargetWeight> {
            Ok(HlTargetWeight {
                coin: (*coin).to_owned(),
                target_weight: dec(w)?,
            })
        })
        .collect()
}

pub(crate) fn input<'a>(
    catalog: &'a HlPerpCatalog,
    equity: &str,
    positions: BTreeMap<String, Decimal>,
    targets: Vec<HlTargetWeight>,
) -> TestResult<HlPlanInput<'a>> {
    Ok(HlPlanInput {
        env: HlEnv::Testnet,
        account_id: "acct-hl-01".to_owned(),
        equity_usd: dec(equity)?,
        max_gross_leverage: Decimal::ONE,
        margin_mode: HlMarginMode::Isolated,
        slippage_bps: Some(50),
        open_orders_notional_usd: Decimal::ZERO,
        observed_at: now_instant()?,
        attach_builder: true,
        catalog,
        expected_origin: catalog.source_origin().to_owned(),
        now: now_instant()?,
        prices: sample_prices()?,
        current_positions: positions,
        targets,
    })
}

pub(crate) fn sample_plan() -> TestResult<HlPlanReport> {
    let specs = hl_reference_specs();
    assert_eq!(specs.len(), HL_DEFAULT_COINS.len());
    let mut current = BTreeMap::new();
    current.insert("DOGE".to_owned(), dec("40")?);
    let targets = weights(&[
        ("BTC", "0.22"),
        ("ETH", "-0.15"),
        ("SOL", "0.18"),
        ("BNB", "0.12"),
        ("DOGE", "0"),
        ("XRP", "-0.10"),
    ])?;
    let catalog = sample_catalog()?;
    Ok(hl_plan_rebalance_orders(&input(
        &catalog, "10000", current, targets,
    )?)?)
}

#[test]
fn six_symbol_rebalance_plans_reductions_first_with_inward_rounded_ioc_legs() -> TestResult {
    let plan = sample_plan()?;
    assert_eq!(plan.target_gross_leverage, dec("0.77")?);
    assert!(!plan.requires_confirmed_reductions_before_increases);
    assert_eq!(plan.orders.len(), 6);
    assert!(plan.skipped.is_empty());
    let first = plan.orders.first().ok_or("missing first order")?;
    assert_eq!(first.spec.coin, "DOGE");
    assert_eq!(first.side, OrderSide::Sell);
    assert!(first.reduce_only);
    assert_eq!(first.size, dec("40")?);

    let prices = sample_prices()?;
    let slip = dec("0.005")?;
    for ord in &plan.orders {
        let quote = prices.get(&ord.spec.coin).ok_or("missing quote")?;
        assert_eq!(
            ord.order_type,
            HlOrderTypeSpec::Limit {
                tif: HlTimeInForce::Ioc
            }
        );
        assert_eq!(ord.grouping, HlGrouping::Na);
        assert_eq!(ord.env, HlEnv::Testnet);
        let _ = hl_validate_size(ord.size, ord.spec.sz_decimals)?;
        let _ = hl_validate_perp_price(ord.limit_px, ord.spec.sz_decimals)?;
        // Rounded inward: never crosses the slippage-capped price in the unfavorable direction.
        match ord.side {
            OrderSide::Buy => assert!(ord.limit_px <= quote.ask * (Decimal::ONE + slip)),
            OrderSide::Sell => assert!(ord.limit_px >= quote.bid * (Decimal::ONE - slip)),
        }
        // Planner output must be directly expressible as a signable wire entry (pure, unsent).
        let wire = HlOrderWire::build(
            ord.spec.asset_index,
            ord.side == OrderSide::Buy,
            ord.limit_px,
            ord.size,
            ord.reduce_only,
            ord.order_type,
            None,
        )?;
        wire.validate()?;
    }
    Ok(())
}

#[test]
fn planner_rejects_excess_gross_leverage_and_skips_sub_min_notional() -> TestResult {
    let catalog = sample_catalog()?;
    let over = input(
        &catalog,
        "10000",
        BTreeMap::new(),
        weights(&[("BTC", "0.60"), ("ETH", "-0.50")])?,
    )?;
    assert_eq!(
        hl_plan_rebalance_orders(&over).err().map(|e| e.kind),
        Some(HlErrorKind::LeverageLimitExceeded)
    );

    let tiny = input(
        &catalog,
        "500",
        BTreeMap::new(),
        weights(&[("BTC", "0.01")])?,
    )?;
    let rep = hl_plan_rebalance_orders(&tiny)?;
    assert!(rep.orders.is_empty());
    assert_eq!(rep.skipped.len(), 1);
    assert_eq!(
        rep.skipped.first().map(|s| s.reason.as_str()),
        Some("hl_notional_below_10_usd")
    );
    Ok(())
}

#[test]
fn planner_defers_increases_until_reductions_confirmed() -> TestResult {
    let mut cur = BTreeMap::new();
    cur.insert("ETH".to_owned(), dec("0.5")?);
    let catalog = sample_catalog()?;
    let mut inp = input(
        &catalog,
        "1000",
        cur,
        weights(&[("BTC", "1"), ("ETH", "0")])?,
    )?;
    inp.prices.insert(
        "BTC".to_owned(),
        HlCoinPriceRef {
            bid: dec("50000")?,
            ask: dec("50000")?,
        },
    );
    inp.prices.insert(
        "ETH".to_owned(),
        HlCoinPriceRef {
            bid: dec("2000")?,
            ask: dec("2000")?,
        },
    );
    let plan = hl_plan_rebalance_orders(&inp)?;
    assert!(plan.requires_confirmed_reductions_before_increases);
    assert_eq!(plan.orders.len(), 1);
    let first_ord = plan.orders.first().ok_or("missing ETH order")?;
    assert_eq!(first_ord.spec.coin, "ETH");
    assert!(first_ord.reduce_only);
    assert_eq!(plan.skipped.len(), 1);
    let first_skip = plan.skipped.first().ok_or("missing BTC skipped")?;
    assert_eq!(first_skip.coin, "BTC");
    assert_eq!(first_skip.reason, "hl_plan_awaiting_confirmed_reduction");
    Ok(())
}

#[test]
fn planner_rejects_duplicate_targets_and_point_specific_bad_inputs() -> TestResult {
    let catalog = sample_catalog()?;
    let dup = input(
        &catalog,
        "10000",
        BTreeMap::new(),
        weights(&[("BTC", "0.5"), ("BTC-PERP", "0.5")])?,
    )?;
    assert_eq!(
        hl_plan_rebalance_orders(&dup).err().map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    let mut non_positive_equity = input(
        &catalog,
        "10000",
        BTreeMap::new(),
        weights(&[("BTC", "0.1")])?,
    )?;
    non_positive_equity.equity_usd = Decimal::ZERO;
    assert_eq!(
        hl_plan_rebalance_orders(&non_positive_equity)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    let mut crossed_quote = input(
        &catalog,
        "10000",
        BTreeMap::new(),
        weights(&[("BTC", "0.1")])?,
    )?;
    crossed_quote.prices.insert(
        "BTC".to_owned(),
        HlCoinPriceRef {
            bid: dec("47626")?,
            ask: dec("47625")?,
        },
    );
    assert_eq!(
        hl_plan_rebalance_orders(&crossed_quote)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    // A coin the sealed catalog does not list can never be planned.
    let missing_spec = input(
        &catalog,
        "10000",
        BTreeMap::new(),
        weights(&[("PEPE", "0.1")])?,
    )?;
    assert_eq!(
        hl_plan_rebalance_orders(&missing_spec)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    let mut too_much_slippage = input(
        &catalog,
        "10000",
        BTreeMap::new(),
        weights(&[("BTC", "0.1")])?,
    )?;
    too_much_slippage.slippage_bps = Some(1_001);
    assert_eq!(
        hl_plan_rebalance_orders(&too_much_slippage)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    let flat = hl_plan_rebalance_orders(&input(
        &catalog,
        "10000",
        BTreeMap::new(),
        weights(&[("BTC", "0")])?,
    )?)?;
    assert!(flat.orders.is_empty() && flat.skipped.is_empty());
    Ok(())
}

#[test]
fn planner_enforces_one_x_isolated_cap_and_fresh_origin_bound_catalog() -> TestResult {
    let catalog = sample_catalog()?;
    // Review counterexample: equity 1,000, BTC 50,000, target 1.2, zero slippage, cap 2.
    let mut counter = input(
        &catalog,
        "1000",
        BTreeMap::new(),
        weights(&[("BTC", "1.2")])?,
    )?;
    counter.slippage_bps = Some(0);
    counter.prices.insert(
        "BTC".to_owned(),
        HlCoinPriceRef {
            bid: dec("50000")?,
            ask: dec("50000")?,
        },
    );
    counter.max_gross_leverage = dec("2")?;
    assert_eq!(
        hl_plan_rebalance_orders(&counter).err().map(|e| e.reason),
        Some("hl_plan_max_leverage_above_1x".to_owned())
    );

    let mut cross = input(
        &catalog,
        "1000",
        BTreeMap::new(),
        weights(&[("BTC", "0.5")])?,
    )?;
    cross.margin_mode = HlMarginMode::Cross;
    assert_eq!(
        hl_plan_rebalance_orders(&cross).err().map(|e| e.reason),
        Some("hl_plan_margin_mode_not_isolated".to_owned())
    );

    let mut foreign = input(
        &catalog,
        "1000",
        BTreeMap::new(),
        weights(&[("BTC", "0.5")])?,
    )?;
    foreign.expected_origin = "https://api.hyperliquid-testnet.xyz".to_owned();
    assert_eq!(
        hl_plan_rebalance_orders(&foreign).err().map(|e| e.reason),
        Some("hl_catalog_origin_mismatch".to_owned())
    );

    let mut stale = input(
        &catalog,
        "1000",
        BTreeMap::new(),
        weights(&[("BTC", "0.5")])?,
    )?;
    stale.now = instant_at(NOW_SECS + 301)?;
    assert_eq!(
        hl_plan_rebalance_orders(&stale).err().map(|e| e.reason),
        Some("hl_catalog_stale".to_owned())
    );

    let mut wrong_env = input(
        &catalog,
        "1000",
        BTreeMap::new(),
        weights(&[("BTC", "0.5")])?,
    )?;
    wrong_env.env = HlEnv::Mainnet;
    assert_eq!(
        hl_plan_rebalance_orders(&wrong_env).err().map(|e| e.reason),
        Some("hl_catalog_env_mismatch".to_owned())
    );
    Ok(())
}

#[test]
fn shared_signer_nonce_pool_is_strictly_monotonic_across_independent_holders() -> TestResult {
    let lower = "0x14791697260e4c9a71f18484c9f997b308e59325";
    let mixed = "0x14791697260E4C9A71F18484C9F997B308E59325";
    let a = HlNoncePool::shared_for_signer(HlEnv::Testnet, lower)?;
    let b = HlNoncePool::shared_for_signer(HlEnv::Testnet, mixed)?;
    assert!(Arc::ptr_eq(&a, &b), "same signer must share one allocator");
    let other_env = HlNoncePool::shared_for_signer(HlEnv::Mainnet, lower)?;
    assert!(!Arc::ptr_eq(&a, &other_env));
    let other_signer = HlNoncePool::shared_for_signer(HlEnv::Testnet, TEST_VAULT_ADDR)?;
    assert!(!Arc::ptr_eq(&a, &other_signer));

    let n1 = a.next_nonce_for_env(HlEnv::Testnet, lower, 1_763_769_600_000)?;
    // Same millisecond and a regressing clock must still increase.
    let n2 = b.next_nonce_for_env(HlEnv::Testnet, mixed, 1_763_769_600_000)?;
    let n3 = a.next_nonce_for_env(HlEnv::Testnet, lower, 1_763_769_599_000)?;
    assert!(n1 < n2 && n2 < n3);
    assert_eq!(b.last_nonce_for_env(HlEnv::Testnet, lower)?, Some(n3));
    Ok(())
}

#[test]
fn nonce_pool_seed_floor_zero_clock_and_bad_address_fail_closed() -> TestResult {
    let pool = HlNoncePool::new();
    pool.seed_floor_for_env(HlEnv::Testnet, TEST_USER_ADDR, 2_000)?;
    assert_eq!(
        pool.next_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR, 1_000)?,
        2_001
    );
    // Seeding a lower floor never moves the high-water mark backwards.
    pool.seed_floor_for_env(HlEnv::Testnet, TEST_USER_ADDR, 10)?;
    assert_eq!(
        pool.last_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR)?,
        Some(2_001)
    );
    assert_eq!(
        pool.next_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR, 0)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::ClockFailure)
    );
    assert_eq!(
        pool.next_nonce_for_env(HlEnv::Testnet, "0x1234", 5)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidAddress)
    );
    Ok(())
}
