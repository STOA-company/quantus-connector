//! Public re-exports for the Bitget V2/V3 Spot & USDT Linear adapter.
pub use crate::adapters::bitget::{
    auth::BitgetCredentials,
    errors::{BitgetErrorKind, BitgetRateLimitInfo},
    order::{
        BitgetAccountSettingOutcome, BitgetAlgoDispatchOutcome, BitgetAlgoSubmitOutcome,
        BitgetAttachedExitRequest, BitgetCancelAlgoOrderRequest, BitgetCancelAlgoOutcome,
        BitgetCancelAlgoSubmitOutcome, BitgetCancelOrderRequest, BitgetCancelOutcome,
        BitgetCancelSubmitOutcome, BitgetNewOrderRequest, BitgetOrderDispatchOutcome,
        BitgetOrderError, BitgetOrderSubmitOutcome, BitgetSetLeverageRequest,
        BitgetSetMarginModeRequest,
    },
    order_client::BitgetOrderClient,
    order_fingerprint::{
        bitget_attached_exit_fingerprint, bitget_cancel_algo_fingerprint,
        bitget_cancel_fingerprint, bitget_leverage_fingerprint, bitget_margin_mode_fingerprint,
        bitget_order_fingerprint, bitget_protection_client_oid,
    },
    order_gate::BitgetWriteGuard,
    order_ledger_finish::bitget_ledger_record_unit,
    reconcile_eval::{bitget_evaluate_reconcile, BitgetReconcileInput},
    types::{
        bitget_floor_to_step, bitget_format_plain_decimal, bitget_is_valid_client_oid,
        bitget_unprotected_exit_delta, BitgetAccountMode, BitgetAlgoOrderSnapshot,
        BitgetExchangeOrderState, BitgetExitKind, BitgetFundingRate, BitgetHoldSide,
        BitgetLeverageSnapshot, BitgetMarginMode, BitgetMarketRule, BitgetMyTradesQuery,
        BitgetOrderLookup, BitgetOrderStatusSnapshot, BitgetOrderUnit, BitgetPlanType,
        BitgetPositionSide, BitgetPositionSnapshot, BitgetReconcileTarget, BitgetTradeFill,
    },
    uta_equity::bitget_uta_isolated_equity_delta,
    BitgetConfig, DEFAULT_BITGET_MAX_PAGES,
};
