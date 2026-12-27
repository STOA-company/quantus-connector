//! Cross-broker matrix: live hosts, look-alike hosts, and live mode are refused before any request.
use quantus_connector::{
    DbfiOrderClient, KbOrderClient, KisOrderClient, KiwoomOrderClient, LsOrderClient, Market,
    MeritzOrderClient, Mode, NhOrderClient, TossOrderClient,
};

use crate::{
    configs::{
        broker, dbfi, deadline, instrument, kb, kis, kiwoom, ls, meritz, nh, toss, Kr, ACCOUNT,
        APP_KEY, APP_SECRET, KIS_CANO, KR_BROKERS, TOKEN,
    },
    env::Env,
    server::{Reply, TestResult},
};

const LIVE_HOSTS: [&str; 8] = [
    "https://openapi.koreainvestment.com:9443",
    "https://api.nhplug.com:8443",
    "https://api.kiwoom.com",
    "https://openapi.ls-sec.co.kr:8080",
    "https://developer.kbsec.com:32484",
    "https://openapi.imeritz.com:9443",
    "https://openapi.dbsec.co.kr:8443",
    "https://openapi.tossinvest.com",
];

const TRICK_HOSTS: [&str; 9] = [
    "",
    "127.0.0.1:1",
    "ftp://127.0.0.1:1",
    "http://127.0.0.1.evil.example",
    "http://localhost.evil.example",
    "http://127.0.0.1:@evil.example",
    "http://user:pw@127.0.0.1:1",
    "http://127.0.0.1:1/path",
    "http://evil.example/?h=127.0.0.1",
];

fn order_client_accepts(venue: Kr, origin: &str) -> bool {
    match venue {
        Kr::Kis => KisOrderClient::new(kis(origin)).is_ok(),
        Kr::Nh => NhOrderClient::new(nh(origin)).is_ok(),
        Kr::Kiwoom => KiwoomOrderClient::new(kiwoom(origin)).is_ok(),
        Kr::Ls => LsOrderClient::new(ls(origin)).is_ok(),
        Kr::Kb => KbOrderClient::new(kb(origin)).is_ok(),
        Kr::Meritz => MeritzOrderClient::new(meritz(origin)).is_ok(),
        Kr::Dbfi => DbfiOrderClient::new(dbfi(origin)).is_ok(),
        Kr::Toss => TossOrderClient::new(toss(origin)).is_ok(),
    }
}

/// Debug text of the broker's order client, with the config types' own `Debug` impls inside.
fn order_client_debug(venue: Kr, origin: &str) -> TestResult<String> {
    Ok(match venue {
        Kr::Kis => format!("{:?}", KisOrderClient::new(kis(origin))?),
        Kr::Nh => format!("{:?}", NhOrderClient::new(nh(origin))?),
        Kr::Kiwoom => format!("{:?}", KiwoomOrderClient::new(kiwoom(origin))?),
        Kr::Ls => format!("{:?}", LsOrderClient::new(ls(origin))?),
        Kr::Kb => format!("{:?}", KbOrderClient::new(kb(origin))?),
        Kr::Meritz => format!("{:?}", MeritzOrderClient::new(meritz(origin))?),
        Kr::Dbfi => format!("{:?}", DbfiOrderClient::new(dbfi(origin))?),
        Kr::Toss => format!("{:?}", TossOrderClient::new(toss(origin))?),
    })
}

#[test]
fn order_client_debug_output_holds_no_secret_or_account_for_any_broker() -> TestResult {
    for venue in KR_BROKERS {
        let shown = order_client_debug(venue, "http://127.0.0.1:1")?;
        for secret in [TOKEN, APP_KEY, APP_SECRET, ACCOUNT, KIS_CANO] {
            assert!(!shown.contains(secret), "{venue:?} client leaked a secret");
        }
    }
    Ok(())
}

#[test]
fn every_broker_accepts_only_the_loopback_mock_host() {
    for venue in KR_BROKERS {
        assert!(broker(venue, "http://127.0.0.1:1").is_ok(), "{venue:?}");
        assert!(
            order_client_accepts(venue, "http://127.0.0.1:1"),
            "{venue:?}"
        );
        for origin in LIVE_HOSTS.into_iter().chain(TRICK_HOSTS) {
            assert!(broker(venue, origin).is_err(), "{venue:?} read {origin}");
            assert!(
                !order_client_accepts(venue, origin),
                "{venue:?} order {origin}"
            );
        }
        for upper in [
            "HTTPS://OPENAPI.KOREAINVESTMENT.COM:9443",
            "https://api.kiwoom.com.",
        ] {
            assert!(broker(venue, upper).is_err(), "{venue:?} read {upper}");
        }
    }
}

#[test]
fn live_mode_and_another_brokers_scope_send_no_request() -> TestResult {
    for venue in KR_BROKERS {
        let env = Env::always(venue, Reply::raw(200, "{}"))?;
        let inst = instrument(Market::Kr)?;
        let mut live = env.kr.clone();
        live.mode = Mode::Live;
        let mut foreign = env.kr.clone();
        foreign.venue = if venue == Kr::Kis {
            Kr::Nh.venue()
        } else {
            Kr::Kis.venue()
        };
        for scope in [&live, &foreign] {
            let quote = env
                .rt
                .block_on(env.broker.quote(scope, &inst, &env.clock, deadline()?));
            let balances = env
                .rt
                .block_on(env.broker.balances(scope, &env.clock, deadline()?));
            assert!(quote.is_err() && balances.is_err(), "{venue:?}");
        }
        assert!(env.finish()?.is_empty(), "{venue:?} sent a request");
    }
    Ok(())
}
