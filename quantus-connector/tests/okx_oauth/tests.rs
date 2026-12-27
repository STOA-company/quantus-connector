use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};
use quantus_connector::{
    Mode, OAuthAccessDecision, OAuthConnectionState, OAuthStateBinding, OkxOAuthConfig,
    OkxOAuthError, OkxOAuthManager, OKX_OAUTH_ACCESS_TTL_SECS, OKX_OAUTH_REFRESH_TTL_SECS,
};
use time::OffsetDateTime;

use crate::{
    extra_tests::spawn_concurrent_refreshers,
    server::{MockOAuthServer, OAuthServerReply},
    store::InMemoryOAuthStore,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const T0: i64 = 1_763_769_600;
const CLIENT_SECRET: &str = "synth-oauth-client-secret-999";

pub fn instant_at(unix_secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_secs)?;
    Ok(UtcInstant::from_offset(dt)?)
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(5)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn manager(origin: &str) -> Result<OkxOAuthManager, Box<dyn std::error::Error>> {
    let cfg = OkxOAuthConfig::new(
        origin,
        "synth-client-id",
        Secret::new(CLIENT_SECRET.to_owned()),
        "https://callback.example.invalid/okx",
    )
    .with_refresh_lead_secs(300)
    .with_worker_heartbeat_max_age_secs(120);
    Ok(OkxOAuthManager::new(cfg)?)
}

pub fn token_reply(access: &str, refresh: &str, delay_ms: u64) -> OAuthServerReply {
    OAuthServerReply::Json {
        status: 200,
        body: format!(
            r#"{{"access_token":"{access}","refresh_token":"{refresh}","expires_in":3600,"refresh_expires_in":259200,"scope":"trade"}}"#
        ),
        delay_ms,
    }
}

pub fn binding(state: &str, user_id: &str, session_id: &str, env: Mode) -> OAuthStateBinding {
    OAuthStateBinding {
        state: state.to_owned(),
        user_id: user_id.to_owned(),
        session_id: session_id.to_owned(),
        environment: env,
    }
}

#[test]
fn oauth_state_binding_blocks_replay_and_mismatches_with_zero_http_calls() -> TestResult {
    let server = MockOAuthServer::start(vec![token_reply("acc-1", "ref-1", 0)])?;
    let mgr = manager(&server.origin)?;
    assert!(!format!("{mgr:?}").contains(CLIENT_SECRET));

    let store = InMemoryOAuthStore::new();
    let valid = binding("state-once-1", "user-a", "sess-1", Mode::Demo);
    store.insert_state(valid.clone(), T0 + 300);
    let clock = FixedClock(instant_at(T0)?);
    let rt = runtime()?;

    assert_eq!(
        rt.block_on(mgr.exchange_code(
            "conn-1",
            &binding("state-once-1", "user-b", "sess-1", Mode::Demo),
            "code-1",
            &store,
            &clock,
            deadline()?,
        ))
        .err(),
        Some(OkxOAuthError::StateRejected {
            reason: "oauth_state_user_mismatch".to_owned()
        })
    );
    assert_eq!(
        rt.block_on(mgr.exchange_code(
            "conn-1",
            &binding("state-once-1", "user-a", "sess-other", Mode::Demo),
            "code-1",
            &store,
            &clock,
            deadline()?,
        ))
        .err(),
        Some(OkxOAuthError::StateRejected {
            reason: "oauth_state_session_mismatch".to_owned()
        })
    );
    assert_eq!(
        rt.block_on(mgr.exchange_code(
            "conn-1",
            &binding("state-once-1", "user-a", "sess-1", Mode::Paper),
            "code-1",
            &store,
            &clock,
            deadline()?,
        ))
        .err(),
        Some(OkxOAuthError::StateRejected {
            reason: "oauth_state_environment_mismatch".to_owned()
        })
    );

    let saved =
        rt.block_on(mgr.exchange_code("conn-1", &valid, "code-1", &store, &clock, deadline()?))?;
    assert_eq!(saved.generation, 1);
    assert_eq!(saved.state, OAuthConnectionState::Active);
    assert_eq!(
        saved.tokens.access_expires_at_unix_secs,
        T0 + OKX_OAUTH_ACCESS_TTL_SECS
    );
    assert_eq!(
        saved.tokens.refresh_expires_at_unix_secs,
        T0 + OKX_OAUTH_REFRESH_TTL_SECS
    );

    assert_eq!(
        rt.block_on(mgr.exchange_code("conn-1", &valid, "code-1", &store, &clock, deadline()?,))
            .err(),
        Some(OkxOAuthError::StateRejected {
            reason: "oauth_state_replayed".to_owned()
        })
    );

    let calls = server.finish()?;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls.first().map(|c| c.path.as_str()),
        Some("/v5/users/oauth/token")
    );
    Ok(())
}

#[test]
fn oauth_1h_window_and_concurrent_two_refreshers_send_single_refresh_post() -> TestResult {
    let server = MockOAuthServer::start(vec![
        token_reply("acc-gen1", "ref-gen1", 0),
        token_reply("acc-gen2", "ref-gen2", 80),
    ])?;
    let mgr = std::sync::Arc::new(manager(&server.origin)?);
    let store = std::sync::Arc::new(InMemoryOAuthStore::new());
    let valid = binding("state-conc", "user-c", "sess-c", Mode::Paper);
    store.insert_state(valid.clone(), T0 + 300);
    let rt = runtime()?;
    drop(rt.block_on(mgr.exchange_code(
        "conn-conc",
        &valid,
        "auth-code-c",
        store.as_ref(),
        &FixedClock(instant_at(T0)?),
        deadline()?,
    ))?);

    let outside_clock = FixedClock(instant_at(T0 + 3_299)?);
    let decision = rt.block_on(mgr.ensure_valid_access_token(
        "conn-conc",
        store.as_ref(),
        &outside_clock,
        deadline()?,
    ))?;
    match decision {
        OAuthAccessDecision::UseExisting {
            credentials,
            generation,
        } => {
            assert_eq!(generation, 1);
            assert_eq!(credentials.access_token.expose(), "acc-gen1");
        }
        other @ (OAuthAccessDecision::Rotated { .. }
        | OAuthAccessDecision::RefreshInProgress { .. }) => {
            return Err(format!("expected UseExisting, got {other:?}").into());
        }
    }

    let outcomes = spawn_concurrent_refreshers(&mgr, &store, instant_at(T0 + 3_300)?)?;
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| o.as_str() == "rotated:2")
            .count(),
        1
    );

    let calls = server.finish()?;
    let refresh_calls: Vec<_> = calls
        .iter()
        .filter(|c| c.body.get("grant_type").and_then(|v| v.as_str()) == Some("refresh_token"))
        .collect();
    assert_eq!(refresh_calls.len(), 1);
    Ok(())
}

#[test]
fn oauth_tcp_loss_and_store_commit_failure_lock_rotation_unknown_without_reusing_old_refresh(
) -> TestResult {
    let server = MockOAuthServer::start(vec![
        token_reply("acc-a1", "ref-a1", 0),
        OAuthServerReply::DropTcp,
        token_reply("acc-b1", "ref-b1", 0),
        token_reply("acc-b2", "ref-b2", 0),
    ])?;
    let mgr = manager(&server.origin)?;
    let store = InMemoryOAuthStore::new();
    let rt = runtime()?;
    let t_init = FixedClock(instant_at(T0)?);
    let t_win = FixedClock(instant_at(T0 + 3_350)?);

    let b1 = binding("st-drop", "u1", "s1", Mode::Demo);
    store.insert_state(b1.clone(), T0 + 300);
    drop(rt.block_on(mgr.exchange_code("conn-drop", &b1, "c1", &store, &t_init, deadline()?))?);
    assert_eq!(
        rt.block_on(mgr.ensure_valid_access_token("conn-drop", &store, &t_win, deadline()?))
            .err(),
        Some(OkxOAuthError::RotationUnknown {
            reason: "http_transport_error".to_owned()
        })
    );
    assert!(matches!(
        rt.block_on(mgr.authorize_order_credentials("conn-drop", &store, &t_win)),
        Err(OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::RotationUnknown { .. },
            ..
        })
    ));
    assert!(matches!(
        rt.block_on(mgr.ensure_valid_access_token("conn-drop", &store, &t_win, deadline()?)),
        Err(OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::RotationUnknown { .. },
            ..
        })
    ));

    let b2 = binding("st-commit", "u2", "s2", Mode::Demo);
    store.insert_state(b2.clone(), T0 + 300);
    drop(rt.block_on(mgr.exchange_code("conn-commit", &b2, "c2", &store, &t_init, deadline()?))?);
    store.fail_next_commit("db_write_timeout");
    assert_eq!(
        rt.block_on(mgr.ensure_valid_access_token("conn-commit", &store, &t_win, deadline()?))
            .err(),
        Some(OkxOAuthError::RotationUnknown {
            reason: "oauth_store_commit_failed:db_write_timeout".to_owned()
        })
    );
    assert!(matches!(
        rt.block_on(mgr.ensure_valid_access_token("conn-commit", &store, &t_win, deadline()?)),
        Err(OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::RotationUnknown { .. },
            ..
        })
    ));

    let calls = server.finish()?;
    let refresh_count = calls
        .iter()
        .filter(|c| c.body.get("grant_type").and_then(|v| v.as_str()) == Some("refresh_token"))
        .count();
    assert_eq!(refresh_count, 2);
    Ok(())
}

#[test]
fn oauth_3d_refresh_expiry_revocation_and_non_identifying_health_summary() -> TestResult {
    let server = MockOAuthServer::start(vec![
        token_reply("acc-exp", "ref-exp", 0),
        token_reply("acc-rev", "ref-rev", 0),
        OAuthServerReply::Json {
            status: 400,
            body: r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#
                .to_owned(),
            delay_ms: 0,
        },
        token_reply("acc-soon", "ref-soon", 0),
    ])?;
    let mgr = manager(&server.origin)?;
    let store = InMemoryOAuthStore::new();
    let rt = runtime()?;
    let t0_clock = FixedClock(instant_at(T0)?);

    for (st, cid, uid) in [
        ("s-exp", "c-exp", "secret-user-1"),
        ("s-rev", "c-rev", "secret-user-2"),
    ] {
        let b = binding(st, uid, "sess", Mode::Paper);
        store.insert_state(b.clone(), T0 + 300);
        drop(rt.block_on(mgr.exchange_code(cid, &b, "code", &store, &t0_clock, deadline()?))?);
    }

    let t_rev = FixedClock(instant_at(T0 + 3_400)?);
    assert_eq!(
        rt.block_on(mgr.ensure_valid_access_token("c-rev", &store, &t_rev, deadline()?))
            .err(),
        Some(OkxOAuthError::ReconsentRequired {
            reason: "oauth_revoked_invalid_grant".to_owned()
        })
    );
    assert!(matches!(
        rt.block_on(mgr.authorize_order_credentials("c-rev", &store, &t_rev)),
        Err(OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::ReconsentRequired { .. },
            ..
        })
    ));

    let t_3d = FixedClock(instant_at(T0 + OKX_OAUTH_REFRESH_TTL_SECS)?);
    assert_eq!(
        rt.block_on(mgr.ensure_valid_access_token("c-exp", &store, &t_3d, deadline()?))
            .err(),
        Some(OkxOAuthError::ReconsentRequired {
            reason: "refresh_token_expired".to_owned()
        })
    );

    let t_new = instant_at(T0 + OKX_OAUTH_REFRESH_TTL_SECS)?;
    let b_soon = binding("s-soon", "secret-user-3", "sess", Mode::Paper);
    store.insert_state(b_soon.clone(), T0 + OKX_OAUTH_REFRESH_TTL_SECS + 300);
    drop(rt.block_on(mgr.exchange_code("c-soon", &b_soon, "code", &store, &t_3d, deadline()?))?);

    let t_check = instant_at(T0 + OKX_OAUTH_REFRESH_TTL_SECS + 3_400)?;
    store.set_worker_heartbeat(Some(instant_at(T0 + OKX_OAUTH_REFRESH_TTL_SECS + 3_350)?));
    let fresh_summary = rt.block_on(mgr.collect_health_summary(&store, &FixedClock(t_check)))?;
    assert_eq!(fresh_summary.expiring_soon_count, 1);
    assert_eq!(fresh_summary.reconsent_required_count, 2);
    assert_eq!(fresh_summary.consecutive_failures, 1);
    assert_eq!(fresh_summary.last_success_at, Some(t_new));
    assert!(!fresh_summary.worker_heartbeat_stale);

    let debug_str = format!("{fresh_summary:?}");
    assert!(!debug_str.contains("secret-user"));
    assert!(!debug_str.contains("acc-"));
    assert!(!debug_str.contains("ref-"));

    store.set_worker_heartbeat(Some(instant_at(T0 + OKX_OAUTH_REFRESH_TTL_SECS + 3_100)?));
    let stale_summary = rt.block_on(mgr.collect_health_summary(&store, &FixedClock(t_check)))?;
    assert!(stale_summary.worker_heartbeat_stale);

    let calls = server.finish()?;
    assert_eq!(calls.len(), 4);
    Ok(())
}

#[test]
fn oauth_orders_and_reconciliation_share_the_mock_allowlist() -> TestResult {
    use quantus_connector::{
        OkxBrokerCode, OkxOAuthOrderGate, OrderGate, OrderGateConfig, OrderReconciler,
        ReconcileConfig,
    };

    let check = |origin: &str, allowed: bool| -> TestResult {
        let code = OkxBrokerCode::parse("TESTBRK01")?;
        let results = [
            OkxOAuthOrderGate::new(origin, code).is_ok(),
            manager(origin).is_ok(),
            OrderGate::new(OrderGateConfig::new(origin)).is_ok(),
            OrderReconciler::new(ReconcileConfig::new(origin, 1)).is_ok(),
        ];
        assert_eq!(results, [allowed; 4], "{origin}");
        Ok(())
    };
    for origin in [
        "https://okx.com",
        "https://www.okx.com",
        "https://evil.example.com",
        "http://evil.example.com",
        "http://127.0.0.2:1",
        "http://127.0.0.1.example.com",
        "https://localhost.example.com",
        "https://user@localhost",
        "https://a.mock.invalid.example.com",
        "https://fixture.local",
        "http://localhost.",
        "http://[::2]",
    ] {
        check(origin, false)?;
    }
    for origin in [
        "http://127.0.0.1:8080",
        "http://localhost/",
        "http://[::1]:8080",
        "https://okx.mock.invalid",
        "https://fixture.mock.invalid",
    ] {
        check(origin, true)?;
    }
    Ok(())
}
