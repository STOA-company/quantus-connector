//! LS TR guide 20261202071727420. Like the runner, dispatch only to the
//! loopback fixture. Reuse the client here so 3,480 inputs don't rebuild TLS per row.
#[path = "../common/krx_regular.rs"]
mod krx;

use crate::{
    harness::{
        client, deadline, intent, kr_limit_req, ledger_with_gen, order_approval, policy, runtime,
        scope, MockLsOrderServer, TestResult,
    },
    replies::{ack, AckTr},
};
use quantus_connector::{
    LsOrderDispatchOutcome, LsOrderSubmitOutcome, LsOrderType, LsWriteGuard, Market, OrderSide,
};
use serde_json::json;

fn run_batch(rows: &[krx::Limit], market: bool) -> TestResult {
    let replies = (1..=rows.len())
        .map(|n| ack(AckTr::KrOrder, &n.to_string()))
        .collect();
    let server = MockLsOrderServer::start(replies)?;
    let rt = runtime()?;
    let cli = client(&server.origin)?;
    let scope = scope(Market::Kr);
    let mut policy = policy(&scope, "1000000000", "KRW", 1)?;
    for (index, row) in rows.iter().enumerate() {
        let clock = krx::regular_clock(if market { 1 } else { index / 120 })?;
        policy.expires_at = clock.0.checked_sub_secs(-180).ok_or("bad clock")?;
        let ledger = ledger_with_gen(1)?;
        let mut req = kr_limit_req(row.symbol, &row.shares.to_string(), &row.won.to_string())?;
        req.side = row.side;
        let reference = if market {
            req.order_type = LsOrderType::Market;
            req.price.take()
        } else {
            None
        };
        let key = intent(row.symbol, row.side, u32::try_from(index + 1)?);
        let mut approval = order_approval(&scope, &key, &req, reference.as_ref(), 1)?;
        approval.approved_at = clock.0;
        let guard = LsWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &key,
            scope: &scope,
            market_reference_price: reference.as_ref(),
        };
        let output = rt.block_on(cli.submit_order(&guard, &req, &ledger, &clock, deadline()?))?;
        assert!(matches!(
            output,
            LsOrderSubmitOutcome::Dispatched {
                outcome: LsOrderDispatchOutcome::Accepted(receipt), ..
            } if receipt.order_id == (index+1).to_string()
                && receipt.quantity == req.quantity && receipt.observed_at == clock.0
        ));
        let replay = rt.block_on(cli.submit_order(&guard, &req, &ledger, &clock, deadline()?))?;
        assert!(matches!(
            replay,
            LsOrderSubmitOutcome::AlreadyRecorded { .. }
        ));
    }
    let seen = server.finish()?;
    assert_eq!(seen.len(), rows.len());
    for (http, row) in seen.iter().zip(rows) {
        assert_eq!(http.method, "POST");
        assert_eq!(http.path, "/stock/order");
        assert_eq!(http.header("tr_cd"), Some("CSPAT00601"));
        assert_eq!(
            http.body_json()?,
            json!({"CSPAT00601InBlock1": {
                "IsuNo":format!("A{}",row.symbol), "OrdQty":row.shares, "OrdPrc":if market { 0 } else { row.won },
                "BnsTpCode":if row.side == OrderSide::Buy { "2" } else { "1" },
                "OrdprcPtnCode":if market { "03" } else { "00" }, "MgntrnCode":"000",
                "LoanDt":"", "OrdCndiTpCode":"0", "MbrNo":"KRX"
            }})
        );
    }
    Ok(())
}

#[test]
fn ls_3360_krx_limit_and_120_market_requests_match_cspat00601() -> TestResult {
    run_batch(&krx::limits(), false)?;
    let market: Vec<_> = (1..=60)
        .flat_map(|shares| {
            [OrderSide::Buy, OrderSide::Sell].map(|side| krx::Limit {
                symbol: "005930",
                shares,
                side,
                won: 72_500,
            })
        })
        .collect();
    assert_eq!(market.len(), 120);
    run_batch(&market, true)
}
