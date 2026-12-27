//! Allowlisted GRVT order reject/cancel reasons.
//!
//! Any wire string outside the documented allowlist is normalized to `Unrecognized`.

/// Allowlisted GRVT reject/cancel reasons; unknown wire values normalize to `Unrecognized`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtRejectReason {
    Unspecified,
    ClientCancel,
    ClientBulkCancel,
    ClientSessionEnd,
    MarketCancel,
    IocCancel,
    AonCancel,
    FokCancel,
    Expired,
    FailPostOnly,
    FailReduceOnly,
    MmProtection,
    SelfTradeProtection,
    SelfMatchedSubaccount,
    OverlappingClientOrderId,
    BelowMargin,
    Liquidation,
    InstrumentInvalid,
    InstrumentDeactivated,
    SystemFailover,
    Unauthorised,
    SessionKeyExpired,
    SubAccountNotFound,
    NoTradePermission,
    UnsupportedTimeInForce,
    MultiLeggedOrder,
    ExceedMaxPositionSize,
    ExceedMaxSignatureExpiration,
    MarketOrderWithLimitPrice,
    ClientCancelOnDisconnectTriggered,
    OcoCounterPartTriggered,
    ReduceOnlyLimit,
    ClientReplace,
    DeriskMustBeIoc,
    DeriskMustBeReduceOnly,
    DeriskNotSupported,
    InvalidOrderType,
    CurrencyNotDefined,
    InvalidChainId,
    BuilderOrderFeeExceed,
    BuilderOrderFeeNegative,
    BuilderOrderBuilderNotAuthorized,
    BuilderOrderBuilderNotExist,
    TradePriceWorseThanBankruptcyPrice,
    TooManyMakerOrders,
    ReduceOnlyNotSupportedForSpotOrder,
    TpslNotSupportedForSpotOrder,
    SpotOrderNotSupported,
    InsufficientBalance,
    SpotTradingBlockedDuringSocializedLoss,
    BelowMarginWithPenaltyDeviation,
    CorporateAction,
    NotQualifiedMaker,
    PrivateQuoteRequiresRfq,
    StablePerpRequiresPriceBound,
    UnsupportedTriggerBy,
    RfqNotFound,
    RestingOrderWouldCross,
    SessionClosed,
    Unrecognized,
}

const REJECT_REASON_TABLE: &[(&str, GrvtRejectReason)] = &[
    ("UNSPECIFIED", GrvtRejectReason::Unspecified),
    ("CLIENT_CANCEL", GrvtRejectReason::ClientCancel),
    ("CLIENT_BULK_CANCEL", GrvtRejectReason::ClientBulkCancel),
    ("CLIENT_SESSION_END", GrvtRejectReason::ClientSessionEnd),
    ("MARKET_CANCEL", GrvtRejectReason::MarketCancel),
    ("IOC_CANCEL", GrvtRejectReason::IocCancel),
    ("AON_CANCEL", GrvtRejectReason::AonCancel),
    ("FOK_CANCEL", GrvtRejectReason::FokCancel),
    ("EXPIRED", GrvtRejectReason::Expired),
    ("FAIL_POST_ONLY", GrvtRejectReason::FailPostOnly),
    ("FAIL_REDUCE_ONLY", GrvtRejectReason::FailReduceOnly),
    ("MM_PROTECTION", GrvtRejectReason::MmProtection),
    (
        "SELF_TRADE_PROTECTION",
        GrvtRejectReason::SelfTradeProtection,
    ),
    (
        "SELF_MATCHED_SUBACCOUNT",
        GrvtRejectReason::SelfMatchedSubaccount,
    ),
    (
        "OVERLAPPING_CLIENT_ORDER_ID",
        GrvtRejectReason::OverlappingClientOrderId,
    ),
    ("BELOW_MARGIN", GrvtRejectReason::BelowMargin),
    ("LIQUIDATION", GrvtRejectReason::Liquidation),
    ("INSTRUMENT_INVALID", GrvtRejectReason::InstrumentInvalid),
    (
        "INSTRUMENT_DEACTIVATED",
        GrvtRejectReason::InstrumentDeactivated,
    ),
    ("SYSTEM_FAILOVER", GrvtRejectReason::SystemFailover),
    ("UNAUTHORISED", GrvtRejectReason::Unauthorised),
    ("SESSION_KEY_EXPIRED", GrvtRejectReason::SessionKeyExpired),
    (
        "SUB_ACCOUNT_NOT_FOUND",
        GrvtRejectReason::SubAccountNotFound,
    ),
    ("NO_TRADE_PERMISSION", GrvtRejectReason::NoTradePermission),
    (
        "UNSUPPORTED_TIME_IN_FORCE",
        GrvtRejectReason::UnsupportedTimeInForce,
    ),
    ("MULTI_LEGGED_ORDER", GrvtRejectReason::MultiLeggedOrder),
    (
        "EXCEED_MAX_POSITION_SIZE",
        GrvtRejectReason::ExceedMaxPositionSize,
    ),
    (
        "EXCEED_MAX_SIGNATURE_EXPIRATION",
        GrvtRejectReason::ExceedMaxSignatureExpiration,
    ),
    (
        "MARKET_ORDER_WITH_LIMIT_PRICE",
        GrvtRejectReason::MarketOrderWithLimitPrice,
    ),
    (
        "CLIENT_CANCEL_ON_DISCONNECT_TRIGGERED",
        GrvtRejectReason::ClientCancelOnDisconnectTriggered,
    ),
    (
        "OCO_COUNTER_PART_TRIGGERED",
        GrvtRejectReason::OcoCounterPartTriggered,
    ),
    ("REDUCE_ONLY_LIMIT", GrvtRejectReason::ReduceOnlyLimit),
    ("CLIENT_REPLACE", GrvtRejectReason::ClientReplace),
    ("DERISK_MUST_BE_IOC", GrvtRejectReason::DeriskMustBeIoc),
    (
        "DERISK_MUST_BE_REDUCE_ONLY",
        GrvtRejectReason::DeriskMustBeReduceOnly,
    ),
    ("DERISK_NOT_SUPPORTED", GrvtRejectReason::DeriskNotSupported),
    ("INVALID_ORDER_TYPE", GrvtRejectReason::InvalidOrderType),
    ("CURRENCY_NOT_DEFINED", GrvtRejectReason::CurrencyNotDefined),
    ("INVALID_CHAIN_ID", GrvtRejectReason::InvalidChainId),
    (
        "BUILDER_ORDER_FEE_EXCEED",
        GrvtRejectReason::BuilderOrderFeeExceed,
    ),
    (
        "BUILDER_ORDER_FEE_NEGATIVE",
        GrvtRejectReason::BuilderOrderFeeNegative,
    ),
    (
        "BUILDER_ORDER_BUILDER_NOT_AUTHORIZED",
        GrvtRejectReason::BuilderOrderBuilderNotAuthorized,
    ),
    (
        "BUILDER_ORDER_BUILDER_NOT_EXIST",
        GrvtRejectReason::BuilderOrderBuilderNotExist,
    ),
    (
        "TRADE_PRICE_WORSE_THAN_BANKRUPTCY_PRICE",
        GrvtRejectReason::TradePriceWorseThanBankruptcyPrice,
    ),
    (
        "TOO_MANY_MAKER_ORDERS",
        GrvtRejectReason::TooManyMakerOrders,
    ),
    (
        "REDUCE_ONLY_NOT_SUPPORTED_FOR_SPOT_ORDER",
        GrvtRejectReason::ReduceOnlyNotSupportedForSpotOrder,
    ),
    (
        "TPSL_NOT_SUPPORTED_FOR_SPOT_ORDER",
        GrvtRejectReason::TpslNotSupportedForSpotOrder,
    ),
    (
        "SPOT_ORDER_NOT_SUPPORTED",
        GrvtRejectReason::SpotOrderNotSupported,
    ),
    (
        "INSUFFICIENT_BALANCE",
        GrvtRejectReason::InsufficientBalance,
    ),
    (
        "SPOT_TRADING_BLOCKED_DURING_SOCIALIZED_LOSS",
        GrvtRejectReason::SpotTradingBlockedDuringSocializedLoss,
    ),
    (
        "BELOW_MARGIN_WITH_PENALTY_DEVIATION",
        GrvtRejectReason::BelowMarginWithPenaltyDeviation,
    ),
    ("CORPORATE_ACTION", GrvtRejectReason::CorporateAction),
    ("NOT_QUALIFIED_MAKER", GrvtRejectReason::NotQualifiedMaker),
    (
        "PRIVATE_QUOTE_REQUIRES_RFQ",
        GrvtRejectReason::PrivateQuoteRequiresRfq,
    ),
    (
        "STABLE_PERP_REQUIRES_PRICE_BOUND",
        GrvtRejectReason::StablePerpRequiresPriceBound,
    ),
    (
        "UNSUPPORTED_TRIGGER_BY",
        GrvtRejectReason::UnsupportedTriggerBy,
    ),
    ("RFQ_NOT_FOUND", GrvtRejectReason::RfqNotFound),
    (
        "RESTING_ORDER_WOULD_CROSS",
        GrvtRejectReason::RestingOrderWouldCross,
    ),
    ("SESSION_CLOSED", GrvtRejectReason::SessionClosed),
];

impl GrvtRejectReason {
    /// Parses a wire reject reason against the exact GRVT allowlist; empty/`None` returns `None`.
    pub fn parse_allowlisted(raw: Option<&str>) -> Option<Self> {
        let text = raw.filter(|s| !s.is_empty())?;
        for &(wire, variant) in REJECT_REASON_TABLE {
            if wire == text {
                return Some(variant);
            }
        }
        Some(Self::Unrecognized)
    }

    pub const fn is_inconclusive_unknown(self) -> bool {
        matches!(self, Self::OverlappingClientOrderId)
    }

    pub const fn is_funds_related(self) -> bool {
        matches!(
            self,
            Self::BelowMargin
                | Self::InsufficientBalance
                | Self::BelowMarginWithPenaltyDeviation
                | Self::ExceedMaxPositionSize
        )
    }

    pub fn as_str(self) -> &'static str {
        for &(wire, variant) in REJECT_REASON_TABLE {
            if variant == self {
                return wire;
            }
        }
        "UNRECOGNIZED"
    }
}
