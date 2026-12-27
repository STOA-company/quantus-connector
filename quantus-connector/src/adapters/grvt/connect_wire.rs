//! HTTP exchange calls and link-store persistence helpers for [`crate::GrvtConnectService`].
use qb_types::{
    time::{Deadline, UtcInstant},
    Secret,
};
use serde_json::{json, Value};

use crate::{
    adapters::grvt::{
        connect_json::{build_authorize_payload, extract_api_key, extract_sub_account_ids},
        connect_state::{ConnectStateClaims, GrvtAuthorizeRequest, GrvtAuthorizeResponse},
        connect_types::{
            GrvtConnectError, GrvtLinkIdentity, GrvtLinkRecord, GrvtLinkStatus, GrvtLinkStorePort,
            GrvtSecretCipherPort,
        },
        env::{grvt_normalize_address, unix_ns_to_utc_instant, GrvtEnv},
        errors::GrvtErrorKind,
        http::{GrvtEndpointOverrides, GrvtHttpClient, GrvtHttpError},
        signing::{GrvtSignatureVrs, GRVT_PERMISSION_TRADE},
    },
    core::Mode,
};

pub(crate) struct AuthorizeDispatchCtx<'a> {
    pub(crate) env: GrvtEnv,
    pub(crate) overrides: Option<&'a GrvtEndpointOverrides>,
    pub(crate) claims: &'a ConnectStateClaims,
    pub(crate) wallet: &'a str,
    pub(crate) sig: &'a GrvtSignatureVrs,
    pub(crate) req: &'a GrvtAuthorizeRequest,
    pub(crate) identity: &'a GrvtLinkIdentity,
    pub(crate) now: UtcInstant,
    pub(crate) deadline: Deadline,
}

pub(crate) struct PersistLinkCtx<'a> {
    pub(crate) identity: &'a GrvtLinkIdentity,
    pub(crate) claims: &'a ConnectStateClaims,
    pub(crate) existing_ref: Option<String>,
    pub(crate) req: &'a GrvtAuthorizeRequest,
    pub(crate) now: UtcInstant,
}

pub(crate) async fn fetch_wallet_login_accounts(
    env: GrvtEnv,
    overrides: Option<&GrvtEndpointOverrides>,
    wallet: &str,
    sig: &GrvtSignatureVrs,
    nonce: u32,
    exp_ns: i64,
    deadline: Deadline,
) -> Result<(String, Vec<String>), GrvtConnectError> {
    let client = GrvtHttpClient::new(env, overrides)
        .map_err(|_| GrvtConnectError::InvalidConfig("http_client_init_failed"))?;
    let payload = json!({
        "address": wallet,
        "signature": {
            "signer": wallet,
            "r": sig.r,
            "s": sig.s,
            "v": sig.v,
            "nonce": nonce,
            "expiration": exp_ns.to_string(),
            "chain_id": env.chain_id().to_string(),
        }
    });
    let login_body = match client.wallet_login(&payload, deadline).await {
        Ok(body) => body,
        Err(GrvtHttpError::Api(api)) if matches!(api.kind, GrvtErrorKind::Auth) => {
            return Err(GrvtConnectError::WalletNotRegistered);
        }
        Err(GrvtHttpError::Api(api)) if api.is_definite_reject() => {
            return Err(GrvtConnectError::ExchangeRejected(api));
        }
        Err(err) => {
            return Err(GrvtConnectError::Unknown {
                reason: err.to_string(),
            });
        }
    };
    let main_raw = login_body
        .get("funding_account_address")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(main_account) = grvt_normalize_address(main_raw) else {
        client.drop_session();
        return Err(GrvtConnectError::Unknown {
            reason: "grvt_wallet_login_missing_funding_account".to_owned(),
        });
    };
    let sub_reply = client
        .post_authed("/full/v1/get_sub_accounts", &json!({}), deadline)
        .await
        .map_err(|err| GrvtConnectError::Unknown {
            reason: err.to_string(),
        });
    client.drop_session();
    Ok((main_account, extract_sub_account_ids(&sub_reply?)))
}

pub(crate) async fn call_authorize_and_verify<S: GrvtLinkStorePort + ?Sized>(
    ctx: &AuthorizeDispatchCtx<'_>,
    store: &S,
) -> Result<Secret<String>, GrvtConnectError> {
    let client = GrvtHttpClient::new(ctx.env, ctx.overrides)
        .map_err(|_| GrvtConnectError::InvalidConfig("http_client_init_failed"))?;
    let reply = match client
        .post_public(
            "/auth/builder/authorize",
            &build_authorize_payload(ctx),
            ctx.deadline,
        )
        .await
    {
        Ok(body) => body,
        Err(GrvtHttpError::Api(api)) if api.is_definite_reject() => {
            return Err(GrvtConnectError::ExchangeRejected(api));
        }
        Err(err) => {
            return mark_unknown_err(
                store,
                ctx.identity,
                ctx.now,
                format!("authorize_http_unknown:{err}"),
            )
            .await;
        }
    };
    let Some(api_key_str) = extract_api_key(&reply) else {
        return mark_unknown_err(
            store,
            ctx.identity,
            ctx.now,
            "authorize_missing_api_key".to_owned(),
        )
        .await;
    };
    let api_key = Secret::new(api_key_str);
    if let Err(err) = client.login_api_key(&api_key, ctx.deadline).await {
        return mark_unknown_err(
            store,
            ctx.identity,
            ctx.now,
            format!("authorize_api_key_login_failed:{err}"),
        )
        .await;
    }
    let sub_reply = client
        .post_authed("/full/v1/get_sub_accounts", &json!({}), ctx.deadline)
        .await;
    client.drop_session();
    let sub_body = match sub_reply {
        Ok(body) => body,
        Err(err) => {
            return mark_unknown_err(
                store,
                ctx.identity,
                ctx.now,
                format!("authorize_get_sub_accounts_failed:{err}"),
            )
            .await;
        }
    };
    if !extract_sub_account_ids(&sub_body)
        .iter()
        .any(|id| id == &ctx.req.sub_account_id)
    {
        return Err(GrvtConnectError::SubAccountNotVisible);
    }
    Ok(api_key)
}

fn resolve_target_account_ref(
    existing_ref: Option<&str>,
    requested_ref: Option<&str>,
    identity: &GrvtLinkIdentity,
) -> String {
    existing_ref
        .or(requested_ref)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "grvt-{}-{}",
                identity.env.network_name(),
                identity.sub_account_id
            )
        })
}

fn check_link_owner_and_lock(
    record: Option<&GrvtLinkRecord>,
    expected_uid: &str,
) -> Result<(), GrvtConnectError> {
    let Some(rec) = record else {
        return Ok(());
    };
    if rec.uid != expected_uid {
        return Err(GrvtConnectError::StateMismatch);
    }
    if rec.status == GrvtLinkStatus::AuthorizationUnknown {
        return Err(GrvtConnectError::AuthorizationUnknownLocked);
    }
    Ok(())
}

pub(crate) async fn ensure_not_unknown_locked<S: GrvtLinkStorePort + ?Sized>(
    store: &S,
    identity: &GrvtLinkIdentity,
    requested_ref: Option<&str>,
) -> Result<Option<String>, GrvtConnectError> {
    let by_id = store
        .load_link_by_identity(identity)
        .await
        .map_err(|err| GrvtConnectError::StoreUnavailable(err.reason))?;
    check_link_owner_and_lock(by_id.as_ref(), &identity.uid)?;
    let existing_ref = by_id.map(|r| r.account_ref);
    let target_ref = resolve_target_account_ref(existing_ref.as_deref(), requested_ref, identity);
    let mut prev: Option<&str> = None;
    for candidate in requested_ref
        .into_iter()
        .chain(std::iter::once(target_ref.as_str()))
    {
        if prev == Some(candidate) {
            continue;
        }
        prev = Some(candidate);
        let by_ref = store
            .load_link(candidate)
            .await
            .map_err(|err| GrvtConnectError::StoreUnavailable(err.reason))?;
        check_link_owner_and_lock(by_ref.as_ref(), &identity.uid)?;
    }
    Ok(existing_ref)
}

pub(crate) async fn persist_connected_link<P, S>(
    cipher: &P,
    store: &S,
    ctx: &PersistLinkCtx<'_>,
    api_key: &Secret<String>,
    signer_key_plain: &Secret<String>,
) -> Result<GrvtAuthorizeResponse, GrvtConnectError>
where
    P: GrvtSecretCipherPort + ?Sized,
    S: GrvtLinkStorePort + ?Sized,
{
    let account_ref = resolve_target_account_ref(
        ctx.existing_ref.as_deref(),
        ctx.req.account_ref.as_deref(),
        ctx.identity,
    );
    check_persist_ref_owner(store, ctx, &account_ref).await?;
    let api_key_enc = encrypt_or_unknown(
        cipher,
        store,
        ctx,
        api_key.expose(),
        "authorize_encrypt_api_key_failed",
    )
    .await?;
    let signer_key_enc = encrypt_or_unknown(
        cipher,
        store,
        ctx,
        signer_key_plain.expose(),
        "authorize_encrypt_signer_key_failed",
    )
    .await?;
    let key_expires_at = unix_ns_to_utc_instant(ctx.now, i128::from(ctx.claims.exp_ns))
        .ok_or(GrvtConnectError::ClockFailure)?;
    let record = GrvtLinkRecord {
        account_ref,
        uid: ctx.req.uid.clone(),
        mode: Mode::Demo,
        env: ctx.identity.env,
        main_account_id: ctx.claims.main.clone(),
        sub_account_id: ctx.req.sub_account_id.clone(),
        signer_address: ctx.claims.signer.clone(),
        builder_account_id: ctx.claims.builder.clone(),
        permissions: GRVT_PERMISSION_TRADE.to_owned(),
        max_futures_fee_rate: 0,
        max_spot_fee_rate: 0,
        api_key_enc,
        signer_key_enc,
        key_expires_at,
        status: GrvtLinkStatus::Connected,
    };
    match store.save_link(&record).await {
        Ok(saved) => Ok(GrvtAuthorizeResponse {
            account_ref: saved.account_ref,
            sub_account_id: saved.sub_account_id,
            network: ctx.req.network.clone(),
            key_expires_at_unix_secs: saved.key_expires_at.utc().unix_timestamp(),
        }),
        Err(err) => {
            mark_unknown_err(
                store,
                ctx.identity,
                ctx.now,
                format!("authorize_save_link_failed:{}", err.reason),
            )
            .await
        }
    }
}

async fn check_persist_ref_owner<S: GrvtLinkStorePort + ?Sized>(
    store: &S,
    ctx: &PersistLinkCtx<'_>,
    account_ref: &str,
) -> Result<(), GrvtConnectError> {
    let mut prev: Option<&str> = None;
    for candidate in ctx
        .req
        .account_ref
        .as_deref()
        .into_iter()
        .chain(std::iter::once(account_ref))
    {
        if prev == Some(candidate) {
            continue;
        }
        prev = Some(candidate);
        match store.load_link(candidate).await {
            Ok(Some(existing)) if existing.uid != ctx.req.uid => {
                return Err(GrvtConnectError::StateMismatch);
            }
            Ok(_) => {}
            Err(err) => {
                return mark_unknown_err(
                    store,
                    ctx.identity,
                    ctx.now,
                    format!("authorize_verify_link_owner_failed:{}", err.reason),
                )
                .await;
            }
        }
    }
    Ok(())
}

async fn encrypt_or_unknown<P, S>(
    cipher: &P,
    store: &S,
    ctx: &PersistLinkCtx<'_>,
    plaintext: &str,
    err_tag: &str,
) -> Result<Secret<Vec<u8>>, GrvtConnectError>
where
    P: GrvtSecretCipherPort + ?Sized,
    S: GrvtLinkStorePort + ?Sized,
{
    match cipher.encrypt(plaintext) {
        Ok(bytes) => Ok(Secret::new(bytes)),
        Err(_) => mark_unknown_err(store, ctx.identity, ctx.now, err_tag.to_owned()).await,
    }
}

async fn mark_unknown_err<T, S: GrvtLinkStorePort + ?Sized>(
    store: &S,
    identity: &GrvtLinkIdentity,
    now: UtcInstant,
    reason: String,
) -> Result<T, GrvtConnectError> {
    drop(
        store
            .mark_authorization_unknown(identity, &reason, now)
            .await,
    );
    Err(GrvtConnectError::Unknown { reason })
}
