//! Deterministic `k256` + `keccak256` Hyperliquid EIP-712 signer and wallet recovery.
use std::{collections::BTreeMap, fmt};

use k256::ecdsa::{RecoveryId, Signature, SigningKey, VerifyingKey};
use qb_types::Secret;
use serde::{Deserialize, Serialize};
use sha3::{Digest, Keccak256};

use crate::adapters::hyperliquid::{
    env::HlEnv,
    errors::{HlError, HlErrorKind},
    order_wire::HlTypedL1Action,
    signing_eip712::{
        hl_action_hash, hl_approve_agent_digest, hl_approve_builder_fee_digest,
        hl_phantom_agent_digest,
    },
};

/// Canonical Ethereum secp256k1 signature (`r`, `s`, `v`) produced by the pure signer.
/// Redacted in `Debug` output to prevent leaking broadcastable signed envelopes into logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HlSignature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl fmt::Debug for HlSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlSignature")
            .field("r", &"[REDACTED]")
            .field("s", &"[REDACTED]")
            .field("v", &"[REDACTED]")
            .finish()
    }
}

impl HlSignature {
    /// Returns `r` formatted without leading zeros after `0x` (matching `eth_utils.to_hex(int)`).
    pub fn r_compact_hex(&self) -> String {
        compact_hex_str(&self.r)
    }

    /// Returns `s` formatted without leading zeros after `0x` (matching `eth_utils.to_hex(int)`).
    pub fn s_compact_hex(&self) -> String {
        compact_hex_str(&self.s)
    }

    /// Validates `r` and `s` are 32-byte lowercase `0x` hex strings and `v` is `27` or `28`.
    pub fn validate(&self) -> Result<(), HlError> {
        validate_hex_32(&self.r)?;
        validate_hex_32(&self.s)?;
        if !matches!(self.v, 27 | 28) {
            return Err(HlError::signature("hl_invalid_signature_v"));
        }
        Ok(())
    }
}

/// Output of signing a Hyperliquid L1 or user-signed action (signature redacted in `Debug`).
#[derive(Clone, PartialEq, Eq)]
pub struct HlSignedDigest {
    pub signer_address: String,
    pub digest: [u8; 32],
    pub signature: HlSignature,
}

impl fmt::Debug for HlSignedDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlSignedDigest")
            .field("signer_address", &self.signer_address)
            .field("digest", &"[REDACTED]")
            .field("signature", &self.signature)
            .finish()
    }
}

/// Secret key lookup port injected into [`HlK256Signer`].
pub trait HlSignerKeyStorePort: Send + Sync {
    fn resolve_private_key(&self, signer_key_ref: &str) -> Result<Secret<[u8; 32]>, HlError>;
}

/// Signing port enabling clean dependency injection for Hyperliquid order/approval clients.
///
/// L1 signing accepts ONLY [`HlTypedL1Action`] (`Order`, `Cancel`, `CancelByCloid`) so arbitrary
/// message trees and custody/transfer/multiSig actions cannot be signed.
pub trait HlSignerPort: Send + Sync {
    fn sign_l1_action(
        &self,
        signer_key_ref: &str,
        env: HlEnv,
        action: &HlTypedL1Action,
        vault_address: Option<&str>,
        nonce: u64,
        expires_after: Option<u64>,
    ) -> Result<HlSignedDigest, HlError>;

    fn sign_approve_builder_fee(
        &self,
        signer_key_ref: &str,
        env: HlEnv,
        max_fee_rate: &str,
        builder_address: &str,
        nonce: u64,
    ) -> Result<HlSignedDigest, HlError>;

    fn sign_approve_agent(
        &self,
        signer_key_ref: &str,
        env: HlEnv,
        agent_address: &str,
        agent_name: &str,
        nonce: u64,
    ) -> Result<HlSignedDigest, HlError>;
}

/// In-memory [`HlSignerKeyStorePort`] with redacted `Debug` output.
#[derive(Default)]
pub struct InMemoryHlSignerKeyStore {
    keys: BTreeMap<String, Secret<[u8; 32]>>,
}

impl fmt::Debug for InMemoryHlSignerKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryHlSignerKeyStore")
            .field("key_count", &self.keys.len())
            .field("keys", &"[REDACTED]")
            .finish()
    }
}

impl InMemoryHlSignerKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse_private_key_hex(
        private_key_hex: &Secret<String>,
    ) -> Result<Secret<[u8; 32]>, HlError> {
        let text = private_key_hex.expose().trim();
        let body = text.strip_prefix("0x").unwrap_or(text);
        if body.len() != 64 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(HlError::signature("hl_invalid_private_key_hex"));
        }
        let mut bytes = [0_u8; 32];
        hex::decode_to_slice(body, &mut bytes)
            .map_err(|_| HlError::signature("hl_invalid_private_key_hex"))?;
        drop(
            SigningKey::from_slice(&bytes)
                .map_err(|_| HlError::signature("hl_invalid_private_key_scalar"))?,
        );
        Ok(Secret::new(bytes))
    }

    pub fn insert_hex_key(
        &mut self,
        signer_key_ref: impl Into<String>,
        private_key_hex: &Secret<String>,
    ) -> Result<String, HlError> {
        let key_ref = signer_key_ref.into();
        if key_ref.trim().is_empty() {
            return Err(HlError::signature("hl_empty_signer_key_ref"));
        }
        let key = Self::parse_private_key_hex(private_key_hex)?;
        let addr = hl_address_from_private_key(&key)?;
        self.keys.insert(key_ref, key);
        Ok(addr)
    }

    pub fn with_hex_key(
        mut self,
        signer_key_ref: impl Into<String>,
        private_key_hex: &Secret<String>,
    ) -> Result<Self, HlError> {
        drop(self.insert_hex_key(signer_key_ref, private_key_hex)?);
        Ok(self)
    }
}

impl HlSignerKeyStorePort for InMemoryHlSignerKeyStore {
    fn resolve_private_key(&self, signer_key_ref: &str) -> Result<Secret<[u8; 32]>, HlError> {
        self.keys
            .get(signer_key_ref)
            .map(|k| Secret::new(*k.expose()))
            .ok_or_else(|| HlError::signature("hl_signer_key_not_found"))
    }
}

/// Fail-closed signer policy (`allow_mainnet_signing = false` by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HlSignerConfig {
    pub allow_mainnet_signing: bool,
}

impl HlSignerConfig {
    pub const fn new() -> Self {
        Self {
            allow_mainnet_signing: false,
        }
    }

    pub const fn with_allow_mainnet_signing(mut self, allow: bool) -> Self {
        self.allow_mainnet_signing = allow;
        self
    }
}

/// Pure-Rust deterministic RFC 6979 `k256` EIP-712 signer for Hyperliquid.
pub struct HlK256Signer<K: HlSignerKeyStorePort> {
    store: K,
    config: HlSignerConfig,
}

impl<K: HlSignerKeyStorePort> fmt::Debug for HlK256Signer<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlK256Signer")
            .field("allow_mainnet_signing", &self.config.allow_mainnet_signing)
            .finish()
    }
}

impl<K: HlSignerKeyStorePort> HlK256Signer<K> {
    pub const fn new(store: K) -> Self {
        Self {
            store,
            config: HlSignerConfig::new(),
        }
    }

    pub const fn with_config(store: K, config: HlSignerConfig) -> Self {
        Self { store, config }
    }

    fn guard_env(&self, env: HlEnv) -> Result<(), HlError> {
        if env == HlEnv::Mainnet && !self.config.allow_mainnet_signing {
            return Err(HlError::new(
                HlErrorKind::LiveModeForbidden,
                "hl_mainnet_signing_disabled",
            ));
        }
        Ok(())
    }

    fn sign_digest(
        &self,
        signer_key_ref: &str,
        digest: [u8; 32],
    ) -> Result<HlSignedDigest, HlError> {
        let key = self.store.resolve_private_key(signer_key_ref)?;
        sign_digest_with_key(&key, digest)
    }
}

impl<K: HlSignerKeyStorePort> HlSignerPort for HlK256Signer<K> {
    fn sign_l1_action(
        &self,
        signer_key_ref: &str,
        env: HlEnv,
        action: &HlTypedL1Action,
        vault_address: Option<&str>,
        nonce: u64,
        expires_after: Option<u64>,
    ) -> Result<HlSignedDigest, HlError> {
        self.guard_env(env)?;
        let (mp_action, _) = action.to_msgpack_and_json()?;
        let hash = hl_action_hash(&mp_action, vault_address, nonce, expires_after)?;
        let digest = hl_phantom_agent_digest(hash, env);
        self.sign_digest(signer_key_ref, digest)
    }

    fn sign_approve_builder_fee(
        &self,
        signer_key_ref: &str,
        env: HlEnv,
        max_fee_rate: &str,
        builder_address: &str,
        nonce: u64,
    ) -> Result<HlSignedDigest, HlError> {
        self.guard_env(env)?;
        let digest = hl_approve_builder_fee_digest(env, max_fee_rate, builder_address, nonce)?;
        self.sign_digest(signer_key_ref, digest)
    }

    fn sign_approve_agent(
        &self,
        signer_key_ref: &str,
        env: HlEnv,
        agent_address: &str,
        agent_name: &str,
        nonce: u64,
    ) -> Result<HlSignedDigest, HlError> {
        self.guard_env(env)?;
        let digest = hl_approve_agent_digest(env, agent_address, agent_name, nonce)?;
        self.sign_digest(signer_key_ref, digest)
    }
}

pub(crate) fn sign_digest_with_key(
    key: &Secret<[u8; 32]>,
    digest: [u8; 32],
) -> Result<HlSignedDigest, HlError> {
    let signing_key = SigningKey::from_slice(key.expose())
        .map_err(|_| HlError::signature("hl_invalid_private_key_scalar"))?;
    let signer_address = verifying_key_to_address(signing_key.verifying_key())?;
    let (signature, recovery_id) = signing_key.sign_prehash_recoverable(&digest);
    if signature.normalize_s() != signature {
        return Err(HlError::signature("hl_non_canonical_low_s"));
    }
    if recovery_id.is_x_reduced() {
        return Err(HlError::signature("hl_invalid_recovery_id"));
    }
    let v = match recovery_id.to_byte() {
        0 => 27_u8,
        1 => 28_u8,
        _ => return Err(HlError::signature("hl_invalid_recovery_id")),
    };
    let (r_bytes, s_bytes) = signature.split_bytes();
    let sig = HlSignature {
        r: format!("0x{}", hex::encode(r_bytes)),
        s: format!("0x{}", hex::encode(s_bytes)),
        v,
    };
    sig.validate()?;
    let recovered = hl_recover_signer_from_digest(digest, &sig)?;
    if recovered != signer_address {
        return Err(HlError::signature("hl_signature_recovery_mismatch"));
    }
    Ok(HlSignedDigest {
        signer_address,
        digest,
        signature: sig,
    })
}

/// Derives the lowercase 20-byte EVM address (`0x...`) from a 32-byte secp256k1 private key.
pub fn hl_address_from_private_key(key: &Secret<[u8; 32]>) -> Result<String, HlError> {
    let signing_key = SigningKey::from_slice(key.expose())
        .map_err(|_| HlError::signature("hl_invalid_private_key_scalar"))?;
    verifying_key_to_address(signing_key.verifying_key())
}

/// Recovers the lowercase EVM signer address from a 32-byte prehash digest and [`HlSignature`].
pub fn hl_recover_signer_from_digest(
    digest: [u8; 32],
    sig: &HlSignature,
) -> Result<String, HlError> {
    sig.validate()?;
    let r_bytes = decode_hex_32(&sig.r)?;
    let s_bytes = decode_hex_32(&sig.s)?;
    let mut rs = [0_u8; 64];
    rs[..32].copy_from_slice(&r_bytes);
    rs[32..].copy_from_slice(&s_bytes);
    let ksig = Signature::from_slice(&rs)
        .map_err(|_| HlError::signature("hl_invalid_signature_scalar"))?;
    if ksig.normalize_s() != ksig {
        return Err(HlError::signature("hl_non_canonical_low_s"));
    }
    let recid_byte = match sig.v {
        27 => 0_u8,
        28 => 1_u8,
        _ => return Err(HlError::signature("hl_invalid_signature_v")),
    };
    let rec_id =
        RecoveryId::from_byte(recid_byte).ok_or_else(|| HlError::signature("hl_invalid_v"))?;
    let vk = VerifyingKey::recover_from_prehash(&digest, &ksig, rec_id)
        .map_err(|_| HlError::signature("hl_ecrecover_failed"))?;
    verifying_key_to_address(&vk)
}

fn verifying_key_to_address(vk: &VerifyingKey) -> Result<String, HlError> {
    let point = vk.to_sec1_point(false);
    let bytes = point.as_bytes();
    if bytes.len() != 65 || bytes.first() != Some(&0x04) {
        return Err(HlError::signature("hl_invalid_uncompressed_pubkey"));
    }
    let xy = bytes
        .get(1..65)
        .ok_or_else(|| HlError::signature("hl_invalid_uncompressed_pubkey"))?;
    let hash = Keccak256::digest(xy);
    let last20 = hash
        .get(12..32)
        .ok_or_else(|| HlError::signature("hl_address_hash_failed"))?;
    Ok(format!("0x{}", hex::encode(last20)))
}

fn validate_hex_32(raw: &str) -> Result<(), HlError> {
    let body = raw
        .strip_prefix("0x")
        .ok_or_else(|| HlError::signature("hl_signature_missing_0x"))?;
    if body.len() != 64 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HlError::signature("hl_signature_invalid_hex_len"));
    }
    Ok(())
}

fn decode_hex_32(raw: &str) -> Result<[u8; 32], HlError> {
    validate_hex_32(raw)?;
    let body = raw.strip_prefix("0x").unwrap_or(raw);
    let mut out = [0_u8; 32];
    hex::decode_to_slice(body, &mut out)
        .map_err(|_| HlError::signature("hl_signature_hex_decode_failed"))?;
    Ok(out)
}

fn compact_hex_str(raw: &str) -> String {
    let body = raw.strip_prefix("0x").unwrap_or(raw);
    let trimmed = body.trim_start_matches('0');
    if trimmed.is_empty() {
        "0x0".to_owned()
    } else {
        format!("0x{}", trimmed.to_ascii_lowercase())
    }
}
