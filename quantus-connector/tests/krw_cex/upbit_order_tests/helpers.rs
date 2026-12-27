use qb_types::{time::FixedClock, Observed};
use quantus_connector::{
    krw_order_fingerprint, parse_strict_krw_json, sha512_hex, KrwJson, KrwNewOrderRequest,
    KrwOrderSubmitOutcome, KrwReconcileTarget, KrwWriteGuard, OrderSide, ReconcileStatus,
    UpbitOrderClient, UpbitReadClient,
};

use super::dec;
use crate::{
    ledger::{approval_for, make_intent, MemLedger},
    server::{deadline_5s, verify_bearer_jwt, MockKrwServer, TEST_SECRET},
};

pub(super) async fn submit_sample_upbit(
    client: &UpbitOrderClient,
    scope: &quantus_connector::KrwScope,
    policy: &quantus_connector::KrwPolicySnapshot,
    ledger: &MemLedger,
    clock: &FixedClock,
    now: qb_types::time::UtcInstant,
    round: &str,
) -> Result<KrwOrderSubmitOutcome, Box<dyn std::error::Error>> {
    let ik = make_intent(round, "BTC/KRW", OrderSide::Buy, 1);
    let rq = KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.001")?, dec("100000000")?);
    let ap = approval_for(&ik, krw_order_fingerprint(scope, &ik, &rq)?, now);
    let g = KrwWriteGuard {
        scope,
        intent_key: &ik,
        policy,
        approval: &ap,
    };
    Ok(client
        .submit_order(&g, &rq, ledger, clock, deadline_5s()?)
        .await?)
}

pub(super) async fn verify_upbit_reconcile_and_wire(
    read: &UpbitReadClient,
    scope: &quantus_connector::KrwScope,
    intent_key: quantus_connector::IntentKey,
    ledger: &MemLedger,
    clock: &FixedClock,
    srv: MockKrwServer,
) -> Result<(), Box<dyn std::error::Error>> {
    let tgt = KrwReconcileTarget {
        intent_key,
        symbol: "BTC/KRW".to_owned(),
        client_order_id: "id-ok.1".to_owned(),
        order_id: Some("up-ord-1".to_owned()),
    };
    let Observed::Known(snap) = read
        .reconcile_order(scope, &tgt, ledger, clock, deadline_5s()?)
        .await?
    else {
        return Err("expected reconciled".into());
    };
    assert_eq!(snap.status, ReconcileStatus::Closed);
    assert_eq!(snap.cumulative_filled.value(), "0.0004");
    assert_eq!(snap.confirmed_cancelled.value(), "0.0006");
    assert_eq!(snap.open_remaining.value(), "0");
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 3);
    let post = reqs.first().ok_or("missing post")?;
    assert_eq!(post.method, "POST");
    let body = parse_strict_krw_json(post.body.as_bytes())?;
    assert_eq!(
        body.get("ord_type").and_then(KrwJson::as_str),
        Some("limit")
    );
    let qs =
        "market=KRW-BTC&side=bid&ord_type=limit&volume=0.001&price=100000000&identifier=id-ok.1";
    let jwt = verify_bearer_jwt(post, TEST_SECRET, "HS256")?;
    assert_eq!(
        jwt.get("query_hash").and_then(KrwJson::as_str),
        Some(sha512_hex(qs).as_str())
    );
    Ok(())
}
