//! Test the 1x exposure cap when resting reduce-only orders consume the position
//! available for a reversal or the exchange clock runs ahead of the local clock.
use std::sync::Arc;

use quantus_connector::{
    hl_order_fingerprint, HlClearinghouseState, HlEnv, HlExposureEvidence, HlExposureTracker,
    HlMarginSummary, HlNewOrderRequest, HlOpenOrder, HlOrderClient, HlPosition, HlReduceOnlyOpenSz,
    Mode, OrderSide,
};
use serde_json::json;

use crate::{
    exposure_harness::{at_secs, filled, order_intent, resting, status, Rig, Snap},
    support::{dec, hl_scope, test_signer, TestResult, NOW_MS},
};

const BUY: OrderSide = OrderSide::Buy;
const SELL: OrderSide = OrderSide::Sell;

fn resting_btc_exit(side: OrderSide, sz: &str, limit_px: &str) -> TestResult<HlOpenOrder> {
    Ok(HlOpenOrder {
        coin: "BTC".to_owned(),
        side,
        limit_px: dec(limit_px)?,
        sz: dec(sz)?,
        orig_sz: Some(dec(sz)?),
        oid: 9_001,
        timestamp_ms: NOW_MS - 10_000,
        cloid: None,
        reduce_only: true,
    })
}

/// Evidence for `coin` from the production constructor: a wallet holding `szi` BTC at 50,000.
fn wallet_read(
    rig: &Rig,
    coin: &str,
    equity: &str,
    szi: &str,
    orders: &[HlOpenOrder],
) -> TestResult<HlExposureEvidence> {
    let ntl = (dec(szi)? * dec("50000")?).abs();
    let state = HlClearinghouseState {
        user_address: rig.acct.trading_user_address().to_owned(),
        margin_summary: HlMarginSummary {
            account_value: dec(equity)?,
            total_ntl_pos: ntl,
            total_raw_usd: dec(equity)?,
            total_margin_used: ntl,
            withdrawable: dec("0")?,
        },
        positions: vec![HlPosition {
            coin: "BTC".to_owned(),
            szi: dec(szi)?,
            entry_px: Some(dec("50000")?),
            position_value: ntl,
            unrealized_pnl: dec("0")?,
            margin_used: ntl,
            liquidation_px: None,
            leverage: 1,
            is_cross: false,
        }],
        observed_at: at_secs(0)?,
        exchange_time_ms: Some(NOW_MS),
    };
    Ok(HlExposureEvidence::from_wallet_reads(
        &rig.acct, coin, orders, &state,
    )?)
}

fn btc_with(
    rig: &Rig,
    side: OrderSide,
    size: &str,
    evidence: &HlExposureEvidence,
) -> TestResult<HlNewOrderRequest> {
    let mut order = rig.btc(side, size, Snap::flat("1"))?;
    order.exposure = evidence.clone();
    Ok(order)
}

fn exit(mut order: HlNewOrderRequest) -> HlNewOrderRequest {
    order.reduce_only = true;
    order.margin_mode = None;
    order
}

/// Flat order seen by us at +1 s in an exchange state `exchange_ms` after `NOW_MS`.
fn at_exchange_ms(mut order: HlNewOrderRequest, exchange_ms: u64) -> HlNewOrderRequest {
    order.exposure.exchange_time_ms = NOW_MS + exchange_ms;
    order
}

#[test]
fn resting_exit_and_reversal_in_one_coin_leave_no_budget_for_another_coin() -> TestResult {
    // At +2 s the exit is not certainly listed yet, at +6 s it is: it must count in both cases.
    for (wallet, at) in [
        ("0xb100000000000000000000000000000000000001", 2),
        ("0xb100000000000000000000000000000000000002", 6),
    ] {
        let rig = Rig::new(wallet, vec![resting(1), resting(2)])?;
        let client = rig.client()?;
        let short = Snap::holding("1000", "500", "-0.01");
        rig.expect_sent(&client, 1, &exit(rig.btc(BUY, "0.01", short)?), 0)?;
        rig.expect_sent(&client, 2, &rig.btc(BUY, "0.02", short.at(at))?, at)?;
        // Exit first, then the reversal: 0.02 BTC long is the whole 1x. Any ETH would exceed it.
        let wallet = Snap::holding("1000", "500", "0").at(at);
        for (leg, size) in [(3, "0.25"), (4, "0.01")] {
            let eth = rig.order("ETH", "2000", SELL, size, wallet)?;
            rig.expect_refused(&client, leg, &eth, at)?;
        }
        assert_eq!(rig.finish()?.len(), 2);
    }
    Ok(())
}

#[test]
fn resting_exit_alone_takes_no_budget_from_another_coin() -> TestResult {
    let rig = Rig::new(
        "0xb100000000000000000000000000000000000003",
        vec![resting(1), resting(2)],
    )?;
    let client = rig.client()?;
    let short = Snap::holding("1000", "500", "-0.01");
    rig.expect_sent(&client, 1, &exit(rig.btc(BUY, "0.01", short)?), 0)?;
    let wallet = Snap::holding("1000", "500", "0").at(6);
    let eth = rig.order("ETH", "2000", SELL, "0.25", wallet)?;
    rig.expect_sent(&client, 2, &eth, 6)?;
    assert_eq!(rig.finish()?.len(), 2);
    Ok(())
}

#[test]
fn exit_that_predates_this_process_counts_against_a_reversal() -> TestResult {
    for (wallet, side, szi) in [
        ("0xb100000000000000000000000000000000000004", BUY, "-0.01"),
        ("0xb100000000000000000000000000000000000005", SELL, "0.01"),
    ] {
        let rig = Rig::new(wallet, vec![resting(1)])?;
        let client = rig.client()?;
        // A stop's far-away limit must not inflate the value of the order under test.
        let orders = [resting_btc_exit(side, "0.01", "60000")?];
        let ev = wallet_read(&rig, "BTC", "500", szi, &orders)?;
        assert_eq!(ev.open_orders_notional_usd, dec("0")?);
        rig.expect_refused(&client, 1, &btc_with(&rig, side, "0.02", &ev)?, 0)?;
        rig.expect_refused(&client, 1, &btc_with(&rig, side, "0.0101", &ev)?, 0)?;
        // Exit first, then 0.01 the other way: exactly 1x.
        rig.expect_sent(&client, 1, &btc_with(&rig, side, "0.01", &ev)?, 0)?;
        assert_eq!(rig.finish()?.len(), 1);
    }
    Ok(())
}

#[test]
fn reversal_without_a_resting_exit_still_nets_the_position() -> TestResult {
    let rig = Rig::new(
        "0xb100000000000000000000000000000000000006",
        vec![resting(1)],
    )?;
    let ev = wallet_read(&rig, "BTC", "500", "-0.01", &[])?;
    rig.expect_sent(&rig.client()?, 1, &btc_with(&rig, BUY, "0.02", &ev)?, 0)?;
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}

#[test]
fn exit_that_predates_this_process_counts_across_coins() -> TestResult {
    let rig = Rig::new(
        "0xb100000000000000000000000000000000000007",
        vec![resting(1)],
    )?;
    let client = rig.client()?;
    let orders = [resting_btc_exit(BUY, "0.01", "50000")?];
    let btc = wallet_read(&rig, "BTC", "1000", "-0.01", &orders)?;
    rig.expect_sent(&client, 1, &btc_with(&rig, BUY, "0.02", &btc)?, 0)?;
    let mut eth = rig.order("ETH", "2000", SELL, "0.25", Snap::flat("1"))?;
    eth.exposure = wallet_read(&rig, "ETH", "1000", "-0.01", &orders)?;
    rig.expect_refused(&client, 2, &eth, 0)?;
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}

#[test]
fn pure_exits_above_the_cap_are_not_blocked_by_other_resting_exits() -> TestResult {
    let rig = Rig::new(
        "0xb100000000000000000000000000000000000008",
        vec![resting(1), resting(2)],
    )?;
    let client = rig.client()?;
    // Equity fell to 400: the 0.01 short is 1.25x gross and already has a resting exit.
    let orders = [resting_btc_exit(BUY, "0.01", "50000")?];
    let ev = wallet_read(&rig, "BTC", "400", "-0.01", &orders)?;
    for leg in [1, 2] {
        rig.expect_sent(&client, leg, &exit(btc_with(&rig, BUY, "0.01", &ev)?), 0)?;
    }
    assert_eq!(rig.finish()?.len(), 2);
    Ok(())
}

#[test]
fn immediate_fill_keeps_its_budget_under_any_accepted_exchange_clock_lead() -> TestResult {
    let rig = Rig::new(
        "0xb100000000000000000000000000000000000009",
        vec![filled(1, "0.01"), filled(2, "0.01")],
    )?;
    let client = rig.client()?;
    let first = at_exchange_ms(rig.btc(BUY, "0.01", Snap::flat("500"))?, 2_000);
    rig.expect_sent(&client, 1, &first, 0)?;
    // With a lead of up to 5 s the fill may carry any exchange time up to +5,000 ms.
    let next = rig.btc(BUY, "0.01", Snap::flat("500").at(1))?;
    for exchange_ms in [1, 2_000, 3_000, 5_000] {
        rig.expect_refused(&client, 2, &at_exchange_ms(next.clone(), exchange_ms), 1)?;
    }
    // Certainly later than the fill: the position was closed elsewhere and the budget is free.
    rig.expect_sent(&client, 2, &at_exchange_ms(next, 5_001), 1)?;
    assert_eq!(rig.finish()?.len(), 2);
    Ok(())
}

#[test]
fn resting_order_counts_on_top_of_listed_ones_until_it_is_certainly_listed() -> TestResult {
    let rig = Rig::new(
        "0xb10000000000000000000000000000000000000a",
        vec![resting(1), resting(2)],
    )?;
    let client = rig.client()?;
    rig.expect_sent(&client, 1, &rig.btc(BUY, "0.01", Snap::flat("1000"))?, 0)?;
    // The snapshot lists 500 USDC of orders. Until +5,000 ms that may be somebody else's order.
    let mut eth = rig.order("ETH", "2000", BUY, "0.1", Snap::flat("1000").at(1))?;
    eth.exposure.open_orders_notional_usd = dec("500")?;
    for exchange_ms in [2_000, 5_000] {
        rig.expect_refused(&client, 2, &at_exchange_ms(eth.clone(), exchange_ms), 1)?;
    }
    rig.expect_sent(&client, 2, &at_exchange_ms(eth, 5_001), 1)?;
    assert_eq!(rig.finish()?.len(), 2);
    Ok(())
}

#[test]
fn order_restored_by_reconciliation_respects_the_clock_lead_too() -> TestResult {
    let rig = Rig::new(
        "0xb10000000000000000000000000000000000000b",
        vec![
            resting(1),
            status(1, BUY, 1, ("0.01", "0.01"), "open")?,
            json!([]),
            resting(2),
        ],
    )?;
    // The previous process had its own memory; this one learns of the order at +2 s.
    let old = HlOrderClient::new(
        rig.config()
            .with_exposure_tracker(Arc::new(HlExposureTracker::new())),
        test_signer(false)?,
    )?;
    let first = rig.btc(BUY, "0.01", Snap::flat("1000"))?;
    rig.expect_sent(&old, 1, &first, 0)?;
    rig.reconcile(1, &first, 2)?;

    let client = rig.client()?;
    let mut eth = rig.order("ETH", "2000", BUY, "0.1", Snap::flat("1000").at(3))?;
    eth.exposure.open_orders_notional_usd = dec("500")?;
    for exchange_ms in [4_000, 7_000] {
        rig.expect_refused(&client, 2, &at_exchange_ms(eth.clone(), exchange_ms), 3)?;
    }
    rig.expect_sent(&client, 2, &at_exchange_ms(eth, 7_001), 3)?;
    assert_eq!(rig.finish()?.len(), 4);
    Ok(())
}

#[test]
fn snapshot_from_before_the_handoff_is_refused_under_any_clock_lead() -> TestResult {
    let rig = Rig::new(
        "0xb10000000000000000000000000000000000000c",
        vec![filled(1, "0.01")],
    )?;
    let client = HlOrderClient::new(
        rig.config().with_exposure_owner_since(at_secs(0)?),
        test_signer(false)?,
    )?;
    let order = rig.btc(BUY, "0.01", Snap::flat("500").at(1))?;
    for exchange_ms in [1_000, 3_000, 5_000] {
        let early = at_exchange_ms(order.clone(), exchange_ms);
        let reason = rig.expect_refused(&client, 1, &early, 1)?;
        assert_eq!(reason, "hl_exposure_predates_writer_ownership");
    }
    rig.expect_sent(&client, 1, &at_exchange_ms(order, 5_001), 1)?;
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}

#[test]
fn reduce_only_evidence_is_validated_and_bound_to_the_approval() -> TestResult {
    let rig = Rig::new("0xb10000000000000000000000000000000000000d", vec![])?;
    let client = rig.client()?;
    let base = rig.btc(BUY, "0.01", Snap::flat("1000"))?;
    let with = |coin: &str, buy: &str, sell: &str| -> TestResult<HlNewOrderRequest> {
        let mut order = base.clone();
        let sz = HlReduceOnlyOpenSz {
            buy: dec(buy)?,
            sell: dec(sell)?,
        };
        order
            .exposure
            .reduce_only_open_sz
            .insert(coin.to_owned(), sz);
        Ok(order)
    };
    for bad in [
        with("btc", "0.01", "0")?,
        with("BTC", "-0.01", "0")?,
        with("ETH", "0", "-0.01")?,
    ] {
        rig.expect_refused(&client, 1, &bad, 0)?;
    }

    let scope = hl_scope(Mode::Demo);
    let mut seen = Vec::new();
    for order in [
        base.clone(),
        with("BTC", "0.01", "0")?,
        with("BTC", "0", "0.01")?,
        with("ETH", "0.01", "0")?,
    ] {
        let intent = order_intent(1, &order);
        let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, &rig.acct, &intent, &order, None)?;
        assert!(!seen.contains(&fp), "{:?}", order.exposure);
        seen.push(fp);
    }

    // A size that cannot be bounded makes the whole read unusable instead of vanishing.
    for reduce_only in [true, false] {
        let mut row = resting_btc_exit(BUY, "0", "50000")?;
        row.reduce_only = reduce_only;
        assert!(wallet_read(&rig, "BTC", "500", "-0.01", &[row]).is_err());
    }
    rig.finish()?;
    Ok(())
}
