//! Public crate-root re-exports keeping internal adapter modules private.
pub use crate::adapters::cex_attribution::{
    load_binance_broker_id, load_bitget_channel_api_code, load_bybit_referer_code, BinanceBrokerId,
    BitgetChannelApiCode, BybitRefererCode, BINANCE_BROKER_ID_ENV, BITGET_CHANNEL_API_CODE_ENV,
    BYBIT_REFERER_HEADER_ENV,
};
pub use crate::adapters::okx::okx_builder_tag::{load_okx_builder_tag, OKX_AI_BUILDER_TAG_ENV};
pub use crate::adapters::{
    binance::{
        auth::BinanceCredentials,
        env::{
            binance_validate_mock_origin, BinanceEnv, DEFAULT_BINANCE_MAX_PAGES,
            DEFAULT_BINANCE_RECV_WINDOW_MS, MAX_BINANCE_RECV_WINDOW_MS,
        },
        errors::BinanceErrorKind,
        order::{
            BinanceAttachedExitRequest, BinanceCancelAlgoOrderRequest, BinanceCancelOrderRequest,
            BinanceNewOrderRequest, BinanceOrderSize,
        },
        order_client::BinanceOrderClient,
        order_fingerprint::{
            binance_attached_exit_fingerprint, binance_cancel_algo_fingerprint,
            binance_cancel_fingerprint, binance_order_fingerprint,
            binance_protection_client_algo_id,
        },
        order_gate::BinanceWriteGuard,
        order_outcomes::{
            BinanceAlgoDispatchOutcome, BinanceAlgoSubmitOutcome, BinanceCancelAlgoOutcome,
            BinanceCancelAlgoSubmitOutcome, BinanceCancelOutcome, BinanceCancelSubmitOutcome,
            BinanceOrderDispatchOutcome, BinanceOrderError, BinanceOrderSubmitOutcome,
        },
        read_types::{
            BinanceAlgoExitKind, BinanceAlgoOrderSnapshot, BinanceExchangeOrderState,
            BinanceMyTradesQuery, BinanceOrderLookup, BinanceOrderStatusSnapshot,
            BinanceReconcileTarget, BinanceTradeFill, BinanceWorkingType,
        },
        types::{
            binance_is_valid_client_id, BinanceExchangeRule, BinanceFundingRate, BinanceMarginType,
            BinanceOrderBookLevel, BinanceOrderBookSnapshot, BinancePositionDirection,
            BinancePositionSide, BinancePositionSnapshot,
        },
        BinanceConfig,
    },
    bybit::{
        auth::{BybitCredentials, DEFAULT_BYBIT_RECV_WINDOW},
        errors::BybitErrorKind,
        order::{
            BybitCancelOrderRequest, BybitCancelOutcome, BybitCancelSubmitOutcome,
            BybitNewOrderRequest, BybitOrderDispatchOutcome, BybitOrderError,
            BybitOrderSubmitOutcome,
        },
        order_client::BybitOrderClient,
        order_fingerprint::{bybit_cancel_fingerprint, bybit_order_fingerprint},
        order_gate::BybitWriteGuard,
        types::{
            BybitAccountConfig, BybitExchangeOrderState, BybitExposureOrder, BybitExposurePosition,
            BybitFundingRate, BybitMarginMode, BybitMarketUnit, BybitOrderLookup,
            BybitOrderStatusSnapshot, BybitOtherAccountExposure, BybitPositionSide,
            BybitPositionSnapshot, BybitReconcileTarget,
        },
        BybitConfig, DEFAULT_BYBIT_MAX_PAGES,
    },
    dbfi::{
        env::{DbfiEnv, DbfiKrVenue, DbfiUsVenue, DBFI_PROD_BASE_URL, DEFAULT_DBFI_MAX_PAGES},
        errors::{DbfiOrderError, DBFI_RSP_SUCCESS},
        order::{
            DbfiCancelDispatchOutcome, DbfiCancelOrderRequest, DbfiCancelSubmitOutcome,
            DbfiNewOrderRequest, DbfiOrderDispatchOutcome, DbfiOrderReceipt,
            DbfiOrderSubmitOutcome,
        },
        order_client::DbfiOrderClient,
        order_fingerprint::{dbfi_cancel_fingerprint, dbfi_order_fingerprint},
        order_gate::DbfiWriteGuard,
        types::{
            DbfiConfig, DbfiExecutionFilter, DbfiHistoryQuery, DbfiOrderBookLevel,
            DbfiOrderBookSnapshot, DbfiOrderLifecycleStatus, DbfiOrderRow, DbfiOrderType,
            DbfiOrderableQuery, DbfiOrderableSnapshot, DbfiOrdersSnapshot, DbfiPosition,
            DbfiPositionsSnapshot, DbfiReconcileTarget,
        },
    },
    grvt::{
        builder_terminal::{
            grvt_build_terminal_authorize_payload, grvt_build_terminal_authorize_preview,
            grvt_verify_terminal_authorize_payload, GrvtBuilderAuthorizeRequest,
            GrvtBuilderMarketKind, GrvtBuilderTerminalOptIn, GrvtVerifiedBuilderAuthorize,
            GRVT_BUILDER_ENV_ACCOUNT_ID, GRVT_BUILDER_ENV_FEE_TENTHS_BPS,
            GRVT_PERP_MAX_FEE_TENTHS_BP, GRVT_SPOT_MAX_FEE_TENTHS_BP,
        },
        builder_terminal_settlement::{
            summarize_grvt_daily_settlement, GrvtDailySettlementSummary, GrvtFillFeeRecord,
        },
        connect::GrvtConnectService,
        connect_state::{
            GrvtAuthorizeRequest, GrvtAuthorizeResponse, GrvtLoginChallengeRequest,
            GrvtLoginChallengeResponse, GrvtWalletLoginRequest, GrvtWalletLoginResponse,
        },
        connect_types::{
            GrvtConnectConfig, GrvtConnectError, GrvtLinkIdentity, GrvtLinkRecord, GrvtLinkStatus,
            GrvtLinkStoreError, GrvtLinkStorePort, GrvtLinkSummary, GrvtSecretCipherPort,
            GRVT_CONNECT_STATE_TTL_SECS, GRVT_DEFAULT_SIGNER_AUTH_SECS,
            GRVT_DEFAULT_WALLET_LOGIN_SECS, GRVT_LINK_RENEW_NOTICE_SECS,
        },
        eip712_hash::grvt_eip712_digest,
        env::{
            grvt_is_valid_address, grvt_is_valid_sub_account_id, grvt_normalize_address, GrvtEnv,
            DEFAULT_GRVT_MARKET_SLIPPAGE_BPS, MAX_GRVT_MARKET_SLIPPAGE_BPS,
        },
        errors::{
            grvt_classify_error, grvt_parse_retry_after_secs, GrvtApiError, GrvtErrorKind,
            GrvtOrderStatus, GrvtRejectReason, GRVT_RATE_LIMIT_DEFAULT_WAIT_SECS,
            GRVT_RATE_LIMIT_MAX_WAIT_SECS,
        },
        http::{
            grvt_validate_origin_host, grvt_validate_path, GrvtEndpointKind, GrvtEndpointOverrides,
            GrvtHttpError, GRVT_EDGE_PATHS, GRVT_FORBIDDEN_PATH_WORDS, GRVT_MARKET_DATA_PATHS,
            GRVT_TRADES_PATHS,
        },
        k256_signer::{
            grvt_address_from_private_key, GrvtK256Eip712Signer, GrvtK256SignerConfig,
            GrvtSignerKeyStorePort, InMemoryGrvtSignerKeyStore,
        },
        order::{
            GrvtAttachedOrderReceipt, GrvtAttachedTpSl, GrvtCancelOrderRequest, GrvtCancelOutcome,
            GrvtCancelSubmitOutcome, GrvtNewOrderRequest, GrvtOrderClientConfig,
            GrvtOrderDispatchOutcome, GrvtOrderError, GrvtOrderKind, GrvtOrderSubmitOutcome,
            GrvtTimeInForce,
        },
        order_client::{GrvtOrderClient, GrvtOrderPorts},
        order_fingerprint::{
            grvt_cancel_fingerprint, grvt_order_fingerprint, grvt_protected_market_bound,
        },
        order_gate::GrvtWriteGuard,
        read::{
            GrvtInstrumentSpec, GrvtMarginMode, GrvtOrderLookup, GrvtOrderStatusSnapshot,
            GrvtPerpPosition, GrvtPerpState, GrvtPositionSide,
        },
        reconcile::GrvtReconcileTarget,
        signing::{
            grvt_client_order_id, grvt_price_int, grvt_require_zero_builder_fee, grvt_scaled_int,
            grvt_split_signature_hex, GrvtEip712Domain, GrvtEip712Field, GrvtEip712PrimaryType,
            GrvtEip712SignerPort, GrvtEip712TypedData, GrvtSignError, GrvtSignatureVrs,
            GrvtSignedDigest, GRVT_BUILDER_FEE_STR, GRVT_BUILDER_FEE_UINT32, GRVT_DOMAIN_NAME,
            GRVT_DOMAIN_VERSION, GRVT_PERMISSION_TRADE, GRVT_PRICE_MULTIPLIER, GRVT_ZERO_ADDRESS,
            SIGNATURE_MAX_SECS, WALLET_LOGIN_MAX_SECS,
        },
        signing_typed::{
            grvt_add_signer_typed_data, grvt_order_typed_data, grvt_wallet_login_typed_data,
            GrvtOrderLegSignInput, GrvtOrderSignInput,
        },
        GrvtConfig, DEFAULT_GRVT_MAX_PAGES,
    },
    kb::{
        env::{KbEnv, KbUsVenue, DEFAULT_KB_MAX_PAGES, KB_PROD_BASE_URL, MAX_KB_PAGES},
        errors::KB_US_INTEGRATED_MARGIN_UNSUPPORTED,
        types::{
            KbConfig, KbCredentials, KbOrderLifecycleStatus, KbOrderRow, KbOrdersSnapshot,
            KbPosition, KbPositionsSnapshot, KB_KR_SELLABLE_ROW_KEY, KB_US_ROW_KEY,
        },
    },
    kis::{
        cancel::{KisCancelReceipt, KisCancelRequest, KisOpenOrderRef},
        daily_orders::{KisDailyOrderQuery, KisDailyOrderReconcileReport, KisDailyOrderRow},
        kr_holdings::{KisKrHolding, KisKrHoldingsSnapshot},
        mock_token::{issue_kis_mock_token, KisMockToken, KisMockTokenError},
        order_gate::{
            kis_cancel_fingerprint, kis_order_fingerprint, KisWriteError, KisWriteGuard,
            KisWriteOutcome,
        },
        orders::{KisOrderClient, KisOrderReceipt, KisOrderRequest},
        quote::KisKrQuoteSnapshot,
        us_balance::{KisUsCashSnapshot, KisUsHolding, KisUsHoldingsSnapshot},
        us_ledger::{KisUsLedgerWindow, KisUsOpenOrdersSnapshot, KisUsOrderLookup, KisUsOrderRow},
        KisAccount, KisAckStatus, KisConfig, KisCredentials, KisHaltStatus, KisOrderStatus,
        KisOrderType, KisUsVenue, KIS_MAX_PAGES,
    },
    kiwoom::{
        auth::{
            issue_kiwoom_token, verify_kiwoom_account, KiwoomIssuedToken, KiwoomTokenIssueRequest,
            KIWOOM_OAUTH_TOKEN_PATH, KIWOOM_TOKEN_EXPIRY_MARGIN_SECS,
        },
        env::{
            KiwoomEnv, KiwoomUsVenue, KIWOOM_MAX_PAGES, KIWOOM_MOCK_BASE_URL, KIWOOM_PROD_BASE_URL,
        },
        errors::{KiwoomOrderError, KIWOOM_UNEXPECTED_ERROR_CODE},
        order::{
            KiwoomCancelDispatchOutcome, KiwoomCancelOrderRequest, KiwoomCancelSubmitOutcome,
            KiwoomNewOrderRequest, KiwoomOrderDispatchOutcome, KiwoomOrderReceipt,
            KiwoomOrderSubmitOutcome,
        },
        order_client::KiwoomOrderClient,
        order_fingerprint::{kiwoom_cancel_fingerprint, kiwoom_order_fingerprint},
        order_gate::KiwoomWriteGuard,
        types::{
            KiwoomConfig, KiwoomCredentials, KiwoomOpenOrdersSnapshot, KiwoomOrderLifecycleStatus,
            KiwoomOrderLookup, KiwoomOrderRow, KiwoomOrderType, KiwoomPosition,
            KiwoomPositionQueryType, KiwoomPositionsSnapshot, KiwoomQuoteSnapshot,
            KiwoomReconcileTarget, KiwoomTradingStatus, KiwoomWriteProfile,
        },
    },
    ls::{
        env::{LsEnv, LsUsVenue, LS_MAX_PAGES, LS_PROD_BASE_URL},
        errors::LsOrderError,
        order::{
            LsCancelDispatchOutcome, LsCancelOrderRequest, LsCancelSubmitOutcome,
            LsNewOrderRequest, LsOrderDispatchOutcome, LsOrderReceipt, LsOrderSubmitOutcome,
        },
        order_client::LsOrderClient,
        order_fingerprint::{ls_cancel_fingerprint, ls_order_fingerprint},
        order_gate::LsWriteGuard,
        parse::canonical_ls_order_id,
        types::{
            LsAccountVerification, LsConfig, LsOrderLifecycleStatus, LsOrderRow, LsOrderType,
            LsOrdersQuery, LsOrdersSnapshot, LsPosition, LsPositionsSnapshot, LsQuoteSnapshot,
            LsReconcileTarget, LsRulesSnapshot,
        },
    },
    meritz::{
        auth::{MeritzCredentials, MERITZ_TOKEN_EXPIRY_MARGIN_SECS},
        env::{MeritzEnv, MeritzUsVenue, MERITZ_MAX_PAGES, MERITZ_PROD_BASE_URL},
        errors::{
            meritz_sanitize_code, MERITZ_DATA_SUCCESS_PATHS, MERITZ_GATEWAY_REFUSALS,
            MERITZ_RATE_LIMIT_CODE, MERITZ_SERVER_ERROR_CODE, MERITZ_SUCCESS_CODES,
            MERITZ_TOKEN_REFUSALS,
        },
        token::{
            issue_meritz_token, MeritzIssuedToken, MeritzTokenIssueRequest, MERITZ_OAUTH_TOKEN_PATH,
        },
        types::{
            MeritzConfig, MeritzOrderLifecycleStatus, MeritzOrderLookup, MeritzOrderRow,
            MeritzOrderType, MeritzOrdersSnapshot, MeritzPosition, MeritzPositionsSnapshot,
            MeritzQuoteSnapshot, MeritzTradingStatus,
        },
    },
    nh::{
        auth::{
            issue_nh_token, NhCredentials, NhIssuedToken, NhTokenIssueRequest, NH_OAUTH_TOKEN_PATH,
            NH_TOKEN_EXPIRY_MARGIN_SECS,
        },
        env::{
            nh_validate_mock_origin, NhBrand, NhEnv, NhKrVenue, NH_API_BASE_URL,
            NH_MAX_BALANCE_PAGES, NH_MOCK_ACCT_TYPE, NH_MOCK_BASE_URL, NH_N2_API_BASE_URL,
            NH_N2_MOCK_BASE_URL,
        },
        errors::{
            NhOrderError, NH_CONTINUATION_CODES, NH_DEFINITE_REJECT_CODES, NH_INVALID_TOKEN_CODE,
            NH_SUCCESS_CODES,
        },
        order::{
            NhCancelDispatchOutcome, NhCancelOrderRequest, NhCancelSubmitOutcome,
            NhNewOrderRequest, NhOrderDispatchOutcome, NhOrderReceipt, NhOrderSubmitOutcome,
        },
        order_client::NhOrderClient,
        order_fingerprint::{nh_cancel_fingerprint, nh_order_fingerprint},
        order_gate::NhWriteGuard,
        read_orders_parse::{nh_us_cancel_closed, NhUsCancelEvidence},
        types::{
            NhCancelReconcileTarget, NhConfig, NhOrderLifecycleStatus, NhOrderRow,
            NhOrdersSnapshot, NhPosition, NhPositionsSnapshot, NhQuoteSnapshot, NhReconcileTarget,
        },
    },
    okx::{
        OkxAccountConfig, OkxAccountLevel, OkxConfig, OkxSpotTdMode, DEFAULT_OKX_MAX_PAGES,
        DEFAULT_OKX_SPOT_CONFIG_MAX_AGE_SECS,
    },
    okx_auth::{OkxApiKeyCredentials, OkxAuthProfile, OkxBrokerCode, OkxOAuthCredentials},
    okx_oauth::{
        LeaseDecision, OAuthAccessDecision, OAuthConnectionMeta, OAuthConnectionRecord,
        OAuthConnectionState, OAuthHealthSummary, OAuthStateBinding, OAuthStoreError,
        OAuthTokenPair, OkxOAuthConfig, OkxOAuthError, OkxOAuthStorePort, StateConsumeDecision,
        DEFAULT_OKX_OAUTH_TOKEN_PATH, OKX_OAUTH_ACCESS_TTL_SECS, OKX_OAUTH_REFRESH_TTL_SECS,
    },
    okx_oauth_client::OkxOAuthManager,
    okx_order::{
        OkxAttachAlgoOrder, OkxCancelOrderRequest, OkxCancelOutcome, OkxCancelSubmitOutcome,
        OkxNewOrderRequest, OkxOrderDispatchOutcome, OkxOrderError, OkxOrderMarketSpec,
        OkxOrderRowOutcome, OkxOrderSubmitOutcome, OkxOrderType, OkxPosSide, OkxPreparedOrderWire,
        OkxSpotTgtCcy, OkxSwapMarginMode,
    },
    okx_order_client::OkxOrderClient,
    okx_order_fingerprint::{
        okx_batch_fingerprint, okx_batch_row_cl_ord_id, okx_cancel_fingerprint,
        okx_order_fingerprint,
    },
    okx_order_gate::OkxWriteGuard,
    okx_order_oauth::{OkxOAuthOrderBinding, OkxOAuthOrderGate},
    okx_order_rwa::OkxRwaOrderSpec,
    okx_reconcile::{
        OkxExchangeOrderState, OkxOrderLookup, OkxOrderStatusSnapshot, OkxReconcileTarget,
    },
    toss::{
        env::{
            toss_is_valid_kr_symbol, toss_is_valid_us_symbol, toss_validate_account_seq, TossEnv,
        },
        errors::{classify_toss_write_http_error, toss_sanitize_error_code, TossWriteHttpError},
        http::TossCredentials,
        order::{
            TossCancelOrderRequest, TossCancelOutcome, TossCancelSubmitOutcome,
            TossNewOrderRequest, TossOrderDispatchOutcome, TossOrderError, TossOrderKind,
            TossOrderSubmitOutcome, TossTimeInForce,
        },
        order_client::TossOrderClient,
        order_fingerprint::{toss_cancel_fingerprint, toss_order_fingerprint},
        order_gate::TossWriteGuard,
        session::in_toss_us_fractional_session,
        types::{
            parse_toss_order_status, TossFundingSnapshot, TossOrderSnapshot, TossOrderStatus,
            TossPositionSnapshot, TossReconcileTarget,
        },
        TossConfig,
    },
};
pub use crate::broker_config::BrokerConfig;
pub use crate::cancel_ledger::{
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, CancelLinkState,
    MarkCancelSentRequest, DEFAULT_CANCEL_LEASE_SECS, MAX_CANCEL_LEASE_SECS, MIN_CANCEL_LEASE_SECS,
};
pub use crate::core::{
    AssetBalance, AssetClass, AvailableBalanceSemantics, BalanceSnapshot, ConfirmedIntent,
    ConnectorError, Instrument, Market, Mode, Product, Quote, ReadOnly, Scope, Venue, WriteCapable,
    WritePermit,
};
pub use crate::mcp::{
    grvt_terminal_tools, CapabilitiesSnapshot, GrvtTerminalMcpServer, GrvtTerminalOrderGate,
    MarketProductCapability, McpPolicyError, McpPolicyPort, McpPolicySnapshot, McpPromptArgument,
    McpPromptDescriptor, McpReadMode, McpRpcError, McpServer, McpToolAnnotations,
    McpToolDescriptor, StaticMcpPolicy, UnsupportedOperation, VenueCapabilities,
    FORBIDDEN_ARGUMENT_KEYS, GRVT_ALLOW_REAL_ORDERS_ENV, JSONRPC_VERSION, MCP_PROTOCOL_VERSION,
};
pub use crate::order::{
    ApprovalRecord, AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError,
    LedgerRecord, LedgerState, OrderLedgerPort, OrderRequest, OrderSide, OrderType,
    OrderWireRequest, OrderWireResponse, PayloadFingerprint, PolicySnapshot, TimeInForce,
};
pub use crate::order_gate::{
    OrderGate, OrderGateConfig, OrderGateError, PayloadConflict, SubmitOutcome,
};
pub use crate::page::{collect_pages, CollectedPages, Page};
pub use crate::reconcile::{
    OrderReconciler, ReconcileConfig, ReconcileSnapshot, ReconcileStatus, ReconcileTarget,
    ReconcileWireEvent, ReconcileWirePage, RecordedCancel, RecordedFill,
};
pub use crate::rwa::{
    RwaInstrumentKey, RwaInstrumentSnapshot, RwaOrderValidationRequest, RwaRegistry, RwaRejection,
    RwaTradingState, RwaValidatedOrder,
};
