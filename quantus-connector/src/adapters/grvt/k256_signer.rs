//! Real `k256` + `sha3` EIP-712 cryptographic signer and wallet recovery for GRVT.
use std::{collections::BTreeMap, fmt};

use k256::ecdsa::{RecoveryId, Signature, SigningKey, VerifyingKey};
use qb_types::Secret;
use sha3::{Digest, Keccak256};

use crate::adapters::grvt::{
    eip712_hash::grvt_eip712_digest,
    env::GrvtEnv,
    signing::{
        GrvtEip712PrimaryType, GrvtEip712SignerPort, GrvtEip712TypedData, GrvtSignError,
        GrvtSignatureVrs, GrvtSignedDigest,
    },
};

/// Secret key lookup port injected into [`GrvtK256Eip712Signer`].
pub trait GrvtSignerKeyStorePort: Send + Sync {
    fn resolve_private_key(&self, signer_key_ref: &str) -> Result<Secret<[u8; 32]>, GrvtSignError>;
}

/// In-memory [`GrvtSignerKeyStorePort`] for isolated/synthetic tests (`Debug` redacted).
///
/// ```compile_fail,E0616
/// use quantus_connector::InMemoryGrvtSignerKeyStore;
/// fn leak_keys(store: &InMemoryGrvtSignerKeyStore) {
///     let _ = &store.keys;
/// }
/// ```
///
/// ```compile_fail,E0308
/// use quantus_connector::grvt_address_from_private_key;
/// fn pass_raw_key_without_secret() {
///     let raw = [1_u8; 32];
///     let _ = grvt_address_from_private_key(&raw);
/// }
/// ```
#[derive(Default)]
pub struct InMemoryGrvtSignerKeyStore {
    keys: BTreeMap<String, Secret<[u8; 32]>>,
}

impl fmt::Debug for InMemoryGrvtSignerKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryGrvtSignerKeyStore")
            .field("key_count", &self.keys.len())
            .field("keys", &"[REDACTED]")
            .finish()
    }
}

impl InMemoryGrvtSignerKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses and validates a 32-byte secp256k1 private key hex string (`0x` optional).
    pub fn parse_private_key_hex(
        private_key_hex: &Secret<String>,
    ) -> Result<Secret<[u8; 32]>, GrvtSignError> {
        let text = private_key_hex.expose().trim();
        let body = text.strip_prefix("0x").unwrap_or(text);
        if body.len() != 64 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(signer_err("invalid_private_key_hex"));
        }
        let mut bytes = [0_u8; 32];
        hex::decode_to_slice(body, &mut bytes)
            .map_err(|_| signer_err("invalid_private_key_hex"))?;
        drop(SigningKey::from_slice(&bytes).map_err(|_| signer_err("invalid_private_key_scalar"))?);
        Ok(Secret::new(bytes))
    }

    /// Registers a validated 32-byte private key and returns its lowercase `0x...` address.
    pub fn insert_key(
        &mut self,
        signer_key_ref: impl Into<String>,
        private_key: Secret<[u8; 32]>,
    ) -> Result<String, GrvtSignError> {
        let key_ref = signer_key_ref.into();
        if key_ref.trim().is_empty() {
            return Err(signer_err("empty_signer_key_ref"));
        }
        let address = grvt_address_from_private_key(&private_key)?;
        self.keys.insert(key_ref, private_key);
        Ok(address)
    }

    /// Registers a validated hex private key wrapped in [`Secret`] and returns its address.
    pub fn insert_hex_key(
        &mut self,
        signer_key_ref: impl Into<String>,
        private_key_hex: &Secret<String>,
    ) -> Result<String, GrvtSignError> {
        let key = Self::parse_private_key_hex(private_key_hex)?;
        self.insert_key(signer_key_ref, key)
    }

    /// Builder variant of [`Self::insert_hex_key`].
    pub fn with_hex_key(
        mut self,
        signer_key_ref: impl Into<String>,
        private_key_hex: &Secret<String>,
    ) -> Result<Self, GrvtSignError> {
        drop(self.insert_hex_key(signer_key_ref, private_key_hex)?);
        Ok(self)
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

impl GrvtSignerKeyStorePort for InMemoryGrvtSignerKeyStore {
    fn resolve_private_key(&self, signer_key_ref: &str) -> Result<Secret<[u8; 32]>, GrvtSignError> {
        if signer_key_ref.trim().is_empty() {
            return Err(signer_err("empty_signer_key_ref"));
        }
        let secret = self
            .keys
            .get(signer_key_ref)
            .ok_or_else(|| signer_err("signer_key_not_found"))?;
        Ok(Secret::new(*secret.expose()))
    }
}

/// Configuration for [`GrvtK256Eip712Signer`] (`allow_mainnet_chain_id = false` by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GrvtK256SignerConfig {
    pub allow_mainnet_chain_id: bool,
}

impl GrvtK256SignerConfig {
    pub const fn new() -> Self {
        Self {
            allow_mainnet_chain_id: false,
        }
    }

    pub const fn with_allow_mainnet_chain_id(mut self, allow: bool) -> Self {
        self.allow_mainnet_chain_id = allow;
        self
    }
}

/// Real `k256` + `sha3` implementation of [`GrvtEip712SignerPort`].
///
/// ```compile_fail,E0603
/// use quantus_connector::adapters::grvt::k256_signer;
/// ```
///
/// ```compile_fail,E0603
/// use quantus_connector::adapters::grvt::eip712_hash;
/// ```
///
/// ```compile_fail,E0616
/// use quantus_connector::{GrvtK256Eip712Signer, InMemoryGrvtSignerKeyStore};
/// fn leak_key_store(signer: &GrvtK256Eip712Signer<InMemoryGrvtSignerKeyStore>) {
///     let _ = &signer.key_store;
/// }
/// ```
pub struct GrvtK256Eip712Signer<K: GrvtSignerKeyStorePort> {
    key_store: K,
    config: GrvtK256SignerConfig,
}

impl<K: GrvtSignerKeyStorePort> fmt::Debug for GrvtK256Eip712Signer<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrvtK256Eip712Signer")
            .field("config", &self.config)
            .field("key_store", &"[REDACTED]")
            .finish()
    }
}

impl<K: GrvtSignerKeyStorePort> GrvtK256Eip712Signer<K> {
    pub fn new(key_store: K) -> Self {
        Self {
            key_store,
            config: GrvtK256SignerConfig::default(),
        }
    }

    pub fn with_config(key_store: K, config: GrvtK256SignerConfig) -> Self {
        Self { key_store, config }
    }

    pub const fn config(&self) -> GrvtK256SignerConfig {
        self.config
    }
}

impl<K: GrvtSignerKeyStorePort> GrvtEip712SignerPort for GrvtK256Eip712Signer<K> {
    fn sign_order_typed_data(
        &self,
        typed_data: &GrvtEip712TypedData,
        signer_key_ref: &str,
    ) -> Result<GrvtSignedDigest, GrvtSignError> {
        ensure_allowlisted_primary_type(typed_data.primary_type);
        validate_signing_chain_id(
            typed_data.domain.chain_id,
            self.config.allow_mainnet_chain_id,
        )?;
        let digest = grvt_eip712_digest(typed_data)?;
        if signer_key_ref.trim().is_empty() {
            return Err(signer_err("empty_signer_key_ref"));
        }
        let secret_key = self.key_store.resolve_private_key(signer_key_ref)?;
        let signing_key = SigningKey::from_slice(secret_key.expose())
            .map_err(|_| signer_err("invalid_private_key"))?;
        let signer = verifying_key_to_address(signing_key.verifying_key())?;
        let (signature, recovery_id) = signing_key.sign_prehash_recoverable(&digest);
        if signature.normalize_s() != signature {
            return Err(signer_err("non_canonical_low_s"));
        }
        if recovery_id.is_x_reduced() {
            return Err(GrvtSignError::InvalidSignatureV);
        }
        let v = match recovery_id.to_byte() {
            0 => 27_u8,
            1 => 28_u8,
            _ => return Err(GrvtSignError::InvalidSignatureV),
        };
        let (r_bytes, s_bytes) = signature.split_bytes();
        let signed = GrvtSignedDigest {
            signer,
            r: format!("0x{}", hex::encode(r_bytes)),
            s: format!("0x{}", hex::encode(s_bytes)),
            v,
        };
        signed.validate()?;
        let vrs = GrvtSignatureVrs {
            r: signed.r.clone(),
            s: signed.s.clone(),
            v: signed.v,
        };
        if self.recover_wallet_signer(typed_data, &vrs)? != signed.signer {
            return Err(GrvtSignError::SignatureMismatch);
        }
        Ok(signed)
    }

    fn recover_wallet_signer(
        &self,
        typed_data: &GrvtEip712TypedData,
        sig: &GrvtSignatureVrs,
    ) -> Result<String, GrvtSignError> {
        ensure_allowlisted_primary_type(typed_data.primary_type);
        sig.validate()?;
        let digest = grvt_eip712_digest(typed_data)?;
        let signature = decode_canonical_low_s_signature(sig)?;
        let recid_byte = match sig.v {
            27 => 0_u8,
            28 => 1_u8,
            _ => return Err(GrvtSignError::InvalidSignatureV),
        };
        let recovery_id =
            RecoveryId::from_byte(recid_byte).ok_or(GrvtSignError::InvalidSignatureV)?;
        let verifying_key = VerifyingKey::recover_from_prehash(&digest, &signature, recovery_id)
            .map_err(|_| GrvtSignError::SignatureMismatch)?;
        verifying_key_to_address(&verifying_key)
    }
}

/// Derives the canonical lowercase Ethereum address (`0x...`) from a 32-byte private key.
pub fn grvt_address_from_private_key(
    private_key: &Secret<[u8; 32]>,
) -> Result<String, GrvtSignError> {
    let signing_key = SigningKey::from_slice(private_key.expose())
        .map_err(|_| signer_err("invalid_private_key"))?;
    verifying_key_to_address(signing_key.verifying_key())
}

fn signer_err(code: &str) -> GrvtSignError {
    GrvtSignError::SignerFailure(code.to_owned())
}

fn validate_signing_chain_id(
    chain_id: u64,
    allow_mainnet_chain_id: bool,
) -> Result<(), GrvtSignError> {
    if chain_id == GrvtEnv::Testnet.chain_id() {
        Ok(())
    } else if chain_id == GrvtEnv::Prod.chain_id() {
        if allow_mainnet_chain_id {
            Ok(())
        } else {
            Err(signer_err("mainnet_chain_id_forbidden"))
        }
    } else {
        Err(signer_err("unsupported_grvt_chain_id"))
    }
}

const fn ensure_allowlisted_primary_type(primary_type: GrvtEip712PrimaryType) {
    match primary_type {
        GrvtEip712PrimaryType::Order
        | GrvtEip712PrimaryType::OrderWithBuilderFee
        | GrvtEip712PrimaryType::WalletLogin
        | GrvtEip712PrimaryType::AddAccountSignerWithBuilder => {}
    }
}

fn verifying_key_to_address(verifying_key: &VerifyingKey) -> Result<String, GrvtSignError> {
    let point = verifying_key.to_sec1_point(false);
    let bytes = point.as_bytes();
    if bytes.len() != 65 || bytes.first() != Some(&0x04) {
        return Err(signer_err("invalid_uncompressed_pubkey"));
    }
    let xy = bytes
        .get(1..65)
        .ok_or_else(|| signer_err("invalid_uncompressed_pubkey"))?;
    let hash = Keccak256::digest(xy);
    let addr_bytes = hash
        .get(12..32)
        .ok_or_else(|| signer_err("address_hash_failed"))?;
    Ok(format!("0x{}", hex::encode(addr_bytes)))
}

fn decode_canonical_low_s_signature(sig: &GrvtSignatureVrs) -> Result<Signature, GrvtSignError> {
    let r_body = sig
        .r
        .strip_prefix("0x")
        .ok_or(GrvtSignError::InvalidSignatureFormat)?;
    let s_body = sig
        .s
        .strip_prefix("0x")
        .ok_or(GrvtSignError::InvalidSignatureFormat)?;
    let mut rs = [0_u8; 64];
    let (r_dst, s_dst) = rs.split_at_mut(32);
    hex::decode_to_slice(r_body, r_dst).map_err(|_| GrvtSignError::InvalidSignatureFormat)?;
    hex::decode_to_slice(s_body, s_dst).map_err(|_| GrvtSignError::InvalidSignatureFormat)?;
    let signature =
        Signature::from_slice(&rs).map_err(|_| GrvtSignError::InvalidSignatureFormat)?;
    if signature.normalize_s() != signature {
        return Err(GrvtSignError::InvalidSignatureFormat);
    }
    Ok(signature)
}
