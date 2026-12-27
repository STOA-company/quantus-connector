//! Unit tests for the UTA isolated-margin equity helper and the fields it reads.
use qb_types::{time::UtcInstant, Currency, Observed, Qty};
use serde_json::{json, Value};
use time::OffsetDateTime;

use super::bitget_uta_isolated_equity_delta;
use crate::adapters::bitget::{
    errors::BitgetEnvelope,
    read_account_parse::{parse_positions_v2, parse_positions_v3},
    types::BitgetPositionSnapshot,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn now() -> TestResult<UtcInstant> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(1_763_769_600)?,
    )?)
}

fn env(data: Value) -> BitgetEnvelope {
    BitgetEnvelope {
        data,
        request_time_ms: None,
    }
}

fn row(patch: &Value) -> Value {
    let mut base = json!({
        "symbol": "BTCUSDT", "posSide": "long", "total": "1", "marginCoin": "USDT",
        "marginMode": "isolated", "positionBalance": "200.10", "unrealisedPnl": "10.05"
    });
    if let (Some(obj), Some(extra)) = (base.as_object_mut(), patch.as_object()) {
        obj.extend(extra.clone());
    }
    base
}

fn positions(patches: &[Value]) -> TestResult<Vec<BitgetPositionSnapshot>> {
    let rows: Vec<Value> = patches.iter().map(row).collect();
    match parse_positions_v3(&env(json!({ "list": rows })), None, now()?) {
        Observed::Known(list) => Ok(list),
        Observed::Unknown { reason } => Err(reason.into()),
    }
}

fn delta(list: &[BitgetPositionSnapshot]) -> TestResult<Result<String, String>> {
    Ok(
        match bitget_uta_isolated_equity_delta(list, &Currency::new("USDT")?) {
            Observed::Known(money) => {
                assert_eq!(money.currency().as_str(), "USDT");
                Ok(money.amount())
            }
            Observed::Unknown { reason } => Err(reason),
        },
    )
}

#[test]
fn isolated_adds_margin_and_pnl_once_and_crossed_adds_nothing() -> TestResult {
    let crossed = json!({
        "symbol": "ETHUSDT", "marginMode": "crossed", "positionBalance": "80",
        "unrealisedPnl": "-3.02"
    });
    let short = json!({ "posSide": "short", "positionBalance": "0.1", "unrealisedPnl": "0.2" });
    for (patches, want) in [
        (vec![], "0"),
        (vec![json!({})], "210.15"),
        (vec![crossed.clone()], "0"),
        (vec![json!({}), crossed], "210.15"),
        (vec![json!({ "unrealisedPnl": "-35.5" })], "164.6"),
        (vec![json!({ "unrealisedPnl": "-250" })], "-49.9"),
        (vec![json!({}), short], "210.45"),
        (vec![json!({}), json!({ "total": "0" })], "210.15"),
    ] {
        assert_eq!(delta(&positions(&patches)?)?, Ok(want.to_owned()));
    }
    Ok(())
}

#[test]
fn any_unreadable_input_is_unknown_and_never_a_smaller_equity() -> TestResult {
    let blank = "bitget_uta_equity_missing_position_balance";
    let cases = [
        (json!({ "positionBalance": null }), blank),
        (json!({ "positionBalance": "" }), blank),
        (json!({ "positionBalance": "NaN" }), blank),
        (json!({ "positionBalance": "1e3" }), blank),
        (json!({ "positionBalance": "-1" }), blank),
        (
            json!({ "unrealisedPnl": null }),
            "bitget_uta_equity_missing_unrealized_pnl",
        ),
        (
            json!({ "marginMode": null }),
            "bitget_uta_equity_missing_margin_mode",
        ),
        (
            json!({ "marginMode": "portfolio" }),
            "bitget_uta_equity_missing_margin_mode",
        ),
        (
            json!({ "marginCoin": null }),
            "bitget_uta_equity_missing_margin_coin",
        ),
        (
            json!({ "marginCoin": "USDC" }),
            "bitget_uta_equity_currency_mismatch",
        ),
    ];
    for (patch, want) in cases {
        // The position itself stays readable, so exits are never blocked by this field.
        let list = positions(std::slice::from_ref(&patch))?;
        assert_eq!(list.len(), 1, "{patch}");
        assert_eq!(delta(&list)?, Err(want.to_owned()), "{patch}");
    }
    let twice = positions(&[json!({}), json!({})])?;
    assert_eq!(
        delta(&twice)?,
        Err("bitget_uta_equity_duplicate_position".to_owned())
    );
    Ok(())
}

#[test]
fn overflow_rounding_and_forged_snapshots_fail_closed() -> TestResult {
    let max = "79228162514264337593543950335";
    let over = positions(&[json!({ "positionBalance": max, "unrealisedPnl": "1" })])?;
    assert_eq!(delta(&over)?, Err("bitget_uta_equity_overflow".to_owned()));
    let inexact = positions(&[json!({ "positionBalance": max, "unrealisedPnl": "0.0000000001" })])?;
    assert_eq!(
        delta(&inexact)?,
        Err("bitget_uta_equity_overflow".to_owned())
    );
    let mut forged = positions(&[json!({})])?;
    if let Some(first) = forged.first_mut() {
        first.size = Qty::parse("-1")?;
    }
    assert_eq!(
        delta(&forged)?,
        Err("bitget_uta_equity_invalid_size".to_owned())
    );
    Ok(())
}

#[test]
fn classic_v2_isolated_position_is_refused_instead_of_counted_twice() -> TestResult {
    let data = json!([{
        "symbol": "BTCUSDT", "holdSide": "long", "total": "1", "marginCoin": "USDT",
        "marginMode": "isolated", "marginSize": "200", "positionBalance": "200",
        "unrealizedPL": "10"
    }]);
    let Observed::Known(list) = parse_positions_v2(&env(data), false, None, now()?) else {
        return Err("expected classic position".into());
    };
    assert!(list.iter().all(|pos| pos.position_balance.is_none()));
    assert_eq!(
        delta(&list)?,
        Err("bitget_uta_equity_missing_position_balance".to_owned())
    );
    Ok(())
}
