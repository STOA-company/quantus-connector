//! Equity broker capability matrix slices (`dbfi`, `kis`, `kiwoom`, `toss`).
use crate::mcp::{
    capabilities::{BrokerAdapterFlags, MarketProductCapability},
    capabilities_venues::{slice, VenueParts},
};

pub(crate) fn dbfi_slices(configured: bool) -> VenueParts {
    let kr_sup: &[&str] = if configured { &["get_quote"] } else { &[] };
    let kr_unsup: &[(&str, &str)] = if configured {
        &[
            ("get_order_book", "dbfi_order_book_not_supported"),
            ("get_balance", "dbfi_balances_not_supported"),
            ("get_positions", "dbfi_positions_not_supported"),
            ("list_orders", "dbfi_orders_not_supported"),
            ("get_executions", "dbfi_executions_not_supported"),
            ("get_rules", "dbfi_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    (
        &["kr"],
        &["stock"],
        vec![
            slice("kr", "stock", kr_sup, kr_unsup),
            slice("us", "stock", &[], &[("*", "dbfi_us_not_supported")]),
        ],
    )
}

pub(crate) fn kis_slices(flags: BrokerAdapterFlags) -> VenueParts {
    let kr_sup: &[&str] = if flags.kis {
        &["get_quote", "list_orders", "get_executions"]
    } else {
        &[]
    };
    let kr_unsup: &[(&str, &str)] = if flags.kis {
        &[
            ("get_order_book", "kis_order_book_not_supported"),
            ("get_balance", "kis_kr_balance_not_supported"),
            ("get_positions", "kis_kr_positions_not_supported"),
            ("get_rules", "kis_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    let us_sup: &[&str] = if !flags.kis {
        &[]
    } else if flags.kis_integrated_margin {
        &["get_positions", "list_orders"]
    } else {
        &[
            "get_balance",
            "get_positions",
            "list_orders",
            "get_portfolio_summary",
        ]
    };
    let mut us_unsup: Vec<(&str, &str)> = if flags.kis {
        vec![
            ("get_quote", "kis_us_quote_not_supported"),
            ("get_order_book", "kis_order_book_not_supported"),
            ("get_executions", "kis_us_executions_not_supported"),
            ("get_rules", "kis_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        vec![
            ("get_balance", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    if flags.kis && flags.kis_integrated_margin {
        us_unsup.push(("get_balance", "kis_mock_integrated_margin_unsupported"));
    }
    (
        &["kr", "us"],
        &["stock"],
        vec![
            slice("kr", "stock", kr_sup, kr_unsup),
            slice("us", "stock", us_sup, &us_unsup),
        ],
    )
}

pub(crate) fn kiwoom_slices(configured: bool) -> VenueParts {
    let sup: &[&str] = if configured {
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
    let unsup: &[(&str, &str)] = if configured {
        &[
            (
                "get_executions",
                "kiwoom_executions_require_reconcile_ledger",
            ),
            ("get_rules", "kiwoom_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    (
        &["kr", "us"],
        &["stock"],
        vec![
            slice("kr", "stock", sup, unsup),
            slice("us", "stock", sup, unsup),
        ],
    )
}

pub(crate) fn toss_slices(flags: BrokerAdapterFlags) -> VenueParts {
    let kr_sup: &[&str] = if flags.toss {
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
    let kr_unsup: &[(&str, &str)] = if flags.toss {
        &[
            ("get_order_book", "toss_order_book_not_supported"),
            ("get_executions", "toss_executions_require_reconcile_ledger"),
            ("get_rules", "toss_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    let us_slice = toss_us_slice(flags, kr_sup, kr_unsup);
    (
        &["kr", "us"],
        &["stock"],
        vec![slice("kr", "stock", kr_sup, kr_unsup), us_slice],
    )
}

fn toss_us_slice(
    flags: BrokerAdapterFlags,
    kr_sup: &[&str],
    kr_unsup: &[(&str, &str)],
) -> MarketProductCapability {
    if !flags.toss {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("*", "not_configured"),
                ("funding_rate", "equity_broker_funding_rate_not_supported"),
            ],
        )
    } else if !flags.toss_us_pilot {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("*", "pilot_disabled"),
                ("funding_rate", "equity_broker_funding_rate_not_supported"),
            ],
        )
    } else {
        slice("us", "stock", kr_sup, kr_unsup)
    }
}

pub(crate) fn nh_slices(flags: BrokerAdapterFlags) -> VenueParts {
    let kr_sup: &[&str] = if flags.nh {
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
    let kr_unsup: &[(&str, &str)] = if flags.nh {
        &[
            ("get_order_book", "nh_order_book_not_supported"),
            ("get_executions", "nh_executions_require_reconcile_ledger"),
            ("get_rules", "nh_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    let us_slice = if !flags.nh {
        slice("us", "stock", &[], kr_unsup)
    } else if !flags.nh_allow_overseas {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("*", "nh_overseas_disabled"),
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

pub(crate) fn kb_slices(flags: BrokerAdapterFlags) -> VenueParts {
    let kr_sup: &[&str] = if flags.kb {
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
    let kr_unsup: &[(&str, &str)] = if flags.kb {
        &[
            ("get_order_book", "kb_order_book_not_supported"),
            ("get_executions", "kb_executions_require_reconcile_ledger"),
            ("get_rules", "kb_rules_not_supported"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("funding_rate", "equity_broker_funding_rate_not_supported"),
        ]
    };
    let us_slice = if !flags.kb {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("get_quote", "not_configured"),
                ("funding_rate", "equity_broker_funding_rate_not_supported"),
            ],
        )
    } else if !flags.kb_allow_overseas {
        slice(
            "us",
            "stock",
            &[],
            &[
                ("*", "kb_overseas_disabled"),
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
