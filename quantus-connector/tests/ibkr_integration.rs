//! Public IBKR options reads over loopback and transport-free TWS status checks.
#[path = "common/kb_http_fixture.rs"]
pub mod http;

use std::time::Duration;

use http::{kb_http as reply, MockKbOrderServer as Server};
use qb_types::{time::Deadline, Secret};
use quantus_connector::{
    ibkr_apply_tws_status_update, ibkr_validate_stock_order_terms, ibkr_write_blocked,
    ConnectorError, IbkrOptionError, IbkrOptionsClient, IbkrOptionsConfig, IbkrSessionHeaders,
    IbkrTwsNormalizedStatus as Status, IbkrTwsOrderState, IbkrTwsOrderStatusKind as Kind,
    IbkrTwsStatusUpdate, Mode, IBKR_MAX_SAFE_INT_QTY, IBKR_MAX_SNAPSHOT_CONIDS,
    IBKR_MAX_SNAPSHOT_FIELDS,
};
use rust_decimal::Decimal;
use tokio::runtime::{Builder, Runtime};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn runtime() -> std::io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

fn deadline() -> TestResult<Deadline> {
    Deadline::after(Duration::from_secs(5)).ok_or_else(|| "deadline overflow".into())
}

#[test]
fn default_config_rejects_unapproved_origins_paths_and_invalid_headers() -> TestResult {
    let server = Server::start(vec![])?;
    for url in [
        "https://unapproved.invalid/v1/api".into(),
        format!("{}/v1/api/extra", server.origin),
        format!("{}/v1/api?query=value", server.origin),
    ] {
        let config = IbkrOptionsConfig::new(url);
        assert!(!config.allow_approved_external_read_hosts);
        assert!(matches!(
            IbkrOptionsClient::new(config),
            Err(ConnectorError::InvalidConfig { .. })
        ));
    }
    let headers = IbkrSessionHeaders::new().insert("X-Demo", Secret::new("bad\nvalue".into()));
    let config = IbkrOptionsConfig::new(&server.origin).with_session_headers(headers);
    assert!(matches!(IbkrOptionsClient::new(config),
        Err(ConnectorError::InvalidConfig { reason }) if reason == "ibkr_invalid_header_value"));
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn live_mode_and_writes_are_blocked_before_transport() -> TestResult {
    let server = Server::start(vec![])?;
    let client = IbkrOptionsClient::new(IbkrOptionsConfig::new(&server.origin))?;
    let result = runtime()?.block_on(client.find_underlying(Mode::Live, "DEMO", deadline()?));
    assert!(
        matches!(result, Err(IbkrOptionError::Connector(ConnectorError::WriteDisabled {reason}))
        if reason == "ibkr_live_mode_forbidden")
    );
    assert!(matches!(
        ibkr_write_blocked(),
        ConnectorError::WriteDisabled { .. }
    ));
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn gateway_search_encodes_symbol_and_keeps_cached_months_after_bad_response() -> TestResult {
    let server = Server::start(vec![
        reply(
            200,
            r#"[{"symbol":"A+B","conid":"17","sections":[{"secType":"OPT","months":"JAN30;;FEB30;"}]}]"#,
        ),
        reply(
            200,
            r#"[{"symbol":"A+B","conid":17,"sections":[{"secType":"OPT","months":"MAR30","months":"APR30"}]}]"#,
        ),
    ])?;
    let headers = IbkrSessionHeaders::new().insert("X-Demo", Secret::new("fixture-only".into()));
    let config =
        IbkrOptionsConfig::new(format!("{}/v1/api/", server.origin)).with_session_headers(headers);
    let client = IbkrOptionsClient::new(config)?;
    assert!(!format!("{client:?}").contains("fixture-only"));
    let rt = runtime()?;
    let deadline_for_search = deadline()?;
    let search = || rt.block_on(client.find_underlying(Mode::Demo, "A+B", deadline_for_search));
    assert!(matches!(
        client.expiry_months(17),
        Err(IbkrOptionError::InvalidInput { .. })
    ));
    assert_eq!(search()?, 17);
    assert_eq!(client.expiry_months(17)?, ["JAN30", "FEB30"]);
    assert!(
        matches!(search(), Err(IbkrOptionError::InvalidResponse { reason }) if reason.contains("duplicate"))
    );
    assert_eq!(client.expiry_months(17)?, ["JAN30", "FEB30"]);
    let seen = server.finish()?;
    assert_eq!(seen.len(), 2);
    for request in seen {
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.path,
            "/v1/api/iserver/secdef/search?symbol=A%2BB&secType=STK"
        );
        assert_eq!(request.header("X-Demo"), Some("fixture-only"));
        assert!(request.raw_body.is_empty());
    }
    Ok(())
}

#[test]
fn snapshot_retries_only_missing_contracts_and_preserves_request_order() -> TestResult {
    let server = Server::start(vec![
        reply(200, r#"[{"conid":7,"31":"1.25"},{"conid":9,"6509":"RpB"}]"#),
        reply(200, r#"[{"conid":"9","31":"C2.50"}]"#),
    ])?;
    let config = IbkrOptionsConfig::new(&server.origin)
        .with_snapshot_retries(1)
        .with_snapshot_wait_ms(12);
    let client = IbkrOptionsClient::new(config)?;
    let mut waits = Vec::new();
    let quotes = runtime()?.block_on(client.snapshot_with_wait(
        Mode::Demo,
        &[9, 7, 9],
        Some(&["last", "31"]),
        |ms| waits.push(ms),
        deadline()?,
    ))?;
    let [first, second] = quotes.as_slice() else {
        return Err("expected two quotes".into());
    };
    assert_eq!(waits, [12]);
    assert_eq!((first.conid, first.last), (9, Some(Decimal::new(250, 2))));
    assert!(first.last_is_prev_close);
    assert_eq!(first.availability.as_deref(), Some("RpB"));
    assert_eq!((second.conid, second.last), (7, Some(Decimal::new(125, 2))));
    let seen = server.finish()?;
    let [initial, retry] = seen.as_slice() else {
        return Err("expected two reads".into());
    };
    assert_eq!(
        initial.path,
        "/iserver/marketdata/snapshot?conids=9%2C7&fields=31%2C6509"
    );
    assert_eq!(
        retry.path,
        "/iserver/marketdata/snapshot?conids=9&fields=31%2C6509"
    );
    Ok(())
}

#[test]
fn snapshot_limits_apply_to_unique_inputs_before_http() -> TestResult {
    let server = Server::start(vec![reply(200, "[]")])?;
    let client =
        IbkrOptionsClient::new(IbkrOptionsConfig::new(&server.origin).with_snapshot_retries(0))?;
    let rt = runtime()?;
    let ids: Vec<_> = (1..=i64::try_from(IBKR_MAX_SNAPSHOT_CONIDS)?).collect();
    let fields: Vec<_> = (1..=IBKR_MAX_SNAPSHOT_FIELDS)
        .map(|n| n.to_string())
        .collect();
    let names: Vec<_> = fields.iter().map(String::as_str).collect();
    let dl = deadline()?;
    let read = |ids: &[i64], fields: &[&str]| {
        rt.block_on(client.snapshot_with_wait(Mode::Demo, ids, Some(fields), |_| {}, dl))
    };
    let mut too_many_ids = ids.clone();
    too_many_ids.push(999);
    let mut too_many_fields = names.clone();
    too_many_fields.push("999");
    for bad in [
        read(&[], &names),
        read(&ids, &[]),
        read(&too_many_ids, &names),
        read(&ids, &too_many_fields),
    ] {
        assert!(matches!(bad, Err(IbkrOptionError::InvalidInput { .. })));
    }
    assert_eq!(server.request_count()?, 0);
    let quotes = read(&ids, &names)?;
    assert_eq!(quotes.len(), ids.len());
    assert!(quotes.iter().all(|q| !q.has_data && q.last.is_none()));
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

#[test]
fn search_distinguishes_missing_data_from_session_and_http_failures() -> TestResult {
    let server = Server::start(vec![
        reply(200, "[]"),
        reply(200, ""),
        reply(401, ""),
        reply(429, r#"{"error":" slow\ndown "}"#),
        reply(503, "[]"),
    ])?;
    let client = IbkrOptionsClient::new(IbkrOptionsConfig::new(&server.origin))?;
    let rt = runtime()?;
    let dl = deadline()?;
    let search = || rt.block_on(client.find_underlying(Mode::Demo, "DEMO", dl));
    assert!(matches!(
        search(),
        Err(IbkrOptionError::UnderlyingNotFound { .. })
    ));
    assert!(matches!(
        search(),
        Err(IbkrOptionError::InvalidResponse { .. })
    ));
    assert_eq!(search(), Err(IbkrOptionError::NotAuthenticated));
    assert_eq!(
        search(),
        Err(IbkrOptionError::RequestError {
            status: 429,
            detail: "slowdown".into()
        })
    );
    assert_eq!(
        search(),
        Err(IbkrOptionError::Transport {
            reason: "ibkr_http_503".into()
        })
    );
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn tws_quantity_and_price_limits_are_inclusive_and_exact() {
    let max = IBKR_MAX_SAFE_INT_QTY;
    let price = Decimal::from(max);
    let validate = |qty, px| ibkr_validate_stock_order_terms("DEMO", "SMART", "USD", qty, Some(px));
    assert_eq!(validate(max, price), Ok(()));
    assert_eq!(validate(1, Decimal::new(1, 2)), Ok(()));
    for qty in [0, max + 1] {
        assert_eq!(validate(qty, price), Err("ibkr_invalid_quantity"));
    }
    for px in [Decimal::ZERO, price + Decimal::new(1, 2)] {
        assert_eq!(validate(1, px), Err("ibkr_invalid_price"));
    }
}

#[test]
fn tws_rejects_conflicting_callbacks_without_mutating_the_last_fill() -> TestResult {
    let mut state = IbkrTwsOrderState {
        client_id: 3,
        vendor_id: "7".into(),
        perm_id: None,
        quantity: Decimal::ONE,
        status: Status::Accepted,
        filled: None,
        remaining: None,
        average_fill_price: None,
    };
    let partial = IbkrTwsStatusUpdate {
        client_id: 3,
        order_id: 7,
        perm_id: 11,
        kind: Kind::Submitted,
        filled: Decimal::new(25, 2),
        remaining: Decimal::new(75, 2),
        average_fill_price: Some(Decimal::ONE),
    };
    ibkr_apply_tws_status_update(&mut state, &partial)?;
    assert_eq!(state.status, Status::PartiallyFilled);
    assert_eq!(state.perm_id, Some(11));
    let saved = state.clone();
    for (update, reason) in [
        (
            IbkrTwsStatusUpdate {
                client_id: 4,
                ..partial.clone()
            },
            "ibkr_tws_client_id_mismatch",
        ),
        (
            IbkrTwsStatusUpdate {
                order_id: 8,
                ..partial.clone()
            },
            "ibkr_tws_order_id_mismatch",
        ),
        (
            IbkrTwsStatusUpdate {
                perm_id: 12,
                ..partial.clone()
            },
            "ibkr_tws_perm_id_mismatch",
        ),
        (
            IbkrTwsStatusUpdate {
                remaining: Decimal::new(76, 2),
                ..partial.clone()
            },
            "ibkr_tws_conservation_mismatch",
        ),
        (
            IbkrTwsStatusUpdate {
                kind: Kind::Filled,
                ..partial.clone()
            },
            "ibkr_tws_filled_with_remaining",
        ),
        (
            IbkrTwsStatusUpdate {
                filled: Decimal::ZERO,
                remaining: Decimal::ONE,
                ..partial
            },
            "ibkr_tws_filled_regressed",
        ),
    ] {
        assert_eq!(
            ibkr_apply_tws_status_update(&mut state, &update),
            Err(reason)
        );
        assert_eq!(state, saved);
    }
    Ok(())
}
