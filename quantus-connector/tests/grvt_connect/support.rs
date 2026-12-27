use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};
use quantus_connector::{
    grvt_normalize_address, GrvtConnectConfig, GrvtConnectService, GrvtEip712SignerPort,
    GrvtEip712TypedData, GrvtEndpointOverrides, GrvtLinkIdentity, GrvtLinkRecord, GrvtLinkStatus,
    GrvtLinkStoreError, GrvtLinkStorePort, GrvtSecretCipherPort, GrvtSignError, GrvtSignatureVrs,
    GrvtSignedDigest, Mode,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;
pub const WALLET_ADDR: &str = "0x1111111111111111111111111111111111111111";
pub const WRONG_WALLET_ADDR: &str = "0x9999999999999999999999999999999999999999";
pub const BUILDER_ADDR: &str = "0x2222222222222222222222222222222222222222";
pub const MAIN_ACCOUNT_ID: &str = "0x3333333333333333333333333333333333333333";
pub const SUB_ACCOUNT_ID: &str = "987654321001";
pub const SYNTH_API_KEY: &str = "synth-grvt-connect-api-key-secret";
pub const SYNTH_COOKIE: &str = "synth-gravity-cookie-secret";

pub fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}

pub fn clock_at(secs: i64) -> Result<FixedClock, Box<dyn std::error::Error>> {
    Ok(FixedClock(instant(secs)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn connect_service(origin: &str) -> Result<GrvtConnectService, Box<dyn std::error::Error>> {
    let cfg = GrvtConnectConfig::new(
        true,
        Some(BUILDER_ADDR.to_owned()),
        Secret::new(b"synth-hmac-state-key-32-bytes-01".to_vec()),
    )
    .with_endpoint_overrides(GrvtEndpointOverrides::single(origin));
    Ok(GrvtConnectService::new(cfg)?)
}

/// Deterministic synthetic EIP-712 signer/verifier for tests (no real keys or secp256k1).
/// Encodes `(wallet_addr_20_bytes || 12_zero_bytes)` in `r` and `SHA-256(wallet || typed_data)` in `s`.
pub struct SynthEip712Signer;

impl SynthEip712Signer {
    pub fn sign_for_wallet(
        wallet: &str,
        typed_data: &GrvtEip712TypedData,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let norm = grvt_normalize_address(wallet).ok_or("invalid wallet")?;
        let addr_hex = norm.strip_prefix("0x").ok_or("missing 0x")?;
        let r_hex = format!("{addr_hex}{}", "0".repeat(24));
        let digest = typed_data_digest(&norm, typed_data)?;
        let s_hex = hex::encode(digest);
        Ok(format!("0x{r_hex}{s_hex}1b"))
    }
}

impl GrvtEip712SignerPort for SynthEip712Signer {
    fn sign_order_typed_data(
        &self,
        typed_data: &GrvtEip712TypedData,
        signer_key_ref: &str,
    ) -> Result<GrvtSignedDigest, GrvtSignError> {
        let digest = Sha256::digest(
            format!("{signer_key_ref}:{}", typed_data.primary_type.as_str()).as_bytes(),
        );
        Ok(GrvtSignedDigest {
            signer: WALLET_ADDR.to_owned(),
            r: format!("0x{}", hex::encode(digest)),
            s: format!("0x{}", hex::encode(Sha256::digest(digest))),
            v: 27,
        })
    }

    fn recover_wallet_signer(
        &self,
        typed_data: &GrvtEip712TypedData,
        sig: &GrvtSignatureVrs,
    ) -> Result<String, GrvtSignError> {
        let r_body = sig
            .r
            .strip_prefix("0x")
            .ok_or(GrvtSignError::InvalidSignatureFormat)?;
        let addr_part = r_body
            .get(0..40)
            .ok_or(GrvtSignError::InvalidSignatureFormat)?;
        let candidate = format!("0x{addr_part}");
        let expected_digest = typed_data_digest(&candidate, typed_data)
            .map_err(|_| GrvtSignError::InvalidTypedData("hash_failed"))?;
        let expected_s = format!("0x{}", hex::encode(expected_digest));
        if !sig.s.eq_ignore_ascii_case(&expected_s) {
            return Err(GrvtSignError::SignatureMismatch);
        }
        Ok(candidate)
    }
}

fn typed_data_digest(
    wallet: &str,
    typed_data: &GrvtEip712TypedData,
) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let payload = serde_json::to_vec(typed_data)?;
    let mut hasher = Sha256::new();
    hasher.update(wallet.as_bytes());
    hasher.update(b":");
    hasher.update(&payload);
    Ok(hasher.finalize().into())
}

/// Deterministic test cipher: tags plaintext with `ENC:` and tracks generated secret keys.
pub struct SynthCipher {
    seq: AtomicUsize,
    generated_keys: Mutex<Vec<String>>,
}

impl SynthCipher {
    pub fn new() -> Self {
        Self {
            seq: AtomicUsize::new(1),
            generated_keys: Mutex::new(Vec::new()),
        }
    }

    pub fn generated_plaintexts(&self) -> Vec<String> {
        self.generated_keys
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl GrvtSecretCipherPort for SynthCipher {
    fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>, String> {
        Ok(format!("ENC:{plaintext}").into_bytes())
    }

    fn decrypt(&self, ciphertext: &[u8]) -> Result<String, String> {
        let text = String::from_utf8(ciphertext.to_vec()).map_err(|_| "utf8".to_owned())?;
        text.strip_prefix("ENC:")
            .map(str::to_owned)
            .ok_or_else(|| "bad_tag".to_owned())
    }

    fn generate_signer_keypair(&self) -> Result<(String, String), String> {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let addr = format!("0x{:040x}", 0xA000_usize + n);
        let key = format!("SYNTH_SIGNER_PRIVATE_KEY_{n:04}_{addr}");
        if let Ok(mut guard) = self.generated_keys.lock() {
            guard.push(key.clone());
        }
        Ok((addr, key))
    }

    fn derive_signer_address(&self, plaintext_key: &str) -> Result<String, String> {
        plaintext_key
            .rsplit('_')
            .next()
            .map(str::to_owned)
            .ok_or_else(|| "cannot_derive".to_owned())
    }
}

#[derive(Default)]
struct StoreInner {
    by_ref: BTreeMap<String, GrvtLinkRecord>,
    by_identity: BTreeMap<GrvtLinkIdentity, String>,
    unknown_marks: Vec<(GrvtLinkIdentity, String)>,
    fail_next_save: Option<String>,
}

#[derive(Default)]
pub struct MemoryLinkStore {
    inner: Mutex<StoreInner>,
}

impl MemoryLinkStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fail_next_save(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_save = Some(reason.to_owned());
        }
    }

    pub fn insert_seed(&self, record: GrvtLinkRecord) {
        if let Ok(mut guard) = self.inner.lock() {
            let id = GrvtLinkIdentity {
                uid: record.uid.clone(),
                env: record.env,
                main_account_id: record.main_account_id.clone(),
                sub_account_id: record.sub_account_id.clone(),
            };
            guard.by_identity.insert(id, record.account_ref.clone());
            guard.by_ref.insert(record.account_ref.clone(), record);
        }
    }

    pub fn all_records(&self) -> Vec<GrvtLinkRecord> {
        self.inner
            .lock()
            .map(|g| g.by_ref.values().map(clone_link).collect())
            .unwrap_or_default()
    }

    pub fn unknown_marks(&self) -> Vec<(GrvtLinkIdentity, String)> {
        self.inner
            .lock()
            .map(|g| g.unknown_marks.clone())
            .unwrap_or_default()
    }
}

impl GrvtLinkStorePort for MemoryLinkStore {
    fn load_link<'a>(
        &'a self,
        account_ref: &'a str,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = self
            .inner
            .lock()
            .map(|g| g.by_ref.get(account_ref).map(clone_link))
            .map_err(|_| GrvtLinkStoreError::new("lock_poisoned"));
        async move { out }
    }

    fn load_link_by_identity<'a>(
        &'a self,
        identity: &'a GrvtLinkIdentity,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = self
            .inner
            .lock()
            .map(|g| {
                g.by_identity
                    .get(identity)
                    .and_then(|r| g.by_ref.get(r))
                    .map(clone_link)
            })
            .map_err(|_| GrvtLinkStoreError::new("lock_poisoned"));
        async move { out }
    }

    fn save_link<'a>(
        &'a self,
        record: &'a GrvtLinkRecord,
    ) -> impl Future<Output = Result<GrvtLinkRecord, GrvtLinkStoreError>> + Send + 'a {
        let out = (|| {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| GrvtLinkStoreError::new("lock_poisoned"))?;
            if let Some(reason) = guard.fail_next_save.take() {
                return Err(GrvtLinkStoreError::new(reason));
            }
            let id = GrvtLinkIdentity {
                uid: record.uid.clone(),
                env: record.env,
                main_account_id: record.main_account_id.clone(),
                sub_account_id: record.sub_account_id.clone(),
            };
            guard.by_identity.insert(id, record.account_ref.clone());
            guard
                .by_ref
                .insert(record.account_ref.clone(), clone_link(record));
            Ok(clone_link(record))
        })();
        async move { out }
    }

    fn mark_authorization_unknown<'a>(
        &'a self,
        identity: &'a GrvtLinkIdentity,
        reason: &'a str,
        observed_at: UtcInstant,
    ) -> impl Future<Output = Result<(), GrvtLinkStoreError>> + Send + 'a {
        let out = (|| {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| GrvtLinkStoreError::new("lock_poisoned"))?;
            guard
                .unknown_marks
                .push((identity.clone(), reason.to_owned()));
            let key_ref = guard
                .by_identity
                .get(identity)
                .cloned()
                .unwrap_or_else(|| format!("grvt-unknown-{}", identity.sub_account_id));
            guard.by_identity.insert(identity.clone(), key_ref.clone());
            guard.by_ref.insert(
                key_ref.clone(),
                GrvtLinkRecord {
                    account_ref: key_ref,
                    uid: identity.uid.clone(),
                    mode: Mode::Demo,
                    env: identity.env,
                    main_account_id: identity.main_account_id.clone(),
                    sub_account_id: identity.sub_account_id.clone(),
                    signer_address: WALLET_ADDR.to_owned(),
                    builder_account_id: BUILDER_ADDR.to_owned(),
                    permissions: "Trade".to_owned(),
                    max_futures_fee_rate: 0,
                    max_spot_fee_rate: 0,
                    api_key_enc: Secret::new(Vec::new()),
                    signer_key_enc: Secret::new(Vec::new()),
                    key_expires_at: observed_at,
                    status: GrvtLinkStatus::AuthorizationUnknown,
                },
            );
            Ok(())
        })();
        async move { out }
    }

    fn list_links_for_user<'a>(
        &'a self,
        uid: &'a str,
    ) -> impl Future<Output = Result<Vec<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = self
            .inner
            .lock()
            .map(|g| {
                g.by_ref
                    .values()
                    .filter(|r| r.uid == uid)
                    .map(clone_link)
                    .collect()
            })
            .map_err(|_| GrvtLinkStoreError::new("lock_poisoned"));
        async move { out }
    }
}

pub fn clone_link(r: &GrvtLinkRecord) -> GrvtLinkRecord {
    GrvtLinkRecord {
        account_ref: r.account_ref.clone(),
        uid: r.uid.clone(),
        mode: r.mode,
        env: r.env,
        main_account_id: r.main_account_id.clone(),
        sub_account_id: r.sub_account_id.clone(),
        signer_address: r.signer_address.clone(),
        builder_account_id: r.builder_account_id.clone(),
        permissions: r.permissions.clone(),
        max_futures_fee_rate: r.max_futures_fee_rate,
        max_spot_fee_rate: r.max_spot_fee_rate,
        api_key_enc: Secret::new(r.api_key_enc.expose().clone()),
        signer_key_enc: Secret::new(r.signer_key_enc.expose().clone()),
        key_expires_at: r.key_expires_at,
        status: r.status,
    }
}
