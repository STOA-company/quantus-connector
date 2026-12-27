//! Public re-exports for the Korean KRW spot CEX trio (Upbit, Bithumb, Korbit).
//!
//! Keeps `adapters` strictly crate-private while exposing guarded read/write clients and pure
//! domain helpers.
pub use crate::adapters::{
    bithumb::{
        auth::build_bithumb_jwt, bithumb_krw_tick_ladder, order_client::BithumbOrderClient,
        read::BithumbReadClient, BithumbConfig, BITHUMB_KRW_AMOUNT_STEP, BITHUMB_KRW_MIN_NOTIONAL,
        BITHUMB_KRW_TICK_LADDER_TIERS, BITHUMB_OFFICIAL_HOST,
    },
    korbit::{
        auth::sign_korbit_params, order_client::KorbitOrderClient, read::KorbitReadClient,
        KorbitConfig, KORBIT_DEFAULT_KRW_MIN_NOTIONAL, KORBIT_OFFICIAL_HOST,
    },
    krw_common::{
        auth::{
            encode_jwt, format_iso_utc_from_ms, format_naive_kst_from_ms, hmac_sha256_hex,
            parse_iso_to_unix_ms, sha512_hex, url_encode_params, JwtAlg, KrwCredentials,
        },
        env::{is_allowed_krw_mock_origin, is_approved_krw_external_read_origin},
        errors::{KrwErrorKind, KrwWireError},
        idempotency::{
            is_valid_bithumb_client_order_id, is_valid_exchange_order_id,
            is_valid_korbit_client_order_id, is_valid_upbit_identifier,
            parse_canonical_spot_symbol, parse_korbit_native_symbol, parse_krw_v1_native_symbol,
            validate_client_order_id, ParsedSpotSymbol,
        },
        json::{parse_strict_krw_json, parse_wire_decimal, KrwJson},
        order::{
            KrwCancelOrderRequest, KrwCancelOutcome, KrwCancelSubmitOutcome, KrwCandleWindow,
            KrwMyTrade, KrwNewOrderRequest, KrwOrderDispatchOutcome, KrwOrderError, KrwOrderLookup,
            KrwOrderSnapshot, KrwOrderSubmitOutcome, KrwReconcileTarget, KrwTimeframe,
            KRW_COIN_LIMIT_ONLY_REASON,
        },
        order_gate::{
            krw_cancel_fingerprint, krw_order_fingerprint, KrwPolicySnapshot, KrwWriteGuard,
            KrwWritePermit,
        },
        tick::{
            is_step_aligned, unpublished_krw_limit_qty_step, AmountStepScope, KrwMarket,
            KrwPublicRules, KrwTickLadder, TickLadderError, TickLadderValidationError, TickTier,
            KRW_LIMIT_QTY_STEP_UNPUBLISHED,
        },
        KrwBalanceSnapshot, KrwCandle, KrwObserved, KrwOrderBook, KrwOrderBookEntry,
        KrwPublicTrade, KrwQuote, KrwScope, KrwVenue, KRW_MARKETS_TTL_SECS,
    },
    upbit::{
        auth::build_upbit_jwt,
        order_client::UpbitOrderClient,
        order_list::UpbitListQuery,
        preview::{preview_upbit_limit, upbit_client_order_id, UpbitPreview},
        read::UpbitReadClient,
        read_helpers::UpbitAccount,
        upbit_krw_tick_ladder, UpbitConfig, UPBIT_KRW_MIN_NOTIONAL, UPBIT_KRW_TICK_LADDER_TIERS,
        UPBIT_OFFICIAL_HOST, UPBIT_OFFICIAL_ORIGIN,
    },
};
