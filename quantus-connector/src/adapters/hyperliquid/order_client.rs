//! Fail-closed Hyperliquid `/exchange` order, parent-linked cancel, and offline approval client.
use std::{fmt, sync::Arc};

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Qty,
};
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        account_binding::HlAccountBinding,
        env::{
            hl_normalize_address, HlBuilderConfig, HlEnv, HlFeatureGate, HL_MAX_ACTION_EXPIRY_MS,
        },
        errors::{HlError, HlErrorKind},
        exchange_wire::{
            hl_build_approve_agent_json, hl_build_approve_builder_fee_json,
            hl_build_exchange_envelope,
        },
        exposure::HlExposureTracker,
        exposure_book::SnapshotId,
        http::HlHttpClient,
        nonce::HlNoncePool,
        order::{
            HlNewOrderRequest, HlOrderClientConfig, HlOrderSubmitOutcome, HlSignedExchangeEnvelope,
        },
        order_dispatch::{
            claim_hl_intent, instant_to_ms, send_and_record_order, ClaimSlot, OrderSendCtx,
            PreparedDispatch,
        },
        order_gate::{hl_gate_new_order, HlGateCtx, HlWriteGuard},
        order_wire::{HlOrderWire, HlTypedL1Action},
        signing::{hl_recover_signer_from_digest, HlSignerPort},
        signing_eip712::{hl_action_hash, hl_phantom_agent_digest},
    },
    order::{OrderLedgerPort, OrderSide},
};

/// Guarded Hyperliquid `/exchange` order client enforcing fail-closed gates, account/signer/vault
/// binding, origin-bound catalog verification, serialized exposure reservations, ledger generation
/// fencing, signer-scoped durable nonces, client-verified L1 digests, and signed `expiresAfter`.
pub struct HlOrderClient<S: HlSignerPort> {
    pub(super) http: HlHttpClient,
    signer: S,
    pub(super) account: HlAccountBinding,
    feature_gate: HlFeatureGate,
    signer_key_ref: String,
    builder: Option<HlBuilderConfig>,
    max_gross_leverage: Decimal,
    nonce_pool: Arc<HlNoncePool>,
    exposure_tracker: Arc<HlExposureTracker>,
    exposure_owner_since: Option<UtcInstant>,
}

impl<S: HlSignerPort> fmt::Debug for HlOrderClient<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlOrderClient")
            .field("env", &self.http.env())
            .field("account", &self.account)
            .field("feature_gate", &self.feature_gate)
            .field("signer_key_ref", &"[REDACTED]")
            .field("builder", &self.builder)
            .field("max_gross_leverage", &self.max_gross_leverage)
            .finish()
    }
}

impl<S: HlSignerPort> HlOrderClient<S> {
    pub fn new(config: HlOrderClientConfig, signer: S) -> Result<Self, HlError> {
        if config.signer_key_ref.trim().is_empty() {
            return Err(HlError::signature("hl_empty_signer_key_ref"));
        }
        let account = config.account.normalized()?;
        if account.env != config.env {
            return Err(HlError::invalid_order("hl_client_account_env_mismatch"));
        }
        if let Some(ref b) = config.builder {
            b.validate()?;
        }
        if config.max_gross_leverage <= Decimal::ZERO {
            return Err(HlError::leverage_limit(
                "hl_non_positive_max_gross_leverage",
            ));
        }
        // Same hard cap as the planner: this adapter never trades above 1x gross.
        if config.max_gross_leverage > Decimal::ONE {
            return Err(HlError::leverage_limit("hl_max_gross_leverage_above_1x"));
        }
        let http = HlHttpClient::new(
            config.env,
            config.base_url_override.as_deref(),
            config.allow_external_host,
        )
        .map_err(|err| HlError::new(HlErrorKind::ForbiddenHost, err.to_string()))?;
        let nonce_pool = match config.nonce_pool {
            Some(pool) => pool,
            None => HlNoncePool::shared_for_signer(config.env, &account.authorized_signer_address)?,
        };
        let exposure_tracker = match config.exposure_tracker {
            Some(tracker) => tracker,
            None => {
                HlExposureTracker::shared_for_wallet(config.env, account.trading_user_address())?
            }
        };
        Ok(Self {
            http,
            signer,
            account,
            feature_gate: config.feature_gate,
            signer_key_ref: config.signer_key_ref,
            builder: config.builder,
            max_gross_leverage: config.max_gross_leverage,
            nonce_pool,
            exposure_tracker,
            exposure_owner_since: config.exposure_owner_since,
        })
    }

    pub const fn env(&self) -> HlEnv {
        self.http.env()
    }

    pub fn account(&self) -> &HlAccountBinding {
        &self.account
    }

    /// Submits a single perpetual order through serialized exposure reservation, fail-closed gates,
    /// client-recomputed L1 digest verification, atomic ledger claim, and sealed `POST /exchange`.
    pub async fn submit_order<L, C>(
        &self,
        guard: &HlWriteGuard<'_>,
        request: &HlNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<HlOrderSubmitOutcome, HlError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if deadline.remaining().is_none_or(|rem| rem.is_zero()) {
            return Err(HlError::new(
                HlErrorKind::HttpError,
                "hl_deadline_expired_before_claim",
            ));
        }
        let now = clock
            .now()
            .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_clock_failure"))?;
        let gate_ctx = self.gate_ctx();
        let ((validated, requested_qty, action), reservation_token) =
            self.exposure_tracker.evaluate_and_reserve(
                guard.intent_key,
                SnapshotId::of(&request.exposure),
                now,
                |pending| {
                    let (validated, leg) =
                        hl_gate_new_order(&gate_ctx, guard, request, pending, now)?;
                    let (requested_qty, action) = build_order_action(&validated, request)?;
                    Ok(((validated, requested_qty, action), leg))
                },
            )?;
        let prepared = match self
            .prepare_signed_l1(
                &action,
                validated.cloid.clone(),
                now,
                validated.earliest_evidence_expiry,
                guard.scope.mode,
                ledger,
            )
            .await
        {
            Ok(p) => p,
            Err(err) => {
                self.exposure_tracker
                    .release_token(guard.intent_key, reservation_token);
                return Err(err);
            }
        };
        let attempt_id = match claim_hl_intent(
            guard,
            &validated.fingerprint,
            &validated.cloid,
            &requested_qty,
            now,
            ledger,
        )
        .await
        {
            Ok(ClaimSlot::Claimed(id)) => id,
            Ok(ClaimSlot::AlreadyClaimed(record)) => {
                self.exposure_tracker
                    .release_token(guard.intent_key, reservation_token);
                return Ok(HlOrderSubmitOutcome::IdempotentReplay {
                    cloid: record.client_order_id.clone(),
                    record,
                });
            }
            Err(err) => {
                self.exposure_tracker
                    .release_token(guard.intent_key, reservation_token);
                return Err(err);
            }
        };
        let send_ctx = OrderSendCtx {
            guard,
            prepared,
            order_type: request.order_type,
            attempt_id,
            requested_qty_dec: validated.size,
            requested_qty,
            claimed_at: now,
            exposure_tracker: &self.exposure_tracker,
            reservation_token,
        };
        send_and_record_order(&self.http, send_ctx, ledger, clock, deadline).await
    }

    /// Builds and signs a main-wallet `ApproveBuilderFee` `/exchange` envelope offline (never dispatches).
    pub fn build_signed_approve_builder_fee(
        &self,
        main_wallet_key_ref: &str,
        builder: &HlBuilderConfig,
        nonce_ms: u64,
    ) -> Result<HlSignedExchangeEnvelope, HlError> {
        builder.validate()?;
        let max_fee_rate = builder.max_fee_rate_percent_str();
        let signed = self.signer.sign_approve_builder_fee(
            main_wallet_key_ref,
            self.env(),
            &max_fee_rate,
            &builder.builder_address,
            nonce_ms,
        )?;
        let action = hl_build_approve_builder_fee_json(
            self.env(),
            &max_fee_rate,
            &builder.builder_address,
            nonce_ms,
        )?;
        let body = hl_build_exchange_envelope(action, nonce_ms, &signed.signature, None, None);
        Ok(HlSignedExchangeEnvelope {
            nonce: nonce_ms,
            signer_address: signed.signer_address,
            signature: signed.signature,
            body,
        })
    }

    /// Builds and signs a main-wallet `ApproveAgent` `/exchange` envelope offline (never dispatches).
    pub fn build_signed_approve_agent(
        &self,
        main_wallet_key_ref: &str,
        agent_address: &str,
        agent_name: Option<&str>,
        nonce_ms: u64,
    ) -> Result<HlSignedExchangeEnvelope, HlError> {
        let norm_agent = hl_normalize_address(agent_address)?;
        let signed = self.signer.sign_approve_agent(
            main_wallet_key_ref,
            self.env(),
            &norm_agent,
            agent_name.unwrap_or(""),
            nonce_ms,
        )?;
        let action = hl_build_approve_agent_json(self.env(), &norm_agent, agent_name, nonce_ms)?;
        let body = hl_build_exchange_envelope(action, nonce_ms, &signed.signature, None, None);
        Ok(HlSignedExchangeEnvelope {
            nonce: nonce_ms,
            signer_address: signed.signer_address,
            signature: signed.signature,
            body,
        })
    }

    pub(super) fn gate_ctx(&self) -> HlGateCtx<'_> {
        HlGateCtx {
            env: self.env(),
            expected_origin: self.http.origin(),
            client_account: &self.account,
            gate: self.feature_gate,
            max_gross_leverage: self.max_gross_leverage,
            configured_builder: self.builder.as_ref(),
            exposure_owner_since: self.exposure_owner_since,
        }
    }

    pub(super) async fn prepare_signed_l1<L: OrderLedgerPort + ?Sized>(
        &self,
        action: &HlTypedL1Action,
        cloid: String,
        now: UtcInstant,
        earliest_evidence_expiry: UtcInstant,
        mode: crate::core::Mode,
        ledger: &L,
    ) -> Result<PreparedDispatch, HlError> {
        let now_ms = instant_to_ms(now)?;
        let evidence_exp_ms = instant_to_ms(earliest_evidence_expiry)?;
        let nonce = self
            .nonce_pool
            .allocate_with_ledger(
                self.env(),
                &self.account.authorized_signer_address,
                now_ms,
                now,
                mode,
                ledger,
            )
            .await?;
        let expires_after = evidence_exp_ms.min(now_ms.saturating_add(HL_MAX_ACTION_EXPIRY_MS));
        if expires_after <= nonce {
            return Err(HlError::live_mode_forbidden(
                "hl_action_expiry_not_after_nonce",
            ));
        }
        let (mp_action, js_action) = action.to_msgpack_and_json()?;
        let expected_hash = hl_action_hash(
            &mp_action,
            self.account.vault_address.as_deref(),
            nonce,
            Some(expires_after),
        )?;
        let expected_digest = hl_phantom_agent_digest(expected_hash, self.env());
        let signed = self.signer.sign_l1_action(
            &self.signer_key_ref,
            self.env(),
            action,
            self.account.vault_address.as_deref(),
            nonce,
            Some(expires_after),
        )?;
        if signed.digest != expected_digest {
            return Err(HlError::signature("hl_signer_digest_mismatch"));
        }
        let recovered = hl_recover_signer_from_digest(expected_digest, &signed.signature)?;
        if recovered != signed.signer_address || recovered != self.account.authorized_signer_address
        {
            return Err(HlError::signature("hl_signer_address_mismatch"));
        }
        let body = hl_build_exchange_envelope(
            js_action,
            nonce,
            &signed.signature,
            self.account.vault_address.as_deref(),
            Some(expires_after),
        );
        Ok(PreparedDispatch {
            cloid,
            nonce,
            expires_after,
            earliest_evidence_expiry,
            body,
        })
    }
}

fn build_order_action(
    validated: &crate::adapters::hyperliquid::order_gate::ValidatedHlOrder,
    request: &HlNewOrderRequest,
) -> Result<(Qty, HlTypedL1Action), HlError> {
    let requested_qty = Qty::parse(&validated.size.normalize().to_string())
        .map_err(|_| HlError::precision("hl_invalid_qty"))?;
    let wire = HlOrderWire::build(
        validated.asset_index,
        request.side == OrderSide::Buy,
        validated.limit_px,
        validated.size,
        request.reduce_only,
        request.order_type,
        Some(&validated.cloid),
    )?;
    let action = HlTypedL1Action::Order {
        orders: vec![wire],
        grouping: request.grouping,
        builder: validated.builder.clone(),
    };
    Ok((requested_qty, action))
}
