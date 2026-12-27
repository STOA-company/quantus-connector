//! Public crate-root re-exports for the Hyperliquid perpetual DEX adapter.
//!
//! `HlHttpClient` and raw `/exchange` dispatch stay strictly crate-private so downstream crates
//! cannot bypass the fail-closed order gates, custody blocks, or ledger idempotency.
pub use crate::adapters::hyperliquid::{
    account::{HlPerpCatalog, HL_MAX_CATALOG_AGE_SECS, HL_MAX_PERP_ASSET_INDEX},
    account_binding::HlAccountBinding,
    builder_terminal::{
        hl_build_approve_builder_fee_payload, hl_format_builder_fee_rate,
        hl_validate_approve_builder_fee_payload, hl_validate_builder_address,
        hl_validate_builder_fee, HlApproveBuilderFeePayload, HlBuilderMarketKind,
        HlBuilderOptInConfig, HL_APPROVE_BUILDER_FEE_DOMAIN_NAME,
        HL_APPROVE_BUILDER_FEE_DOMAIN_VERSION, HL_APPROVE_BUILDER_FEE_PRIMARY_TYPE,
        HL_ENV_BUILDER_ADDRESS, HL_ENV_BUILDER_FEE_TENTHS_BPS, HL_MAX_SPOT_BUILDER_FEE_TENTHS_BP,
        HL_ZERO_ADDRESS,
    },
    env::{
        hl_normalize_address, hl_normalize_cloid, hl_normalize_coin, hl_parse_bool_flag,
        HlBuilderApprovalEvidence, HlBuilderConfig, HlConfig, HlEnv, HlFeatureGate,
        DEFAULT_HL_MARKET_SLIPPAGE_BPS, HL_DEFAULT_COINS, HL_L1_DOMAIN_CHAIN_ID,
        HL_MAX_ACTION_EXPIRY_MS, HL_MAX_PERP_BUILDER_FEE_TENTHS_BP, HL_USER_SIGNED_CHAIN_ID,
        HL_USER_SIGNED_CHAIN_ID_HEX, MAX_HL_MARKET_SLIPPAGE_BPS,
    },
    errors::{HlError, HlErrorKind},
    exchange_wire::{
        hl_build_approve_agent_json, hl_build_approve_builder_fee_json, hl_build_exchange_envelope,
    },
    exposure::HlExposureTracker,
    http::{hl_guard_l1_action, HL_ALLOWED_PATHS, HL_FORBIDDEN_EXCHANGE_ACTIONS},
    nonce::{hl_nonce_scope_key, HlNoncePool},
    order::{
        HlCancelByCloidRequest, HlCancelRequest, HlCancelSubmitOutcome, HlExchangeOrderStatus,
        HlNewOrderRequest, HlOrderClientConfig, HlOrderSubmitOutcome, HlReconcileTarget,
        HlSignedExchangeEnvelope,
    },
    order_client::HlOrderClient,
    order_evidence::{
        HlExposureEvidence, HlMarginModeEvidence, HlMarketPriceRef, HlReduceOnlyOpenSz,
        HL_MAX_REF_PRICE_AGE_SECS,
    },
    order_gate::{
        hl_cancel_by_cloid_fingerprint, hl_cancel_fingerprint, hl_derive_cloid,
        hl_order_fingerprint, hl_resolve_order_cloid, HlWriteGuard,
    },
    order_plan::{
        hl_plan_rebalance_orders, HlCoinPriceRef, HlMarginMode, HlPlanInput, HlPlanReport,
        HlPlannedOrder, HlSkippedOrder, HlTargetWeight,
    },
    order_wire::{
        hl_build_cancel_action, hl_build_cancel_by_cloid_action, hl_build_order_action, HlGrouping,
        HlOrderTypeSpec, HlOrderWire, HlTimeInForce, HlTriggerKind, HlTypedL1Action,
    },
    precision::{
        hl_format_decimal_wire, hl_min_notional_usd, hl_reference_specs, hl_round_perp_price,
        hl_round_size_down, hl_validate_perp_price, hl_validate_size, hl_validate_sz_decimals,
        HlInstrumentSpec, HL_MAX_PRICE_SIG_FIGS, HL_MIN_NOTIONAL_USD_INT, HL_PERP_MAX_DECIMALS,
    },
    read_parse::{
        hl_parse_clearinghouse_state, hl_parse_l2_book, hl_parse_max_builder_fee,
        hl_parse_meta_and_asset_ctxs, hl_parse_open_orders, hl_parse_order_status,
        hl_parse_user_fills,
    },
    read_types::{
        HlAssetCtx, HlClearinghouseState, HlL2Book, HlL2Level, HlMarginSummary, HlOpenOrder,
        HlOrderLookup, HlOrderStatusSnapshot, HlOrderStatusState, HlPosition, HlUniverseEntry,
        HlUniverseSnapshot, HlUserFill, HL_USER_FILLS_PAGE_LIMIT, HL_USER_FILLS_RETENTION_LIMIT,
    },
    signing::{
        hl_address_from_private_key, hl_recover_signer_from_digest, HlK256Signer, HlSignature,
        HlSignedDigest, HlSignerConfig, HlSignerKeyStorePort, HlSignerPort,
        InMemoryHlSignerKeyStore,
    },
    signing_eip712::{
        hl_action_hash, hl_approve_agent_digest, hl_approve_builder_fee_digest,
        hl_phantom_agent_digest,
    },
    signing_msgpack::{hl_msgpack_encode, HlMsgpackValue},
    sub_builder::{
        HlSubBuilderAllocation, HlSubBuilderOrderHook, HlSubBuilderRouteConfig, HlSubBuilderSlot,
        HL_MAX_SUB_BUILDER_SLOTS, HL_SUB_BUILDER_SHARE_SCALE,
    },
    testnet_approval::HlTestnetBuilderApproval,
};
pub use crate::mcp::{
    registered_hl_terminal_tools, HlTerminalMcpConfig, HlTerminalMcpServer, HlTerminalOrderGate,
    HL_TERMINAL_TOOLS,
};
