use qb_types::Observed;
use quantus_connector::{Broker, BrokerConfig, Market, Mode, NhKrVenue};

use crate::{
    schemas::{
        CapturedInputEnvelope, CapturedKrQuoteInput, NhAcctInfoRow, NhEnvelope, NhKrQuoteOutput0,
        NhUsQuoteOutput0, NhWireVal,
    },
    server::{
        deadline, expect_known, fixed_clock, json_reply, kr_instrument, nh_config, nh_scope,
        runtime, us_instrument, MockLoopbackServer, MockReply, TestResult, TEST_ACCOUNT_NO,
    },
};

fn kr_quote_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    let ok_quote = NhKrQuoteOutput0 {
        stck_prdy_clpr: Some(71_000),
        stck_mxpr: Some(92_300),
        stck_llam: Some(49_700),
        bidp: Some(72_400),
        askp: Some(72_500),
        ..NhKrQuoteOutput0::last("005930", NhWireVal::Int(72_500))
    };
    let crossed = NhKrQuoteOutput0 {
        bidp: Some(72_600),
        askp: Some(72_500),
        ..NhKrQuoteOutput0::last("005930", NhWireVal::Int(72_500))
    };
    let band = NhKrQuoteOutput0 {
        stck_mxpr: Some(92_300),
        stck_llam: Some(49_700),
        ..NhKrQuoteOutput0::last("005930", NhWireVal::Int(95_000))
    };
    Ok(vec![
        json_reply(
            200,
            &NhEnvelope::ok_out0(vec![NhAcctInfoRow {
                acct_no: TEST_ACCOUNT_NO,
                acct_type: "03",
            }]),
        )?,
        json_reply(
            200,
            &NhEnvelope::ok_out0(vec![NhAcctInfoRow {
                acct_no: TEST_ACCOUNT_NO,
                acct_type: "01",
            }]),
        )?,
        json_reply(200, &NhEnvelope::ok_out0(ok_quote))?,
        json_reply(200, &NhEnvelope::ok_out0(crossed))?,
        json_reply(200, &NhEnvelope::ok_out0(band))?,
    ])
}

#[test]
fn nh_verify_account_and_kr_quotes_crossed_and_band_guards() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(kr_quote_replies()?)?;

    let cfg = nh_config(&srv.origin)?.with_kr_venue(NhKrVenue::Nxt);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let inst = kr_instrument("005930")?;

    assert_eq!(
        rt.block_on(broker.nh_verify_account(&kr_sc, &clock, deadline()?))?,
        Observed::Known("03".to_owned())
    );
    assert!(matches!(
        rt.block_on(broker.nh_verify_account(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));

    let q_ok = expect_known(
        rt.block_on(broker.nh_quote(&kr_sc, &inst, &clock, deadline()?))?,
        "KR quote",
    )?;
    assert_eq!(
        (q_ok.quote.price.amount().as_str(), q_ok.kr_venue),
        ("72500", Some(NhKrVenue::Nxt))
    );
    assert_eq!(
        q_ok.bid.as_ref().map(|p| p.amount()),
        Some("72400".to_owned())
    );
    assert_eq!(
        q_ok.ask.as_ref().map(|p| p.amount()),
        Some("72500".to_owned())
    );

    let q_cross = expect_known(
        rt.block_on(broker.nh_quote(&kr_sc, &inst, &clock, deadline()?))?,
        "crossed quote",
    )?;
    assert!(q_cross.bid.is_none() && q_cross.ask.is_none());
    assert!(matches!(
        rt.block_on(broker.nh_quote(&kr_sc, &inst, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_kr_quote_band_violation"
    ));

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 5);
    let quote_req: CapturedInputEnvelope<CapturedKrQuoteInput> =
        seen.get(2).ok_or("missing")?.parse_body()?;
    assert_eq!(
        (
            quote_req.input_0.market_cd.as_str(),
            quote_req.input_0.iem_cd.as_str()
        ),
        ("NXT", "005930")
    );
    Ok(())
}

fn us_quote_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    let aapl = NhUsQuoteOutput0 {
        hst_trdprc: Some("187.50"),
        best_bid1: Some("189.20"),
        best_ask1: Some("189.30"),
        ..NhUsQuoteOutput0::last("AAPL", "189.25")
    };
    Ok(vec![
        json_reply(200, &NhEnvelope::ok_out0(aapl))?,
        json_reply(
            200,
            &NhEnvelope::ok_out0(NhUsQuoteOutput0::last("MSFT", "420.10")),
        )?,
        MockReply::DropTcp,
    ])
}

#[test]
fn nh_us_quote_known_mismatch_and_drop() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(us_quote_replies()?)?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let us_sc = nh_scope(Market::Us, Mode::Demo);
    let inst = us_instrument("AAPL")?;

    let q_us = expect_known(
        rt.block_on(broker.nh_quote(&us_sc, &inst, &clock, deadline()?))?,
        "US quote",
    )?;
    assert_eq!(
        (
            q_us.quote.price.amount().as_str(),
            q_us.quote.price.currency().as_str()
        ),
        ("189.25", "USD")
    );
    assert_eq!(
        q_us.bid.as_ref().map(|p| p.amount()),
        Some("189.2".to_owned())
    );
    assert!(matches!(
        rt.block_on(broker.nh_quote(&us_sc, &inst, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_us_quote_symbol_mismatch"
    ));
    assert!(matches!(
        rt.block_on(broker.nh_quote(&us_sc, &inst, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));

    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}
