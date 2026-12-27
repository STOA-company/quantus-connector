//! Reconciliation on the KB read transport.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    core::{ConnectorError, Scope},
    Broker, CancelLedgerPort, OrderLedgerPort, ReconcileSnapshot,
};

use super::{
    reconcile::reconcile_kb_order,
    reconcile_cancel::reconcile_kb_cancel,
    types::{KbCancelReconcileTarget, KbReconcileTarget},
};

impl<M> Broker<M> {
    /// Reconciles a KB order and persists verified broker observations on its intent.
    pub async fn kb_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &KbReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_kb_order(
            &self.require_kb()?.transport,
            scope,
            target,
            ledger,
            clock,
            deadline,
        )
        .await
    }

    /// Reconciles the parent of a KB cancellation and applies the cumulative attribution rule.
    ///
    /// A known result is the parent snapshot. The cancel link records whether the cancellation
    /// was fully consumed or superseded when its parent closed.
    pub async fn kb_reconcile_cancel<L, C>(
        &self,
        scope: &Scope,
        target: &KbCancelReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_kb_cancel(
            &self.require_kb()?.transport,
            scope,
            target,
            ledger,
            clock,
            deadline,
        )
        .await
    }
}
