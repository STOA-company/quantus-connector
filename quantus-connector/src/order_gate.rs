//! Guarded order submission gate enforcing double evidence, atomic ledger claim, and single POST.
use std::fmt;

use qb_http_client::{Method, NoRetry};
use qb_types::time::{Clock, Deadline, UtcInstant};
use rust_decimal::Decimal;

use crate::{
    core::{classify_http_error, ConfirmedIntent, WritePermit},
    mock_origin::normalize_mock_origin,
    order::{
        ApprovalRecord, AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord,
        OrderLedgerPort, OrderRequest, PayloadFingerprint, PolicySnapshot,
    },
    order_policy::{
        build_order_headers, build_wire_request, finalize_http_response, not_sent_result,
        post_dispatch_error, validate_request_and_notional, verify_approval, verify_policy,
        verify_token_binding, DispatchResult,
    },
};

pub(crate) const ORDER_POST_PATH: &str = "/api/v1/orders";

/// Configuration for the guarded order submission gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderGateConfig {
    pub base_url: String,
}

impl OrderGateConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
        }
    }
}

/// Details of a payload conflict for an existing economic `IntentKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadConflict {
    pub intent_key: IntentKey,
    pub existing_fingerprint: PayloadFingerprint,
    pub requested_fingerprint: PayloadFingerprint,
}

/// Explicit rejection or failure returned by [`OrderGate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderGateError {
    InvalidConfig { reason: String },
    InvalidRequest { reason: String },
    PolicyRejected { reason: String },
    ApprovalRejected { reason: String },
    Conflict(Box<PayloadConflict>),
    LedgerUnavailable { reason: String },
    ClockFailure,
}

impl OrderGateError {
    pub(crate) fn invalid_config(reason: impl Into<String>) -> Self {
        Self::InvalidConfig {
            reason: reason.into(),
        }
    }

    pub(crate) fn invalid_request(reason: impl Into<String>) -> Self {
        Self::InvalidRequest {
            reason: reason.into(),
        }
    }

    pub(crate) fn policy_rejected(reason: impl Into<String>) -> Self {
        Self::PolicyRejected {
            reason: reason.into(),
        }
    }

    pub(crate) fn approval_rejected(reason: impl Into<String>) -> Self {
        Self::ApprovalRejected {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for OrderGateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid order gate config: {reason}"),
            Self::InvalidRequest { reason } => write!(f, "invalid order request: {reason}"),
            Self::PolicyRejected { reason } => write!(f, "order policy rejected: {reason}"),
            Self::ApprovalRejected { reason } => write!(f, "order approval rejected: {reason}"),
            Self::Conflict(conflict) => write!(
                f,
                "payload conflict for intent {}:{}",
                conflict.intent_key.round_id, conflict.intent_key.leg_seq
            ),
            Self::LedgerUnavailable { reason } => write!(f, "order ledger unavailable: {reason}"),
            Self::ClockFailure => f.write_str("order gate clock unavailable"),
        }
    }
}

impl std::error::Error for OrderGateError {}

/// Result of calling [`OrderGate::submit_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// A new ledger claim succeeded and at most one `NoRetry::send` attempt was executed.
    ///
    /// Once `claim_sending` succeeds, `submit_order` always returns `Ok(SubmitOutcome::Dispatched)`
    /// (even on post-dispatch clock or ledger persistence failures) so callers never confuse an
    /// already-dispatched attempt with a pre-send rejection.
    Dispatched {
        attempt_id: u64,
        client_order_id: String,
        outcome: AttemptOutcome,
        /// Broker-assigned vendor ID if observed on the wire, preserved even when outcome
        /// persistence or post-dispatch clock lookup fails.
        observed_vendor_id: Option<String>,
        record: Option<Box<LedgerRecord>>,
    },
    /// The economic intent key already existed with the same payload fingerprint; 0 writes sent.
    AlreadyRecorded { record: Box<LedgerRecord> },
}

/// Move-only internal token uniting verified policy permit, confirmed intent, and ledger claim.
struct DispatchGrant {
    permit: WritePermit,
    intent: ConfirmedIntent,
    attempt_id: u64,
    expected_qty: Decimal,
    client_order_id: String,
    claimed_at: UtcInstant,
}

impl DispatchGrant {
    fn seal(
        permit: WritePermit,
        intent: ConfirmedIntent,
        attempt_id: u64,
        expected_qty: Decimal,
        client_order_id: String,
        claimed_at: UtcInstant,
    ) -> Self {
        Self {
            permit,
            intent,
            attempt_id,
            expected_qty,
            client_order_id,
            claimed_at,
        }
    }
}

/// Single-dispatch order gate requiring valid policy, matching approval, and atomic ledger claim.
pub struct OrderGate {
    origin: String,
    http: NoRetry,
}

impl fmt::Debug for OrderGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrderGate")
            .field("origin", &self.origin)
            .finish()
    }
}

impl OrderGate {
    /// Constructs a guarded order gate restricted to loopback and mock hosts.
    pub fn new(config: OrderGateConfig) -> Result<Self, OrderGateError> {
        let origin = normalize_mock_origin(&config.base_url, ORDER_POST_PATH)
            .map_err(|_| OrderGateError::invalid_config("invalid_order_base_url"))?;
        let http = NoRetry::new()
            .map_err(|_| OrderGateError::invalid_config("http_client_init_failed"))?;
        Ok(Self { origin, http })
    }

    /// Verifies policy, approval, and atomic ledger claim before dispatching at most one POST.
    pub async fn submit_order<L, C>(
        &self,
        policy: &PolicySnapshot,
        approval: &ApprovalRecord,
        request: &OrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<SubmitOutcome, OrderGateError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let (qty_dec, notional_dec) = validate_request_and_notional(request)?;
        let fingerprint = PayloadFingerprint::compute(request)?;
        let now = clock.now().map_err(|_| OrderGateError::ClockFailure)?;

        let permit = verify_policy(policy, request, notional_dec, now)?;
        let confirmed = verify_approval(approval, request, &fingerprint, policy.generation, now)?;
        verify_token_binding(&permit, &confirmed)?;

        let client_order_id = request.intent_key.client_order_id();
        let attempt_id = match claim_intent(
            ledger,
            request,
            &fingerprint,
            &client_order_id,
            policy.generation,
            now,
        )
        .await?
        {
            ClaimSlot::Acquired(id) => id,
            ClaimSlot::Existing(record) => {
                return Ok(SubmitOutcome::AlreadyRecorded { record });
            }
        };

        let grant = DispatchGrant::seal(
            permit,
            confirmed,
            attempt_id,
            qty_dec,
            client_order_id.clone(),
            now,
        );
        let dispatch = self.dispatch_once(grant, request, clock, deadline).await;
        Ok(finish_dispatch(
            ledger,
            request,
            attempt_id,
            client_order_id,
            dispatch,
            clock,
        )
        .await)
    }

    async fn dispatch_once<C: Clock + ?Sized>(
        &self,
        grant: DispatchGrant,
        request: &OrderRequest,
        clock: &C,
        deadline: Deadline,
    ) -> DispatchResult {
        let _consumed_attempt = grant.attempt_id;
        let wire_req = build_wire_request(
            &grant.permit,
            &grant.intent,
            request,
            &grant.client_order_id,
        );
        let Ok(body) = serde_json::to_vec(&wire_req) else {
            return not_sent_result("order_body_serialize_failed", grant.claimed_at, clock);
        };
        let Ok(headers) = build_order_headers(
            &grant.client_order_id,
            &request.scope.request_id,
            grant.intent.fingerprint.as_str(),
            &grant.intent.approval_ref,
        ) else {
            return not_sent_result("invalid_order_request_headers", grant.claimed_at, clock);
        };
        if !NoRetry::preserves_target(&self.origin, ORDER_POST_PATH) {
            return not_sent_result("invalid_order_target", grant.claimed_at, clock);
        }
        let url = format!("{}{ORDER_POST_PATH}", self.origin);
        let response = match self
            .http
            .send(deadline, Method::POST, &url, headers, body)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return post_dispatch_error(classify_http_error(error), grant.claimed_at, clock);
            }
        };
        finalize_http_response(
            response,
            &grant.client_order_id,
            grant.expected_qty,
            grant.claimed_at,
            clock,
        )
        .await
    }
}

enum ClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

async fn claim_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    request: &OrderRequest,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    generation: u64,
    claimed_at: UtcInstant,
) -> Result<ClaimSlot, OrderGateError> {
    let claim = ClaimRequest {
        intent_key: request.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: request.quantity.clone(),
        order_currency: request.price.currency().clone(),
        generation,
        claimed_at,
    };
    match ledger.claim_sending(&claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(ClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(ClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(OrderGateError::Conflict(Box::new(PayloadConflict {
            intent_key: request.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(OrderGateError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(error) => Err(OrderGateError::LedgerUnavailable {
            reason: error.reason,
        }),
    }
}

async fn finish_dispatch<L, C>(
    ledger: &L,
    request: &OrderRequest,
    attempt_id: u64,
    client_order_id: String,
    dispatch: DispatchResult,
    clock: &C,
) -> SubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    match dispatch {
        DispatchResult::Recordable(outcome) => {
            persist_attempt_outcome(ledger, request, attempt_id, client_order_id, outcome, clock)
                .await
        }
        DispatchResult::PostDispatchClockFailed {
            reason,
            observed_vendor_id,
            fallback_at,
        } => SubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: AttemptOutcome::Unknown {
                reason,
                observed_at: fallback_at,
            },
            observed_vendor_id,
            record: None,
        },
    }
}

async fn persist_attempt_outcome<L, C>(
    ledger: &L,
    request: &OrderRequest,
    attempt_id: u64,
    client_order_id: String,
    outcome: AttemptOutcome,
    clock: &C,
) -> SubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_vendor_id = outcome.vendor_id().map(str::to_owned);
    let fallback_at = outcome.observed_at();
    match ledger
        .record_outcome(&request.intent_key, attempt_id, &outcome)
        .await
    {
        Ok(saved) => SubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            observed_vendor_id,
            record: Some(Box::new(saved)),
        },
        Err(error) => {
            let observed_at = clock.now().unwrap_or(fallback_at);
            SubmitOutcome::Dispatched {
                attempt_id,
                client_order_id,
                outcome: AttemptOutcome::Unknown {
                    reason: format!("ledger_record_outcome_failed:{}", error.reason),
                    observed_at,
                },
                observed_vendor_id,
                record: None,
            }
        }
    }
}
