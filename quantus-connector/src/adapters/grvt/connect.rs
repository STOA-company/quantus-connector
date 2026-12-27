//! GRVT 3-step Builder Connect service (`login_challenge -> wallet_login -> authorize`).
use std::sync::atomic::{AtomicU64, Ordering};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use qb_types::time::{Clock, Deadline};
use sha2::{Digest, Sha256};

use crate::{
    adapters::grvt::{
        connect_state::{
            check_authorize_typed_data, check_wallet_login_typed_data, decrypt_and_verify_signer,
            generate_and_encrypt_signer, issue_state_token, verify_state_token, verify_wallet_sig,
            ConnectStateClaims, GrvtAuthorizeRequest, GrvtAuthorizeResponse,
            GrvtLoginChallengeRequest, GrvtLoginChallengeResponse, GrvtWalletLoginRequest,
            GrvtWalletLoginResponse, CONNECT_NS_PER_SEC,
        },
        connect_types::{
            GrvtConnectConfig, GrvtConnectError, GrvtLinkIdentity, GrvtLinkStorePort,
            GrvtLinkSummary, GrvtSecretCipherPort,
        },
        connect_wire::{
            call_authorize_and_verify, ensure_not_unknown_locked, fetch_wallet_login_accounts,
            persist_connected_link, AuthorizeDispatchCtx, PersistLinkCtx,
        },
        env::{grvt_is_valid_sub_account_id, grvt_normalize_address, GrvtEnv},
        signing::GrvtEip712SignerPort,
        signing_typed::{grvt_add_signer_typed_data, grvt_wallet_login_typed_data},
    },
    core::is_clean_text,
};

/// Orchestrates external-wallet GRVT Builder onboarding without ever accepting wallet private keys.
pub struct GrvtConnectService {
    config: GrvtConnectConfig,
    nonce_seq: AtomicU64,
}

impl std::fmt::Debug for GrvtConnectService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrvtConnectService")
            .field("connect_enabled", &self.config.connect_enabled)
            .field("has_overrides", &self.config.endpoint_overrides.is_some())
            .finish()
    }
}

impl GrvtConnectService {
    pub fn new(config: GrvtConnectConfig) -> Result<Self, GrvtConnectError> {
        config.validate_basic()?;
        Ok(Self {
            config,
            nonce_seq: AtomicU64::new(1),
        })
    }

    /// Step 1: issues a `WalletLogin` EIP-712 challenge (`expiry <= 300s`, testnet only).
    pub fn login_challenge<C: Clock + ?Sized>(
        &self,
        req: &GrvtLoginChallengeRequest,
        clock: &C,
    ) -> Result<GrvtLoginChallengeResponse, GrvtConnectError> {
        let _builder = self.config.require_open_builder()?;
        let env = resolve_connect_env(&req.network)?;
        validate_uid(&req.uid)?;
        let wallet = grvt_normalize_address(&req.wallet).ok_or(GrvtConnectError::WalletInvalid)?;
        let now = clock.now().map_err(|_| GrvtConnectError::ClockFailure)?;
        let now_ns = now.utc().unix_timestamp_nanos();
        let exp_ns = compute_expiry_ns(now_ns, self.config.wallet_login_ttl_secs)?;
        let nonce = req
            .nonce_override
            .unwrap_or_else(|| self.derive_nonce(now_ns, &req.uid, &wallet));
        let typed_data =
            grvt_wallet_login_typed_data(&wallet, env.chain_id(), nonce, exp_ns, now_ns)
                .map_err(|_| GrvtConnectError::TypedDataMismatch)?;
        Ok(GrvtLoginChallengeResponse {
            typed_data,
            network: req.network.clone(),
        })
    }

    /// Step 2: verifies customer `WalletLogin` signature locally (HTTP 0 on mismatch), logs in,
    /// discovers sub-accounts, creates+encrypts a server Trade signer key, and issues HMAC state.
    pub async fn wallet_login<E, P, C>(
        &self,
        req: &GrvtWalletLoginRequest,
        signer: &E,
        cipher: &P,
        clock: &C,
        deadline: Deadline,
    ) -> Result<GrvtWalletLoginResponse, GrvtConnectError>
    where
        E: GrvtEip712SignerPort + ?Sized,
        P: GrvtSecretCipherPort + ?Sized,
        C: Clock + ?Sized,
    {
        let builder = self.config.require_open_builder()?;
        let env = resolve_connect_env(&req.network)?;
        validate_uid(&req.uid)?;
        let wallet = grvt_normalize_address(&req.wallet).ok_or(GrvtConnectError::WalletInvalid)?;
        let now = clock.now().map_err(|_| GrvtConnectError::ClockFailure)?;
        let now_ns = now.utc().unix_timestamp_nanos();
        let (nonce, exp_ns) = check_wallet_login_typed_data(&req.typed_data, &wallet, env, now_ns)?;
        let sig = verify_wallet_sig(&req.typed_data, &req.signature_hex, &wallet, signer)?;
        let (main_account, sub_account_ids) = fetch_wallet_login_accounts(
            env,
            self.config.endpoint_overrides.as_ref(),
            &wallet,
            &sig,
            nonce,
            exp_ns,
            deadline,
        )
        .await?;
        let (signer_addr, enc_signer_key) = generate_and_encrypt_signer(cipher)?;
        let auth_exp_ns = compute_expiry_ns(now_ns, self.config.signer_auth_ttl_secs)?;
        let auth_nonce = req
            .authorize_nonce_override
            .unwrap_or_else(|| self.derive_nonce(now_ns, &req.uid, &signer_addr));
        let authorize_data = grvt_add_signer_typed_data(
            &main_account,
            &signer_addr,
            &builder,
            env.chain_id(),
            auth_nonce,
            auth_exp_ns,
            now_ns,
        )
        .map_err(|_| GrvtConnectError::TypedDataMismatch)?;
        let claims = ConnectStateClaims {
            uid: req.uid.clone(),
            wallet,
            network: req.network.clone(),
            main: main_account.clone(),
            signer: signer_addr,
            builder,
            exp_ns: auth_exp_ns,
            nonce: auth_nonce,
            iat: now.utc().unix_timestamp(),
        };
        let state_token = issue_state_token(self.config.state_hmac_key.expose(), &claims)?;
        Ok(GrvtWalletLoginResponse {
            typed_data: authorize_data,
            state_token,
            signer_key_enc_b64: URL_SAFE_NO_PAD.encode(enc_signer_key),
            sub_account_ids,
            main_account_id: main_account,
            network: req.network.clone(),
        })
    }

    /// Step 3: verifies HMAC state, typed data, signature, encrypted key, and `AuthorizationUnknown`
    /// lock, then authorizes a Trade-only zero-fee API key and verifies sub-account visibility.
    pub async fn authorize<E, P, S, C>(
        &self,
        req: &GrvtAuthorizeRequest,
        signer: &E,
        cipher: &P,
        store: &S,
        clock: &C,
        deadline: Deadline,
    ) -> Result<GrvtAuthorizeResponse, GrvtConnectError>
    where
        E: GrvtEip712SignerPort + ?Sized,
        P: GrvtSecretCipherPort + ?Sized,
        S: GrvtLinkStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        let builder = self.config.require_open_builder()?;
        let env = resolve_connect_env(&req.network)?;
        validate_uid(&req.uid)?;
        let wallet = grvt_normalize_address(&req.wallet).ok_or(GrvtConnectError::WalletInvalid)?;
        let now = clock.now().map_err(|_| GrvtConnectError::ClockFailure)?;
        let claims = verify_state_token(
            self.config.state_hmac_key.expose(),
            &req.state_token,
            now.utc().unix_timestamp(),
            self.config.state_ttl_secs,
        )?;
        if claims.uid != req.uid
            || claims.wallet != wallet
            || claims.network != req.network
            || claims.builder != builder
        {
            return Err(GrvtConnectError::StateMismatch);
        }
        check_authorize_typed_data(
            &req.typed_data,
            &claims,
            env,
            now.utc().unix_timestamp_nanos(),
        )?;
        let sig = verify_wallet_sig(&req.typed_data, &req.signature_hex, &wallet, signer)?;
        let signer_key_plain = decrypt_and_verify_signer(cipher, &req.signer_key_enc_b64, &claims)?;
        if !grvt_is_valid_sub_account_id(&req.sub_account_id) {
            return Err(GrvtConnectError::SubAccountInvalid);
        }
        let identity = GrvtLinkIdentity {
            uid: req.uid.clone(),
            env,
            main_account_id: claims.main.clone(),
            sub_account_id: req.sub_account_id.clone(),
        };
        let existing_ref =
            ensure_not_unknown_locked(store, &identity, req.account_ref.as_deref()).await?;
        let dispatch_ctx = AuthorizeDispatchCtx {
            env,
            overrides: self.config.endpoint_overrides.as_ref(),
            claims: &claims,
            wallet: &wallet,
            sig: &sig,
            req,
            identity: &identity,
            now,
            deadline,
        };
        let api_key = call_authorize_and_verify(&dispatch_ctx, store).await?;
        let persist_ctx = PersistLinkCtx {
            identity: &identity,
            claims: &claims,
            existing_ref,
            req,
            now,
        };
        persist_connected_link(cipher, store, &persist_ctx, &api_key, &signer_key_plain).await
    }

    /// Lists secret-free link summaries with computed `Expiring`/`Expired` statuses for `uid`.
    pub async fn list_links<S, C>(
        &self,
        uid: &str,
        store: &S,
        clock: &C,
    ) -> Result<Vec<GrvtLinkSummary>, GrvtConnectError>
    where
        S: GrvtLinkStorePort + ?Sized,
        C: Clock + ?Sized,
    {
        if !self.config.connect_enabled {
            return Err(GrvtConnectError::FeatureDisabled);
        }
        validate_uid(uid)?;
        let now = clock.now().map_err(|_| GrvtConnectError::ClockFailure)?;
        let records = store
            .list_links_for_user(uid)
            .await
            .map_err(|err| GrvtConnectError::StoreUnavailable(err.reason))?;
        let mut summaries: Vec<GrvtLinkSummary> = records
            .into_iter()
            .map(|rec| GrvtLinkSummary {
                status: rec.effective_status(now),
                sub_account_tail: tail_six(&rec.sub_account_id),
                network: rec.env.network_name().to_owned(),
                key_expires_at_unix_secs: rec.key_expires_at.utc().unix_timestamp(),
                account_ref: rec.account_ref,
            })
            .collect();
        summaries.sort_by(|a, b| {
            a.key_expires_at_unix_secs
                .cmp(&b.key_expires_at_unix_secs)
                .then_with(|| a.account_ref.cmp(&b.account_ref))
        });
        Ok(summaries)
    }

    fn derive_nonce(&self, now_ns: i128, uid: &str, addr: &str) -> u32 {
        let seq = self.nonce_seq.fetch_add(1, Ordering::Relaxed);
        let mut hasher = Sha256::new();
        hasher.update(self.config.state_hmac_key.expose());
        hasher.update(now_ns.to_be_bytes());
        hasher.update(seq.to_be_bytes());
        hasher.update(uid.as_bytes());
        hasher.update(addr.as_bytes());
        let digest = hasher.finalize();
        let mut bytes = [0_u8; 4];
        if let Some(head) = digest.get(..4) {
            bytes.copy_from_slice(head);
        }
        u32::from_be_bytes(bytes)
    }
}

fn resolve_connect_env(network: &str) -> Result<GrvtEnv, GrvtConnectError> {
    match network {
        "testnet" => Ok(GrvtEnv::Testnet),
        "mainnet" => Err(GrvtConnectError::LiveModeForbidden),
        _ => Err(GrvtConnectError::NetworkUnknown),
    }
}

fn validate_uid(uid: &str) -> Result<(), GrvtConnectError> {
    if is_clean_text(uid) {
        Ok(())
    } else {
        Err(GrvtConnectError::InvalidUid)
    }
}

fn compute_expiry_ns(now_ns: i128, ttl_secs: i64) -> Result<i64, GrvtConnectError> {
    let exp = now_ns
        .checked_add(i128::from(ttl_secs) * CONNECT_NS_PER_SEC)
        .ok_or(GrvtConnectError::ClockFailure)?;
    i64::try_from(exp).map_err(|_| GrvtConnectError::ClockFailure)
}

fn tail_six(sub_account_id: &str) -> String {
    let start = sub_account_id.len().saturating_sub(6);
    sub_account_id
        .get(start..)
        .unwrap_or(sub_account_id)
        .to_owned()
}
