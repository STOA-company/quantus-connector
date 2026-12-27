use crate::order_schemas::NhEnvelope;
use crate::wire_fixtures::{kr_ack, kr_ack_message};
use quantus_connector::{
    LedgerState, Market, Mode, NhOrderClient, NhOrderDispatchOutcome, NhOrderError,
    NhOrderSubmitOutcome, OrderSide, NH_DEFINITE_REJECT_CODES,
};

use crate::{
    pg_faithful_ledger::ERR_INVALID_UNKNOWN_RESOLUTION,
    server::{
        deadline, fixed_clock, guard, intent, json_reply, kr_limit_req, ledger_with_gen, nh_scope,
        order_approval, policy, runtime, unlocked_nh_config, MockReply, OrderLoopbackServer,
        TestResult, TEST_ACCOUNT_REF,
    },
};

#[test]
fn nh_igw7_definite_reject_allowlist_and_unknown_account_freeze() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let mut replies: Vec<MockReply> = NH_DEFINITE_REJECT_CODES
        .iter()
        .map(|code| json_reply(200, &NhEnvelope::<()>::empty(code, "invalid parameter")))
        .collect::<Result<_, _>>()?;
    replies.push(kr_ack_message("IGW40012", "0009999", "invalid", None)?);
    let srv = OrderLoopbackServer::start(replies)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let ledger = ledger_with_gen(1)?;
    let (kr_sc, kr_pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );
    let req = kr_limit_req(OrderSide::Buy, "1", "72000", None)?;

    for (idx, code) in NH_DEFINITE_REJECT_CODES.iter().enumerate() {
        let key = intent("005930", OrderSide::Buy, u32::try_from(idx)? + 1);
        let app = order_approval(&kr_sc, &key, &req, 1, now)?;
        let out = rt.block_on(client.submit_order(
            &guard(&kr_pol, &app, &key, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?,
        ))?;
        assert!(
            matches!(out, NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Rejected { code: ref got }, .. } if got == *code)
        );
    }
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 0);

    let k_ambig = intent("005930", OrderSide::Buy, 100);
    let a_ambig = order_approval(&kr_sc, &k_ambig, &req, 1, now)?;
    let out_ambig = rt.block_on(client.submit_order(
        &guard(&kr_pol, &a_ambig, &k_ambig, &kr_sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        out_ambig,
        NhOrderSubmitOutcome::Dispatched {
            outcome: NhOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 1);

    let bad_res = ledger.resolve_unknown(&k_ambig, "invalid_kind");
    assert!(matches!(bad_res, Err(ref e) if e.reason == ERR_INVALID_UNKNOWN_RESOLUTION));

    let k_next = intent("005930", OrderSide::Buy, 101);
    let a_next = order_approval(&kr_sc, &k_next, &req, 1, now)?;
    assert!(matches!(
        rt.block_on(client.submit_order(
            &guard(&kr_pol, &a_next, &k_next, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::LedgerUnavailable { .. })
    ));

    ledger.resolve_unknown(&k_ambig, "confirmed_rejected")?;
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 0);
    assert_eq!(srv.finish()?.len(), NH_DEFINITE_REJECT_CODES.len() + 1);
    Ok(())
}

#[test]
fn nh_undocumented_codes_http_faults_and_ledger_fault_injection() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![
        json_reply(200, &NhEnvelope::<()>::empty("90001", "business error"))?,
        json_reply(200, &NhEnvelope::<()>::empty("IGW40043", "invalid token"))?,
        MockReply::Redirect {
            status: 302,
            location: "https://openapi.nhplug.com/krstock/order/v1/cashBuy".to_owned(),
        },
        MockReply::DropTcp,
        kr_ack("0004001")?,
    ])?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let (kr_sc, kr_pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );
    let req = kr_limit_req(OrderSide::Buy, "1", "72000", None)?;

    for seq in 1_u32..=4 {
        let ledger = ledger_with_gen(1)?;
        let key = intent("005930", OrderSide::Buy, seq);
        let app = order_approval(&kr_sc, &key, &req, 1, now)?;
        let out = rt.block_on(client.submit_order(
            &guard(&kr_pol, &app, &key, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?,
        ))?;
        assert!(matches!(
            out,
            NhOrderSubmitOutcome::Dispatched {
                outcome: NhOrderDispatchOutcome::Unknown { .. },
                ..
            }
        ));
        assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 1);
    }

    let ledger = ledger_with_gen(1)?;
    let key = intent("005930", OrderSide::Buy, 5);
    let app = order_approval(&kr_sc, &key, &req, 1, now)?;
    ledger.inject_fail_next_claim("injected_claim_err");
    assert!(matches!(
        rt.block_on(client.submit_order(
            &guard(&kr_pol, &app, &key, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::LedgerUnavailable { .. })
    ));

    ledger.inject_fail_next_record_outcome("injected_record_err");
    let out = rt.block_on(client.submit_order(
        &guard(&kr_pol, &app, &key, &kr_sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(out, NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Unknown { ref reason }, record: None, .. } if reason.contains("nh_ledger_record_outcome_failed"))
    );
    assert_eq!(
        ledger.record_for(&key).ok_or("missing sending")?.state,
        LedgerState::Sending
    );
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}
