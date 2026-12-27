//! Read-only Upbit order reconciliation via `GET /v1/order` + conservation check.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::{
        krw_common::{
            env::validate_krw_read_scope,
            order::KrwReconcileTarget,
            reconcile_eval::{evaluate_krw_reconcile, load_and_build_lookup},
            KrwObserved, KrwScope, KrwVenue,
        },
        upbit::read::UpbitReadClient,
    },
    core::ConnectorError,
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

const UPBIT_OPEN: &[&str] = &["wait", "watch"];
const UPBIT_FILLED: &[&str] = &["done"];
const UPBIT_CANCELLED: &[&str] = &["cancel"];

pub(crate) async fn reconcile_upbit_order<L, C>(
    client: &UpbitReadClient,
    scope: &KrwScope,
    target: &KrwReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_krw_read_scope(KrwVenue::Upbit, scope)?;
    let (record, lookup) = match load_and_build_lookup(ledger, scope, target).await {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let snap = match client.fetch_order(scope, &lookup, clock, deadline).await? {
        KrwObserved::Known(order) => order,
        KrwObserved::Unknown { error } => {
            return Ok(Observed::Unknown {
                reason: error.reason,
            });
        }
    };
    if !matches!(
        record.state,
        crate::LedgerState::Accepted { .. } | crate::LedgerState::Unknown { .. }
    ) || snap.side != Some(target.intent_key.side)
        || snap.client_order_id.as_deref() != Some(record.client_order_id.as_str())
        || snap.amount != crate::parse_wire_decimal(&record.requested_qty.value())
        || snap.order_type != Some(crate::OrderType::Limit)
        || snap.price.zip(snap.amount).is_none_or(|(price, qty)| {
            let request =
                crate::KrwNewOrderRequest::limit(&snap.symbol, target.intent_key.side, qty, price)
                    .with_client_order_id(&record.client_order_id);
            crate::krw_order_fingerprint(scope, &target.intent_key, &request)
                .ok()
                .as_ref()
                != Some(&record.fingerprint)
        })
    {
        return Ok(Observed::Unknown {
            reason: "upbit_reconcile_identity_mismatch".into(),
        });
    }
    let evaluated = evaluate_krw_reconcile(
        &scope.account_ref,
        &record,
        &snap,
        UPBIT_CANCELLED,
        UPBIT_FILLED,
        UPBIT_OPEN,
    );
    let snapshot = match evaluated {
        Observed::Known(s) => s,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger
        .save_verified_upbit_reconcile(&target.intent_key, &snapshot)
        .await
    {
        return Ok(Observed::Unknown {
            reason: format!("reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}
