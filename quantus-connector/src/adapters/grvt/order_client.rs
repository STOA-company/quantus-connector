//! Guarded GRVT order client (`submit_order`, `cancel_order`) with double-evidence authorization,
//! active link binding, EIP-712 signing, strict envelope verification, and safe 401 recovery.
use std::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use qb_types::{
    time::{Clock, Deadline},
    Qty, Secret,
};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::grvt::{
        connect_types::GrvtLinkStorePort,
        env::{normalize_grvt_perp_instrument, GrvtEnv},
        http::GrvtHttpClient,
        order::{
            GrvtCancelOrderRequest, GrvtCancelSubmitOutcome, GrvtNewOrderRequest,
            GrvtOrderClientConfig, GrvtOrderDispatchOutcome, GrvtOrderError,
            GrvtOrderSubmitOutcome,
        },
        order_dispatch::{
            build_and_verify_cancel_body, dispatch_cancel_wire, dispatch_signed_order,
            verify_cancel_ledger_binding, GrvtOrderDispatchCtx,
        },
        order_fingerprint::{grvt_cancel_fingerprint, grvt_order_fingerprint},
        order_gate::{
            authorize_grvt_write, validate_grvt_guard_identity, validate_grvt_write_scope,
            verify_active_grvt_link, GrvtLinkExpectation, GrvtWriteGuard,
        },
        order_ledger::{
            claim_grvt_intent, finish_grvt_cancel_dispatch, finish_grvt_order_dispatch,
            GrvtClaimSlot, GrvtRecordCtx,
        },
        order_plan::{resolve_order_client_ids, validate_and_plan_order},
        order_wire::{build_sign_and_verify_order_wire, SignEnvelopeCtx},
        signing::{grvt_client_order_id, GrvtEip712SignerPort},
    },
    order::OrderLedgerPort,
};

/// Mandatory port bundle injected into [`GrvtOrderClient::submit_order`].
pub struct GrvtOrderPorts<'a, L, S, E>
where
    L: OrderLedgerPort + ?Sized,
    S: GrvtLinkStorePort + ?Sized,
    E: GrvtEip712SignerPort + ?Sized,
{
    pub ledger: &'a L,
    pub links: &'a S,
    pub signer: &'a E,
}

/// GRVT perpetual order client enforcing double evidence, active `GrvtLinkRecord` binding,
/// EIP-712 zero-fee signing, strict envelope verification, and `NoRetry` dispatch with 401 recovery.
///
/// Public write methods cannot be called without [`GrvtWriteGuard`] and [`GrvtOrderPorts`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{GrvtNewOrderRequest, GrvtOrderClient, Scope};
/// async fn unguarded_grvt_submit(
///     client: &GrvtOrderClient,
///     scope: &Scope,
///     req: &GrvtNewOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{GrvtCancelOrderRequest, GrvtOrderClient, Scope};
/// async fn unguarded_grvt_cancel(
///     client: &GrvtOrderClient,
///     scope: &Scope,
///     req: &GrvtCancelOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.cancel_order(scope, req, clock, deadline).await;
/// }
/// ```
pub struct GrvtOrderClient {
    env: GrvtEnv,
    http: GrvtHttpClient,
    api_key: Secret<String>,
    signer_address: String,
    signer_key_ref: String,
    builder_account_id: String,
    nonce_seq: AtomicU64,
}

impl fmt::Debug for GrvtOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrvtOrderClient")
            .field("env", &self.env)
            .field("signer_address", &self.signer_address)
            .field("builder_account_id", &self.builder_account_id)
            .field("api_key", &"[REDACTED]")
            .field("signer_key_ref", &"[REDACTED]")
            .finish()
    }
}

impl GrvtOrderClient {
    /// Builds a guarded GRVT order client targeting validated endpoints.
    pub fn new(config: GrvtOrderClientConfig) -> Result<Self, GrvtOrderError> {
        if config.env != GrvtEnv::Testnet {
            return Err(GrvtOrderError::invalid_config("grvt_live_mode_forbidden"));
        }
        let (signer_address, builder_account_id) = config.validate_and_normalize()?;
        let http = GrvtHttpClient::new(config.env, config.endpoint_overrides.as_ref())
            .map_err(|err| GrvtOrderError::invalid_config(err.to_string()))?;
        Ok(Self {
            env: config.env,
            http,
            api_key: config.api_key,
            signer_address,
            signer_key_ref: config.signer_key_ref,
            builder_account_id,
            nonce_seq: AtomicU64::new(1),
        })
    }

    /// Submits a guarded GRVT perpetual order (single or TP/SL OTO/OTOCO bulk).
    pub async fn submit_order<L, S, E, C>(
        &self,
        guard: &GrvtWriteGuard<'_>,
        request: &GrvtNewOrderRequest,
        ports: &GrvtOrderPorts<'_, L, S, E>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<GrvtOrderSubmitOutcome, GrvtOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        S: GrvtLinkStorePort + ?Sized,
        E: GrvtEip712SignerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_grvt_write_scope(guard.scope, self.env)?;
        validate_grvt_guard_identity(guard)?;
        let now = clock.now().map_err(|_| GrvtOrderError::ClockFailure)?;
        let link_expect = GrvtLinkExpectation {
            env: self.env,
            sub_account_id: &request.sub_account_id,
            builder_account_id: &self.builder_account_id,
            signer_address: &self.signer_address,
        };
        let _active = verify_active_grvt_link(ports.links, guard.scope, &link_expect, now).await?;
        let plan = validate_and_plan_order(request)?;
        verify_intent_matches_order(guard, &plan.native_instrument, request)?;
        let fingerprint = grvt_order_fingerprint(guard.scope, request)?;
        let grant = authorize_grvt_write(
            guard,
            plan.ref_notional,
            plan.bound_notional,
            &fingerprint,
            now,
        )?;
        let ids = resolve_order_client_ids(guard.intent_key, request)?;
        let attempt_id = match claim_grvt_intent(
            ports.ledger,
            guard,
            &fingerprint,
            &ids.parent,
            &plan.requested_qty,
            now,
        )
        .await?
        {
            GrvtClaimSlot::Acquired(id) => id,
            GrvtClaimSlot::Existing(record) => {
                return Ok(GrvtOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let rec_ctx = GrvtRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: ids.parent.clone(),
            requested_qty: &plan.requested_qty,
            claimed_at: now,
        };
        let sign_ctx = SignEnvelopeCtx {
            chain_id: self.env.chain_id(),
            signer_address: &self.signer_address,
            signer_key_ref: &self.signer_key_ref,
            builder_account_id: &self.builder_account_id,
            now,
            base_nonce: self.derive_order_nonce(now.utc().unix_timestamp_nanos(), &ids.parent),
        };
        let prepared =
            match build_sign_and_verify_order_wire(request, &plan, &ids, &sign_ctx, ports.signer) {
                Ok(wire) => wire,
                Err(err) => {
                    let reason = format!("post_claim_sign_or_verify_failed:{err}");
                    let out = GrvtOrderDispatchOutcome::Unknown {
                        reason: reason.clone(),
                    };
                    return Ok(finish_grvt_order_dispatch(
                        ports.ledger,
                        rec_ctx,
                        out,
                        Some(reason),
                        clock,
                    )
                    .await);
                }
            };
        let dispatch_ctx = GrvtOrderDispatchCtx {
            http: &self.http,
            api_key: &self.api_key,
            scope: guard.scope,
            sub_account_id: &request.sub_account_id,
            expected_native: &plan.native_instrument,
        };
        let outcome = dispatch_signed_order(&dispatch_ctx, grant, &prepared, clock, deadline).await;
        Ok(finish_grvt_order_dispatch(ports.ledger, rec_ctx, outcome, None, clock).await)
    }

    /// Cancels a single GRVT order after ledger pre-lookup, active link verification, and double evidence.
    ///
    /// Returns `CancelPendingReconcile` (`Unknown` in ledger) on exchange ACK; final status must be
    /// confirmed via read-only `grvt_order_status` / `grvt_reconcile_order`.
    pub async fn cancel_order<L, S, C>(
        &self,
        guard: &GrvtWriteGuard<'_>,
        request: &GrvtCancelOrderRequest,
        ledger: &L,
        links: &S,
        clock: &C,
        deadline: Deadline,
    ) -> Result<GrvtCancelSubmitOutcome, GrvtOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        S: GrvtLinkStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_grvt_write_scope(guard.scope, self.env)?;
        validate_grvt_guard_identity(guard)?;
        let now = clock.now().map_err(|_| GrvtOrderError::ClockFailure)?;
        let _native = verify_cancel_ledger_binding(ledger, guard.scope, request).await?;
        let link_expect = GrvtLinkExpectation {
            env: self.env,
            sub_account_id: &request.sub_account_id,
            builder_account_id: &self.builder_account_id,
            signer_address: &self.signer_address,
        };
        let _active = verify_active_grvt_link(links, guard.scope, &link_expect, now).await?;
        let fingerprint = grvt_cancel_fingerprint(guard.scope, request)?;
        let grant = authorize_grvt_write(guard, Decimal::ZERO, Decimal::ZERO, &fingerprint, now)?;
        let zero_qty = Qty::parse("0")
            .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_cancel_qty_init_failed"))?;
        let cancel_cid = grvt_client_order_id(&guard.intent_key.client_order_id());
        let attempt_id =
            match claim_grvt_intent(ledger, guard, &fingerprint, &cancel_cid, &zero_qty, now)
                .await?
            {
                GrvtClaimSlot::Acquired(id) => id,
                GrvtClaimSlot::Existing(record) => {
                    return Ok(GrvtCancelSubmitOutcome::AlreadyRecorded { record });
                }
            };
        let body = build_and_verify_cancel_body(&request.sub_account_id, &request.order_id)?;
        let outcome = dispatch_cancel_wire(
            &self.http,
            &self.api_key,
            grant,
            guard.scope,
            &request.order_id,
            body,
            deadline,
        )
        .await;
        let rec_ctx = GrvtRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: cancel_cid,
            requested_qty: &zero_qty,
            claimed_at: now,
        };
        Ok(finish_grvt_cancel_dispatch(ledger, rec_ctx, outcome, clock).await)
    }

    fn derive_order_nonce(&self, now_ns: i128, client_order_id: &str) -> u32 {
        let seq = self.nonce_seq.fetch_add(1, Ordering::Relaxed);
        let mut hasher = Sha256::new();
        hasher.update(now_ns.to_be_bytes());
        hasher.update(seq.to_be_bytes());
        hasher.update(client_order_id.as_bytes());
        let digest = hasher.finalize();
        let mut bytes = [0_u8; 4];
        if let Some(head) = digest.get(..4) {
            bytes.copy_from_slice(head);
        }
        u32::from_be_bytes(bytes)
    }
}

fn verify_intent_matches_order(
    guard: &GrvtWriteGuard<'_>,
    native_instrument: &str,
    request: &GrvtNewOrderRequest,
) -> Result<(), GrvtOrderError> {
    let intent_inst = normalize_grvt_perp_instrument(&guard.intent_key.instrument_id)
        .map_err(GrvtOrderError::pre_send_rejected)?;
    if intent_inst.native != native_instrument {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_intent_instrument_mismatch",
        ));
    }
    if guard.intent_key.side != request.side {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_intent_side_mismatch",
        ));
    }
    Ok(())
}
