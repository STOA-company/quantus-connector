use qb_types::Secret;
use quantus_connector::{
    issue_kiwoom_token, Broker, BrokerConfig, ConnectorError, KiwoomConfig, KiwoomCredentials,
    KiwoomEnv, KiwoomOrderClient, KiwoomOrderDispatchOutcome, KiwoomOrderError,
    KiwoomOrderSubmitOutcome, KiwoomTokenIssueRequest, KiwoomWriteProfile, LedgerState, Market,
    Mode, OrderSide,
};
use serde_json::json;

use crate::{
    kr_buy_req,
    ledger::{guard, intent, order_approval, policy, InMemoryKiwoomLedger},
    server::{
        deadline, fixed_clock, json_reply, order_config, runtime, scope, MockReply,
        OrderLoopbackServer, TestResult, TEST_APP_KEY, TEST_TOKEN, VALID_FUTURE_EXPIRES_DT,
    },
};

const SECRET_VENDOR_MSG: &str = "RAW_VENDOR_SECRET_DETAIL_999";

#[test]
fn uncertain_1999_non_int_tcp_drop_bad_ord_no_and_wrong_exchange_are_unknown_single_post(
) -> TestResult {
    let server = OrderLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({"return_code": 1999, "return_msg": SECRET_VENDOR_MSG}),
            "",
        )?,
        json_reply(200, &json!({"return_code": "0", "ord_no": "00024"}), "")?,
        MockReply::DropTcp,
        json_reply(200, &json!({"return_code": 0, "ord_no": "0000000"}), "")?,
        json_reply(
            200,
            &json!({"return_code": 0, "ord_no": "00025", "dmst_stex_tp": "NXT"}),
            "",
        )?,
    ])?;
    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let req = kr_buy_req()?;
    let ledger = InMemoryKiwoomLedger::new();

    for leg in 1_u32..=5 {
        let key = intent("005930", OrderSide::Buy, leg);
        let app = order_approval(&sc, &key, &req, 1, now)?;
        let g = guard(&pol, &app, &key, &sc);
        let first = rt.block_on(client.submit_order(&g, &req, &ledger, &clock, deadline()?))?;
        let KiwoomOrderSubmitOutcome::Dispatched {
            outcome, record, ..
        } = first
        else {
            return Err("expected Dispatched".into());
        };
        assert!(matches!(
            outcome,
            KiwoomOrderDispatchOutcome::Unknown { .. }
        ));
        assert!(!format!("{outcome:?}").contains(SECRET_VENDOR_MSG));
        assert!(matches!(
            record.as_ref().map(|r| &r.state),
            Some(LedgerState::Unknown { .. })
        ));
        let second = rt.block_on(client.submit_order(&g, &req, &ledger, &clock, deadline()?))?;
        assert!(matches!(
            second,
            KiwoomOrderSubmitOutcome::AlreadyRecorded { .. }
        ));
    }
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn definite_rejection_hides_vendor_msg_and_record_failure_downgrades_to_unknown() -> TestResult {
    let server = OrderLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({"return_code": 8005, "return_msg": SECRET_VENDOR_MSG}),
            "",
        )?,
        json_reply(200, &json!({"return_code": 0, "ord_no": "00026"}), "")?,
    ])?;
    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let req = kr_buy_req()?;
    let ledger = InMemoryKiwoomLedger::new();

    let key1 = intent("005930", OrderSide::Buy, 1);
    let app1 = order_approval(&sc, &key1, &req, 1, now)?;
    let out1 = rt.block_on(client.submit_order(
        &guard(&pol, &app1, &key1, &sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        out1,
        KiwoomOrderSubmitOutcome::Dispatched {
            outcome: KiwoomOrderDispatchOutcome::Rejected { return_code: 8005 },
            ..
        }
    ));
    assert!(!format!("{out1:?}").contains(SECRET_VENDOR_MSG));

    let key2 = intent("005930", OrderSide::Buy, 2);
    let app2 = order_approval(&sc, &key2, &req, 1, now)?;
    let g2 = guard(&pol, &app2, &key2, &sc);
    ledger.inject_next_record_failure("disk_full");
    let out2 = rt.block_on(client.submit_order(&g2, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        out2,
        KiwoomOrderSubmitOutcome::Dispatched {
            outcome: KiwoomOrderDispatchOutcome::Unknown { ref reason },
            record: None,
            ..
        } if reason == "kiwoom_ledger_record_failed:disk_full"
    ));
    let retry2 = rt.block_on(client.submit_order(&g2, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry2,
        KiwoomOrderSubmitOutcome::AlreadyRecorded { .. }
    ));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn strict_host_allowlist_blocks_trailing_dot_external_ip_and_alias_hosts_zero_http() -> TestResult {
    let rt = runtime()?;
    let disallowed = [
        "https://api.kiwoom.com.",
        "https://api.kiwoom.com",
        "https://mockapi.kiwoom.com",
        "https://203.0.113.10",
        "https://203.0.113.1:8443",
        "https://[2001:db8::1]:8443",
        "https://kiwoom-alias.example.com",
        "https://kiwoom.local.",
        "https://kiwoom.mock.invalid.",
        "https://localhost.",
        "http://127.0.0.1.",
        "https://127.0.0.1:@api.kiwoom.com",
    ];
    for origin in disallowed {
        let cfg = order_config(
            origin,
            KiwoomWriteProfile::CanonicalRest,
            Some(VALID_FUTURE_EXPIRES_DT),
        );
        assert_eq!(
            KiwoomOrderClient::new(cfg).err(),
            Some(KiwoomOrderError::PreSendRejected {
                reason: "kiwoom_live_mode_forbidden".to_owned()
            }),
            "expected write block for {origin}"
        );
        let read_cfg = order_config(origin, KiwoomWriteProfile::CanonicalRest, None);
        assert_eq!(
            Broker::read_only(BrokerConfig::new().with_kiwoom(read_cfg)).err(),
            Some(ConnectorError::Unsupported {
                reason: "kiwoom_live_mode_forbidden".to_owned()
            }),
            "expected read block for {origin}"
        );
        let tok_req = KiwoomTokenIssueRequest::mock(
            Secret::new(TEST_APP_KEY.to_owned()),
            Secret::new("synth-secret-key".to_owned()),
        )
        .with_base_url(origin);
        assert_eq!(
            rt.block_on(issue_kiwoom_token(&tok_req, deadline()?)).err(),
            Some(ConnectorError::Unsupported {
                reason: "kiwoom_live_mode_forbidden".to_owned()
            }),
            "expected token issue block for {origin}"
        );
    }

    for allowed in [
        "http://127.0.0.1:18080",
        "https://localhost:8443",
        "https://[::1]:8443",
        "https://kiwoom.mock.invalid",
        "https://sub.kiwoom.mock.invalid",
    ] {
        let w_cfg = order_config(
            allowed,
            KiwoomWriteProfile::CanonicalRest,
            Some(VALID_FUTURE_EXPIRES_DT),
        );
        drop(KiwoomOrderClient::new(w_cfg)?);
        let r_cfg = order_config(allowed, KiwoomWriteProfile::CanonicalRest, None);
        drop(Broker::read_only(BrokerConfig::new().with_kiwoom(r_cfg))?);
    }
    Ok(())
}

#[test]
fn order_client_rejects_missing_expires_dt_with_zero_http_and_zero_claims() -> TestResult {
    let server = OrderLoopbackServer::start(Vec::new())?;
    let creds = KiwoomCredentials::new(
        Secret::new(TEST_TOKEN.to_owned()),
        Secret::new(TEST_APP_KEY.to_owned()),
    );
    assert_eq!(
        KiwoomOrderClient::new(KiwoomConfig::new(KiwoomEnv::Mock, &server.origin, creds)).err(),
        Some(KiwoomOrderError::InvalidConfig {
            reason: "kiwoom_write_requires_expires_dt".to_owned()
        })
    );
    // Read-only Broker preserves compatibility with `expires_dt: None`.
    let read_creds = KiwoomCredentials::new(
        Secret::new(TEST_TOKEN.to_owned()),
        Secret::new(TEST_APP_KEY.to_owned()),
    );
    drop(Broker::read_only(BrokerConfig::new().with_kiwoom(
        KiwoomConfig::new(KiwoomEnv::Mock, &server.origin, read_creds),
    ))?);
    assert!(server.finish()?.is_empty());
    Ok(())
}
