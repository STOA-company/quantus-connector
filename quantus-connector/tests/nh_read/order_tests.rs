use qb_types::Observed;
use quantus_connector::{
    nh_us_cancel_closed, Broker, BrokerConfig, ConnectorError, Market, Mode,
    NhOrderLifecycleStatus, NhUsCancelEvidence, OrderSide,
};

use crate::{
    schemas::{
        NhEnvelope, NhKrBalanceOutput0, NhKrOrderRow, NhKrPositionRow, NhUsOrderRow,
        NhUsQuoteOutput0,
    },
    server::{
        deadline, expect_known, fixed_clock, json_paged, json_reply, nh_config, nh_scope, runtime,
        us_instrument, MockLoopbackServer, TestResult,
    },
};

#[test]
fn nh_decimal_lossless_parsing_without_arbitrary_precision() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    // Raw unquoted RFC 8259 numeric tokens serialized via contract structs + RawValue:
    // >u64::MAX (21 digits, within Decimal 28-digit precision) and 1e-28 (28 decimal places).
    let huge = "184467440737095516160";
    let srv = MockLoopbackServer::start(vec![
        json_reply(
            200,
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::raw_summary(huge, huge, huge)?,
                Vec::<NhKrPositionRow>::new(),
            ),
        )?,
        json_reply(
            200,
            &NhEnvelope::ok_out0(NhUsQuoteOutput0::raw_last(
                "AAPL",
                "0.0000000000000000000000000001",
            )?),
        )?,
    ])?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;

    let kr_bal = expect_known(
        rt.block_on(broker.balances(&nh_scope(Market::Kr, Mode::Demo), &clock, deadline()?))?,
        "lossless KR balance",
    )?;
    let krw = kr_bal.entries.first().ok_or("missing KRW")?;
    assert_eq!(krw.free.amount(), huge);

    let us_quote = expect_known(
        rt.block_on(broker.nh_quote(
            &nh_scope(Market::Us, Mode::Demo),
            &us_instrument("AAPL")?,
            &clock,
            deadline()?,
        ))?,
        "lossless US quote",
    )?;
    assert_eq!(
        us_quote.quote.price.amount(),
        "0.0000000000000000000000000001"
    );
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}

#[test]
fn nh_decimal_scientific_notation_lossless_and_bad_exponent_fail_closed() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![
        json_reply(
            200,
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::raw_summary("1.2e2", "1E5", "5e-2")?,
                Vec::<NhKrPositionRow>::new(),
            ),
        )?,
        json_reply(
            200,
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::raw_summary("1e99999", "100", "100")?,
                Vec::<NhKrPositionRow>::new(),
            ),
        )?,
        json_reply(
            200,
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::summary("1e99999", "100", None, "100"),
                Vec::<NhKrPositionRow>::new(),
            ),
        )?,
        json_reply(
            200,
            &NhEnvelope::ok_out0(NhUsQuoteOutput0::raw_last("AAPL", "5e-2")?),
        )?,
    ])?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);

    let kr_bal = expect_known(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        "scientific KR balance",
    )?;
    let krw = kr_bal.entries.first().ok_or("missing KRW")?;
    assert_eq!(krw.free.amount(), "120");

    assert!(matches!(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_invalid_number_dca"
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_invalid_decimal_dca"
    ));

    let us_quote = expect_known(
        rt.block_on(broker.nh_quote(
            &nh_scope(Market::Us, Mode::Demo),
            &us_instrument("AAPL")?,
            &clock,
            deadline()?,
        ))?,
        "scientific US quote",
    )?;
    assert_eq!(us_quote.quote.price.amount(), "0.05");
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[test]
fn nh_orders_kr_and_us_parsing_and_calendar_date_validation() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![
        json_paged(
            &NhEnvelope::ok_out1(vec![NhKrOrderRow::kr_limit(
                "0090001",
                "005930",
                "매수",
                ["10", "4", "0", "6"],
                "72000",
                Some("71950"),
            )]),
            "N",
            None,
        )?,
        json_paged(
            &NhEnvelope::ok_out0(vec![NhUsOrderRow::us_limit(
                "0007001",
                "AAPL",
                ["3", "1", "2", "0"],
                "185.50",
            )]),
            "N",
            None,
        )?,
    ])?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);

    for bad_date in ["20260231", "20260229", "20260431"] {
        assert!(matches!(
            rt.block_on(broker.nh_orders(&kr_sc, None, Some(bad_date), &clock, deadline()?)),
            Err(ConnectorError::InvalidConfig { ref reason }) if reason == "nh_invalid_trade_date"
        ));
    }

    let kr_snap = expect_known(
        rt.block_on(broker.nh_orders(&kr_sc, None, Some("20240229"), &clock, deadline()?))?,
        "KR orders",
    )?;
    let kr = kr_snap.orders.first().ok_or("missing kr order")?;
    assert_eq!(
        (kr.order_id.as_str(), kr.side, kr.status),
        (
            "itg:0090001",
            Some(OrderSide::Buy),
            NhOrderLifecycleStatus::Partial
        )
    );

    let us_snap = expect_known(
        rt.block_on(broker.nh_orders(
            &nh_scope(Market::Us, Mode::Demo),
            None,
            Some("20261127"),
            &clock,
            deadline()?,
        ))?,
        "US orders",
    )?;
    let us = us_snap.orders.first().ok_or("missing us order")?;
    assert_eq!(
        (us.order_id.as_str(), us.status),
        ("us:0007001", NhOrderLifecycleStatus::Cancelled)
    );
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}

#[test]
fn nh_us_cancel_closed_predicate_matrix() {
    let base = NhUsCancelEvidence {
        quantity: 3,
        filled: 1,
        remaining: 0,
        cancelled: 2,
        corrected: 0,
        rjt_rsn_cts: None,
        oss_ato_orr_sts_cd: None,
        has_org_orr_no: false,
    };
    assert!(nh_us_cancel_closed(&base));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        remaining: 1,
        cancelled: 1,
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        filled: 3,
        cancelled: 0,
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        corrected: 1,
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        rjt_rsn_cts: Some("rejected"),
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        oss_ato_orr_sts_cd: Some("2"),
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        oss_ato_orr_sts_cd: Some("\u{00A0}2"),
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        oss_ato_orr_sts_cd: Some("\u{0085}2"),
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        rjt_rsn_cts: Some("\n"),
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        rjt_rsn_cts: Some("\u{0085}"),
        ..base
    }));
    assert!(!nh_us_cancel_closed(&NhUsCancelEvidence {
        has_org_orr_no: true,
        ..base
    }));
}

#[test]
fn nh_control_chars_fail_closed_across_balance_quote_and_orders() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let us_bid_nl = NhUsQuoteOutput0 {
        best_bid1: Some("\n"),
        ..NhUsQuoteOutput0::last("AAPL", "189.25")
    };
    let us_bid_nel = NhUsQuoteOutput0 {
        best_bid1: Some("\u{0085}"),
        ..NhUsQuoteOutput0::last("AAPL", "189.25")
    };
    let kr_can_nl = NhKrOrderRow::kr_limit(
        "0090002",
        "005930",
        "매수",
        ["10", "0", "\n", "10"],
        "72000",
        None,
    );
    let kr_can_nel = NhKrOrderRow::kr_limit(
        "0090003",
        "005930",
        "매수",
        ["10", "0", "\u{0085}", "10"],
        "72000",
        None,
    );
    let srv = MockLoopbackServer::start(vec![
        json_reply(
            200,
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::summary("\u{0085}1.2e2", "100", None, "100"),
                Vec::<NhKrPositionRow>::new(),
            ),
        )?,
        json_reply(200, &NhEnvelope::ok_out0(us_bid_nl))?,
        json_reply(200, &NhEnvelope::ok_out0(us_bid_nel))?,
        json_paged(&NhEnvelope::ok_out1(vec![kr_can_nl]), "N", None)?,
        json_paged(&NhEnvelope::ok_out1(vec![kr_can_nel]), "N", None)?,
    ])?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let us_sc = nh_scope(Market::Us, Mode::Demo);
    let aapl = us_instrument("AAPL")?;

    assert!(matches!(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_invalid_decimal_dca"
    ));
    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.nh_quote(&us_sc, &aapl, &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_invalid_decimal_best_bid1"
        ));
    }
    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.nh_orders(&kr_sc, None, Some("20261127"), &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_invalid_decimal_can_qty"
        ));
    }
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}
