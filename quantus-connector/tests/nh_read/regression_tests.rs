use qb_types::{Observed, Secret};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, Market, Mode, NhConfig, NhCredentials,
    NhOrderLifecycleStatus,
};
use serde::Serialize;

use crate::{
    schemas::{
        NhEnvelope, NhKrBalanceOutput0, NhKrOrderRow, NhKrPositionRow, NhKrQuoteOutput0,
        NhMessageBlock, NhUsBalanceOutput0, NhUsOrderRow, NhUsPositionRow, NhWireVal,
    },
    server::{
        deadline, expect_known, fixed_clock, instant_at, json_paged, json_reply, kr_instrument,
        nh_config, nh_scope, runtime, MockLoopbackServer, MockReply, TestResult, FIXED_UNIX_SECS,
        TEST_ACCOUNT_NO, TEST_ACCOUNT_REF, TEST_APP_KEY,
    },
};

#[derive(Serialize)]
struct NhKrPositionRowBadName {
    iem_cd: &'static str,
    iem_nm: u64,
    itg_bnc_qty: &'static str,
    phs_pr: &'static str,
    now_pr: &'static str,
    eal_amt: &'static str,
}

#[derive(Serialize)]
struct NhUsPositionRowBadName {
    fc_sec_trd_nat_cd: &'static str,
    cur_cd: &'static str,
    iem_cd: &'static str,
    iem_nm: u64,
    cns_bse_bnc_qty: &'static str,
    sll_pbl_qty1: &'static str,
    fc_phs_uit_pr: &'static str,
    fc_sec_end_pr: &'static str,
    fc_eal_amt: &'static str,
}

#[test]
fn nh_us_nbsp_sts_cd_blocks_cancel_confirmation_and_ctrl_fails_closed() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let nbsp_cancel_blocked = NhUsOrderRow {
        oss_ato_orr_sts_cd: Some("\u{00A0}2"),
        ..NhUsOrderRow::us_limit("0007101", "AAPL", ["3", "1", "2", "0"], "185.50")
    };
    let nel_sts_cd = NhUsOrderRow {
        oss_ato_orr_sts_cd: Some("\u{0085}2"),
        ..NhUsOrderRow::us_limit("0007102", "AAPL", ["3", "1", "2", "0"], "185.50")
    };
    let srv = MockLoopbackServer::start(vec![
        json_paged(&NhEnvelope::ok_out0(vec![nbsp_cancel_blocked]), "N", None)?,
        json_paged(&NhEnvelope::ok_out0(vec![nel_sts_cd]), "N", None)?,
    ])?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let us_sc = nh_scope(Market::Us, Mode::Demo);

    let snap = expect_known(
        rt.block_on(broker.nh_orders(&us_sc, None, Some("20261127"), &clock, deadline()?))?,
        "US nbsp sts_cd order",
    )?;
    let row = snap.orders.first().ok_or("missing US order")?;
    assert_eq!(row.status, NhOrderLifecycleStatus::Unknown);

    assert!(matches!(
        rt.block_on(broker.nh_orders(&us_sc, None, Some("20261127"), &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_malformed_string_field"
    ));
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}

#[test]
fn nh_kr_zero_fill_price_and_us_changed_fields_never_skipped() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let kr_bad_nl = NhKrOrderRow::kr_limit(
        "0090101",
        "005930",
        "매수",
        ["10", "0", "0", "10"],
        "72000",
        Some("\n"),
    );
    let kr_bad_nel = NhKrOrderRow::kr_limit(
        "0090102",
        "005930",
        "매수",
        ["10", "0", "0", "10"],
        "72000",
        Some("\u{0085}"),
    );
    let kr_valid_zero_fill = NhKrOrderRow::kr_limit(
        "0090103",
        "005930",
        "매수",
        ["10", "0", "0", "10"],
        "72000",
        Some("71950"),
    );
    let us_bad_cor_can_nm = NhUsOrderRow {
        cor_can_dit_cd: Some("1"),
        cor_can_dit_nm: Some("\n"),
        ..NhUsOrderRow::us_limit("0007201", "AAPL", ["3", "0", "0", "3"], "185.50")
    };
    let us_bad_orr_sts_nm = NhUsOrderRow {
        cor_can_dit_cd: Some("1"),
        orr_sts_nm: Some("\u{0085}"),
        ..NhUsOrderRow::us_limit("0007202", "AAPL", ["3", "0", "0", "3"], "185.50")
    };
    let srv = MockLoopbackServer::start(vec![
        json_paged(&NhEnvelope::ok_out1(vec![kr_bad_nl]), "N", None)?,
        json_paged(&NhEnvelope::ok_out1(vec![kr_bad_nel]), "N", None)?,
        json_paged(&NhEnvelope::ok_out1(vec![kr_valid_zero_fill]), "N", None)?,
        json_paged(&NhEnvelope::ok_out0(vec![us_bad_cor_can_nm]), "N", None)?,
        json_paged(&NhEnvelope::ok_out0(vec![us_bad_orr_sts_nm]), "N", None)?,
    ])?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let us_sc = nh_scope(Market::Us, Mode::Demo);

    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.nh_orders(&kr_sc, None, Some("20261127"), &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_invalid_decimal_cns_avg_uit_pr"
        ));
    }
    let valid_snap = expect_known(
        rt.block_on(broker.nh_orders(&kr_sc, None, Some("20261127"), &clock, deadline()?))?,
        "KR zero-fill valid cns_avg_uit_pr",
    )?;
    let valid_row = valid_snap.orders.first().ok_or("missing KR order")?;
    assert_eq!(valid_row.fill_price, None);

    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.nh_orders(&us_sc, None, Some("20261127"), &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_malformed_string_field"
        ));
    }
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}

#[test]
fn nh_envelope_rsp_msg_and_usr_msg_control_chars_fail_closed() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let mut env_rsp_msg_nl =
        NhEnvelope::ok_out0(NhKrQuoteOutput0::last("005930", NhWireVal::Int(72_500)));
    env_rsp_msg_nl.rsp_msg = Some("\n");

    let mut env_usr_msg_nel =
        NhEnvelope::ok_out0(NhKrQuoteOutput0::last("005930", NhWireVal::Int(72_500)));
    env_usr_msg_nel.message = Some(NhMessageBlock {
        usr_msg: Some("\u{0085}"),
    });

    let srv = MockLoopbackServer::start(vec![
        json_reply(200, &env_rsp_msg_nl)?,
        json_reply(200, &env_usr_msg_nel)?,
    ])?;

    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let samsung = kr_instrument("005930")?;

    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.nh_quote(&kr_sc, &samsung, &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_control_char_in_message"
        ));
    }
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}

fn bad_position_name_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    let kr_bad_nl = NhEnvelope::with_outputs(
        "00000",
        NhKrBalanceOutput0::default(),
        vec![NhKrPositionRow::new(
            "005930",
            Some("삼성\n전자"),
            "5",
            "70000",
            "72000",
            "360000",
        )],
    );
    let kr_bad_type = NhEnvelope::with_outputs(
        "00000",
        NhKrBalanceOutput0::default(),
        vec![NhKrPositionRowBadName {
            iem_cd: "005930",
            iem_nm: 123,
            itg_bnc_qty: "5",
            phs_pr: "70000",
            now_pr: "72000",
            eal_amt: "360000",
        }],
    );
    let us_bad_nel = NhEnvelope::with_outputs(
        "00000",
        NhUsBalanceOutput0 {
            fc_eal_amt: Some("1915.00"),
        },
        vec![NhUsPositionRow::usd(
            "AAPL",
            "AAPL\u{0085}",
            "10",
            "10",
            "180.00",
            "191.50",
            "1915.00",
        )],
    );
    let us_bad_type = NhEnvelope::with_outputs(
        "00000",
        NhUsBalanceOutput0 {
            fc_eal_amt: Some("1915.00"),
        },
        vec![NhUsPositionRowBadName {
            fc_sec_trd_nat_cd: "200",
            cur_cd: "USD",
            iem_cd: "AAPL",
            iem_nm: 456,
            cns_bse_bnc_qty: "10",
            sll_pbl_qty1: "10",
            fc_phs_uit_pr: "180.00",
            fc_sec_end_pr: "191.50",
            fc_eal_amt: "1915.00",
        }],
    );
    Ok(vec![
        json_paged(&kr_bad_nl, "N", None)?,
        json_paged(&kr_bad_type, "N", None)?,
        json_paged(&us_bad_nel, "N", None)?,
        json_paged(&us_bad_type, "N", None)?,
    ])
}

#[test]
fn nh_kr_and_us_position_iem_nm_control_chars_and_non_string_fail_closed() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(bad_position_name_replies()?)?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let us_sc = nh_scope(Market::Us, Mode::Demo);

    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.nh_positions(&kr_sc, &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_invalid_position_name"
        ));
    }
    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.nh_positions(&us_sc, &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_invalid_position_name"
        ));
    }
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[test]
fn nh_bearer_credentials_with_control_chars_rejected_before_http() -> TestResult {
    let srv = MockLoopbackServer::start(vec![])?;
    let exp = instant_at(FIXED_UNIX_SECS + 3_600)?;

    for bad_token in ["Bearer\u{0085}tok", "Bearer \u{0085}tok", "Bearer\ntok"] {
        let creds = NhCredentials::new(
            Secret::new(TEST_APP_KEY.to_owned()),
            Secret::new(bad_token.to_owned()),
        )
        .with_expires_at(exp);
        let cfg = NhConfig::new(&srv.origin, Secret::new(TEST_ACCOUNT_NO.to_owned()), creds)
            .with_bound_account_ref(TEST_ACCOUNT_REF);
        assert!(matches!(
            Broker::read_only(BrokerConfig::new().with_nh(cfg)),
            Err(ConnectorError::InvalidConfig { ref reason }) if reason == "nh_invalid_access_token"
        ));
    }
    assert_eq!(srv.finish()?.len(), 0);
    Ok(())
}
