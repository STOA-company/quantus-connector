//! Public crate-root re-exports for DigitalX, IBKR (read-only), and Saxo adapters.
//! Internal `adapters` modules remain strictly crate-private (`pub(crate)`).
pub use crate::adapters::{
    digitalx::{
        auth::{DigitalXAuthType, DigitalXCredentials},
        env::{digitalx_is_allowed_mock_origin, DIGITALX_PROD_BASE_URL},
        errors::{DigitalXErrorKind, DigitalXWireError},
        order::{
            DigitalXCancelOrderRequest, DigitalXCancelOutcome, DigitalXCancelSubmitOutcome,
            DigitalXNewOrderRequest, DigitalXOrderDispatchOutcome, DigitalXOrderError,
            DigitalXOrderSubmitOutcome, DigitalXWriteGuard, DigitalXWritePolicy,
        },
        order_client::DigitalXOrderClient,
        order_gate::{digitalx_cancel_fingerprint, digitalx_order_fingerprint},
        read::DigitalXReadClient,
        reconcile_eval::{evaluate_digitalx_reconcile, DigitalXReconcileReport},
        types::{
            digitalx_from_native_symbol, digitalx_is_valid_client_order_id,
            digitalx_to_native_symbol, DigitalXBalanceEntry, DigitalXBookLevel, DigitalXCandle,
            DigitalXCandleInterval, DigitalXConfig, DigitalXMarketPair, DigitalXMyTrade,
            DigitalXOrderBook, DigitalXOrderLookup, DigitalXOrderSnapshot, DigitalXOrderStatus,
            DigitalXOrderType, DigitalXPublicTrade, DigitalXStp, DigitalXTickTier, DigitalXTicker,
            DigitalXTimeInForce,
        },
    },
    ibkr::{
        client::IbkrOptionsClient,
        env::{
            ibkr_write_blocked, IBKR_GATEWAY_BASE_URL, IBKR_PROD_BASE_URL, IBKR_SANDBOX_BASE_URL,
        },
        tws_rules::{
            ibkr_apply_tws_status_update, ibkr_canonical_decimal, ibkr_classify_tws_notice,
            ibkr_normalize_tws_status, ibkr_validate_stock_order_terms, IbkrTwsNormalizedStatus,
            IbkrTwsNoticeClass, IbkrTwsOrderState, IbkrTwsOrderStatusKind, IbkrTwsStatusUpdate,
            IBKR_MAX_SAFE_INT_QTY,
        },
        types::{
            IbkrCalendarDate, IbkrHistoryBar, IbkrHistorySource, IbkrOptionContract,
            IbkrOptionError, IbkrOptionQuote, IbkrOptionRight, IbkrOptionsConfig,
            IbkrSessionHeaders, IbkrStrikes, IBKR_DEFAULT_SNAPSHOT_FIELDS,
            IBKR_DEFAULT_SNAPSHOT_RETRIES, IBKR_DEFAULT_SNAPSHOT_WAIT_MS, IBKR_FIELD_ASK,
            IBKR_FIELD_ASK_SIZE, IBKR_FIELD_AVAILABILITY, IBKR_FIELD_BID, IBKR_FIELD_BID_SIZE,
            IBKR_FIELD_DELTA, IBKR_FIELD_IV_PCT, IBKR_FIELD_LAST, IBKR_FIELD_OPEN_INTEREST,
            IBKR_FIELD_VOLUME, IBKR_MAX_SNAPSHOT_CONIDS, IBKR_MAX_SNAPSHOT_FIELDS,
        },
    },
    saxo::{
        env::{
            SAXO_LIVE_BASE_URL, SAXO_LIVE_TOKEN_URL, SAXO_SIM_BASE_URL, SAXO_SIM_TOKEN_URL,
            SAXO_UNVERIFIED_ASSUMPTIONS,
        },
        order::{
            SaxoAmendOrderRequest, SaxoCancelOrderRequest, SaxoCancelOutcome,
            SaxoCancelSubmitOutcome, SaxoNewOrderRequest, SaxoOrderDispatchOutcome, SaxoOrderError,
            SaxoOrderSubmitOutcome, SaxoWriteGuard, SaxoWritePolicy,
        },
        order_client::SaxoOrderClient,
        order_wire::{saxo_amend_fingerprint, saxo_cancel_fingerprint, saxo_order_fingerprint},
        read::SaxoReadClient,
        reject_codes::{
            saxo_classify_write_failure, SaxoRejectKind, SaxoWriteFailure,
            SAXO_DEFINITIVE_BUSINESS_REJECTS, SAXO_UNKNOWN_CODES,
        },
        types::{
            saxo_external_reference, SaxoAssetType, SaxoBalance, SaxoCapabilities, SaxoConfig,
            SaxoCredentials, SaxoDurationType, SaxoInstrument, SaxoMarket, SaxoOrderSnapshot,
            SaxoOrderStatus, SaxoOrderType, SaxoPosition, SaxoRules, SaxoTokenState,
            SAXO_CLOSED_ASSET_TYPES, SAXO_DEFAULT_MAX_PAGES, SAXO_DEFAULT_PAGE_SIZE,
            SAXO_EXTERNAL_REFERENCE_MAX, SAXO_HASHED_PREFIX,
        },
    },
};
