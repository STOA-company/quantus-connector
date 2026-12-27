//! Saxo OpenAPI definitive reject table.
use serde_json::Value;

/// Error codes explicitly listed in Saxo docs that do NOT prove "not accepted" (always Unknown).
pub const SAXO_UNKNOWN_CODES: [&str; 7] = [
    "OrderCommandPending",
    "OrderCommandTimeout",
    "CouldNotCompleteRequest",
    "OtherError",
    "BrokerOption",
    "AlreadyPendingCancelReplace",
    "TradeNotCompleted",
];

/// Definitive business rejection codes (excluding unknowns).
pub const SAXO_DEFINITIVE_BUSINESS_REJECTS: &[&str] = &[
    // POST /trade/v2/orders
    "ActiveFollowerCannotDoManualTrade",
    "AlgoOrderTimeBeforeExchangeOpen",
    "AmountBelowMinimumLotSize",
    "AmountCannotBeLessThanFilledAmount",
    "AmountNotInLotSize",
    "BlocksExistForOwnedContracts",
    "BreakoutUpPriceCannotBeLessThanDownPrice",
    "CashAmountLessThanMinInitialInvestmentAmount",
    "ClientCountrySanctioned",
    "ClientExposureLimitation",
    "ClientNotEnabledForExtendedTradingHours",
    "ClientOnReduceForcedExposureReductionViolation",
    "ClosingPositionNotAllowedForMultiDayExecutionOrder",
    "ClosingPositionNotAllowedOnJointExecutionModel",
    "ConditionDurationNotSupported",
    "ConditionOnWrongSideOfMarket",
    "ConditionPriceExceedsAggressiveTolerance",
    "ConditionTooFarFromMarket",
    "ContactExposureLimitation",
    "CrossCurrencyOrderOnMarginLendingAccountNotAllowed",
    "DealCaptureAllocationKeyNotCorrect",
    "DealCaptureInformationNotCorrect",
    "DurationNotSupported",
    "ExpirationDateInPast",
    "ExpirationDateRequired",
    "ExplicitCloseNotAllowedForIntradayNetting",
    "ExtendedHoursTradingCannotBeChanged",
    "ForceOpenNotAllowed",
    "ForcedExposureReductionViolation",
    "ForwardDateInPast",
    "ForwardDateRequired",
    "GtdOrderCannotBeLaterThanExpiry",
    "IllegalAccount",
    "IllegalAmount",
    "IllegalAssetType",
    "IllegalDate",
    "IllegalInstrumentId",
    "IllegalRequest",
    "IllegalStrike",
    "IncorrectValuationTypeAndNettingMethod",
    "InstrumentDisabledForTrading",
    "InstrumentForcedExposureReductionViolation",
    "InstrumentHasExpired",
    "InstrumentNotAllowed",
    "InstrumentNotSupportedForExtendedHours",
    "InsufficientCash",
    "InsufficientCash_CausedByOvernightAddOn",
    "InvalidAllocationKeyUsed",
    "InvalidModelState",
    "InvalidOrderRelation",
    "InvalidRequest",
    "InvalidUic",
    "InvalidValueDate",
    "LimitTooFarFromStop",
    "MarketClosed",
    "NotOwned",
    "NotPrimarySession",
    "NotSuitable",
    "NotTradableAtPresent",
    "OnWrongSideOfMarket",
    "OnlyLimitOrderAllowedForExtendedHours",
    "OnlySidedReductionAllowed",
    "OptionExerciseAfterCutoff",
    "OptionExerciseNotAllowedDueExDateOfUpcomingCorporateActionOnInstrument",
    "OrderExceedsMarketLimitUpDownTolerance",
    "OrderNotFound",
    "OrderNotPlaced",
    "OrderNotSupportedForAccountType",
    "OrderPriceOutsideLimit",
    "OrderRejectedByBroker",
    "OrderRelatedPositionIsClosed",
    "OrderRelatedPositionMissMatch",
    "OrderRequestAfterLastTradingDate",
    "OrderSizeGreaterThanMaximumAllowed",
    "OrderTypeNotSupported",
    "OrderValueToSmall",
    "OrderValueTooLarge",
    "PriceExceedsAggressiveTolerance",
    "PriceHasMoved",
    "PriceNotInTickSizeIncrements",
    "RelatedOrClosingOrderNotAllowedForIntradayNettingClients",
    "RelatedOrderNotAllowedForInstrument",
    "RelatedOrderNotAllowedForIpo",
    "RelatedOrderNotAllowedForShortLived",
    "RelatedOrderNotAllowedOnChildOrder",
    "RelatedOrderNotAllowedOnMultiLegPartialFilled",
    "RelatedOrderNotAllowedOnTrailingStopOrder",
    "RelatedPositionAlreadyHasImplicitClosingOrders",
    "RelatedPositionAlreadyHasRelatedOrderType",
    "RelatedPositionAlreadyHasRelatedOrders",
    "RelatedPositionNotFound",
    "RepeatTradeOnAutoQuote",
    "ReservedByShortContractOptions",
    "SellExceedsSettledExposure",
    "SellOrdersAlreadyExistForOwnedContracts",
    "ShortTradeDisabled",
    "ToOpenNotAllowedOnInstrument",
    "TooCloseToMarket",
    "TooCloseToOcoRelatedOrderPrice",
    "TooFarFromEntryOrder",
    "TooFarFromMarket",
    "TradingDisabled",
    "WouldComeTooCloseToAccountValueProtectionLimit",
    "WouldExceedAccountValueProtectionLimit",
    "WouldExceedMargin",
    "WouldExceedMarginCeiling",
    "WouldExceedMaxCreditLine",
    "WouldExceedMaxCreditLineLimit",
    "WouldExceedTradingLine",
    "WrongSideOfRelatedOrder",
    // PATCH /trade/v2/orders (excluding AlreadyPendingCancelReplace which is in UNKNOWN!)
    "ActiveFollowerCannotChangeOrderManually",
    "AmendmentsNotSupportedInBreakSession",
    "AmountChangeNotAllowedWhenAmountIsInAllocationUnitKey",
    "IllegalOrderTypeChange",
    "LimitOrderHigherStopOnSell",
    "LimitOrderLowerThenStopOnBuy",
    "OrderCannotBeChangedAtThisTime",
    "StopOrderLowerLimitOnSell",
    "TooLateToChangeOrder",
    // DELETE /trade/v2/orders/{orderIds}
    "ActiveFollowerCannotCancelOrderManually",
    "ClientCannotCancelStopOutOrder",
    "ClientCannotChangeAllocatedOrder",
    "OrderCannotBeCancelledAtThisTime",
    "TooLateToCancelOrder",
    // POST /trade/v2/orders/precheck
    "AllocationKeyDoesNotMatchAccount",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaxoRejectKind {
    Rejected,
    TokenExpired,
    RateLimited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaxoWriteFailure {
    Definitive {
        kind: SaxoRejectKind,
        code: String,
        reason: &'static str,
    },
    /// Outcome unknown — never resend without reconciling by `ExternalReference`.
    /// Preserves `observed_order_id` when Saxo returned an `OrderId` alongside `ErrorInfo`.
    Unknown {
        http_status: u16,
        observed_order_id: Option<String>,
        reason: String,
    },
}

/// Extracts the first `ErrorInfo.ErrorCode` from top-level body or `Orders[]` (DELETE reply).
pub(crate) fn extract_error_code(body: Option<&Value>) -> Option<String> {
    let obj = body?.as_object()?;
    let info = match obj.get("ErrorInfo") {
        Some(v) if !v.is_null() => Some(v),
        Some(_) | None => obj.get("Orders").and_then(Value::as_array).and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .find_map(|item| item.get("ErrorInfo").filter(|v| !v.is_null()))
        }),
    }?;
    if let Some(map) = info.as_object() {
        match map.get("ErrorCode").and_then(Value::as_str) {
            Some(code) => Some(code.to_owned()),
            None => Some("UnknownErrorInfo".to_owned()),
        }
    } else {
        None
    }
}

pub(crate) fn is_failed_reply(status: u16, body: Option<&Value>) -> bool {
    status >= 300
        || extract_error_code(body).is_some()
        || body
            .and_then(Value::as_object)
            .and_then(|o| o.get("PreCheckResult"))
            .and_then(Value::as_str)
            == Some("Error")
}

/// Classifies a failed Saxo order write reply.
pub fn saxo_classify_write_failure(status: u16, body: Option<&Value>) -> SaxoWriteFailure {
    let order_id = body
        .and_then(Value::as_object)
        .and_then(|o| o.get("OrderId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if status == 401 {
        return SaxoWriteFailure::Definitive {
            kind: SaxoRejectKind::TokenExpired,
            code: "HTTP401".to_owned(),
            reason: "token_expired",
        };
    }
    if status == 429 {
        return SaxoWriteFailure::Definitive {
            kind: SaxoRejectKind::RateLimited,
            code: "HTTP429".to_owned(),
            reason: "rate_limited",
        };
    }
    // Rule 1 & Rule 2: 5xx, 409 duplicate, 202 TradeNotCompleted, or OrderId next to ErrorInfo -> Unknown.
    if status >= 500 || status == 409 || status == 202 || order_id.is_some() {
        return SaxoWriteFailure::Unknown {
            http_status: status,
            observed_order_id: order_id,
            reason: format!("saxo_write_unknown_http_{status}"),
        };
    }
    if let Some(code) = extract_error_code(body) {
        if !SAXO_UNKNOWN_CODES.contains(&code.as_str())
            && SAXO_DEFINITIVE_BUSINESS_REJECTS.contains(&code.as_str())
        {
            return SaxoWriteFailure::Definitive {
                kind: SaxoRejectKind::Rejected,
                code,
                reason: "business_rejected",
            };
        }
    }
    SaxoWriteFailure::Unknown {
        http_status: status,
        observed_order_id: None,
        reason: format!("saxo_write_unknown_http_{status}"),
    }
}
