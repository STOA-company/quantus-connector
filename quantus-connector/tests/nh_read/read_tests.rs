use qb_types::Observed;
use quantus_connector::{AvailableBalanceSemantics, Broker, BrokerConfig, Market, Mode, Venue};

use crate::{
    schemas::{
        CapturedInputEnvelope, CapturedUsBalanceInput, NhEnvelope, NhKrBalanceOutput0,
        NhKrPositionRow, NhKrSellableOutput0, NhUsBalanceOutput0, NhUsMarginRow, NhUsPositionRow,
    },
    server::{
        deadline, expect_known, fixed_clock, json_paged, json_reply, nh_config, nh_scope, runtime,
        MockLoopbackServer, MockReply, TestResult, TEST_ACCOUNT_NO,
    },
};

fn balance_multipage_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    let kr_summary = NhKrBalanceOutput0::summary("5000000", "3200000", Some("4100000"), "7200000");
    let kr_p2 = NhKrBalanceOutput0::summary("5000000", "3200000", Some("4100000"), "7200000");
    Ok(vec![
        json_paged(
            &NhEnvelope::with_outputs("00165", kr_summary, Vec::<NhKrPositionRow>::new()),
            "Y",
            Some("KR-P2"),
        )?,
        json_paged(
            &NhEnvelope::with_outputs("00000", kr_p2, Vec::<NhKrPositionRow>::new()),
            "N",
            None,
        )?,
        json_paged(
            &NhEnvelope::with_outputs(
                "00000",
                NhUsBalanceOutput0 {
                    fc_eal_amt: Some("15000.00"),
                },
                Vec::<NhUsPositionRow>::new(),
            ),
            "N",
            None,
        )?,
        json_paged(
            &NhEnvelope::with_code_out0(
                "00165",
                vec![NhUsMarginRow {
                    cur_cd: "JPY",
                    fc_dca: "10000",
                    fc_drn_pbl_amt: "10000",
                }],
            ),
            "Y",
            Some("US-M2"),
        )?,
        json_paged(
            &NhEnvelope::ok_out0(vec![NhUsMarginRow {
                cur_cd: "USD",
                fc_dca: "12500.50",
                fc_drn_pbl_amt: "9400.25",
            }]),
            "N",
            None,
        )?,
    ])
}

#[test]
fn nh_balances_kr_us_multipage_conservative_min() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(balance_multipage_replies()?)?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;

    let kr_bal = expect_known(
        rt.block_on(broker.balances(&nh_scope(Market::Kr, Mode::Demo), &clock, deadline()?))?,
        "KR balance",
    )?;
    let krw = kr_bal.entries.first().ok_or("missing KRW")?;
    assert_eq!(
        (krw.asset.as_str(), krw.free.amount().as_str()),
        ("KRW", "3200000")
    );
    assert_eq!(
        kr_bal.available_semantics,
        AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
    );

    let us_bal = expect_known(
        rt.block_on(broker.balances(&nh_scope(Market::Us, Mode::Demo), &clock, deadline()?))?,
        "US balance",
    )?;
    let usd = us_bal.entries.first().ok_or("missing USD")?;
    assert_eq!(
        (usd.asset.as_str(), usd.free.amount().as_str()),
        ("USD", "9400.25")
    );

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 5);
    let page2 = seen.get(1).ok_or("missing kr page 2")?;
    assert_eq!(
        (page2.header("cts_flag"), page2.header("cts")),
        (Some("Y"), Some("KR-P2"))
    );
    let us_m2 = seen.get(4).ok_or("missing us margin page 2")?;
    assert_eq!(
        (us_m2.header("cts_flag"), us_m2.header("cts")),
        (Some("Y"), Some("US-M2"))
    );
    Ok(())
}

#[test]
fn nh_balance_pagination_cycle_conflict_and_page_cap_fail_closed() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let page_body = NhEnvelope::with_outputs(
        "00165",
        NhKrBalanceOutput0::summary("1000000", "900000", None, "0"),
        Vec::<NhKrPositionRow>::new(),
    );
    let srv = MockLoopbackServer::start(vec![
        json_paged(&page_body, "Y", Some("CUR-A"))?,
        json_paged(&page_body, "Y", Some("CUR-A"))?,
        json_paged(&page_body, "N", None)?,
        json_paged(&page_body, "Y", Some("CUR-1"))?,
        json_paged(&page_body, "Y", Some("CUR-2"))?,
    ])?;

    let cfg = nh_config(&srv.origin)?.with_max_pages(2);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);

    assert!(matches!(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_continuation_signal_conflict"
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}

fn kr_positions_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    Ok(vec![
        json_paged(
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::default(),
                vec![
                    NhKrPositionRow::new(
                        "005930",
                        Some("Samsung"),
                        "4",
                        "70000",
                        "72000",
                        "288000",
                    ),
                    NhKrPositionRow::new(
                        "005930",
                        Some("Samsung"),
                        "6",
                        "72000",
                        "72000",
                        "432000",
                    ),
                ],
            ),
            "N",
            None,
        )?,
        json_reply(
            200,
            &NhEnvelope::ok_out0(NhKrSellableOutput0 {
                iem_cd: "005930",
                sll_pbl_qty: "8",
            }),
        )?,
        json_paged(
            &NhEnvelope::<NhKrBalanceOutput0, Vec<NhKrPositionRow>>::empty("13578", "no holdings"),
            "N",
            None,
        )?,
        json_paged(
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::default(),
                vec![
                    NhKrPositionRow::new("005930", None, "2", "70000", "72000", "144000"),
                    NhKrPositionRow::new("005930", None, "3", "70000", "73000", "219000"),
                ],
            ),
            "N",
            None,
        )?,
    ])
}

#[test]
fn nh_positions_kr_skips_sold_rows_before_sellable_lookup() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let sold = || NhKrPositionRow::new("005930", None, "0", "0", "0", "0");
    let page = |rows: Vec<NhKrPositionRow>| {
        json_paged(
            &NhEnvelope::with_outputs("00000", NhKrBalanceOutput0::default(), rows),
            "N",
            None,
        )
    };
    let srv = MockLoopbackServer::start(vec![
        page(vec![sold()])?,
        page(vec![
            sold(),
            NhKrPositionRow::new("A00088K", None, "2", "10", "12", "24"),
        ])?,
        json_reply(
            200,
            &NhEnvelope::ok_out0(NhKrSellableOutput0 {
                iem_cd: "00088K",
                sll_pbl_qty: "1",
            }),
        )?,
        page(vec![NhKrPositionRow::new(
            "005930", None, "-1", "0", "0", "0",
        )])?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let scope = nh_scope(Market::Kr, Mode::Demo);
    let empty = expect_known(
        rt.block_on(broker.nh_positions(&scope, &clock, deadline()?))?,
        "sold out",
    )?;
    assert!(empty.positions.is_empty());
    let mixed = expect_known(
        rt.block_on(broker.nh_positions(&scope, &clock, deadline()?))?,
        "remaining position",
    )?;
    let [row] = mixed.positions.as_slice() else {
        return Err("expected one position".into());
    };
    assert_eq!(row.symbol, "00088K");
    assert_eq!(row.sellable.value().as_str(), "1");
    assert!(matches!(
        rt.block_on(broker.nh_positions(&scope, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_negative_itg_bnc_qty"
    ));
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[test]
fn nh_positions_kr_grouping_sellable_empty_13578_and_conflict() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(kr_positions_replies()?)?;

    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);

    let pos = expect_known(
        rt.block_on(broker.nh_positions(&kr_sc, &clock, deadline()?))?,
        "KR pos",
    )?;
    let row = pos.positions.first().ok_or("missing position")?;
    assert_eq!(
        (
            row.symbol.as_str(),
            row.quantity.value().as_str(),
            row.sellable.value().as_str()
        ),
        ("005930", "10", "8")
    );
    assert_eq!(
        (
            row.average_price.amount().as_str(),
            row.market_value.amount().as_str()
        ),
        ("71200", "720000")
    );

    let empty = expect_known(
        rt.block_on(broker.nh_positions(&kr_sc, &clock, deadline()?))?,
        "empty pos",
    )?;
    assert!(empty.positions.is_empty());
    assert!(matches!(
        rt.block_on(broker.nh_positions(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_kr_position_price_conflict"
    ));
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

fn us_positions_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    let summary = || NhUsBalanceOutput0 {
        fc_eal_amt: Some("4426.75"),
    };
    Ok(vec![
        json_paged(
            &NhEnvelope::with_outputs(
                "00165",
                summary(),
                vec![NhUsPositionRow::usd(
                    "AAPL",
                    "Apple Inc.",
                    "12",
                    "10",
                    "180.25",
                    "191.50",
                    "2298.00",
                )],
            ),
            "Y",
            Some("US-POS-P2"),
        )?,
        json_paged(
            &NhEnvelope::with_outputs(
                "00000",
                summary(),
                vec![NhUsPositionRow::usd(
                    "MSFT",
                    "Microsoft Corp.",
                    "5",
                    "5",
                    "410.125",
                    "425.75",
                    "2128.75",
                )],
            ),
            "N",
            None,
        )?,
    ])
}

#[test]
fn nh_positions_us_multipage_success_and_input_contract() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(us_positions_replies()?)?;

    let cfg = nh_config(&srv.origin)?.with_allow_overseas(true);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(cfg))?;
    let snap = expect_known(
        rt.block_on(broker.nh_positions(&nh_scope(Market::Us, Mode::Demo), &clock, deadline()?))?,
        "US positions",
    )?;
    assert_eq!(
        (
            snap.provider,
            snap.market,
            snap.pages_fetched,
            snap.positions.len()
        ),
        (Venue::Nh, Market::Us, 2, 2)
    );
    let aapl = snap.positions.first().ok_or("missing AAPL")?;
    assert_eq!(
        (
            aapl.symbol.as_str(),
            aapl.name.as_str(),
            aapl.quantity.value().as_str(),
            aapl.sellable.value().as_str(),
            aapl.average_price.amount().as_str(),
            aapl.last_price.amount().as_str(),
            aapl.market_value.amount().as_str(),
            aapl.market_value.currency().as_str(),
        ),
        (
            "AAPL",
            "Apple Inc.",
            "12",
            "10",
            "180.25",
            "191.5",
            "2298",
            "USD"
        )
    );
    let msft = snap.positions.get(1).ok_or("missing MSFT")?;
    assert_eq!(
        (
            msft.symbol.as_str(),
            msft.quantity.value().as_str(),
            msft.sellable.value().as_str(),
            msft.average_price.amount().as_str(),
            msft.market_value.amount().as_str(),
        ),
        ("MSFT", "5", "5", "410.125", "2128.75")
    );

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 2);
    let first = seen.first().ok_or("missing US pos page 1")?;
    assert_eq!(first.path, "/gbstock/inquiry/v1/balance");
    let first_body: CapturedInputEnvelope<CapturedUsBalanceInput> = first.parse_body()?;
    assert_eq!(
        (
            first_body.input_0.act_no.as_str(),
            first_body.input_0.fc_sec_trd_nat_cd.as_str(),
            first_body.input_0.cur_cd.as_str(),
        ),
        (TEST_ACCOUNT_NO, "200", "USD")
    );
    let second = seen.get(1).ok_or("missing US pos page 2")?;
    assert_eq!(
        (second.header("cts_flag"), second.header("cts")),
        (Some("Y"), Some("US-POS-P2"))
    );
    Ok(())
}
