//! GRVT Builder Connect request/response DTOs, HMAC state tokens, and typed-data validators.
use std::fmt;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, Mac};
use qb_types::Secret;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::adapters::grvt::{
    connect_types::{GrvtConnectError, GrvtSecretCipherPort},
    env::{grvt_is_valid_address, grvt_normalize_address, GrvtEnv},
    http_json::parse_grvt_json_strict,
    signing::{
        grvt_split_signature_hex, GrvtEip712PrimaryType, GrvtEip712SignerPort, GrvtEip712TypedData,
        GrvtSignatureVrs, GRVT_DOMAIN_NAME, GRVT_DOMAIN_VERSION, GRVT_PERMISSION_TRADE,
        SIGNATURE_MAX_SECS, WALLET_LOGIN_MAX_SECS,
    },
};

type HmacSha256 = Hmac<Sha256>;
pub(crate) const CONNECT_NS_PER_SEC: i128 = 1_000_000_000;

/// Step 1 input: generate a `WalletLogin` EIP-712 challenge for a customer external wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtLoginChallengeRequest {
    pub uid: String,
    pub wallet: String,
    pub network: String,
    pub nonce_override: Option<u32>,
}

/// Step 1 output: browser-ready `WalletLogin` typed data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtLoginChallengeResponse {
    pub typed_data: GrvtEip712TypedData,
    pub network: String,
}

/// Step 2 input: verify customer `WalletLogin` signature and establish GRVT login session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtWalletLoginRequest {
    pub uid: String,
    pub wallet: String,
    pub network: String,
    pub typed_data: GrvtEip712TypedData,
    pub signature_hex: String,
    pub authorize_nonce_override: Option<u32>,
}

/// Step 2 output: `AddAccountSignerWithBuilder` typed data + HMAC state + encrypted signer key.
pub struct GrvtWalletLoginResponse {
    pub typed_data: GrvtEip712TypedData,
    pub state_token: String,
    pub signer_key_enc_b64: String,
    pub sub_account_ids: Vec<String>,
    pub main_account_id: String,
    pub network: String,
}

impl fmt::Debug for GrvtWalletLoginResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrvtWalletLoginResponse")
            .field("primary_type", &self.typed_data.primary_type)
            .field("state_token", &"[REDACTED]")
            .field("signer_key_enc_b64", &"[REDACTED]")
            .field("sub_account_count", &self.sub_account_ids.len())
            .field("network", &self.network)
            .finish()
    }
}

/// Step 3 input: verify customer `AddAccountSignerWithBuilder` signature and authorize Trade key.
pub struct GrvtAuthorizeRequest {
    pub uid: String,
    pub wallet: String,
    pub network: String,
    pub typed_data: GrvtEip712TypedData,
    pub signature_hex: String,
    pub state_token: String,
    pub signer_key_enc_b64: String,
    pub sub_account_id: String,
    pub label: String,
    pub account_ref: Option<String>,
}

impl fmt::Debug for GrvtAuthorizeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrvtAuthorizeRequest")
            .field("uid", &self.uid)
            .field("network", &self.network)
            .field("sub_account_id", &self.sub_account_id)
            .field("state_token", &"[REDACTED]")
            .field("signer_key_enc_b64", &"[REDACTED]")
            .finish()
    }
}

/// Step 3 output: secret-free confirmation of a stored `Connected` GRVT Builder link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtAuthorizeResponse {
    pub account_ref: String,
    pub sub_account_id: String,
    pub network: String,
    pub key_expires_at_unix_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ConnectStateClaims {
    pub(crate) uid: String,
    pub(crate) wallet: String,
    pub(crate) network: String,
    pub(crate) main: String,
    pub(crate) signer: String,
    pub(crate) builder: String,
    pub(crate) exp_ns: i64,
    pub(crate) nonce: u32,
    pub(crate) iat: i64,
}

pub(crate) fn issue_state_token(
    key: &[u8],
    claims: &ConnectStateClaims,
) -> Result<String, GrvtConnectError> {
    let body = serde_json::to_vec(claims).map_err(|_| GrvtConnectError::StateInvalid)?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| GrvtConnectError::StateInvalid)?;
    mac.update(&body);
    let tag = mac.finalize().into_bytes();
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&body),
        URL_SAFE_NO_PAD.encode(tag)
    ))
}

pub(crate) fn verify_state_token(
    key: &[u8],
    token: &str,
    now_secs: i64,
    ttl_secs: i64,
) -> Result<ConnectStateClaims, GrvtConnectError> {
    let (body_b64, mac_b64) = token
        .split_once('.')
        .ok_or(GrvtConnectError::StateInvalid)?;
    let body = URL_SAFE_NO_PAD
        .decode(body_b64)
        .map_err(|_| GrvtConnectError::StateInvalid)?;
    let mac_bytes = URL_SAFE_NO_PAD
        .decode(mac_b64)
        .map_err(|_| GrvtConnectError::StateInvalid)?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| GrvtConnectError::StateInvalid)?;
    mac.update(&body);
    mac.verify_slice(&mac_bytes)
        .map_err(|_| GrvtConnectError::StateInvalid)?;
    let val = parse_grvt_json_strict(&body).map_err(|_| GrvtConnectError::StateInvalid)?;
    let claims: ConnectStateClaims =
        serde_json::from_value(val).map_err(|_| GrvtConnectError::StateInvalid)?;
    if !grvt_is_valid_address(&claims.wallet)
        || !grvt_is_valid_address(&claims.main)
        || !grvt_is_valid_address(&claims.signer)
        || !grvt_is_valid_address(&claims.builder)
    {
        return Err(GrvtConnectError::StateInvalid);
    }
    match now_secs.checked_sub(claims.iat) {
        Some(delta) if (0..=ttl_secs).contains(&delta) => Ok(claims),
        Some(delta) if delta > ttl_secs => Err(GrvtConnectError::StateExpired),
        Some(_) | None => Err(GrvtConnectError::StateInvalid),
    }
}

pub(crate) fn check_wallet_login_typed_data(
    data: &GrvtEip712TypedData,
    wallet: &str,
    env: GrvtEnv,
    now_ns: i128,
) -> Result<(u32, i64), GrvtConnectError> {
    let signer_ok = data
        .message_str("signer")
        .and_then(grvt_normalize_address)
        .is_some_and(|addr| addr == wallet);
    if data.primary_type != GrvtEip712PrimaryType::WalletLogin
        || data.domain.name != GRVT_DOMAIN_NAME
        || data.domain.version != GRVT_DOMAIN_VERSION
        || data.domain.chain_id != env.chain_id()
        || !signer_ok
    {
        return Err(GrvtConnectError::TypedDataMismatch);
    }
    let nonce = data
        .message_u32("nonce")
        .ok_or(GrvtConnectError::TypedDataMismatch)?;
    let exp_ns = data
        .message_i64("expiration")
        .ok_or(GrvtConnectError::TypedDataMismatch)?;
    let remaining = i128::from(exp_ns) - now_ns;
    if remaining <= 0 || remaining > i128::from(WALLET_LOGIN_MAX_SECS) * CONNECT_NS_PER_SEC {
        return Err(GrvtConnectError::SignatureExpired);
    }
    Ok((nonce, exp_ns))
}

pub(crate) fn check_authorize_typed_data(
    data: &GrvtEip712TypedData,
    claims: &ConnectStateClaims,
    env: GrvtEnv,
    now_ns: i128,
) -> Result<(), GrvtConnectError> {
    let valid_fields = data.primary_type == GrvtEip712PrimaryType::AddAccountSignerWithBuilder
        && data.domain.name == GRVT_DOMAIN_NAME
        && data.domain.version == GRVT_DOMAIN_VERSION
        && data.domain.chain_id == env.chain_id()
        && data
            .message_str("accountID")
            .and_then(grvt_normalize_address)
            .is_some_and(|v| v == claims.main)
        && data
            .message_str("signer")
            .and_then(grvt_normalize_address)
            .is_some_and(|v| v == claims.signer)
        && data
            .message_str("builderAccountID")
            .and_then(grvt_normalize_address)
            .is_some_and(|v| v == claims.builder)
        && data.message_str("permissions") == Some(GRVT_PERMISSION_TRADE)
        && data.message_u32("maxFutureFeeRate") == Some(0)
        && data.message_u32("maxSpotFeeRate") == Some(0)
        && data.message_u32("nonce") == Some(claims.nonce)
        && data.message_i64("expiration") == Some(claims.exp_ns);
    if !valid_fields {
        return Err(GrvtConnectError::TypedDataMismatch);
    }
    let remaining = i128::from(claims.exp_ns) - now_ns;
    if remaining <= 0 || remaining > i128::from(SIGNATURE_MAX_SECS) * CONNECT_NS_PER_SEC {
        return Err(GrvtConnectError::SignatureExpired);
    }
    Ok(())
}

pub(crate) fn verify_wallet_sig<E: GrvtEip712SignerPort + ?Sized>(
    typed_data: &GrvtEip712TypedData,
    sig_hex: &str,
    expected_wallet: &str,
    signer: &E,
) -> Result<GrvtSignatureVrs, GrvtConnectError> {
    let sig = grvt_split_signature_hex(sig_hex).map_err(|_| GrvtConnectError::SignatureInvalid)?;
    sig.validate()
        .map_err(|_| GrvtConnectError::SignatureInvalid)?;
    let recovered = signer
        .recover_wallet_signer(typed_data, &sig)
        .map_err(|_| GrvtConnectError::SignatureMismatch)?;
    let norm = grvt_normalize_address(&recovered).ok_or(GrvtConnectError::SignatureMismatch)?;
    if norm != expected_wallet {
        return Err(GrvtConnectError::SignatureMismatch);
    }
    Ok(sig)
}

pub(crate) fn generate_and_encrypt_signer<P: GrvtSecretCipherPort + ?Sized>(
    cipher: &P,
) -> Result<(String, Vec<u8>), GrvtConnectError> {
    let (addr_raw, key_plain) = cipher
        .generate_signer_keypair()
        .map_err(|_| GrvtConnectError::CipherFailure)?;
    let key_secret = Secret::new(key_plain);
    let addr = grvt_normalize_address(&addr_raw).ok_or(GrvtConnectError::CipherFailure)?;
    let derived = cipher
        .derive_signer_address(key_secret.expose())
        .map_err(|_| GrvtConnectError::CipherFailure)?;
    if grvt_normalize_address(&derived).as_deref() != Some(addr.as_str()) {
        return Err(GrvtConnectError::CipherFailure);
    }
    let encrypted = cipher
        .encrypt(key_secret.expose())
        .map_err(|_| GrvtConnectError::CipherFailure)?;
    Ok((addr, encrypted))
}

pub(crate) fn decrypt_and_verify_signer<P: GrvtSecretCipherPort + ?Sized>(
    cipher: &P,
    signer_key_enc_b64: &str,
    claims: &ConnectStateClaims,
) -> Result<Secret<String>, GrvtConnectError> {
    let ciphertext = URL_SAFE_NO_PAD
        .decode(signer_key_enc_b64)
        .map_err(|_| GrvtConnectError::StateInvalid)?;
    let key_secret = Secret::new(
        cipher
            .decrypt(&ciphertext)
            .map_err(|_| GrvtConnectError::StateInvalid)?,
    );
    let derived = cipher
        .derive_signer_address(key_secret.expose())
        .map_err(|_| GrvtConnectError::StateMismatch)?;
    if grvt_normalize_address(&derived).as_deref() != Some(claims.signer.as_str()) {
        return Err(GrvtConnectError::StateMismatch);
    }
    Ok(key_secret)
}
