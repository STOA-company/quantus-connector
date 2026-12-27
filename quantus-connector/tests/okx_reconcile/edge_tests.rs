//! OKX reconcile edge cases: size units, sides, duplicate keys, `[]` vs `null`, and conservation.
use qb_types::Observed;
use quantus_connector::{
    Broker, BrokerConfig, Mode, OkxConfig, OkxOrderLookup, OkxReconcileTarget, Product,
    ReconcileStatus, Scope,
};

use crate::{
    binding_tests::seed_accepted,
    ledger::{deadline, fixed_clock, runtime, ReconcileLedger, TestResult},
    server::{json_ok, MockOkxReconcileServer, MockReply},
    tests::{api_auth, fill_item, swap_scope},
};

const EMPTY: &str = r#"{"code":"0","msg":"","data":[]}"#;
const ACCEPTED: &str =
    r#"{"code":"0","msg":"","data":[{"ordId":"o1","clOrdId":"cl1","sCode":"0","sMsg":""}]}"#;

fn order(state: &str, filled: &str, extra: &str) -> String {
    format!(
        r#"{{"code":"0","msg":"","data":[{{"ordId":"o1","clOrdId":"cl1","instId":"BTC-USDT-SWAP","state":"{state}","sz":"5","accFillSz":"{filled}","avgPx":""{extra}}}]}}"#
    )
}

fn fill(trade: &str, size: &str) -> String {
    fill_item("BTC-USDT-SWAP", "o1", "cl1", trade, trade, size, "50000")
}

fn page(rows: &[String]) -> String {
    format!(r#"{{"code":"0","msg":"","data":[{}]}}"#, rows.join(","))
}

/// `Ok((filled, cancelled, open, closed))` or the refusal reason.
type Outcome = Result<(&'static str, &'static str, &'static str, bool), &'static str>;

fn reconcile(replies: &[String], want: Outcome) -> TestResult {
    let mut queue: Vec<MockReply> = vec![json_ok(ACCEPTED)];
    queue.extend(replies.iter().cloned().map(json_ok));
    let server = MockOkxReconcileServer::start(queue)?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let (rt, ledger, clock) = (runtime()?, ReconcileLedger::new(), fixed_clock()?);
    let scope = swap_scope("acct-279b", Mode::Demo);
    let key = seed_accepted(&rt, &server.origin, &ledger, &scope, 1, "cl1")?;
    let target = OkxReconcileTarget::new(key.clone(), "BTC-USDT-SWAP");
    let seen =
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?;
    let got = match &seen {
        Observed::Known(snap) => Ok((
            snap.cumulative_filled.value(),
            snap.confirmed_cancelled.value(),
            snap.open_remaining.value(),
            snap.status == ReconcileStatus::Closed,
        )),
        Observed::Unknown { reason } => Err(reason.clone()),
    };
    let want = want
        .map(|(f, c, o, closed)| (f.to_owned(), c.to_owned(), o.to_owned(), closed))
        .map_err(str::to_owned);
    assert_eq!(got, want, "{replies:?}");
    let saved = ledger.snapshot(&key).and_then(|rec| rec.reconciled);
    assert_eq!(saved.is_some(), want.is_ok());
    drop(server.finish()?);
    Ok(())
}

#[test]
fn partial_fill_then_cancel_conserves_and_duplicate_trade_counts_once() -> TestResult {
    let rows = [fill("t2", "1.5"), fill("t1", "0.5"), fill("t2", "1.5")];
    reconcile(
        &[order("canceled", "2", ""), page(&rows), EMPTY.to_owned()],
        Ok(("2", "3", "0", true)),
    )?;
    reconcile(
        &[order("mmp_canceled", "0", ""), EMPTY.to_owned()],
        Ok(("0", "5", "0", true)),
    )?;
    let clash = [fill("t1", "1"), fill("t1", "2")];
    reconcile(
        &[order("canceled", "2", ""), page(&clash), EMPTY.to_owned()],
        Err("okx_reconcile_conflicting_duplicate_fill"),
    )?;
    reconcile(
        &[
            order("canceled", "2", ""),
            page(&rows[1..2]),
            EMPTY.to_owned(),
        ],
        Err("okx_reconcile_fills_mismatch_acc_fill"),
    )
}

#[test]
fn contradictory_states_sides_and_shapes_are_unknown_and_never_saved() -> TestResult {
    let null = r#"{"code":"0","msg":"","data":null}"#.to_owned();
    reconcile(
        &[order("partially_filled", "0", ""), EMPTY.to_owned()],
        Err("okx_reconcile_partial_state_zero_fills"),
    )?;
    reconcile(
        &[order("filled", "6", "")],
        Err("okx_order_acc_fill_exceeds_sz"),
    )?;
    reconcile(
        &[
            order("canceled", "0", r#","side":"sell""#),
            EMPTY.to_owned(),
        ],
        Err("okx_reconcile_side_mismatch"),
    )?;
    let sold = fill("t1", "2").replace(r#""tradeId""#, r#""side":"sell","tradeId""#);
    reconcile(
        &[
            order("canceled", "2", r#","side":"buy""#),
            page(&[sold]),
            EMPTY.to_owned(),
        ],
        Err("okx_reconcile_fill_side_mismatch"),
    )?;
    reconcile(std::slice::from_ref(&null), Err("okx_missing_data"))?;
    reconcile(&[order("canceled", "0", ""), null], Err("okx_missing_data"))?;
    reconcile(
        &[order("canceled", "0", r#","accFillSz":"0""#)],
        Err("invalid_okx_json"),
    )
}

/// 10 USDT of BTC: `sz` is USDT, `accFillSz` is BTC. Subtracting them reported 9.9999 cancelled.
#[test]
fn spot_market_buy_size_is_marked_as_quote_currency() -> TestResult {
    let row = |side: &str, target: &str| {
        format!(
            r#"{{"code":"0","msg":"","data":[{{"ordId":"o1","clOrdId":"cl1","instId":"DOGE-USDT","ordType":"market","side":"{side}","state":"filled","sz":"10","accFillSz":"8","avgPx":""{target}}}]}}"#
        )
    };
    let cases = [
        (row("buy", r#","tgtCcy":"quote_ccy""#), Ok(true)),
        (row("buy", ""), Ok(true)),
        (row("buy", r#","tgtCcy":"base_ccy""#), Ok(false)),
        (row("sell", ""), Ok(false)),
        (
            row("buy", r#","tgtCcy":"x""#),
            Err("okx_order_invalid_tgt_ccy"),
        ),
        (row("hold", ""), Err("okx_invalid_side")),
        // 40 DOGE bought with 10 USDT is a normal fill, not an overfill.
        (
            row("buy", "").replace(r#""accFillSz":"8""#, r#""accFillSz":"40""#),
            Ok(true),
        ),
    ];
    let server = MockOkxReconcileServer::start(
        cases
            .iter()
            .map(|(body, _)| json_ok(body.clone()))
            .collect(),
    )?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let (rt, clock) = (runtime()?, fixed_clock()?);
    let scope = Scope {
        product: Product::Spot,
        ..swap_scope("acct-279b", Mode::Demo)
    };
    let lookup = OkxOrderLookup::by_ord_id("DOGE-USDT", "o1");
    for (body, want) in cases {
        let seen = rt.block_on(broker.okx_order_status(&scope, &lookup, &clock, deadline()?))?;
        let got = match seen {
            Observed::Known(snap) => Ok(snap.sz_in_quote_ccy),
            Observed::Unknown { reason } => Err(reason),
        };
        assert_eq!(got, want.map_err(str::to_owned), "{body}");
    }
    drop(server.finish()?);
    Ok(())
}
