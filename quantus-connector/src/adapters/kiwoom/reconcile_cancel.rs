//! A short kt10003 receipt stays unknown until kt00007 proves the parent closed.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use super::{
    auth::kst_today_yyyymmdd,
    parse::{is_valid_kr_order_no, parse_positive_whole_qty},
    reconcile::reconcile_order,
    reconcile_eval::EvaluatedKiwoomOrder,
    types::KiwoomReconcileTarget,
};
use crate::{
    Broker, CancelAttributionMode, CancelLedgerPort, CancelLinkRecord, CancelLinkState,
    ConnectorError, LedgerRecord, LedgerState, Market, ReconcileSnapshot, Scope,
};

const PENDING: &str = "kiwoom_cancel_pending_reconcile";
pub(super) const PARTIAL: &str = "kiwoom_partial_cancel_ack:";

pub(super) struct Receipt {
    id: String,
    requested: u64,
    acknowledged: u64,
    pub(super) trade_date: String,
}

impl Receipt {
    fn from_record(link: &CancelLinkRecord, record: LedgerRecord) -> Option<Self> {
        if record.intent_key != link.cancel_key || record.requested_qty != link.requested_cancel_qty
        {
            return None;
        }
        let requested = parse_positive_whole_qty(&record.requested_qty, PENDING).ok()?;
        let (id, acknowledged, observed_at) = match record.state {
            LedgerState::Accepted {
                vendor_id,
                accepted_qty,
                observed_at,
            } if accepted_qty == record.requested_qty => (vendor_id, requested, observed_at),
            LedgerState::Unknown {
                reason,
                observed_at,
            } => {
                let (id, qty) = reason.strip_prefix(PARTIAL)?.split_once(':')?;
                let qty = qty.parse::<u64>().ok()?;
                if qty == 0 || qty >= requested {
                    return None;
                }
                (id.to_owned(), qty, observed_at)
            }
            LedgerState::Sending
            | LedgerState::NotSent { .. }
            | LedgerState::Rejected { .. }
            | LedgerState::Accepted { .. } => return None,
        };
        if !is_valid_kr_order_no(&id)
            || link
                .broker_cancel_id
                .as_ref()
                .is_some_and(|prior| prior != &id)
        {
            return None;
        }
        Some(Self {
            id,
            requested,
            acknowledged,
            trade_date: kst_today_yyyymmdd(observed_at),
        })
    }

    pub(super) fn matches_parent(&self, record: &LedgerRecord, order_id: &str) -> bool {
        matches!(&record.state, LedgerState::Accepted { vendor_id, observed_at, .. }
            if vendor_id == order_id && kst_today_yyyymmdd(*observed_at) == self.trade_date)
    }

    // Only fresh rows count. A previous snapshot may contain historical cancels.
    pub(super) fn matches(&self, eval: &EvaluatedKiwoomOrder, parent: &LedgerRecord) -> bool {
        let Some((_, actual)) = eval.confirmed_cancels.iter().find(|(id, _)| id == &self.id) else {
            return false;
        };
        if eval
            .row
            .side
            .is_some_and(|side| side != parent.intent_key.side)
            || *actual == 0
            || *actual > self.requested
            || (self.acknowledged < self.requested && *actual != self.acknowledged)
        {
            return false;
        }
        if *actual == self.requested {
            return true;
        }
        // The ACK may echo the requested quantity or report what was cancelled.
        // A different cancel never accounts for the shortfall.
        eval.explicit_cancel_quantities
            && eval.row.side == Some(parent.intent_key.side)
            && eval.remaining == 0
            && eval.filled >= self.requested - *actual
    }

    async fn attribute<L: CancelLedgerPort + ?Sized>(
        &self,
        ledger: &L,
        mut link: CancelLinkRecord,
        snapshot: &ReconcileSnapshot,
    ) -> Option<()> {
        let actual = snapshot.cancels.get(&self.id)?;
        if link.link_state == CancelLinkState::Sent {
            link = ledger
                .consume_cancel(&link.cancel_key, Some(&self.id))
                .await
                .ok()?;
            if link.broker_cancel_id.as_ref() != Some(&self.id) || link.consumed_qty != actual.qty {
                return None;
            }
            if link.link_state == CancelLinkState::Sent && actual.qty != link.requested_cancel_qty {
                // The parent was proven closed before saving. If this operation
                // fails, retry reconciliation, never the cancel POST.
                link = ledger
                    .close_cancel_parent_closed(&link.cancel_key)
                    .await
                    .ok()?;
            }
        }
        let terminal = if actual.qty == link.requested_cancel_qty {
            CancelLinkState::Consumed
        } else {
            CancelLinkState::SupersededParentClosed
        };
        (link.link_state == terminal
            && link.broker_cancel_id.as_ref() == Some(&self.id)
            && link.consumed_qty == actual.qty)
            .then_some(())
    }
}

impl<M> Broker<M> {
    /// Reconciles a KR order or a linked cancel against the original order's kt00007 history.
    pub async fn kiwoom_reconcile_linked<L: CancelLedgerPort + ?Sized, C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        target: &KiwoomReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError> {
        let pending = || {
            Ok(Observed::Unknown {
                reason: PENDING.to_owned(),
            })
        };
        let link = match ledger.load_cancel_link(&target.intent_key).await {
            Ok(Some(link)) => link,
            Ok(None) => {
                return self
                    .kiwoom_reconcile_order(scope, target, ledger, clock, deadline)
                    .await
            }
            Err(_) => return pending(),
        };
        if scope.market != Market::Kr
            || link.cancel_key != target.intent_key
            || link.cancel_key.account_id != scope.account_ref
            || link.cancel_key.instrument_id != target.symbol
            || link.parent_key.account_id != scope.account_ref
            || link.parent_key.instrument_id != target.symbol
            || link.parent_key.side != link.cancel_key.side
            || link.attribution_mode != CancelAttributionMode::PerCancel
            || !matches!(
                link.link_state,
                CancelLinkState::Sent
                    | CancelLinkState::Consumed
                    | CancelLinkState::SupersededParentClosed
            )
        {
            return pending();
        }
        let Ok(Some(record)) = ledger.load_record(&link.cancel_key).await else {
            return pending();
        };
        let Some(receipt) = Receipt::from_record(&link, record) else {
            return pending();
        };
        let parent =
            KiwoomReconcileTarget::new(link.parent_key.clone(), &target.order_id, &target.symbol);
        let Ok(Observed::Known(snapshot)) = reconcile_order(
            &self.require_kiwoom()?.transport,
            scope,
            &parent,
            ledger,
            clock,
            deadline,
            Some(&receipt),
        )
        .await
        else {
            return pending();
        };
        if receipt.attribute(ledger, link, &snapshot).await.is_none() {
            return pending();
        }
        Ok(Observed::Known(snapshot))
    }
}
