use qb_types::Secret;
use quantus_connector::{
    GrvtAuthorizeRequest, GrvtConnectConfig, GrvtConnectError, GrvtConnectService, GrvtEnv,
    GrvtLinkRecord, GrvtLinkStatus, GrvtLoginChallengeRequest, GrvtWalletLoginRequest, Mode,
    GRVT_LINK_RENEW_NOTICE_SECS,
};
use serde_json::{json, Value};

use crate::{
    server::{MockGrvtServer, ServerReply},
    support::{
        clock_at, connect_service, deadline, instant, runtime, MemoryLinkStore, SynthCipher,
        SynthEip712Signer, TestResult, BUILDER_ADDR, FIXED_UNIX_SECS, MAIN_ACCOUNT_ID,
        SUB_ACCOUNT_ID, SYNTH_API_KEY, SYNTH_COOKIE, WALLET_ADDR, WRONG_WALLET_ADDR,
    },
};

fn happy_replies(api_key: &str) -> Vec<ServerReply> {
    vec![
        ServerReply::login_ok(
            SYNTH_COOKIE,
            MAIN_ACCOUNT_ID,
            json!({"funding_account_address": MAIN_ACCOUNT_ID}).to_string(),
        ),
        ServerReply::json(
            200,
            json!({"sub_account_ids": [SUB_ACCOUNT_ID]}).to_string(),
        ),
        ServerReply::json(200, json!({"api_key": api_key}).to_string()),
        ServerReply::login_ok(
            "synth-api-cookie",
            MAIN_ACCOUNT_ID,
            json!({"status": "ok"}).to_string(),
        ),
        ServerReply::json(
            200,
            json!({"sub_account_ids": [SUB_ACCOUNT_ID]}).to_string(),
        ),
    ]
}

#[test]
fn three_step_connect_happy_path_renewal_and_secret_redaction() -> TestResult {
    let mut replies = happy_replies(SYNTH_API_KEY);
    replies.extend(happy_replies("synth-grvt-renewed-api-key-02"));
    let server = MockGrvtServer::start(replies)?;
    let svc = connect_service(&server.origin)?;
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let cipher = SynthCipher::new();
    let store = MemoryLinkStore::new();
    let rt = runtime()?;

    let first_ref = run_full_connect(&rt, &svc, &cipher, &store, &clock, "user-01")?;
    let second_ref = run_full_connect(&rt, &svc, &cipher, &store, &clock, "user-01")?;
    assert_eq!(first_ref, second_ref);

    let stored = store.all_records();
    assert_eq!(stored.len(), 1);
    let rec = stored.first().ok_or("missing stored link")?;
    assert_eq!(rec.status, GrvtLinkStatus::Connected);
    assert_eq!(rec.permissions, "Trade");
    assert_eq!(rec.max_futures_fee_rate, 0);
    assert_eq!(rec.max_spot_fee_rate, 0);
    assert_eq!(
        rec.api_key_enc.expose(),
        b"ENC:synth-grvt-renewed-api-key-02"
    );

    let summaries = rt.block_on(svc.list_links("user-01", &store, &clock))?;
    assert_eq!(summaries.len(), 1);
    let summary = summaries.first().ok_or("missing summary")?;
    assert_eq!(summary.status, GrvtLinkStatus::Connected);
    assert_eq!(summary.sub_account_tail, "54321001".get(2..).unwrap_or(""));
    let summary_dbg = format!("{summary:?}");
    assert!(!summary_dbg.contains(SYNTH_API_KEY));
    assert!(!summary_dbg.contains("SYNTH_SIGNER_PRIVATE_KEY"));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 10);
    let login_req = seen.first().ok_or("missing wallet login req")?;
    assert_eq!(login_req.path, "/auth/wallet/login");
    assert_eq!(login_req.header("cookie"), Some("rm=true;"));

    let auth_req = seen.get(2).ok_or("missing authorize req")?;
    assert_eq!(auth_req.path, "/auth/builder/authorize");
    let auth_body: Value = serde_json::from_slice(&auth_req.raw_body)?;
    assert_eq!(
        auth_body
            .get("max_futures_fee_rate")
            .and_then(Value::as_str),
        Some("0")
    );
    assert_eq!(
        auth_body.get("max_spot_fee_rate").and_then(Value::as_str),
        Some("0")
    );
    assert_eq!(
        auth_body
            .get("builder_api_key_permissions")
            .and_then(Value::as_str),
        Some("Trade")
    );

    for plain_key in cipher.generated_plaintexts() {
        for req in &seen {
            assert!(!req.body_text().contains(&plain_key));
        }
    }
    Ok(())
}

fn run_full_connect(
    rt: &tokio::runtime::Runtime,
    svc: &GrvtConnectService,
    cipher: &SynthCipher,
    store: &MemoryLinkStore,
    clock: &qb_types::time::FixedClock,
    uid: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let ch = svc.login_challenge(
        &GrvtLoginChallengeRequest {
            uid: uid.to_owned(),
            wallet: WALLET_ADDR.to_owned(),
            network: "testnet".to_owned(),
            nonce_override: None,
        },
        clock,
    )?;
    let login_sig = SynthEip712Signer::sign_for_wallet(WALLET_ADDR, &ch.typed_data)?;
    let wl = rt.block_on(svc.wallet_login(
        &GrvtWalletLoginRequest {
            uid: uid.to_owned(),
            wallet: WALLET_ADDR.to_owned(),
            network: "testnet".to_owned(),
            typed_data: ch.typed_data,
            signature_hex: login_sig,
            authorize_nonce_override: None,
        },
        &SynthEip712Signer,
        cipher,
        clock,
        deadline()?,
    ))?;
    let wl_dbg = format!("{wl:?}");
    assert!(!wl_dbg.contains(&wl.state_token));
    assert!(!wl_dbg.contains(&wl.signer_key_enc_b64));
    assert_eq!(wl.sub_account_ids, vec![SUB_ACCOUNT_ID.to_owned()]);

    let auth_sig = SynthEip712Signer::sign_for_wallet(WALLET_ADDR, &wl.typed_data)?;
    let auth_req = GrvtAuthorizeRequest {
        uid: uid.to_owned(),
        wallet: WALLET_ADDR.to_owned(),
        network: "testnet".to_owned(),
        typed_data: wl.typed_data,
        signature_hex: auth_sig,
        state_token: wl.state_token,
        signer_key_enc_b64: wl.signer_key_enc_b64,
        sub_account_id: SUB_ACCOUNT_ID.to_owned(),
        label: "quantus-test".to_owned(),
        account_ref: None,
    };
    let resp = rt.block_on(svc.authorize(
        &auth_req,
        &SynthEip712Signer,
        cipher,
        store,
        clock,
        deadline()?,
    ))?;
    let resp_dbg = format!("{resp:?}");
    assert!(!resp_dbg.contains(SYNTH_API_KEY));
    Ok(resp.account_ref)
}

#[test]
fn feature_flag_builder_and_mainnet_gates() -> TestResult {
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let key = Secret::new(b"synth-hmac-state-key-32-bytes-01".to_vec());
    let disabled = GrvtConnectService::new(GrvtConnectConfig::new(
        false,
        Some(BUILDER_ADDR.to_owned()),
        Secret::new(key.expose().clone()),
    ))?;
    let req = GrvtLoginChallengeRequest {
        uid: "u1".to_owned(),
        wallet: WALLET_ADDR.to_owned(),
        network: "testnet".to_owned(),
        nonce_override: Some(1),
    };
    assert_eq!(
        disabled.login_challenge(&req, &clock),
        Err(GrvtConnectError::FeatureDisabled)
    );

    let no_builder = GrvtConnectService::new(GrvtConnectConfig::new(true, None, key))?;
    assert_eq!(
        no_builder.login_challenge(&req, &clock),
        Err(GrvtConnectError::BuilderNotConfigured)
    );

    let svc = connect_service("http://127.0.0.1:9")?;
    let mainnet_req = GrvtLoginChallengeRequest {
        network: "mainnet".to_owned(),
        ..req
    };
    assert_eq!(
        svc.login_challenge(&mainnet_req, &clock),
        Err(GrvtConnectError::LiveModeForbidden)
    );
    Ok(())
}

#[test]
fn wallet_login_wrong_signature_is_zero_http_and_401_is_unregistered() -> TestResult {
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let server = MockGrvtServer::start(vec![ServerReply::json(
        401,
        json!({"code": 1000, "message": "SECRET_WALLET_NOT_REGISTERED"}).to_string(),
    )])?;
    let svc = connect_service(&server.origin)?;
    let req = GrvtLoginChallengeRequest {
        uid: "u1".to_owned(),
        wallet: WALLET_ADDR.to_owned(),
        network: "testnet".to_owned(),
        nonce_override: Some(1),
    };
    let ch = svc.login_challenge(&req, &clock)?;
    let wrong_sig = SynthEip712Signer::sign_for_wallet(WRONG_WALLET_ADDR, &ch.typed_data)?;
    let rt = runtime()?;
    let cipher = SynthCipher::new();
    let mismatch = rt.block_on(svc.wallet_login(
        &GrvtWalletLoginRequest {
            uid: "u1".to_owned(),
            wallet: WALLET_ADDR.to_owned(),
            network: "testnet".to_owned(),
            typed_data: ch.typed_data.clone(),
            signature_hex: wrong_sig,
            authorize_nonce_override: None,
        },
        &SynthEip712Signer,
        &cipher,
        &clock,
        deadline()?,
    ));
    assert_eq!(mismatch.err(), Some(GrvtConnectError::SignatureMismatch));

    let good_sig = SynthEip712Signer::sign_for_wallet(WALLET_ADDR, &ch.typed_data)?;
    let unregistered = rt.block_on(svc.wallet_login(
        &GrvtWalletLoginRequest {
            uid: "u1".to_owned(),
            wallet: WALLET_ADDR.to_owned(),
            network: "testnet".to_owned(),
            typed_data: ch.typed_data,
            signature_hex: good_sig,
            authorize_nonce_override: None,
        },
        &SynthEip712Signer,
        &cipher,
        &clock,
        deadline()?,
    ));
    assert_eq!(
        unregistered.err(),
        Some(GrvtConnectError::WalletNotRegistered)
    );
    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    Ok(())
}

#[test]
fn list_links_computes_expiring_and_expired_transitions() -> TestResult {
    let store = MemoryLinkStore::new();
    let seed = |ref_name: &str,
                status: GrvtLinkStatus,
                exp_secs: i64|
     -> Result<(), Box<dyn std::error::Error>> {
        store.insert_seed(GrvtLinkRecord {
            account_ref: ref_name.to_owned(),
            uid: "user-exp".to_owned(),
            mode: Mode::Demo,
            env: GrvtEnv::Testnet,
            main_account_id: MAIN_ACCOUNT_ID.to_owned(),
            sub_account_id: format!("90000{exp_secs}"),
            signer_address: WALLET_ADDR.to_owned(),
            builder_account_id: BUILDER_ADDR.to_owned(),
            permissions: "Trade".to_owned(),
            max_futures_fee_rate: 0,
            max_spot_fee_rate: 0,
            api_key_enc: Secret::new(b"ENC:k".to_vec()),
            signer_key_enc: Secret::new(b"ENC:s".to_vec()),
            key_expires_at: instant(exp_secs)?,
            status,
        });
        Ok(())
    };
    seed(
        "ref-connected",
        GrvtLinkStatus::Connected,
        FIXED_UNIX_SECS + GRVT_LINK_RENEW_NOTICE_SECS + 100,
    )?;
    seed(
        "ref-expiring",
        GrvtLinkStatus::Connected,
        FIXED_UNIX_SECS + GRVT_LINK_RENEW_NOTICE_SECS - 10,
    )?;
    seed(
        "ref-expired",
        GrvtLinkStatus::Connected,
        FIXED_UNIX_SECS - 1,
    )?;
    seed(
        "ref-disconnected",
        GrvtLinkStatus::Disconnected,
        FIXED_UNIX_SECS + 999_999,
    )?;
    seed(
        "ref-unknown",
        GrvtLinkStatus::AuthorizationUnknown,
        FIXED_UNIX_SECS + 999_999,
    )?;

    let svc = connect_service("http://127.0.0.1:9")?;
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let rt = runtime()?;
    let list = rt.block_on(svc.list_links("user-exp", &store, &clock))?;
    let status_of = |name: &str| {
        list.iter()
            .find(|s| s.account_ref == name)
            .map(|s| s.status)
    };
    assert_eq!(status_of("ref-connected"), Some(GrvtLinkStatus::Connected));
    assert_eq!(status_of("ref-expiring"), Some(GrvtLinkStatus::Expiring));
    assert_eq!(status_of("ref-expired"), Some(GrvtLinkStatus::Expired));
    assert_eq!(
        status_of("ref-disconnected"),
        Some(GrvtLinkStatus::Disconnected)
    );
    assert_eq!(
        status_of("ref-unknown"),
        Some(GrvtLinkStatus::AuthorizationUnknown)
    );
    Ok(())
}
