use std::{
    sync::{Arc, Barrier},
    thread,
};

use qb_types::time::{FixedClock, UtcInstant};
use quantus_connector::{
    LeaseDecision, Mode, OAuthAccessDecision, OAuthConnectionState, OkxOAuthError, OkxOAuthManager,
    OkxOAuthStorePort,
};

use crate::{
    server::{MockOAuthServer, OAuthServerReply},
    store::InMemoryOAuthStore,
    tests::{binding, deadline, instant_at, manager, runtime, token_reply, T0},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub fn spawn_concurrent_refreshers(
    mgr: &Arc<OkxOAuthManager>,
    store: &Arc<InMemoryOAuthStore>,
    t_refresh: UtcInstant,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let b = Arc::clone(&barrier);
        let m = Arc::clone(mgr);
        let s = Arc::clone(store);
        handles.push(thread::spawn(move || -> Result<String, String> {
            let local_rt = runtime().map_err(|e| e.to_string())?;
            let clock = FixedClock(t_refresh);
            let dl = deadline().map_err(|e| e.to_owned())?;
            b.wait();
            match local_rt.block_on(m.ensure_valid_access_token(
                "conn-conc",
                s.as_ref(),
                &clock,
                dl,
            )) {
                Ok(OAuthAccessDecision::Rotated { generation, .. }) => {
                    Ok(format!("rotated:{generation}"))
                }
                Ok(OAuthAccessDecision::RefreshInProgress { generation }) => {
                    Ok(format!("in_progress:{generation}"))
                }
                Ok(OAuthAccessDecision::UseExisting { generation, .. }) => {
                    Ok(format!("existing:{generation}"))
                }
                Err(err) => Err(err.to_string()),
            }
        }));
    }
    let mut outcomes = Vec::new();
    for handle in handles {
        let res = handle.join().map_err(|_| "worker thread panicked")??;
        outcomes.push(res);
    }
    Ok(outcomes)
}

#[test]
fn oauth_rejects_live_mode_and_withdraw_scope_and_explicit_revocation_blocks_orders() -> TestResult
{
    let server = MockOAuthServer::start(vec![
        OAuthServerReply::Json {
            status: 200,
            body: r#"{"access_token":"acc-w","refresh_token":"ref-w","expires_in":3600,"refresh_expires_in":259200,"scope":"trade withdraw"}"#.to_owned(),
            delay_ms: 0,
        },
        token_reply("acc-ok", "ref-ok", 0),
        token_reply("acc-gen2", "ref-gen2", 0),
    ])?;
    let mgr = manager(&server.origin)?;
    let store = InMemoryOAuthStore::new();
    let rt = runtime()?;
    let clock = FixedClock(instant_at(T0)?);

    let live_b = binding("st-live", "u-live", "s-live", Mode::Live);
    store.insert_state(live_b.clone(), T0 + 300);
    assert_eq!(
        rt.block_on(mgr.exchange_code("c-live", &live_b, "code", &store, &clock, deadline()?))
            .err(),
        Some(OkxOAuthError::StateRejected {
            reason: "live_mode_forbidden".to_owned()
        })
    );

    let withdraw_b = binding("st-wd", "u-wd", "s-wd", Mode::Demo);
    store.insert_state(withdraw_b.clone(), T0 + 300);
    assert_eq!(
        rt.block_on(mgr.exchange_code("c-wd", &withdraw_b, "code", &store, &clock, deadline()?,))
            .err(),
        Some(OkxOAuthError::ExchangeFailed {
            reason: "oauth_invalid_scope".to_owned()
        })
    );

    let ok_b = binding("st-ok", "u-ok", "s-ok", Mode::Demo);
    store.insert_state(ok_b.clone(), T0 + 300);
    drop(rt.block_on(mgr.exchange_code("c-ok", &ok_b, "code", &store, &clock, deadline()?))?);
    let t_rot = FixedClock(instant_at(T0 + 3_350)?);
    drop(rt.block_on(mgr.ensure_valid_access_token("c-ok", &store, &t_rot, deadline()?))?);

    let stale_lease =
        rt.block_on(store.acquire_refresh_lease("c-ok", 1, instant_at(T0 + 3_350)?))?;
    assert!(matches!(stale_lease, LeaseDecision::GenerationAdvanced(_)));

    rt.block_on(mgr.revoke_connection("c-ok", "user_disconnected", &store, &t_rot))?;
    assert_eq!(
        store.inspect_state("c-ok"),
        Some((
            2,
            OAuthConnectionState::ReconsentRequired {
                reason: "user_disconnected".to_owned()
            },
            1
        ))
    );
    assert_eq!(
        rt.block_on(mgr.authorize_order_credentials("c-ok", &store, &t_rot))
            .err(),
        Some(OkxOAuthError::OrdersBlocked {
            state: OAuthConnectionState::ReconsentRequired {
                reason: "user_disconnected".to_owned(),
            },
            reason: "user_disconnected".to_owned(),
        })
    );
    let calls = server.finish()?;
    assert_eq!(calls.len(), 3);
    Ok(())
}

#[test]
fn oauth_commit_and_mark_failure_surfaces_store_unavailable_and_blocks_refresh_reuse() -> TestResult
{
    let server = MockOAuthServer::start(vec![
        token_reply("acc-lock-1", "ref-lock-1", 0),
        token_reply("acc-lock-2", "ref-lock-2", 0),
    ])?;
    let mgr = manager(&server.origin)?;
    let store = InMemoryOAuthStore::new();
    let rt = runtime()?;
    let t_init = FixedClock(instant_at(T0)?);
    let t_win = FixedClock(instant_at(T0 + 3_350)?);

    let b = binding("st-lock-fail", "u-lock", "s-lock", Mode::Demo);
    store.insert_state(b.clone(), T0 + 300);
    drop(rt.block_on(mgr.exchange_code(
        "conn-lock",
        &b,
        "code-1",
        &store,
        &t_init,
        deadline()?,
    ))?);

    store.fail_next_commit("db_commit_down");
    store.fail_next_mark_rotation_unknown("db_mark_down");
    assert_eq!(
        rt.block_on(mgr.ensure_valid_access_token("conn-lock", &store, &t_win, deadline()?))
            .err(),
        Some(OkxOAuthError::StoreUnavailable {
            reason: "oauth_store_commit_failed:db_commit_down;lock_persist_failed:db_mark_down"
                .to_owned()
        })
    );

    let followup =
        rt.block_on(mgr.ensure_valid_access_token("conn-lock", &store, &t_win, deadline()?))?;
    assert!(matches!(
        followup,
        OAuthAccessDecision::RefreshInProgress { generation: 1 }
    ));

    let t_expired = FixedClock(instant_at(T0 + 259_200)?);
    store.fail_next_mark_reconsent_required("db_reconsent_down");
    assert_eq!(
        rt.block_on(mgr.ensure_valid_access_token("conn-lock", &store, &t_expired, deadline()?))
            .err(),
        Some(OkxOAuthError::StoreUnavailable {
            reason: "refresh_token_expired;lock_persist_failed:db_reconsent_down".to_owned()
        })
    );

    let calls = server.finish()?;
    let refresh_calls = calls
        .iter()
        .filter(|c| c.body.get("grant_type").and_then(|v| v.as_str()) == Some("refresh_token"))
        .count();
    assert_eq!(refresh_calls, 1);
    Ok(())
}
