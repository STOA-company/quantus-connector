use qb_types::Secret;
use quantus_connector::{
    GrvtAuthorizeRequest, GrvtConnectError, GrvtConnectService, GrvtEnv, GrvtLinkRecord,
    GrvtLinkStatus, GrvtLoginChallengeRequest, GrvtWalletLoginRequest, GrvtWalletLoginResponse,
    Mode, GRVT_CONNECT_STATE_TTL_SECS,
};
use serde_json::{json, Value};

use crate::{
    server::{MockGrvtServer, ServerReply},
    support::{
        clock_at, connect_service, deadline, instant, runtime, MemoryLinkStore, SynthCipher,
        SynthEip712Signer, TestResult, BUILDER_ADDR, FIXED_UNIX_SECS, MAIN_ACCOUNT_ID,
        SUB_ACCOUNT_ID, SYNTH_API_KEY, SYNTH_COOKIE, WALLET_ADDR,
    },
};

fn step2_login(
    rt: &tokio::runtime::Runtime,
    svc: &GrvtConnectService,
    cipher: &SynthCipher,
    clock: &qb_types::time::FixedClock,
) -> Result<GrvtWalletLoginResponse, Box<dyn std::error::Error>> {
    let ch = svc.login_challenge(
        &GrvtLoginChallengeRequest {
            uid: "user-fault".to_owned(),
            wallet: WALLET_ADDR.to_owned(),
            network: "testnet".to_owned(),
            nonce_override: None,
        },
        clock,
    )?;
    let sig = SynthEip712Signer::sign_for_wallet(WALLET_ADDR, &ch.typed_data)?;
    Ok(rt.block_on(svc.wallet_login(
        &GrvtWalletLoginRequest {
            uid: "user-fault".to_owned(),
            wallet: WALLET_ADDR.to_owned(),
            network: "testnet".to_owned(),
            typed_data: ch.typed_data,
            signature_hex: sig,
            authorize_nonce_override: None,
        },
        &SynthEip712Signer,
        cipher,
        clock,
        deadline()?,
    ))?)
}

fn login_step_replies() -> Vec<ServerReply> {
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
    ]
}

fn build_auth_req(
    wl: &GrvtWalletLoginResponse,
) -> Result<GrvtAuthorizeRequest, Box<dyn std::error::Error>> {
    let sig = SynthEip712Signer::sign_for_wallet(WALLET_ADDR, &wl.typed_data)?;
    Ok(GrvtAuthorizeRequest {
        uid: "user-fault".to_owned(),
        wallet: WALLET_ADDR.to_owned(),
        network: "testnet".to_owned(),
        typed_data: wl.typed_data.clone(),
        signature_hex: sig,
        state_token: wl.state_token.clone(),
        signer_key_enc_b64: wl.signer_key_enc_b64.clone(),
        sub_account_id: SUB_ACCOUNT_ID.to_owned(),
        label: "quantus".to_owned(),
        account_ref: None,
    })
}

#[test]
fn authorize_rejects_tampered_uid_mac_fee_permissions_and_expired_state() -> TestResult {
    let server = MockGrvtServer::start(login_step_replies())?;
    let svc = connect_service(&server.origin)?;
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let cipher = SynthCipher::new();
    let store = MemoryLinkStore::new();
    let rt = runtime()?;
    let wl = step2_login(&rt, &svc, &cipher, &clock)?;

    let mut bad_uid = build_auth_req(&wl)?;
    bad_uid.uid = "other-user".to_owned();
    let mut bad_mac = build_auth_req(&wl)?;
    bad_mac.state_token.push('A');
    let mut bad_fee = build_auth_req(&wl)?;
    bad_fee
        .typed_data
        .message
        .insert("maxFutureFeeRate".to_owned(), Value::from(1));
    let mut bad_perm = build_auth_req(&wl)?;
    bad_perm.typed_data.message.insert(
        "permissions".to_owned(),
        Value::String("Withdraw".to_owned()),
    );
    let cases = [
        (bad_uid, FIXED_UNIX_SECS, GrvtConnectError::StateMismatch),
        (bad_mac, FIXED_UNIX_SECS, GrvtConnectError::StateInvalid),
        (
            bad_fee,
            FIXED_UNIX_SECS,
            GrvtConnectError::TypedDataMismatch,
        ),
        (
            bad_perm,
            FIXED_UNIX_SECS,
            GrvtConnectError::TypedDataMismatch,
        ),
        (
            build_auth_req(&wl)?,
            FIXED_UNIX_SECS + GRVT_CONNECT_STATE_TTL_SECS + 1,
            GrvtConnectError::StateExpired,
        ),
    ];
    for (req, secs, expected) in cases {
        let clk = clock_at(secs)?;
        let res = rt.block_on(svc.authorize(
            &req,
            &SynthEip712Signer,
            &cipher,
            &store,
            &clk,
            deadline()?,
        ));
        assert_eq!(res, Err(expected));
    }
    assert!(store.all_records().is_empty());
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn authorize_rejects_invisible_sub_account_without_storing_link() -> TestResult {
    let mut replies = login_step_replies();
    replies.extend(vec![
        ServerReply::json(200, json!({"api_key": SYNTH_API_KEY}).to_string()),
        ServerReply::login_ok("c2", MAIN_ACCOUNT_ID, json!({"status": "ok"}).to_string()),
        ServerReply::json(
            200,
            json!({"sub_account_ids": ["999999999999"]}).to_string(),
        ),
    ]);
    let server = MockGrvtServer::start(replies)?;
    let svc = connect_service(&server.origin)?;
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let cipher = SynthCipher::new();
    let store = MemoryLinkStore::new();
    let rt = runtime()?;

    let wl = step2_login(&rt, &svc, &cipher, &clock)?;
    let req = build_auth_req(&wl)?;
    assert_eq!(
        rt.block_on(svc.authorize(
            &req,
            &SynthEip712Signer,
            &cipher,
            &store,
            &clock,
            deadline()?
        )),
        Err(GrvtConnectError::SubAccountNotVisible)
    );
    assert!(store.all_records().is_empty());
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn authorize_keyless_approval_and_lost_response_lock_authorization_unknown() -> TestResult {
    for (fault_reply, expected_tag) in [
        (
            ServerReply::json(200, json!({"status": "ok"}).to_string()),
            "authorize_missing_api_key",
        ),
        (ServerReply::DropTcp, "grvt_transport"),
        (
            ServerReply::json(
                500,
                json!({"code": 1002, "message": "RAW_SENSITIVE_ERR"}).to_string(),
            ),
            "grvt_unknown",
        ),
    ] {
        let mut replies = login_step_replies();
        replies.push(fault_reply);
        let server = MockGrvtServer::start(replies)?;
        let svc = connect_service(&server.origin)?;
        let clock = clock_at(FIXED_UNIX_SECS)?;
        let cipher = SynthCipher::new();
        let store = MemoryLinkStore::new();
        let rt = runtime()?;

        let wl = step2_login(&rt, &svc, &cipher, &clock)?;
        let req = build_auth_req(&wl)?;
        let err = rt
            .block_on(svc.authorize(
                &req,
                &SynthEip712Signer,
                &cipher,
                &store,
                &clock,
                deadline()?,
            ))
            .err()
            .ok_or("expected Unknown error")?;
        let GrvtConnectError::Unknown { reason } = err else {
            return Err("expected GrvtConnectError::Unknown".into());
        };
        assert!(reason.contains(expected_tag));
        assert!(!reason.contains("RAW_SENSITIVE_ERR"));
        assert_eq!(store.unknown_marks().len(), 1);

        let retry = rt.block_on(svc.authorize(
            &req,
            &SynthEip712Signer,
            &cipher,
            &store,
            &clock,
            deadline()?,
        ));
        assert_eq!(retry, Err(GrvtConnectError::AuthorizationUnknownLocked));

        let seen = server.finish()?;
        assert_eq!(seen.len(), 3);
    }
    Ok(())
}

#[test]
fn authorize_store_save_failure_marks_authorization_unknown_and_locks() -> TestResult {
    let mut replies = login_step_replies();
    replies.extend(vec![
        ServerReply::json(200, json!({"api_key": SYNTH_API_KEY}).to_string()),
        ServerReply::login_ok("c2", MAIN_ACCOUNT_ID, json!({"status": "ok"}).to_string()),
        ServerReply::json(
            200,
            json!({"sub_account_ids": [SUB_ACCOUNT_ID]}).to_string(),
        ),
    ]);
    let server = MockGrvtServer::start(replies)?;
    let svc = connect_service(&server.origin)?;
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let cipher = SynthCipher::new();
    let store = MemoryLinkStore::new();
    let rt = runtime()?;

    let wl = step2_login(&rt, &svc, &cipher, &clock)?;
    store.fail_next_save("db_write_timeout");
    let req = build_auth_req(&wl)?;
    let err = rt
        .block_on(svc.authorize(
            &req,
            &SynthEip712Signer,
            &cipher,
            &store,
            &clock,
            deadline()?,
        ))
        .err()
        .ok_or("expected Unknown on save failure")?;
    assert!(matches!(err, GrvtConnectError::Unknown { .. }));
    assert_eq!(store.unknown_marks().len(), 1);
    let rec = store
        .all_records()
        .into_iter()
        .next()
        .ok_or("expected unknown record")?;
    assert_eq!(rec.status, GrvtLinkStatus::AuthorizationUnknown);

    let locked = rt.block_on(svc.authorize(
        &req,
        &SynthEip712Signer,
        &cipher,
        &store,
        &clock,
        deadline()?,
    ));
    assert_eq!(locked, Err(GrvtConnectError::AuthorizationUnknownLocked));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 5);
    Ok(())
}

fn seed_owner_link(
    store: &MemoryLinkStore,
    account_ref: &str,
    sub_account_id: &str,
    enc_api: &[u8],
) -> TestResult {
    store.insert_seed(GrvtLinkRecord {
        account_ref: account_ref.to_owned(),
        uid: "user-owner".to_owned(),
        mode: Mode::Demo,
        env: GrvtEnv::Testnet,
        main_account_id: MAIN_ACCOUNT_ID.to_owned(),
        sub_account_id: sub_account_id.to_owned(),
        signer_address: WALLET_ADDR.to_owned(),
        builder_account_id: BUILDER_ADDR.to_owned(),
        permissions: "Trade".to_owned(),
        max_futures_fee_rate: 0,
        max_spot_fee_rate: 0,
        api_key_enc: Secret::new(enc_api.to_vec()),
        signer_key_enc: Secret::new(b"ENC:owner-signer".to_vec()),
        key_expires_at: instant(FIXED_UNIX_SECS + 86_400)?,
        status: GrvtLinkStatus::Connected,
    });
    Ok(())
}

#[test]
fn authorize_rejects_cross_uid_account_ref_overwrite_with_zero_http_and_intact_link() -> TestResult
{
    let server = MockGrvtServer::start(login_step_replies())?;
    let svc = connect_service(&server.origin)?;
    let clock = clock_at(FIXED_UNIX_SECS)?;
    let cipher = SynthCipher::new();
    let store = MemoryLinkStore::new();
    let rt = runtime()?;

    seed_owner_link(
        &store,
        "grvt-owner-custom-ref",
        "111111111111",
        b"ENC:owner-k1",
    )?;
    let default_ref = format!("grvt-testnet-{SUB_ACCOUNT_ID}");
    seed_owner_link(&store, &default_ref, SUB_ACCOUNT_ID, b"ENC:owner-k2")?;

    let wl = step2_login(&rt, &svc, &cipher, &clock)?;

    let mut explicit_collision = build_auth_req(&wl)?;
    explicit_collision.account_ref = Some("grvt-owner-custom-ref".to_owned());
    assert_eq!(
        rt.block_on(svc.authorize(
            &explicit_collision,
            &SynthEip712Signer,
            &cipher,
            &store,
            &clock,
            deadline()?,
        )),
        Err(GrvtConnectError::StateMismatch)
    );

    let default_collision = build_auth_req(&wl)?;
    assert_eq!(
        rt.block_on(svc.authorize(
            &default_collision,
            &SynthEip712Signer,
            &cipher,
            &store,
            &clock,
            deadline()?,
        )),
        Err(GrvtConnectError::StateMismatch)
    );

    let seen = server.finish()?;
    assert_eq!(seen.len(), 2);
    assert!(store.unknown_marks().is_empty());
    let records = store.all_records();
    assert_eq!(records.len(), 2);
    for (ref_name, expected_enc) in [
        ("grvt-owner-custom-ref", b"ENC:owner-k1".as_slice()),
        (default_ref.as_str(), b"ENC:owner-k2".as_slice()),
    ] {
        let rec = records
            .iter()
            .find(|r| r.account_ref == ref_name)
            .ok_or("missing intact owner link")?;
        assert_eq!(rec.uid, "user-owner");
        assert_eq!(rec.status, GrvtLinkStatus::Connected);
        assert_eq!(rec.api_key_enc.expose().as_slice(), expected_enc);
    }
    Ok(())
}
