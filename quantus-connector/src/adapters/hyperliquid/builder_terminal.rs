//! Hyperliquid Builder Codes configuration, Default 0 bps default opt-in env parser,
//! and EIP-712 `ApproveBuilderFee` payload builder & fail-closed validator.
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::adapters::hyperliquid::{
    env::{
        hl_normalize_address, HlBuilderConfig, HlEnv, HL_MAX_PERP_BUILDER_FEE_TENTHS_BP,
        HL_USER_SIGNED_CHAIN_ID, HL_USER_SIGNED_CHAIN_ID_HEX,
    },
    errors::HlError,
    exchange_wire::hl_build_approve_builder_fee_json,
    signing_eip712::hl_approve_builder_fee_digest,
};

/// Zero EVM address forbidden for builder fee recipients.
pub const HL_ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// Hyperliquid spot builder fee hard cap: `100 bps` = `1_000` tenths of bp (`"1%"`).
pub const HL_MAX_SPOT_BUILDER_FEE_TENTHS_BP: u32 = 1_000;

/// Opt-in env variable for the builder wallet address (unset => 0 bps / OFF).
pub const HL_ENV_BUILDER_ADDRESS: &str = "CONNECTOR_HL_BUILDER_ADDRESS";

/// Opt-in env variable for the builder fee in tenths of bp (unset => 0 bps / OFF).
pub const HL_ENV_BUILDER_FEE_TENTHS_BPS: &str = "CONNECTOR_HL_BUILDER_FEE_TENTHS_BPS";

/// Canonical EIP-712 domain name for Hyperliquid user-signed approval transactions.
pub const HL_APPROVE_BUILDER_FEE_DOMAIN_NAME: &str = "HyperliquidSignTransaction";

/// Canonical EIP-712 domain version for Hyperliquid user-signed approval transactions.
pub const HL_APPROVE_BUILDER_FEE_DOMAIN_VERSION: &str = "1";

/// Canonical EIP-712 primaryType for `ApproveBuilderFee`.
pub const HL_APPROVE_BUILDER_FEE_PRIMARY_TYPE: &str = "HyperliquidTransaction:ApproveBuilderFee";

/// Market classification governing Hyperliquid builder fee defaults and protocol hard caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlBuilderMarketKind {
    Perp,
    Spot,
}

impl HlBuilderMarketKind {
    /// Canonical lowercase label (`"perp"` or `"spot"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Perp => "perp",
            Self::Spot => "spot",
        }
    }

    /// Strict case-insensitive parser accepting only `"perp"` or `"spot"`.
    pub fn parse(raw: &str) -> Result<Self, HlError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "perp" => Ok(Self::Perp),
            "spot" => Ok(Self::Spot),
            _ => Err(HlError::builder_not_configured(
                "hl_builder_unknown_market_kind",
            )),
        }
    }

    /// Hyperliquid protocol hard cap in tenths of a basis point (`100` perp, `1_000` spot).
    pub const fn max_fee_tenths_bp(self) -> u32 {
        match self {
            Self::Perp => HL_MAX_PERP_BUILDER_FEE_TENTHS_BP,
            Self::Spot => HL_MAX_SPOT_BUILDER_FEE_TENTHS_BP,
        }
    }
}

/// Formats `fee_tenths_bp` into Hyperliquid `maxFeeRate` percent string using exact `Decimal`.
pub fn hl_format_builder_fee_rate(fee_tenths_bp: u32) -> String {
    let percent = Decimal::from(fee_tenths_bp) / Decimal::from(1_000_u32);
    format!("{}%", percent.normalize())
}

/// Normalizes a builder address and rejects the zero address.
pub fn hl_validate_builder_address(raw: &str) -> Result<String, HlError> {
    let normalized = hl_normalize_address(raw)?;
    if normalized == HL_ZERO_ADDRESS {
        return Err(HlError::builder_not_configured("hl_builder_zero_address"));
    }
    Ok(normalized)
}

/// Validates a strictly positive builder fee against the market's protocol hard cap.
pub fn hl_validate_builder_fee(
    market_kind: HlBuilderMarketKind,
    fee_tenths_bp: u32,
) -> Result<(), HlError> {
    if fee_tenths_bp == 0 {
        return Err(HlError::builder_not_configured(
            "hl_builder_fee_must_be_positive",
        ));
    }
    if fee_tenths_bp > market_kind.max_fee_tenths_bp() {
        let reason = match market_kind {
            HlBuilderMarketKind::Perp => "hl_builder_fee_exceeds_perp_cap",
            HlBuilderMarketKind::Spot => "hl_builder_fee_exceeds_spot_cap",
        };
        return Err(HlError::builder_not_configured(reason));
    }
    Ok(())
}

/// Opt-in Hyperliquid builder fee configuration (`None` = Default `0 bps` / OFF).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlBuilderOptInConfig {
    pub market_kind: HlBuilderMarketKind,
    pub builder_address: String,
    pub fee_tenths_bp: u32,
}

impl HlBuilderOptInConfig {
    /// Constructs a validated opt-in builder config for `market_kind`.
    pub fn new(
        market_kind: HlBuilderMarketKind,
        builder_address: &str,
        fee_tenths_bp: u32,
    ) -> Result<Self, HlError> {
        let normalized = hl_validate_builder_address(builder_address)?;
        hl_validate_builder_fee(market_kind, fee_tenths_bp)?;
        Ok(Self {
            market_kind,
            builder_address: normalized,
            fee_tenths_bp,
        })
    }

    /// Pure env lookup parser (no global env mutation).
    ///
    /// Both `CONNECTOR_HL_BUILDER_ADDRESS` and `CONNECTOR_HL_BUILDER_FEE_TENTHS_BPS` unset or blank
    /// returns `Ok(None)` (Default `0 bps` / OFF). Partial configuration or any invalid value
    /// fails closed with `Err`.
    pub fn from_env_lookup<F>(
        market_kind: HlBuilderMarketKind,
        lookup: F,
    ) -> Result<Option<Self>, HlError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let raw_addr = lookup(HL_ENV_BUILDER_ADDRESS)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let raw_fee = lookup(HL_ENV_BUILDER_FEE_TENTHS_BPS)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        match (raw_addr, raw_fee) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => Err(HlError::builder_not_configured(
                "hl_builder_env_partial_config",
            )),
            (Some(addr), Some(fee_str)) => {
                if !fee_str.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(HlError::builder_not_configured(
                        "hl_builder_env_invalid_fee",
                    ));
                }
                let fee_tenths_bp = fee_str
                    .parse::<u32>()
                    .map_err(|_| HlError::builder_not_configured("hl_builder_env_invalid_fee"))?;
                Self::new(market_kind, &addr, fee_tenths_bp).map(Some)
            }
        }
    }

    /// Returns the exact Hyperliquid `maxFeeRate` percent string (e.g. `"0.02%"`).
    pub fn max_fee_rate_percent_str(&self) -> String {
        hl_format_builder_fee_rate(self.fee_tenths_bp)
    }

    /// Converts a perp opt-in config into the wire-level [`HlBuilderConfig`].
    pub fn to_perp_builder_config(&self) -> Result<HlBuilderConfig, HlError> {
        if self.market_kind != HlBuilderMarketKind::Perp {
            return Err(HlError::builder_not_configured(
                "hl_builder_perp_config_required",
            ));
        }
        HlBuilderConfig::new(&self.builder_address, self.fee_tenths_bp)
    }
}

/// Complete offline EIP-712 `ApproveBuilderFee` preview & verification bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlApproveBuilderFeePayload {
    pub env: HlEnv,
    pub market_kind: HlBuilderMarketKind,
    pub builder_address: String,
    pub fee_tenths_bp: u32,
    pub max_fee_rate: String,
    pub nonce: u64,
    pub typed_data: Value,
    pub exchange_action: Value,
    pub digest_hex: String,
}

/// Builds a validated EIP-712 `ApproveBuilderFee` typed-data JSON, `/exchange` action JSON, and
/// 32-byte digest hex reusing [`hl_build_approve_builder_fee_json`] and
/// [`hl_approve_builder_fee_digest`].
pub fn hl_build_approve_builder_fee_payload(
    env: HlEnv,
    market_kind: HlBuilderMarketKind,
    builder_address: &str,
    fee_tenths_bp: u32,
    nonce: u64,
) -> Result<HlApproveBuilderFeePayload, HlError> {
    let builder = hl_validate_builder_address(builder_address)?;
    hl_validate_builder_fee(market_kind, fee_tenths_bp)?;
    if nonce == 0 {
        return Err(HlError::builder_not_configured(
            "hl_builder_approve_zero_nonce",
        ));
    }
    let max_fee_rate = hl_format_builder_fee_rate(fee_tenths_bp);
    let exchange_action = hl_build_approve_builder_fee_json(env, &max_fee_rate, &builder, nonce)?;
    let digest = hl_approve_builder_fee_digest(env, &max_fee_rate, &builder, nonce)?;
    let digest_hex = format!("0x{}", hex::encode(digest));
    let typed_data = json!({
        "domain": {
            "name": HL_APPROVE_BUILDER_FEE_DOMAIN_NAME,
            "version": HL_APPROVE_BUILDER_FEE_DOMAIN_VERSION,
            "chainId": HL_USER_SIGNED_CHAIN_ID,
            "verifyingContract": HL_ZERO_ADDRESS,
        },
        "types": expected_eip712_types(),
        "primaryType": HL_APPROVE_BUILDER_FEE_PRIMARY_TYPE,
        "message": {
            "hyperliquidChain": env.chain_name(),
            "maxFeeRate": max_fee_rate,
            "builder": builder,
            "nonce": nonce,
        }
    });
    let payload = HlApproveBuilderFeePayload {
        env,
        market_kind,
        builder_address: builder,
        fee_tenths_bp,
        max_fee_rate,
        nonce,
        typed_data,
        exchange_action,
        digest_hex,
    };
    hl_validate_approve_builder_fee_payload(&payload)?;
    Ok(payload)
}

/// Fail-closed validator verifying chain, signatureChainId, maxFeeRate, builder address, nonce,
/// market hard cap, EIP-712 types/domain, `/exchange` action shape, and exact digest equality.
pub fn hl_validate_approve_builder_fee_payload(
    payload: &HlApproveBuilderFeePayload,
) -> Result<(), HlError> {
    let builder = hl_validate_builder_address(&payload.builder_address)?;
    if payload.builder_address != builder {
        return Err(HlError::builder_not_configured(
            "hl_builder_address_not_normalized",
        ));
    }
    hl_validate_builder_fee(payload.market_kind, payload.fee_tenths_bp)?;
    if payload.nonce == 0 {
        return Err(HlError::builder_not_configured(
            "hl_builder_approve_zero_nonce",
        ));
    }
    let expected_rate = hl_format_builder_fee_rate(payload.fee_tenths_bp);
    if payload.max_fee_rate != expected_rate {
        return Err(HlError::builder_not_configured(
            "hl_builder_max_fee_rate_mismatch",
        ));
    }
    validate_typed_data(payload)?;
    validate_exchange_action(payload)?;
    let expected_digest =
        hl_approve_builder_fee_digest(payload.env, &expected_rate, &builder, payload.nonce)?;
    let expected_hex = format!("0x{}", hex::encode(expected_digest));
    if payload.digest_hex != expected_hex {
        return Err(HlError::signature("hl_builder_approve_digest_mismatch"));
    }
    Ok(())
}

fn expected_eip712_types() -> Value {
    json!({
        "EIP712Domain": [
            { "name": "name", "type": "string" },
            { "name": "version", "type": "string" },
            { "name": "chainId", "type": "uint256" },
            { "name": "verifyingContract", "type": "address" }
        ],
        "HyperliquidTransaction:ApproveBuilderFee": [
            { "name": "hyperliquidChain", "type": "string" },
            { "name": "maxFeeRate", "type": "string" },
            { "name": "builder", "type": "address" },
            { "name": "nonce", "type": "uint64" }
        ]
    })
}

fn validate_typed_data(payload: &HlApproveBuilderFeePayload) -> Result<(), HlError> {
    let Some(root) = payload.typed_data.as_object() else {
        return Err(HlError::builder_not_configured(
            "hl_builder_typed_data_not_object",
        ));
    };
    let domain = root
        .get("domain")
        .and_then(Value::as_object)
        .ok_or_else(|| HlError::builder_not_configured("hl_builder_missing_domain"))?;
    let domain_ok = domain.get("name").and_then(Value::as_str)
        == Some(HL_APPROVE_BUILDER_FEE_DOMAIN_NAME)
        && domain.get("version").and_then(Value::as_str)
            == Some(HL_APPROVE_BUILDER_FEE_DOMAIN_VERSION)
        && domain.get("chainId").and_then(Value::as_u64) == Some(HL_USER_SIGNED_CHAIN_ID)
        && domain.get("verifyingContract").and_then(Value::as_str) == Some(HL_ZERO_ADDRESS);
    if !domain_ok {
        return Err(HlError::builder_not_configured(
            "hl_builder_domain_mismatch",
        ));
    }
    if root.get("types") != Some(&expected_eip712_types()) {
        return Err(HlError::builder_not_configured("hl_builder_types_mismatch"));
    }
    if root.get("primaryType").and_then(Value::as_str) != Some(HL_APPROVE_BUILDER_FEE_PRIMARY_TYPE)
    {
        return Err(HlError::builder_not_configured(
            "hl_builder_primary_type_mismatch",
        ));
    }
    let message = root
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| HlError::builder_not_configured("hl_builder_missing_message"))?;
    let msg_ok = message.get("hyperliquidChain").and_then(Value::as_str)
        == Some(payload.env.chain_name())
        && message.get("maxFeeRate").and_then(Value::as_str) == Some(payload.max_fee_rate.as_str())
        && message.get("builder").and_then(Value::as_str) == Some(payload.builder_address.as_str())
        && message.get("nonce").and_then(Value::as_u64) == Some(payload.nonce);
    if !msg_ok {
        return Err(HlError::builder_not_configured(
            "hl_builder_message_mismatch",
        ));
    }
    Ok(())
}

fn validate_exchange_action(payload: &HlApproveBuilderFeePayload) -> Result<(), HlError> {
    let Some(action) = payload.exchange_action.as_object() else {
        return Err(HlError::builder_not_configured(
            "hl_builder_action_not_object",
        ));
    };
    let ok = action.get("type").and_then(Value::as_str) == Some("approveBuilderFee")
        && action.get("hyperliquidChain").and_then(Value::as_str) == Some(payload.env.chain_name())
        && action.get("signatureChainId").and_then(Value::as_str)
            == Some(HL_USER_SIGNED_CHAIN_ID_HEX)
        && action.get("maxFeeRate").and_then(Value::as_str) == Some(payload.max_fee_rate.as_str())
        && action.get("builder").and_then(Value::as_str) == Some(payload.builder_address.as_str())
        && action.get("nonce").and_then(Value::as_u64) == Some(payload.nonce);
    if !ok {
        return Err(HlError::builder_not_configured(
            "hl_builder_exchange_action_mismatch",
        ));
    }
    Ok(())
}
