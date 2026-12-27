//! Equity broker capability matrix slices for LS Securities (`ls`).
use crate::mcp::{
    capabilities::BrokerAdapterFlags,
    capabilities_venues::{slice, VenueParts},
};

pub(crate) fn ls_slices(flags: BrokerAdapterFlags) -> VenueParts {
    let kr_sup: &[&str] = if flags.ls {
        &[
            "get_quote",
            "get_balance",
            "get_positions",
            "list_orders",
            "get_portfolio_summary",
        ]
    } else {
        &[]
    };
    let kr_unsup: &[(&str, &str)] = if flags.ls {
        &[
            ("get_order_book", "ls_order_book_not_supported"),
            ("get_executions", "ls_executions_require_reconcile_ledger"),
            ("get_rules", "ls_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    let us_slice = if !flags.ls {
        slice("us", "stock", &[], kr_unsup)
    } else if !flags.ls_overseas {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("*", "ls_overseas_disabled"),
                ("funding_rate", "equity_broker_funding_rate_not_supported"),
            ],
        )
    } else {
        slice("us", "stock", kr_sup, kr_unsup)
    };
    (
        &["kr", "us"],
        &["stock"],
        vec![slice("kr", "stock", kr_sup, kr_unsup), us_slice],
    )
}
