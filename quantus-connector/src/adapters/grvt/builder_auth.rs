//! Offline GRVT builder authorization. The existing Connect and order paths remain zero-only.
use serde_json::{json, Value};

use super::{
    env::{grvt_normalize_address, GrvtEnv},
    signing::{grvt_split_signature_hex, GRVT_BUILDER_FEE_STR},
};
use crate::ConnectorError;

#[derive(Clone, PartialEq, Eq)]
pub struct GrvtBuilderOptIn {
    builder_account_id: String,
    fee_bps_hundredths: u32,
}

fn address(raw: &str) -> Result<String, ConnectorError> {
    grvt_normalize_address(raw)
        .filter(|s| s.trim_start_matches("0x").bytes().any(|b| b != b'0'))
        .ok_or_else(|| ConnectorError::invalid_config("invalid_grvt_authorization_address"))
}

impl GrvtBuilderOptIn {
    /// The input counts hundredths of the 10 bp cap. 1 = 0.001%, 100 = 0.1%.
    pub fn new(builder_account_id: &str, fee_bps_hundredths: u32) -> Result<Self, ConnectorError> {
        if !(1..=100).contains(&fee_bps_hundredths) {
            return Err(ConnectorError::invalid_config("invalid_grvt_builder_fee"));
        }
        Ok(Self {
            builder_account_id: address(builder_account_id)?,
            fee_bps_hundredths,
        })
    }

    pub fn builder_account_id(&self) -> &str {
        &self.builder_account_id
    }

    pub fn fee_bps_hundredths(&self) -> u32 {
        self.fee_bps_hundredths
    }
}

/// Inputs for a separately signed futures authorization. No API key is requested.
pub struct GrvtBuilderAuthorization<'a> {
    pub env: GrvtEnv,
    pub main_account_id: &'a str,
    pub signer: &'a str,
    pub signature_hex: &'a str,
    pub expiration_ns: i64,
    pub nonce: u32,
}

/// Serialize only. The caller must sign the same limits, nonce, chain and expiry.
/// This helper checks signature format only and never sends the request.
pub fn grvt_build_builder_authorize_payload(
    config: &GrvtBuilderOptIn,
    auth: &GrvtBuilderAuthorization<'_>,
) -> Result<Value, ConnectorError> {
    let main = address(auth.main_account_id)?;
    let signer = address(auth.signer)?;
    if auth.expiration_ns <= 0 {
        return Err(ConnectorError::invalid_config(
            "invalid_grvt_builder_expiration",
        ));
    }
    let sig = grvt_split_signature_hex(auth.signature_hex)
        .map_err(|_| ConnectorError::invalid_config("invalid_grvt_builder_signature"))?;
    let rate = rust_decimal::Decimal::new(i64::from(config.fee_bps_hundredths), 3).normalize();
    Ok(json!({
        "main_account_id": main,
        "builder_account_id": config.builder_account_id,
        "max_futures_fee_rate": rate.to_string(),
        "max_spot_fee_rate": GRVT_BUILDER_FEE_STR,
        "signature": {
            "signer": signer,
            "r": sig.r,
            "s": sig.s,
            "v": sig.v,
            "expiration": auth.expiration_ns.to_string(),
            "nonce": auth.nonce,
            "chain_id": auth.env.chain_id().to_string(),
        },
    }))
}
