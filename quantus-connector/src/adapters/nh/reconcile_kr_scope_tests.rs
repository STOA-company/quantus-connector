//! Order-ID parsing and unique day-scope row selection for NH KR `unknown` reconciliation.
use crate::{
    adapters::nh::{
        json::{parse_json_reject_duplicate_keys, NhJsonObject},
        order_parse::parse_kr_itg_order_id,
        reconcile_kr_scope::{parse_order_id_match, select_unknown_scope_row, OrderIdMatch},
    },
    core::Market,
    order::LedgerState,
};

fn row(body: &str) -> Result<NhJsonObject, String> {
    parse_json_reject_duplicate_keys(body.as_bytes())
}

#[test]
fn itg_order_id_boundaries() {
    assert_eq!(
        parse_kr_itg_order_id("itg:0090001"),
        Some(("itg:0090001".to_owned(), 90_001))
    );
    assert_eq!(
        parse_kr_itg_order_id("itg:1"),
        Some(("itg:1".to_owned(), 1))
    );
    assert_eq!(
        parse_kr_itg_order_id("itg:12345678901"),
        Some(("itg:12345678901".to_owned(), 12_345_678_901))
    );
    for bad in [
        "itg:",
        "itg:0",
        "itg:00000",
        "itg:123456789012",
        "itg:12a",
        "itg:-1",
        "itg: 1",
        "itg:1 ",
        " itg:1",
        "ITG:1",
        "mkt:1",
        "us:1",
        "1",
        "",
    ] {
        assert_eq!(parse_kr_itg_order_id(bad), None, "{bad}");
    }
}

#[test]
fn kr_order_id_modes_and_us_strictness() {
    assert!(matches!(
        parse_order_id_match(Market::Kr, "mkt:0001001"),
        Ok(OrderIdMatch::Exact { ref exact_order_id, order_no_u64: 1001 })
            if exact_order_id == "mkt:0001001"
    ));
    assert!(matches!(
        parse_order_id_match(Market::Kr, ""),
        Ok(OrderIdMatch::UnknownByScope {
            expected_itg_no: None
        })
    ));
    assert!(matches!(
        parse_order_id_match(Market::Kr, "itg:0090001"),
        Ok(OrderIdMatch::UnknownByScope {
            expected_itg_no: Some(90_001)
        })
    ));
    for bad in ["itg:0", " ", "mkt:", "us:0001001", "cancel:1", "0001001"] {
        assert!(parse_order_id_match(Market::Kr, bad).is_err(), "{bad}");
    }
    for bad in ["", "itg:0090001", "mkt:0001001"] {
        assert!(parse_order_id_match(Market::Us, bad).is_err(), "{bad}");
    }
    assert!(matches!(
        parse_order_id_match(Market::Us, "us:0007001"),
        Ok(OrderIdMatch::Exact {
            order_no_u64: 7001,
            ..
        })
    ));
}

#[test]
fn scope_mode_rejects_non_unknown_ledger_state() {
    let scope = OrderIdMatch::UnknownByScope {
        expected_itg_no: None,
    };
    let exact = OrderIdMatch::Exact {
        exact_order_id: "mkt:0001001".to_owned(),
        order_no_u64: 1001,
    };
    assert!(!scope.permits_ledger_state(&LedgerState::Sending));
    assert!(exact.permits_ledger_state(&LedgerState::Sending));
}

#[test]
fn scope_selection_zero_one_two_rows() -> Result<(), String> {
    let with_mkt = row(r#"{"itg_orr_no":"0090001","mkt_orr_no":"0001001"}"#)?;
    let without_mkt = row(r#"{"itg_orr_no":"0090002","mkt_orr_no":"0"}"#)?;

    assert_eq!(
        select_unknown_scope_row(None, &[]).err().as_deref(),
        Some("nh_reconcile_order_not_found")
    );
    let found = select_unknown_scope_row(None, &[&with_mkt])?;
    assert_eq!(found.vendor_id, "mkt:0001001");
    let found = select_unknown_scope_row(None, &[&without_mkt])?;
    assert_eq!(found.vendor_id, "itg:0090002");

    for hint in [None, Some(90_001), Some(90_002)] {
        assert_eq!(
            select_unknown_scope_row(hint, &[&with_mkt, &without_mkt])
                .err()
                .as_deref(),
            Some("nh_kr_order_linkage_ambiguous")
        );
    }
    Ok(())
}

#[test]
fn scope_selection_itg_hint_must_match_only_row() -> Result<(), String> {
    let only = row(r#"{"itg_orr_no":"0090002"}"#)?;
    assert_eq!(
        select_unknown_scope_row(Some(90_002), &[&only])?.vendor_id,
        "itg:0090002"
    );
    assert_eq!(
        select_unknown_scope_row(Some(90_001), &[&only])
            .err()
            .as_deref(),
        Some("nh_kr_order_linkage_ambiguous")
    );
    let bad_itg = row(r#"{"itg_orr_no":"0"}"#)?;
    assert_eq!(
        select_unknown_scope_row(None, &[&bad_itg]).err().as_deref(),
        Some("nh_kr_order_invalid_itg_orr_no")
    );
    let bad_mkt = row(r#"{"itg_orr_no":"90002","mkt_orr_no":"12ab"}"#)?;
    assert_eq!(
        select_unknown_scope_row(None, &[&bad_mkt]).err().as_deref(),
        Some("nh_reconcile_kr_invalid_mkt_no")
    );
    Ok(())
}
