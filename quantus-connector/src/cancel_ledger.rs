//! Durable cancellation attribution ledger contract.
use std::future::Future;

use qb_types::{time::UtcInstant, Qty};

use crate::{ClaimDecision, ClaimRequest, IntentKey, LedgerError, OrderLedgerPort};

pub const DEFAULT_CANCEL_LEASE_SECS: u64 = 120;
pub const MIN_CANCEL_LEASE_SECS: u64 = 1;
pub const MAX_CANCEL_LEASE_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelAttributionMode {
    PerCancel,
    Cumulative,
}

impl CancelAttributionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerCancel => "per_cancel",
            Self::Cumulative => "cumulative",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, LedgerError> {
        match raw {
            "per_cancel" => Ok(Self::PerCancel),
            "cumulative" => Ok(Self::Cumulative),
            _ => Err(LedgerError::new("invalid_cancel_attribution_mode")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelLinkState {
    Sending,
    Sent,
    Consumed,
    SupersededParentClosed,
    VoidNotSent,
}

impl CancelLinkState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Consumed => "consumed",
            Self::SupersededParentClosed => "superseded_parent_closed",
            Self::VoidNotSent => "void_not_sent",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, LedgerError> {
        match raw {
            "sending" => Ok(Self::Sending),
            "sent" => Ok(Self::Sent),
            "consumed" => Ok(Self::Consumed),
            "superseded_parent_closed" => Ok(Self::SupersededParentClosed),
            "void_not_sent" => Ok(Self::VoidNotSent),
            _ => Err(LedgerError::new("invalid_cancel_link_state")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelClaimRequest {
    pub claim: ClaimRequest,
    pub parent_key: IntentKey,
    pub attribution_mode: CancelAttributionMode,
    pub lease_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkCancelSentRequest {
    pub attempt_id: u64,
    pub vendor_id: String,
    pub accepted_qty: Qty,
    pub observed_at: UtcInstant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelLinkRecord {
    pub cancel_key: IntentKey,
    pub parent_key: IntentKey,
    pub attribution_mode: CancelAttributionMode,
    pub requested_cancel_qty: Qty,
    pub broker_cancel_id: Option<String>,
    pub consumed_qty: Qty,
    pub link_state: CancelLinkState,
    pub lease_until: Option<UtcInstant>,
    pub closed_evidence: Option<String>,
}

pub trait CancelLedgerPort: OrderLedgerPort + Send + Sync {
    fn claim_cancel_sending<'a>(
        &'a self,
        request: &'a CancelClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a;
    /// Like [`Self::claim_cancel_sending`], for venues that can only cancel whole orders: under the
    /// same lock it also requires the claimed quantity to equal the parent's current unfilled
    /// remainder. Ledgers without this check refuse.
    fn claim_full_remaining_cancel_sending<'a>(
        &'a self,
        _request: &'a CancelClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        async { Err(LedgerError::new("full_remaining_cancel_unsupported")) }
    }
    fn mark_cancel_sent<'a>(
        &'a self,
        cancel_key: &'a IntentKey,
        input: &'a MarkCancelSentRequest,
    ) -> impl Future<Output = Result<CancelLinkRecord, LedgerError>> + Send + 'a;
    fn consume_cancel<'a>(
        &'a self,
        cancel_key: &'a IntentKey,
        broker_cancel_id: Option<&'a str>,
    ) -> impl Future<Output = Result<CancelLinkRecord, LedgerError>> + Send + 'a;
    fn close_cancel_parent_closed<'a>(
        &'a self,
        cancel_key: &'a IntentKey,
    ) -> impl Future<Output = Result<CancelLinkRecord, LedgerError>> + Send + 'a;
    fn expire_stale_sending_for_account<'a>(
        &'a self,
        account_id: &'a str,
        now: UtcInstant,
    ) -> impl Future<Output = Result<Vec<IntentKey>, LedgerError>> + Send + 'a;
    fn load_cancel_link<'a>(
        &'a self,
        cancel_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<CancelLinkRecord>, LedgerError>> + Send + 'a;
}
