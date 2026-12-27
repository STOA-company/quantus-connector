//! A normal order-only ledger cannot link a cancellation receipt to its parent.
//! Keep that API conservative, and use the durable cancel port in the gateway.
use crate::{
    AttemptOutcome, CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, ClaimDecision,
    ClaimRequest, IntentKey, LedgerError, LedgerRecord, MarkCancelSentRequest, OrderLedgerPort,
};

pub(super) trait Journal: Sync {
    type Ledger: OrderLedgerPort + ?Sized;
    fn store(&self) -> &Self::Ledger;
    async fn claim(
        &self,
        claim: ClaimRequest,
        parent: &IntentKey,
    ) -> Result<ClaimDecision, LedgerError>;
    async fn ack(
        &self,
        key: &IntentKey,
        receipt: MarkCancelSentRequest,
    ) -> Result<LedgerRecord, LedgerError>;
}

pub(super) struct Standalone<'a, L: ?Sized>(pub &'a L);

impl<L: OrderLedgerPort + ?Sized> Journal for Standalone<'_, L> {
    type Ledger = L;
    fn store(&self) -> &L {
        self.0
    }

    async fn claim(
        &self,
        claim: ClaimRequest,
        _parent: &IntentKey,
    ) -> Result<ClaimDecision, LedgerError> {
        self.0.claim_sending(&claim).await
    }

    async fn ack(
        &self,
        key: &IntentKey,
        receipt: MarkCancelSentRequest,
    ) -> Result<LedgerRecord, LedgerError> {
        self.0
            .record_outcome(
                key,
                receipt.attempt_id,
                &AttemptOutcome::Unknown {
                    reason: "kiwoom_cancel_pending_reconcile".to_owned(),
                    observed_at: receipt.observed_at,
                },
            )
            .await
    }
}

pub(super) struct Linked<'a, L: ?Sized>(pub &'a L);

impl<L: CancelLedgerPort + ?Sized> Journal for Linked<'_, L> {
    type Ledger = L;
    fn store(&self) -> &L {
        self.0
    }

    async fn claim(
        &self,
        claim: ClaimRequest,
        parent: &IntentKey,
    ) -> Result<ClaimDecision, LedgerError> {
        self.0
            .claim_cancel_sending(&CancelClaimRequest {
                claim,
                parent_key: parent.clone(),
                attribution_mode: CancelAttributionMode::PerCancel,
                lease_secs: None,
            })
            .await
    }

    async fn ack(
        &self,
        key: &IntentKey,
        receipt: MarkCancelSentRequest,
    ) -> Result<LedgerRecord, LedgerError> {
        self.0.mark_cancel_sent(key, &receipt).await?;
        self.0
            .load_record(key)
            .await?
            .ok_or_else(|| LedgerError::new("kiwoom_missing_cancel_receipt"))
    }
}
