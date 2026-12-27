//! Read-only Korbit v2 order reconciliation via `GET /v2/orders` + conservation check.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::{
        korbit::read::KorbitReadClient,
        krw_common::{
            env::validate_krw_read_scope,
            order::KrwReconcileTarget,
            reconcile_eval::{evaluate_krw_reconcile, load_and_build_lookup},
            KrwObserved, KrwScope, KrwVenue,
        },
    },
    core::ConnectorError,
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

const KORBIT_OPEN: &[&str] = &["unfilled", "partially_filled", "partiallyFilled", "open"];
const KORBIT_FILLED: &[&str] = &["filled"];
const KORBIT_CANCELLED: &[&str] = &["canceled", "partiallyFilledCanceled", "expired"];

pub(crate) async fn reconcile_korbit_order<L, C>(
    client: &KorbitReadClient,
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
    validate_krw_read_scope(KrwVenue::Korbit, scope)?;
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
    let evaluated = evaluate_krw_reconcile(
        &scope.account_ref,
        &record,
        &snap,
        KORBIT_CANCELLED,
        KORBIT_FILLED,
        KORBIT_OPEN,
    );
    let snapshot = match evaluated {
        Observed::Known(s) => s,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}
