//! Cross-broker matrix: malformed payloads and vendor text never become a value or leak a secret.
use quantus_connector::Market;

use crate::{
    configs::{
        config_for, deadline, instrument, unknown, Kr, ACCOUNT, APP_KEY, APP_SECRET, KIS_CANO,
        KR_BROKERS, TOKEN,
    },
    env::Env,
    server::{Reply, TestResult},
};

fn assert_no_secret(venue: Kr, text: &str) {
    for secret in [TOKEN, APP_KEY, APP_SECRET, ACCOUNT, KIS_CANO] {
        assert!(!text.contains(secret), "{venue:?} leaked a secret value");
    }
    assert!(
        !text.contains("vendor said"),
        "{venue:?} echoed vendor text"
    );
}

/// Reads a quote and the balances of both markets and requires every answer to be `Unknown`.
fn assert_every_read_is_unknown(venue: Kr, reply: &Reply) -> TestResult {
    for market in [Market::Kr, Market::Us] {
        let env = Env::always(venue, reply.clone())?;
        let scope = if market == Market::Kr {
            &env.kr
        } else {
            &env.us
        };
        let inst = instrument(market)?;
        let context = |err: Box<dyn std::error::Error>| format!("{venue:?} {market:?}: {err}");
        if let Ok(observed) =
            env.rt
                .block_on(env.broker.quote(scope, &inst, &env.clock, deadline()?))
        {
            assert_no_secret(venue, &unknown(observed).map_err(context)?);
        }
        if let Ok(observed) = env
            .rt
            .block_on(env.broker.balances(scope, &env.clock, deadline()?))
        {
            assert_no_secret(venue, &unknown(observed).map_err(context)?);
        }
        assert!(env.finish()?.iter().all(|r| !r.method.is_empty()));
    }
    Ok(())
}

#[test]
fn malformed_bodies_are_unknown_for_every_broker() -> TestResult {
    let bodies = [
        "",
        "null",
        "[]",
        "{}",
        "not json",
        r#"{"rt_cd":"0","rsp_cd":"00000","return_code":0,"output":"#,
        r#"{"rt_cd":"0","rsp_cd":"00000","return_code":0,"output":null,"data":null,"result":null}"#,
        r#"{"rt_cd":"0","rsp_cd":"00000","return_code":0,"output":[],"data":[],"result":[]}"#,
        r#"{"dataHeader":{"resultCode":"200","processFlag":"A","processCode":"0011"},"dataBody":null}"#,
    ];
    for venue in KR_BROKERS {
        for body in bodies {
            assert_every_read_is_unknown(venue, &Reply::raw(200, body))?;
        }
    }
    Ok(())
}

#[test]
fn error_replies_that_echo_credentials_never_reach_the_reason_text() -> TestResult {
    let echo = format!("vendor said Bearer {TOKEN} {APP_KEY} {APP_SECRET} {ACCOUNT} {KIS_CANO}01");
    let body = format!(
        r#"{{"rt_cd":"1","rsp_cd":"{echo}","msg_cd":"{echo}","msg1":"{echo}","rsp_msg":"{echo}",
        "return_code":9,"return_msg":"{echo}","error":{{"code":"{echo}","message":"{echo}"}},
        "dataHeader":{{"resultCode":"{echo}","resultMessage":"{echo}","processFlag":"B","processCode":"{echo}"}}}}"#
    );
    for venue in KR_BROKERS {
        for status in [200, 400, 401, 403, 429, 500] {
            assert_every_read_is_unknown(venue, &Reply::raw(status, body.as_str()))?;
        }
    }
    Ok(())
}

#[test]
fn config_debug_output_holds_no_secret_or_account_for_any_broker() {
    for venue in KR_BROKERS {
        let shown = format!("{:?}", config_for(venue, "http://127.0.0.1:1"));
        for secret in [TOKEN, APP_KEY, APP_SECRET, ACCOUNT, KIS_CANO] {
            assert!(!shown.contains(secret), "{venue:?} config leaked a secret");
        }
    }
}
