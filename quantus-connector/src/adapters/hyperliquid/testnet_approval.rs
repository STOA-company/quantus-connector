//! Testnet-only `approveBuilderFee` sender.
//!
//! The trading client keeps refusing approval actions. This path exists only for the testnet
//! origin and sends only a payload whose signature recovers to the signer.
use qb_types::time::Deadline;
use serde_json::Value;

use crate::adapters::hyperliquid::{
    builder_terminal::{hl_validate_approve_builder_fee_payload, HlApproveBuilderFeePayload},
    env::HlEnv,
    errors::{HlError, HlErrorKind},
    exchange_wire::hl_build_exchange_envelope,
    http::{HlHttpClient, HlTransportError},
    signing::{hl_recover_signer_from_digest, HlSignerPort},
};

/// Locally signed and signer-verified testnet approval. Its body is private because it carries
/// the signature.
pub struct HlTestnetBuilderApproval {
    signer_address: String,
    body: Value,
}

impl HlTestnetBuilderApproval {
    /// Validates `payload`, signs it, and requires the signature to recover to the signer.
    pub fn sign<S: HlSignerPort + ?Sized>(
        signer: &S,
        signer_key_ref: &str,
        payload: &HlApproveBuilderFeePayload,
    ) -> Result<Self, HlError> {
        if payload.env != HlEnv::Testnet {
            return Err(HlError::new(
                HlErrorKind::LiveModeForbidden,
                "hl_approval_testnet_only",
            ));
        }
        hl_validate_approve_builder_fee_payload(payload)?;
        let signed = signer.sign_approve_builder_fee(
            signer_key_ref,
            payload.env,
            &payload.max_fee_rate,
            &payload.builder_address,
            payload.nonce,
        )?;
        if format!("0x{}", hex::encode(signed.digest)) != payload.digest_hex {
            return Err(HlError::signature("hl_builder_approve_digest_mismatch"));
        }
        let recovered = hl_recover_signer_from_digest(signed.digest, &signed.signature)?;
        if recovered != signed.signer_address {
            return Err(HlError::signature("hl_signature_recovery_mismatch"));
        }
        let action = payload.exchange_action.clone();
        Ok(Self {
            signer_address: recovered,
            body: hl_build_exchange_envelope(action, payload.nonce, &signed.signature, None, None),
        })
    }

    /// Address recovered from the signature.
    pub fn signer_address(&self) -> &str {
        &self.signer_address
    }

    pub(crate) const fn body(&self) -> &Value {
        &self.body
    }

    /// Sends the approval once to the fixed testnet origin and returns the raw reply.
    pub async fn send(self, deadline: Deadline) -> Result<Value, HlError> {
        let http = HlHttpClient::new(HlEnv::Testnet, None, true)
            .map_err(|_| HlError::new(HlErrorKind::HttpError, "hl_approval_http_init"))?;
        http.post_testnet_approval(&self, deadline)
            .await
            .map_err(|err| match err {
                HlTransportError::PreSend { reason } | HlTransportError::Uncertain { reason } => {
                    HlError::new(HlErrorKind::HttpError, reason)
                }
            })
    }
}
