//! Pure `/info` parser tests (no network): each failure is injected at exactly one point of a
//! real-shape Hyperliquid response.
use quantus_connector::{
    hl_parse_l2_book, hl_parse_meta_and_asset_ctxs, hl_parse_order_status, hl_parse_user_fills,
    HlEnv, HlOrderLookup, HlOrderStatusState,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::support::{dec, now_instant, sample_meta_and_ctxs_fixture, TestResult};

const CLOID_A: &str = "0x00000000000000000000000000000002";
const CLOID_B: &str = "0x00000000000000000000000000000003";

fn rename_eth(name: &str) -> TestResult<Value> {
    let mut body = sample_meta_and_ctxs_fixture();
    let eth_row = body.pointer_mut("/0/universe/1").ok_or("no ETH row")?;
    eth_row["name"] = json!(name);
    Ok(body)
}

#[test]
fn duplicate_coin_names_in_meta_are_rejected_after_normalization() -> TestResult {
    let at = now_instant()?;
    let base = hl_parse_meta_and_asset_ctxs(HlEnv::Testnet, &sample_meta_and_ctxs_fixture(), at);
    assert!(base.is_ok());
    // Review counterexample: ETH row renamed BTC (two different prices for "BTC").
    for dup_name in ["BTC", " btc ", "BTC-PERP", "btc_perp"] {
        let body = rename_eth(dup_name)?;
        let res = hl_parse_meta_and_asset_ctxs(HlEnv::Testnet, &body, at);
        let err = res.err().ok_or("duplicate coin must be rejected")?;
        assert_eq!(err.reason, "hl_meta_duplicate_coin", "name {dup_name:?}");
    }
    Ok(())
}

fn fill_row() -> Value {
    json!({
        "coin": "BTC", "px": "47625.5", "sz": "0.05", "side": "B",
        "time": 1_763_769_600_500_u64, "oid": 9002, "tid": 777_001,
        "fee": "0.083344", "feeToken": "USDC", "crossed": true,
        "closedPnl": "0", "hash": "0xabc123"
    })
}

fn remove_keys(mut row: Value, keys: &[&str]) -> TestResult<Value> {
    let obj = row.as_object_mut().ok_or("fill row is an object")?;
    for key in keys {
        drop(obj.remove(*key));
    }
    Ok(row)
}

#[test]
fn missing_fee_token_and_closed_pnl_stay_missing_but_real_values_are_kept() -> TestResult {
    let present = hl_parse_user_fills(&json!([fill_row()]))?;
    let first = present.first().ok_or("missing fill")?;
    assert_eq!(first.fee_token.as_deref(), Some("USDC"));
    assert_eq!(first.closed_pnl, Some(Decimal::ZERO));

    let trimmed = remove_keys(fill_row(), &["feeToken", "closedPnl"])?;
    let absent = hl_parse_user_fills(&json!([trimmed]))?;
    let first = absent.first().ok_or("missing fill")?;
    assert_eq!(first.fee_token, None);
    assert_eq!(first.closed_pnl, None);

    let mut real_loss = fill_row();
    if let Some(m) = real_loss.as_object_mut() {
        m.insert("closedPnl".to_owned(), json!("-12.5"));
    }
    if let Some(m) = real_loss.as_object_mut() {
        m.insert("feeToken".to_owned(), json!(" usdc "));
    }
    let rows = hl_parse_user_fills(&json!([real_loss]))?;
    let first = rows.first().ok_or("missing fill")?;
    assert_eq!(first.closed_pnl, Some(dec("-12.5")?));
    assert_eq!(first.fee_token.as_deref(), Some("USDC"));
    Ok(())
}

#[test]
fn present_but_malformed_fee_token_or_closed_pnl_still_errors() -> TestResult {
    for (key, bad) in [
        ("feeToken", json!(5)),
        ("feeToken", json!("")),
        ("closedPnl", json!("abc")),
        ("closedPnl", json!("")),
        ("closedPnl", json!(7)),
    ] {
        let mut row = fill_row();
        if let Some(m) = row.as_object_mut() {
            m.insert(key.to_owned(), bad.clone());
        }
        assert!(
            hl_parse_user_fills(&json!([row])).is_err(),
            "{key}={bad} must be rejected"
        );
    }
    Ok(())
}

fn order_reply(oid: u64, cloid: Option<&str>, status: &str) -> Value {
    let mut inner = json!({
        "coin": "BTC", "side": "B", "limitPx": "47625.5", "sz": "0",
        "origSz": "0.05", "oid": oid, "timestamp": 1_763_769_600_000_u64
    });
    if let Some(c) = cloid {
        if let Some(m) = inner.as_object_mut() {
            m.insert("cloid".to_owned(), json!(c));
        }
    }
    json!({
        "status": "order",
        "order": { "order": inner, "status": status, "statusTimestamp": 1_763_769_600_500_u64 }
    })
}

fn parse_status(
    raw: &Value,
    want: &HlOrderLookup,
) -> TestResult<Result<quantus_connector::HlOrderStatusSnapshot, String>> {
    Ok(hl_parse_order_status(raw, now_instant()?, want).map_err(|e| e.reason))
}

#[test]
fn order_status_must_echo_the_requested_oid() -> TestResult {
    let want = HlOrderLookup::Oid(9002);
    let ok = parse_status(&order_reply(9002, Some(CLOID_A), "filled"), &want)??;
    assert_eq!(ok.state, HlOrderStatusState::Filled);
    assert_eq!(ok.oid, Some(9002));
    // Requested 9002 but the reply describes order 9003.
    assert_eq!(
        parse_status(&order_reply(9003, Some(CLOID_A), "filled"), &want)?.err(),
        Some("hl_order_status_identity_mismatch".to_owned())
    );
    // A reply that carries no oid cannot be tied to the request.
    let mut no_oid = order_reply(9002, Some(CLOID_A), "filled");
    let inner = no_oid
        .pointer_mut("/order/order")
        .and_then(Value::as_object_mut)
        .ok_or("no inner")?;
    drop(inner.remove("oid"));
    assert_eq!(
        parse_status(&no_oid, &want)?.err(),
        Some("hl_order_status_identity_mismatch".to_owned())
    );
    Ok(())
}

#[test]
fn order_status_must_echo_the_requested_cloid() -> TestResult {
    let want = HlOrderLookup::Cloid(CLOID_A.to_owned());
    let ok = parse_status(&order_reply(9002, Some(CLOID_A), "open"), &want)??;
    assert_eq!(ok.state, HlOrderStatusState::Open);
    assert_eq!(ok.cloid.as_deref(), Some(CLOID_A));
    assert_eq!(
        parse_status(&order_reply(9002, Some(CLOID_B), "filled"), &want)?.err(),
        Some("hl_order_status_identity_mismatch".to_owned())
    );
    assert_eq!(
        parse_status(&order_reply(9002, None, "filled"), &want)?.err(),
        Some("hl_order_status_identity_mismatch".to_owned())
    );
    Ok(())
}

#[test]
fn unknown_oid_reply_is_accepted_for_either_lookup() -> TestResult {
    let raw = json!({ "status": "unknownOid" });
    for want in [
        HlOrderLookup::Oid(9002),
        HlOrderLookup::Cloid(CLOID_A.to_owned()),
    ] {
        let snap = parse_status(&raw, &want)??;
        assert_eq!(snap.state, HlOrderStatusState::UnknownOid);
        assert_eq!(snap.raw_status, "unknownOid");
    }
    Ok(())
}

#[test]
fn every_official_terminal_status_is_classified_and_raw_text_is_kept() -> TestResult {
    let canceled = [
        "canceled",
        "selfTradeCanceled",
        "siblingFilledCanceled",
        "delistedCanceled",
        "liquidatedCanceled",
        "scheduledCancel",
        "openInterestCapCanceled",
        "positionFlipAtIocCancel",
        "reduceOnlyCanceled",
        "vaultWithdrawalCanceled",
    ];
    let rejected = [
        "rejected",
        "tickRejected",
        "perpMarginRejected",
        "minTradeNtlRejected",
        "badAloPxRejected",
        "iocCancelRejected",
        "reduceOnlyRejected",
        "badTriggerPxRejected",
        "marketOrderNoLiquidityRejected",
        "positionIncreaseAtOpenInterestCapRejected",
        "positionFlipAtOpenInterestCapRejected",
        "tooAggressiveAtOpenInterestCapRejected",
        "openInterestIncreaseRejected",
        "insufficientSpotBalanceRejected",
        "oracleRejected",
    ];
    let want = HlOrderLookup::Oid(9002);
    let mut table: Vec<(&str, HlOrderStatusState)> = Vec::new();
    for s in canceled {
        table.push((s, HlOrderStatusState::Canceled));
    }
    for s in rejected {
        table.push((s, HlOrderStatusState::Rejected));
    }
    table.push(("marginCanceled", HlOrderStatusState::MarginCanceled));
    table.push(("filled", HlOrderStatusState::Filled));
    for (raw_status, expected) in table {
        let snap = parse_status(&order_reply(9002, None, raw_status), &want)??;
        assert_eq!(snap.state, expected, "{raw_status}");
        assert!(snap.state.is_terminal(), "{raw_status} must be terminal");
        assert_eq!(snap.raw_status, raw_status);
    }
    for (raw_status, expected) in [
        ("open", HlOrderStatusState::Open),
        ("triggered", HlOrderStatusState::Triggered),
        ("someFutureStatus", HlOrderStatusState::Other),
    ] {
        let snap = parse_status(&order_reply(9002, None, raw_status), &want)??;
        assert_eq!(snap.state, expected, "{raw_status}");
        assert!(!snap.state.is_terminal(), "{raw_status} is not terminal");
        assert_eq!(snap.raw_status, raw_status);
    }
    Ok(())
}

#[test]
fn l2_mid_price_does_not_panic_when_bid_plus_ask_overflows() -> TestResult {
    let max_px = Decimal::MAX.to_string();
    let raw = json!({
        "coin": "BTC", "time": 1_763_769_600_000_u64,
        "levels": [
            [{ "px": max_px, "sz": "1", "n": 1 }],
            [{ "px": max_px, "sz": "1", "n": 1 }]
        ]
    });
    let book = hl_parse_l2_book(&raw, now_instant()?)?;
    assert_eq!(book.mid_price(), None);
    let normal = json!({
        "coin": "BTC", "time": 1_763_769_600_000_u64,
        "levels": [
            [{ "px": "47624.5", "sz": "1.2", "n": 2 }],
            [{ "px": "47625.5", "sz": "1.5", "n": 3 }]
        ]
    });
    assert_eq!(
        hl_parse_l2_book(&normal, now_instant()?)?.mid_price(),
        Some(dec("47625")?)
    );
    Ok(())
}
