use super::*;

// NH PLUG cashBuy/cashSell, KRX cash-equity price grid. Drive the same loopback
// recorder and ledger. Capture only synthetic, sanitized fields.
#[test]
fn nh_kr_cash_limit_wire_matrix() -> TestResult {
    const BANDS: [(u64, u64); 7] = [
        (1000, 1),
        (2000, 5),
        (5000, 10),
        (20000, 50),
        (50000, 100),
        (200000, 500),
        (500000, 1000),
    ];
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let count = BANDS.len() * 15 * 10 * 2 * 2;
    let srv = OrderLoopbackServer::start(vec![kr_ack("0008901")?; count])?;
    let sc = nh_scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let mut cases = Vec::with_capacity(count);
    for (venue, code) in [(NhKrVenue::Krx, "KRX"), (NhKrVenue::Nxt, "NXT")] {
        let client =
            NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?.with_kr_venue(venue))?;
        for (side, path) in [(OrderSide::Buy, "cashBuy"), (OrderSide::Sell, "cashSell")] {
            for (base, tick) in BANDS {
                for step in 0..15 {
                    let price = base + tick * step;
                    for qty in 1..=10_u64 {
                        let ledger = ledger_with_gen(1)?;
                        let k = intent("005930", side, u32::try_from(cases.len())?);
                        let req =
                            kr_limit_req(side, &qty.to_string(), &price.to_string(), Some(venue))?;
                        let approval = order_approval(&sc, &k, &req, 1, now)?;
                        let result = rt.block_on(client.submit_order(
                            &guard(&pol, &approval, &k, &sc),
                            &req,
                            &ledger,
                            &clock,
                            deadline()?,
                        ))?;
                        assert!(matches!(
                            result,
                            NhOrderSubmitOutcome::Dispatched {
                                outcome: quantus_connector::NhOrderDispatchOutcome::Accepted(_),
                                ..
                            }
                        ));
                        cases.push((path, code, price, qty));
                    }
                }
            }
        }
    }
    let seen = srv.finish()?;
    assert_eq!(seen.len(), count);
    for (http, (path, code, price, qty)) in seen.iter().zip(cases) {
        assert_eq!(http.method, "POST");
        assert_eq!(http.path, format!("/krstock/order/v1/{path}"));
        let body = http.json_body()?;
        assert_eq!(
            body,
            serde_json::json!({"Input_0": {
                "act_no": crate::server::TEST_ACCOUNT_NO, "iem_cd": "005930",
                "orr_qty":qty, "orr_pr":price, "orr_amt":price * qty, "nmn_pr_tp_cd":"01",
                "orr_cnd_dit_cd":"00", "ssl_nmn_pr_dit_cd":"00", "rmt_mkt_cd":code, "sor_mkt_sli_yn":"N"
            }})
        );
    }
    Ok(())
}
