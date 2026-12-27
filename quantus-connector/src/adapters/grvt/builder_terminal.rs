//! GRVT builder authorization terminal model, fee caps, and env opt-in.
//!
//! Default is `0 bps` / OFF (`Ok(None)` from `from_env_lookup`).
//! Caps are `10 bps` (Perp) and `100 bps` (Spot). A fee is never assumed: it must be given.
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    adapters::grvt::{
        builder_auth::{
            grvt_build_builder_authorize_payload, GrvtBuilderAuthorization, GrvtBuilderOptIn,
        },
        env::{grvt_normalize_address, GrvtEnv},
        signing::{grvt_split_signature_hex, GRVT_BUILDER_FEE_STR},
    },
    core::{parse_strict_decimal, ConnectorError},
};

/// Environment variable configuring the GRVT builder account address (OFF when unset).
pub const GRVT_BUILDER_ENV_ACCOUNT_ID: &str = "CONNECTOR_GRVT_BUILDER_ACCOUNT_ID";
/// Environment variable configuring the GRVT builder fee in tenths of a basis point (`1 = 0.001%`).
pub const GRVT_BUILDER_ENV_FEE_TENTHS_BPS: &str = "CONNECTOR_GRVT_BUILDER_FEE_TENTHS_BPS";
/// Hosted-profile default builder fee for Spot markets, in tenths of a basis point.
/// Hard cap for Perp builder fee: `10 bps` (`100` tenths of bp, `"0.1%"`).
pub const GRVT_PERP_MAX_FEE_TENTHS_BP: u32 = 100;
/// Hard cap for Spot builder fee: `100 bps` (`1_000` tenths of bp, `"1%"`).
pub const GRVT_SPOT_MAX_FEE_TENTHS_BP: u32 = 1_000;

/// Supported GRVT market kinds for builder authorization and fee caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrvtBuilderMarketKind {
    Perp,
    Spot,
}

impl GrvtBuilderMarketKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Perp => "perp",
            Self::Spot => "spot",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ConnectorError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "perp" | "futures" | "linear" => Ok(Self::Perp),
            "spot" => Ok(Self::Spot),
            _ => Err(invalid("invalid_grvt_builder_market_kind")),
        }
    }

    pub const fn max_fee_tenths_bp(self) -> u32 {
        match self {
            Self::Perp => GRVT_PERP_MAX_FEE_TENTHS_BP,
            Self::Spot => GRVT_SPOT_MAX_FEE_TENTHS_BP,
        }
    }

    pub fn validate_fee_tenths_bp(self, fee_tenths_bp: u32) -> Result<u32, ConnectorError> {
        if fee_tenths_bp == 0 || fee_tenths_bp > self.max_fee_tenths_bp() {
            return Err(invalid("invalid_grvt_builder_fee"));
        }
        Ok(fee_tenths_bp)
    }

    pub fn rate_decimal_string(self, fee_tenths_bp: u32) -> Result<String, ConnectorError> {
        self.validate_fee_tenths_bp(fee_tenths_bp)?;
        Ok(fee_tenths_to_rate_decimal(fee_tenths_bp).to_string())
    }

    pub fn rate_percent_string(self, fee_tenths_bp: u32) -> Result<String, ConnectorError> {
        Ok(format!("{}%", self.rate_decimal_string(fee_tenths_bp)?))
    }
}

/// Validated non-zero GRVT builder opt-in configuration scoped to a single market kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtBuilderTerminalOptIn {
    builder_account_id: String,
    market_kind: GrvtBuilderMarketKind,
    fee_tenths_bp: u32,
}

impl GrvtBuilderTerminalOptIn {
    pub fn new(
        builder_account_id: &str,
        market_kind: GrvtBuilderMarketKind,
        fee_tenths_bp: u32,
    ) -> Result<Self, ConnectorError> {
        market_kind.validate_fee_tenths_bp(fee_tenths_bp)?;
        Ok(Self {
            builder_account_id: normalize_nonzero_address(builder_account_id)?,
            market_kind,
            fee_tenths_bp,
        })
    }

    /// Reads opt-in via an injectable lookup closure; both unset/empty returns `Ok(None)`.
    pub fn from_env_lookup<F: Fn(&str) -> Option<String>>(
        market_kind: GrvtBuilderMarketKind,
        lookup: F,
    ) -> Result<Option<Self>, ConnectorError> {
        let acct = non_empty(lookup(GRVT_BUILDER_ENV_ACCOUNT_ID));
        let fee = non_empty(lookup(GRVT_BUILDER_ENV_FEE_TENTHS_BPS));
        match (acct, fee) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => Err(invalid("grvt_builder_env_partial")),
            (Some(a), Some(f)) => {
                if !f.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid("invalid_grvt_builder_fee"));
                }
                let tenths = f
                    .parse::<u32>()
                    .map_err(|_| invalid("invalid_grvt_builder_fee"))?;
                Self::new(&a, market_kind, tenths).map(Some)
            }
        }
    }

    pub fn to_perp_opt_in(&self) -> Result<GrvtBuilderOptIn, ConnectorError> {
        if self.market_kind != GrvtBuilderMarketKind::Perp {
            return Err(invalid("invalid_grvt_builder_market_kind"));
        }
        GrvtBuilderOptIn::new(&self.builder_account_id, self.fee_tenths_bp)
    }

    pub fn builder_account_id(&self) -> &str {
        &self.builder_account_id
    }

    pub const fn market_kind(&self) -> GrvtBuilderMarketKind {
        self.market_kind
    }

    pub const fn fee_tenths_bp(&self) -> u32 {
        self.fee_tenths_bp
    }

    pub const fn cap_tenths_bp(&self) -> u32 {
        self.market_kind.max_fee_tenths_bp()
    }

    pub fn fee_rate_str(&self) -> String {
        fee_tenths_to_rate_decimal(self.fee_tenths_bp).to_string()
    }
}

/// Signed request inputs for building a GRVT `/auth/builder/authorize` JSON payload.
pub struct GrvtBuilderAuthorizeRequest<'a> {
    pub env: GrvtEnv,
    pub main_account_id: &'a str,
    pub signer: &'a str,
    pub signature_hex: &'a str,
    pub expiration_ns: i64,
    pub nonce: u32,
}

/// Verified `/auth/builder/authorize` payload fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrvtVerifiedBuilderAuthorize {
    pub env: String,
    pub chain_id: u64,
    pub market_kind: GrvtBuilderMarketKind,
    pub main_account_id: String,
    pub builder_account_id: String,
    pub signer: String,
    pub max_futures_fee_rate: String,
    pub max_spot_fee_rate: String,
    pub active_fee_tenths_bp: u32,
    pub cap_tenths_bp: u32,
    pub expiration_ns: i64,
    pub nonce: u32,
}

/// Builds and self-verifies a `/auth/builder/authorize` JSON payload using existing GRVT helpers.
pub fn grvt_build_terminal_authorize_payload(
    opt_in: &GrvtBuilderTerminalOptIn,
    req: &GrvtBuilderAuthorizeRequest<'_>,
) -> Result<Value, ConnectorError> {
    let payload = match opt_in.market_kind {
        GrvtBuilderMarketKind::Perp => {
            let perp = opt_in.to_perp_opt_in()?;
            let auth = GrvtBuilderAuthorization {
                env: req.env,
                main_account_id: req.main_account_id,
                signer: req.signer,
                signature_hex: req.signature_hex,
                expiration_ns: req.expiration_ns,
                nonce: req.nonce,
            };
            grvt_build_builder_authorize_payload(&perp, &auth)?
        }
        GrvtBuilderMarketKind::Spot => build_spot_authorize_payload(opt_in, req)?,
    };
    let _verified = grvt_verify_terminal_authorize_payload(&payload, req.env, opt_in.market_kind)?;
    Ok(payload)
}

/// Builds an unsigned offline `/auth/builder/authorize` preview payload (zero signing, zero HTTP).
pub fn grvt_build_terminal_authorize_preview(
    opt_in: &GrvtBuilderTerminalOptIn,
    env: GrvtEnv,
    main_account_id: &str,
    signer: &str,
    expiration_ns: i64,
    nonce: u32,
) -> Result<Value, ConnectorError> {
    let main = normalize_nonzero_address(main_account_id)?;
    let signer_norm = normalize_nonzero_address(signer)?;
    if expiration_ns <= 0 {
        return Err(invalid("invalid_grvt_builder_expiration"));
    }
    let rate = opt_in.fee_rate_str();
    let (max_futures, max_spot) = match opt_in.market_kind {
        GrvtBuilderMarketKind::Perp => (rate, GRVT_BUILDER_FEE_STR.to_owned()),
        GrvtBuilderMarketKind::Spot => (GRVT_BUILDER_FEE_STR.to_owned(), rate),
    };
    Ok(json!({
        "main_account_id": main,
        "builder_account_id": opt_in.builder_account_id,
        "max_futures_fee_rate": max_futures,
        "max_spot_fee_rate": max_spot,
        "signature": {
            "signer": signer_norm,
            "expiration": expiration_ns.to_string(),
            "nonce": nonce,
            "chain_id": env.chain_id().to_string(),
            "signed": false,
        },
        "preview_only": true,
    }))
}

/// Verifies a signed GRVT `/auth/builder/authorize` JSON payload fail-closed.
pub fn grvt_verify_terminal_authorize_payload(
    payload: &Value,
    expected_env: GrvtEnv,
    market_kind: GrvtBuilderMarketKind,
) -> Result<GrvtVerifiedBuilderAuthorize, ConnectorError> {
    let obj = payload
        .as_object()
        .ok_or_else(|| invalid("invalid_grvt_builder_payload"))?;
    let main = require_normalized_field(obj, "main_account_id")?;
    let builder = require_normalized_field(obj, "builder_account_id")?;
    let fut_rate = require_fee_rate(obj, "max_futures_fee_rate", GRVT_PERP_MAX_FEE_TENTHS_BP)?;
    let spot_rate = require_fee_rate(obj, "max_spot_fee_rate", GRVT_SPOT_MAX_FEE_TENTHS_BP)?;
    let active_fee_tenths_bp = match market_kind {
        GrvtBuilderMarketKind::Perp if spot_rate == 0 && fut_rate > 0 => fut_rate,
        GrvtBuilderMarketKind::Spot if fut_rate == 0 && spot_rate > 0 => spot_rate,
        GrvtBuilderMarketKind::Perp | GrvtBuilderMarketKind::Spot => {
            return Err(invalid("invalid_grvt_builder_fee"));
        }
    };
    let sig = obj
        .get("signature")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("invalid_grvt_builder_signature"))?;
    let signer = require_normalized_field(sig, "signer")?;
    if sig.get("chain_id").and_then(Value::as_str)
        != Some(expected_env.chain_id().to_string().as_str())
    {
        return Err(invalid("invalid_grvt_builder_chain_id"));
    }
    let expiration_ns = sig
        .get("expiration")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i64>().ok().filter(|v| v.to_string() == s))
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid("invalid_grvt_builder_expiration"))?;
    let nonce = sig
        .get("nonce")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| invalid("invalid_grvt_builder_nonce"))?;
    verify_signature_vrs_fields(sig)?;
    Ok(GrvtVerifiedBuilderAuthorize {
        env: expected_env.as_str().to_owned(),
        chain_id: expected_env.chain_id(),
        market_kind,
        main_account_id: main,
        builder_account_id: builder,
        signer,
        max_futures_fee_rate: fee_tenths_to_rate_decimal(fut_rate).to_string(),
        max_spot_fee_rate: fee_tenths_to_rate_decimal(spot_rate).to_string(),
        active_fee_tenths_bp,
        cap_tenths_bp: market_kind.max_fee_tenths_bp(),
        expiration_ns,
        nonce,
    })
}

fn build_spot_authorize_payload(
    opt_in: &GrvtBuilderTerminalOptIn,
    req: &GrvtBuilderAuthorizeRequest<'_>,
) -> Result<Value, ConnectorError> {
    let main = normalize_nonzero_address(req.main_account_id)?;
    let signer = normalize_nonzero_address(req.signer)?;
    if req.expiration_ns <= 0 {
        return Err(invalid("invalid_grvt_builder_expiration"));
    }
    let sig = grvt_split_signature_hex(req.signature_hex)
        .map_err(|_| invalid("invalid_grvt_builder_signature"))?;
    Ok(json!({
        "main_account_id": main,
        "builder_account_id": opt_in.builder_account_id,
        "max_futures_fee_rate": GRVT_BUILDER_FEE_STR,
        "max_spot_fee_rate": opt_in.fee_rate_str(),
        "signature": {
            "signer": signer,
            "r": sig.r,
            "s": sig.s,
            "v": sig.v,
            "expiration": req.expiration_ns.to_string(),
            "nonce": req.nonce,
            "chain_id": req.env.chain_id().to_string(),
        },
    }))
}

fn normalize_nonzero_address(raw: &str) -> Result<String, ConnectorError> {
    grvt_normalize_address(raw)
        .filter(|s| s.trim_start_matches("0x").bytes().any(|b| b != b'0'))
        .ok_or_else(|| invalid("invalid_grvt_authorization_address"))
}

fn require_normalized_field(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<String, ConnectorError> {
    let raw = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("invalid_grvt_authorization_address"))?;
    let norm = normalize_nonzero_address(raw)?;
    if raw != norm {
        return Err(invalid("invalid_grvt_authorization_address"));
    }
    Ok(norm)
}

fn require_fee_rate(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    cap_tenths_bp: u32,
) -> Result<u32, ConnectorError> {
    let raw = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("invalid_grvt_builder_fee"))?;
    let dec = parse_strict_decimal(raw)
        .filter(|d| !d.is_sign_negative())
        .ok_or_else(|| invalid("invalid_grvt_builder_fee"))?;
    let scaled = dec
        .checked_mul(Decimal::from(1_000_u32))
        .ok_or_else(|| invalid("invalid_grvt_builder_fee"))?;
    if scaled != scaled.trunc() {
        return Err(invalid("invalid_grvt_builder_fee"));
    }
    let tenths = scaled
        .normalize()
        .to_string()
        .parse::<u32>()
        .map_err(|_| invalid("invalid_grvt_builder_fee"))?;
    if tenths > cap_tenths_bp {
        return Err(invalid("invalid_grvt_builder_fee"));
    }
    Ok(tenths)
}

fn verify_signature_vrs_fields(sig: &serde_json::Map<String, Value>) -> Result<(), ConnectorError> {
    let r = hex32(sig, "r")?;
    let s = hex32(sig, "s")?;
    let v_byte = match sig.get("v").and_then(Value::as_u64) {
        Some(27) => "1b",
        Some(28) => "1c",
        _ => return Err(invalid("invalid_grvt_builder_signature")),
    };
    let _parsed = grvt_split_signature_hex(&format!("0x{r}{s}{v_byte}"))
        .map_err(|_| invalid("invalid_grvt_builder_signature"))?;
    Ok(())
}

fn hex32<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a str, ConnectorError> {
    obj.get(key)
        .and_then(Value::as_str)
        .and_then(|v| v.strip_prefix("0x"))
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("invalid_grvt_builder_signature"))
}

fn fee_tenths_to_rate_decimal(fee_tenths_bp: u32) -> Decimal {
    let norm = Decimal::new(i64::from(fee_tenths_bp), 3).normalize();
    if norm.is_zero() {
        Decimal::ZERO
    } else {
        norm
    }
}

fn non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn invalid(reason: &'static str) -> ConnectorError {
    ConnectorError::invalid_config(reason)
}
