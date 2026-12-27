//! Crypto exchange capability matrix slices (`binance`, `okx`, `grvt`, `bybit`).
use crate::mcp::{
    capabilities::{BrokerAdapterFlags, MarketProductCapability},
    capabilities_venues::{slice, VenueParts},
};

pub(crate) fn binance_slices(flags: BrokerAdapterFlags) -> VenueParts {
    (
        &["global"],
        &["spot", "linear_perp"],
        vec![
            binance_product_slice(
                "spot",
                flags.binance,
                flags.binance_spot,
                "binance_spot_not_configured",
            ),
            binance_product_slice(
                "linear_perp",
                flags.binance,
                flags.binance_linear,
                "binance_linear_not_configured",
            ),
        ],
    )
}

fn binance_product_slice(
    product: &str,
    configured: bool,
    enabled: bool,
    missing_reason: &str,
) -> MarketProductCapability {
    let sup: &[&str] = if configured && enabled {
        &["get_quote", "get_balance"]
    } else {
        &[]
    };
    let mut unsup = vec![
        ("get_order_book", "binance_order_book_not_supported"),
        ("get_positions", "binance_positions_not_supported"),
        ("list_orders", "binance_orders_not_supported"),
        ("get_executions", "binance_executions_not_supported"),
        ("get_rules", "binance_rules_not_supported"),
        ("funding_rate", "binance_funding_rate_not_supported"),
    ];
    if sup.is_empty() {
        let reason = if configured {
            missing_reason
        } else {
            "not_configured"
        };
        unsup.push(("get_quote", reason));
        unsup.push(("get_balance", reason));
    }
    slice("global", product, sup, &unsup)
}

pub(crate) fn okx_slices(configured: bool) -> VenueParts {
    let sup: &[&str] = if configured {
        &[
            "get_balance",
            "list_orders",
            "get_rules",
            "get_portfolio_summary",
        ]
    } else {
        &[]
    };
    let unsup: &[(&str, &str)] = if configured {
        &[
            ("get_quote", "okx_quote_not_supported"),
            ("get_order_book", "okx_order_book_not_supported"),
            ("get_positions", "okx_positions_not_supported"),
            ("get_executions", "okx_executions_require_reconcile_ledger"),
            ("funding_rate", "okx_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_balance", "not_configured"),
            ("list_orders", "not_configured"),
            ("get_rules", "not_configured"),
            ("funding_rate", "okx_funding_rate_not_supported"),
        ]
    };
    (
        &["global"],
        &["spot", "linear_perp"],
        vec![
            slice("global", "spot", sup, unsup),
            slice("global", "linear_perp", sup, unsup),
        ],
    )
}

pub(crate) fn hyperliquid_slices(configured: bool) -> VenueParts {
    let sup: &[&str] = if configured {
        &["get_quote", "get_balance"]
    } else {
        &[]
    };
    let unsup: &[(&str, &str)] = if configured {
        &[
            ("get_order_book", "hyperliquid_order_book_not_wired_in_mcp"),
            ("get_positions", "hyperliquid_positions_not_wired_in_mcp"),
            ("list_orders", "hyperliquid_orders_not_wired_in_mcp"),
            (
                "get_executions",
                "hyperliquid_executions_require_reconcile_ledger",
            ),
            ("get_rules", "hyperliquid_rules_via_meta_and_asset_ctxs"),
            (
                "funding_rate",
                "hyperliquid_funding_via_meta_and_asset_ctxs",
            ),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("get_balance", "not_configured"),
            ("get_order_book", "hyperliquid_order_book_not_wired_in_mcp"),
            ("get_positions", "hyperliquid_positions_not_wired_in_mcp"),
            ("list_orders", "hyperliquid_orders_not_wired_in_mcp"),
        ]
    };
    (
        &["global"],
        &["linear_perp"],
        vec![
            slice("global", "linear_perp", sup, unsup),
            slice(
                "global",
                "spot",
                &[],
                &[("*", "unsupported_hyperliquid_product")],
            ),
        ],
    )
}

pub(crate) fn grvt_slices(configured: bool) -> VenueParts {
    let sup: &[&str] = if configured {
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
    let unsup: &[(&str, &str)] = if configured {
        &[
            ("get_order_book", "grvt_order_book_not_supported"),
            ("get_executions", "grvt_executions_require_reconcile_ledger"),
            ("get_rules", "grvt_rules_not_supported"),
            ("funding_rate", "grvt_funding_rate_not_supported"),
        ]
    } else {
        &[
            ("get_quote", "not_configured"),
            ("get_balance", "not_configured"),
            ("funding_rate", "grvt_funding_rate_not_supported"),
        ]
    };
    (
        &["global"],
        &["linear_perp"],
        vec![
            slice("global", "linear_perp", sup, unsup),
            slice("global", "spot", &[], &[("*", "unsupported_grvt_product")]),
        ],
    )
}

pub(crate) fn bybit_slices(configured: bool) -> VenueParts {
    let spot_sup: &[&str] = if configured {
        &[
            "get_quote",
            "get_balance",
            "list_orders",
            "get_rules",
            "get_portfolio_summary",
        ]
    } else {
        &[]
    };
    let lin_sup: &[&str] = if configured {
        &[
            "get_quote",
            "get_balance",
            "get_positions",
            "list_orders",
            "get_rules",
            "get_portfolio_summary",
        ]
    } else {
        &[]
    };
    let uncfg: &[(&str, &str)] = &[
        ("get_quote", "not_configured"),
        ("funding_rate", "bybit_funding_rate_not_supported"),
    ];
    let spot_unsup: &[(&str, &str)] = if configured {
        &[
            ("get_order_book", "bybit_order_book_not_supported"),
            ("get_positions", "bybit_positions_requires_linear"),
            (
                "get_executions",
                "bybit_executions_require_reconcile_ledger",
            ),
            ("funding_rate", "bybit_funding_rate_not_supported"),
        ]
    } else {
        uncfg
    };
    let lin_unsup: &[(&str, &str)] = if configured {
        &[
            ("get_order_book", "bybit_order_book_not_supported"),
            (
                "get_executions",
                "bybit_executions_require_reconcile_ledger",
            ),
            ("funding_rate", "bybit_funding_rate_not_supported"),
        ]
    } else {
        uncfg
    };
    (
        &["global"],
        &["spot", "linear_perp"],
        vec![
            slice("global", "spot", spot_sup, spot_unsup),
            slice("global", "linear_perp", lin_sup, lin_unsup),
        ],
    )
}
