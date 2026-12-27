//! Equity broker capability matrix slices for Meritz (`meritz`).
use crate::mcp::{
    capabilities::BrokerAdapterFlags,
    capabilities_venues::{slice, VenueParts},
};

pub(crate) fn meritz_slices(flags: BrokerAdapterFlags) -> VenueParts {
    let kr_sup: &[&str] = if flags.meritz {
        &[
            "get_quote",
            "get_order_book",
            "get_balance",
            "get_positions",
            "list_orders",
            "get_portfolio_summary",
        ]
    } else {
        &[]
    };
    let kr_unsup: &[(&str, &str)] = if flags.meritz {
        &[
            (
                "get_executions",
                "meritz_executions_require_reconcile_ledger",
            ),
            ("get_rules", "meritz_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    let us_slice = if !flags.meritz {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("get_quote", "not_configured"),
                ("funding_rate", "equity_broker_funding_rate_not_supported"),
            ],
        )
    } else if !flags.meritz_overseas {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("*", "meritz_overseas_disabled"),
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
