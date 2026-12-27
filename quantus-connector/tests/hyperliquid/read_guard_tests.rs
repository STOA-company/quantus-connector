//! Over-HTTP proofs (loopback mock `/info`) that ambiguous or mismatched replies become `Unknown`.
use qb_types::Observed;
use quantus_connector::Mode;
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{MockHlReply, MockHlServer},
    read_tests::{btc_instrument, read_broker},
    support::{hl_scope, sample_meta_and_ctxs_fixture, test_clock, test_deadline, TestResult},
};

const CLOID_A: &str = "0x00000000000000000000000000000002";
const CLOID_B: &str = "0x00000000000000000000000000000003";

fn status_reply(oid: u64, cloid: &str) -> MockHlReply {
    MockHlReply::ok(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC", "side": "B", "limitPx": "47625.5", "sz": "0",
                "origSz": "0.05", "oid": oid, "timestamp": 1_763_769_600_000_u64,
                "cloid": cloid
            },
            "status": "filled", "statusTimestamp": 1_763_769_600_500_u64
        }
    }))
}

#[test]
fn duplicate_coin_universe_never_yields_a_known_quote() -> TestResult {
    // Review counterexample: the ETH row renamed BTC leaves two different "BTC" prices.
    let mut dup = sample_meta_and_ctxs_fixture();
    let eth_row = dup.pointer_mut("/0/universe/1").ok_or("no ETH row")?;
    eth_row["name"] = json!("BTC");
    let server = MockHlServer::start(vec![MockHlReply::ok(dup)])?;
    let broker = read_broker(&server.origin, true)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, scope, dl) = (test_clock()?, hl_scope(Mode::Demo), test_deadline()?);
    let res = rt.block_on(broker.quote(&scope, &btc_instrument()?, &clock, dl))?;
    assert!(
        matches!(res, Observed::Unknown { ref reason } if reason.contains("hl_meta_duplicate_coin")),
        "duplicate BTC must be Unknown, got {res:?}"
    );
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

#[test]
fn order_status_for_a_different_order_is_unknown_over_http() -> TestResult {
    let server = MockHlServer::start(vec![
        status_reply(9003, CLOID_A),
        status_reply(9002, CLOID_B),
        status_reply(9002, CLOID_A),
        status_reply(9002, CLOID_A),
    ])?;
    let broker = read_broker(&server.origin, true)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, scope, dl) = (test_clock()?, hl_scope(Mode::Demo), test_deadline()?);
    // OID 9002 asked, OID 9003 answered.
    let by_oid = rt.block_on(broker.hl_order_status_by_oid(&scope, None, 9002, &clock, dl))?;
    assert!(matches!(by_oid, Observed::Unknown { .. }));
    // CLOID ...02 asked, CLOID ...03 answered.
    let by_cloid =
        rt.block_on(broker.hl_order_status_by_cloid(&scope, None, CLOID_A, &clock, dl))?;
    assert!(matches!(by_cloid, Observed::Unknown { .. }));
    // Matching replies are Known.
    let ok_oid = rt.block_on(broker.hl_order_status_by_oid(&scope, None, 9002, &clock, dl))?;
    assert!(matches!(ok_oid, Observed::Known(_)));
    let ok_cloid =
        rt.block_on(broker.hl_order_status_by_cloid(&scope, None, CLOID_A, &clock, dl))?;
    assert!(matches!(ok_cloid, Observed::Known(_)));
    assert_eq!(server.finish()?.len(), 4);
    Ok(())
}
