//! Postable `/exchange` JSON bodies: offline approval actions and the signed envelope wrapper.
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use crate::{
    adapters::hyperliquid::{
        builder_terminal::hl_validate_builder_address,
        env::{hl_normalize_address, HlEnv, HL_USER_SIGNED_CHAIN_ID_HEX},
        errors::HlError,
        signing::HlSignature,
    },
    core::parse_strict_decimal,
};

/// Builds JSON action body for offline main-wallet `approveBuilderFee`.
///
/// Rejects the zero builder address, a zero nonce, and a `max_fee_rate` that is not a plain
/// percent from `0%` to the 1% protocol cap.
pub fn hl_build_approve_builder_fee_json(
    env: HlEnv,
    max_fee_rate: &str,
    builder_address: &str,
    nonce: u64,
) -> Result<Value, HlError> {
    let builder = hl_validate_builder_address(builder_address)?;
    if nonce == 0 {
        return Err(HlError::builder_not_configured(
            "hl_builder_approve_zero_nonce",
        ));
    }
    let rate_ok = max_fee_rate
        .strip_suffix('%')
        .and_then(parse_strict_decimal)
        .is_some_and(|rate| rate >= Decimal::ZERO && rate <= Decimal::ONE);
    if !rate_ok {
        return Err(HlError::builder_not_configured(
            "hl_builder_invalid_max_fee_rate",
        ));
    }
    Ok(json!({
        "type": "approveBuilderFee",
        "hyperliquidChain": env.chain_name(),
        "signatureChainId": HL_USER_SIGNED_CHAIN_ID_HEX,
        "maxFeeRate": max_fee_rate,
        "builder": builder,
        "nonce": nonce,
    }))
}

/// Builds JSON action body for offline main-wallet `approveAgent`.
pub fn hl_build_approve_agent_json(
    env: HlEnv,
    agent_address: &str,
    agent_name: Option<&str>,
    nonce: u64,
) -> Result<Value, HlError> {
    let agent = hl_normalize_address(agent_address)?;
    let mut obj = Map::new();
    obj.insert("type".to_owned(), Value::String("approveAgent".to_owned()));
    obj.insert(
        "hyperliquidChain".to_owned(),
        Value::String(env.chain_name().to_owned()),
    );
    obj.insert(
        "signatureChainId".to_owned(),
        Value::String(HL_USER_SIGNED_CHAIN_ID_HEX.to_owned()),
    );
    obj.insert("agentAddress".to_owned(), Value::String(agent));
    if let Some(name) = agent_name.filter(|s| !s.is_empty()) {
        obj.insert("agentName".to_owned(), Value::String(name.to_owned()));
    }
    obj.insert("nonce".to_owned(), Value::from(nonce));
    Ok(Value::Object(obj))
}

/// Wraps an action JSON, nonce, signature, and optional `vaultAddress`/`expiresAfter` into a
/// `/exchange` POST body.
pub fn hl_build_exchange_envelope(
    action: Value,
    nonce: u64,
    signature: &HlSignature,
    vault_address: Option<&str>,
    expires_after: Option<u64>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("action".to_owned(), action);
    obj.insert("nonce".to_owned(), Value::from(nonce));
    obj.insert(
        "signature".to_owned(),
        json!({ "r": signature.r, "s": signature.s, "v": signature.v }),
    );
    if let Some(vault) = vault_address {
        obj.insert("vaultAddress".to_owned(), Value::String(vault.to_owned()));
    }
    if let Some(exp) = expires_after {
        obj.insert("expiresAfter".to_owned(), Value::from(exp));
    }
    Value::Object(obj)
}
