use qb_types::{
    time::{FixedClock, UtcInstant},
    Observed, Qty,
};
use quantus_connector::{
    Broker, BrokerConfig, CancelLedgerPort, CancelLinkState, KiwoomCancelOrderRequest,
    KiwoomCancelSubmitOutcome, KiwoomOrderClient, KiwoomReconcileTarget, KiwoomWriteProfile,
    LedgerState, Market, Mode, OrderSide, ReadOnly, ReconcileStatus, Scope,
};
use serde_json::{json, Value};

use crate::{
    ledger::{cancel_approval, guard, intent, policy},
    pg_faithful_ledger::PgFaithfulTestLedger,
    server::{
        deadline, fixed_clock, json_reply, order_config, runtime, scope, OrderLoopbackServer,
        TestResult,
    },
};

fn history(id: &str, filled: &str, cancelled: &str, remaining: &str, side: &str) -> Value {
    json!({"return_code":0,"acnt_ord_cntr_prps_dtl":[
        {"ord_no":"0000140","stk_cd":"A005930","io_tp_nm":side,
         "ord_qty":"5","cntr_qty":filled,"ord_remnq":remaining},
        {"ord_no":id,"ori_ord":"0000140","stk_cd":"A005930","dmst_stex_tp":"KRX",
         "mdfy_cncl":"취소확인","ord_qty":cancelled,"cnfm_qty":cancelled}
    ]})
}

fn invalid_history(ack: &str) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let closed = history("0000141", "2", "3", "0", "현금매수");
    let mut no_confirmed_qty = closed.clone();
    *no_confirmed_qty
        .pointer_mut("/acnt_ord_cntr_prps_dtl/1/cnfm_qty")
        .ok_or("missing confirmation quantity")? = Value::Null;
    let mut invalid = vec![
        history("0000142", "2", "3", "0", "현금매수"),
        history("0000141", "2", "3", "0", "현금매도"),
        history("0000141", "1", "3", "1", "현금매수"),
        history("0000141", "1", "3", "0", "현금매수"),
        no_confirmed_qty,
    ];
    if ack != "5" {
        invalid.push(history("0000141", "3", "2", "0", "현금매수"));
    }
    Ok(invalid)
}

struct Case {
    server: OrderLoopbackServer,
    broker: Broker<ReadOnly>,
    ledger: PgFaithfulTestLedger,
    target: KiwoomReconcileTarget,
    scope: Scope,
}

fn send_cancel(
    ack: &str,
    parent_at: UtcInstant,
    rows: &[Value],
) -> Result<Case, Box<dyn std::error::Error>> {
    let mut replies = vec![json_reply(
        200,
        &json!({"return_code":0,"ord_no":"0000141","cncl_qty":ack}),
        "",
    )?];
    for response in rows {
        replies.push(json_reply(200, response, "cont-yn: N\r\n")?);
    }
    let server = OrderLoopbackServer::start(replies)?;
    let config = || {
        order_config(
            &server.origin,
            KiwoomWriteProfile::CanonicalRest,
            Some("20991231235959"),
        )
    };
    let client = KiwoomOrderClient::new(config())?;
    let broker = Broker::read_only(BrokerConfig::new().with_kiwoom(config()))?;
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "500000")?;
    let ledger = PgFaithfulTestLedger::new();
    let parent = intent("005930", OrderSide::Buy, 1);
    ledger.seed_accepted(&parent, "0000140", "5", "KRW", parent_at)?;
    let key = intent("005930", OrderSide::Buy, 2);
    let request = KiwoomCancelOrderRequest {
        order_id: "0000140".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("5")?,
        us_venue: None,
        original_intent_key: parent,
    };
    let approval = cancel_approval(&sc, &key, &request, 1, now)?;
    let guard = guard(&pol, &approval, &key, &sc);
    let dispatch =
        |end| rt.block_on(client.cancel_order_linked(&guard, &request, &ledger, &clock, end));
    assert!(matches!(
        dispatch(deadline()?)?,
        KiwoomCancelSubmitOutcome::Dispatched { .. }
    ));
    assert!(matches!(
        dispatch(deadline()?)?,
        KiwoomCancelSubmitOutcome::AlreadyRecorded { .. }
    ));
    if ack != "5" {
        assert!(matches!(
            ledger.record_for(&key).map(|r| r.state),
            Some(LedgerState::Unknown { .. })
        ));
    }

    Ok(Case {
        server,
        broker,
        ledger,
        scope: sc,
        target: KiwoomReconcileTarget::new(key, "0000140", "005930"),
    })
}

fn check_race(ack: &str) -> TestResult {
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let mut rows = invalid_history(ack)?;
    let invalid = rows.len();
    let closed = history("0000141", "2", "3", "0", "현금매수");
    rows.extend([closed.clone(), closed]);
    let Case {
        server,
        broker,
        ledger,
        scope: sc,
        target,
    } = send_cancel(ack, now, &rows)?;
    let key = &target.intent_key;
    let reconcile =
        |end| rt.block_on(broker.kiwoom_reconcile_linked(&sc, &target, &ledger, &clock, end));
    let link = || rt.block_on(ledger.load_cancel_link(key));
    for _ in 0..invalid {
        assert!(matches!(reconcile(deadline()?)?, Observed::Unknown { .. }));
        let pending = link()?.ok_or("missing pending link")?;
        assert_eq!(pending.link_state, CancelLinkState::Sent);
        assert_eq!(pending.consumed_qty, Qty::parse("0")?);
        assert_eq!(
            ledger.unresolved_unknown_count(&sc.account_ref),
            usize::from(ack != "5")
        );
    }
    assert_eq!(ledger.save_reconcile_calls(), 0);
    for _ in 0..2 {
        let Observed::Known(status) = reconcile(deadline()?)? else {
            return Err("expected confirmed partial cancellation".into());
        };
        assert_eq!(status.status, ReconcileStatus::Closed);
        assert_eq!(status.cumulative_filled, Qty::parse("2")?);
        assert_eq!(status.confirmed_cancelled, Qty::parse("3")?);
        let closed = link()?.ok_or("missing terminal link")?;
        assert_eq!(closed.link_state, CancelLinkState::SupersededParentClosed);
        assert_eq!(closed.broker_cancel_id.as_deref(), Some("0000141"));
        assert_eq!(closed.requested_cancel_qty, Qty::parse("5")?);
        assert_eq!(closed.consumed_qty, Qty::parse("3")?);
        assert_eq!(ledger.unresolved_unknown_count(&sc.account_ref), 0);
    }
    let calls = server.finish()?;
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.header("api-id") == Some("kt10003"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn short_cancel_ack_stays_frozen_until_exact_partial_fill_history() -> TestResult {
    check_race("+000003")
}

#[test]
fn full_cancel_ack_defers_to_smaller_confirmed_quantity_on_closed_parent() -> TestResult {
    check_race("5")
}

#[test]
fn same_numbers_across_kst_midnight_do_not_release_the_cancel() -> TestResult {
    let rt = runtime()?;
    let (_, now) = fixed_clock()?;
    // 01:00 KST. The previous 23:00 KST is on the same UTC date.
    let previous = now.checked_sub_secs(7200).ok_or("invalid previous day")?;
    let tomorrow = now.checked_sub_secs(-23 * 3600).ok_or("invalid next day")?;
    for (parent, query) in [(previous, now), (now, tomorrow), (previous, previous)] {
        let rows = [history("0000141", "2", "3", "0", "현금매수")];
        let Case {
            server,
            broker,
            ledger,
            scope,
            target,
        } = send_cancel("3", parent, &rows)?;
        let status = rt.block_on(broker.kiwoom_reconcile_linked(
            &scope,
            &target,
            &ledger,
            &FixedClock(query),
            deadline()?,
        ))?;
        assert!(matches!(status, Observed::Unknown { .. }));
        assert_eq!(ledger.save_reconcile_calls(), 0);
        assert_eq!(ledger.unresolved_unknown_count(&scope.account_ref), 1);
        assert_eq!(server.finish()?.len(), 1, "only the original cancel POST");
    }
    Ok(())
}
