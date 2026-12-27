use qb_types::Observed;
use quantus_connector::{Broker, BrokerConfig, Market, Mode};
use serde::Serialize;

use crate::{
    schemas::{NhEnvelope, NhKrOrderRow, NhUsOrderRow},
    server::{
        deadline, expect_known, fixed_clock, json_paged, nh_config, nh_scope, runtime,
        MockLoopbackServer, TestResult,
    },
};

#[derive(Serialize)]
struct KrRowWithMkt {
    #[serde(flatten)]
    order: NhKrOrderRow,
    mkt_orr_no: &'static str,
}

fn kr_row(itg_no: &'static str, mkt_no: &'static str) -> KrRowWithMkt {
    KrRowWithMkt {
        order: NhKrOrderRow::kr_limit(
            itg_no,
            "005930",
            "매수",
            ["10", "0", "0", "10"],
            "72000",
            None,
        ),
        mkt_orr_no: mkt_no,
    }
}

#[test]
fn nh_orders_expose_market_order_id_with_leading_zeros_kr_only() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![
        json_paged(
            &NhEnvelope::ok_out1(vec![
                kr_row("0090001", "0001001"),
                kr_row("0090002", "0"),
                kr_row("0090003", "12ab"),
            ]),
            "N",
            None,
        )?,
        json_paged(
            &NhEnvelope::ok_out1(vec![kr_row("0090001", "0001001"), kr_row("0090002", "0")]),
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

    assert!(matches!(
        rt.block_on(broker.nh_orders(&kr_sc, None, Some("20240229"), &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_invalid_parent_order_no"
    ));
    let kr_snap = expect_known(
        rt.block_on(broker.nh_orders(&kr_sc, None, Some("20240229"), &clock, deadline()?))?,
        "KR orders",
    )?;
    let ids: Vec<(&str, Option<&str>)> = kr_snap
        .orders
        .iter()
        .map(|o| (o.order_id.as_str(), o.market_order_id.as_deref()))
        .collect();
    assert_eq!(
        ids,
        vec![("itg:0090001", Some("mkt:0001001")), ("itg:0090002", None)]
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
    assert_eq!(us.market_order_id, None);
    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}
