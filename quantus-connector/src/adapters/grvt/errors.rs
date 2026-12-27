//! GRVT allowlisted order statuses and sanitized API error classification.
//!
//! Raw exchange `message` strings are intentionally discarded and never stored or formatted.
use std::fmt;

use rust_decimal::Decimal;

use crate::core::parse_strict_decimal;

pub use crate::adapters::grvt::errors_reasons::GrvtRejectReason;

/// Default wait duration (seconds) when HTTP 429 / code `1006` omits or sends invalid `Retry-After`.
pub const GRVT_RATE_LIMIT_DEFAULT_WAIT_SECS: u64 = 30;
/// Upper bound (seconds) on parsed `Retry-After` wait durations.
pub const GRVT_RATE_LIMIT_MAX_WAIT_SECS: u64 = 600;

/// Allowlisted GRVT order statuses. Unknown wire values map to `Unrecognized`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtOrderStatus {
    Pending,
    Open,
    Filled,
    Rejected,
    Cancelled,
    Unrecognized,
}

impl GrvtOrderStatus {
    pub fn parse_allowlisted(raw: Option<&str>) -> Option<Self> {
        let text = raw.filter(|s| !s.is_empty())?;
        Some(match text {
            "PENDING" => Self::Pending,
            "OPEN" => Self::Open,
            "FILLED" => Self::Filled,
            "REJECTED" => Self::Rejected,
            "CANCELLED" => Self::Cancelled,
            _ => Self::Unrecognized,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Open => "OPEN",
            Self::Filled => "FILLED",
            Self::Rejected => "REJECTED",
            Self::Cancelled => "CANCELLED",
            Self::Unrecognized => "UNRECOGNIZED",
        }
    }
}

/// Canonical classification of a GRVT API error response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtErrorKind {
    Unknown,
    Auth,
    AccountRestricted,
    InsufficientFunds,
    SymbolNotFound,
    NotSupported,
    InvalidOrder,
    OpenOrdersLimit,
    RateLimited { retry_after_secs: u64 },
}

impl GrvtErrorKind {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Auth => "auth",
            Self::AccountRestricted => "account_restricted",
            Self::InsufficientFunds => "insufficient_funds",
            Self::SymbolNotFound => "symbol_not_found",
            Self::NotSupported => "not_supported",
            Self::InvalidOrder => "invalid_order",
            Self::OpenOrdersLimit => "open_orders_limit",
            Self::RateLimited { .. } => "rate_limited",
        }
    }
}

/// Sanitized GRVT API error containing ONLY numeric code, HTTP status, and canonical category.
///
/// Raw exchange `message` text is structurally absent so it can never be logged or surfaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrvtApiError {
    pub kind: GrvtErrorKind,
    pub code: Option<i64>,
    pub http_status: Option<u16>,
}

impl GrvtApiError {
    pub const fn is_definite_reject(self) -> bool {
        !matches!(self.kind, GrvtErrorKind::Unknown)
    }

    pub const fn is_not_found_1004(self) -> bool {
        matches!((self.http_status, self.code), (Some(404), Some(1004)))
    }

    pub const fn is_recoverable_session_401(self) -> bool {
        matches!(self.http_status, Some(401)) && !matches!(self.code, Some(1008))
    }
}

impl fmt::Display for GrvtApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "grvt_{}", self.kind.as_tag())?;
        if let Some(code) = self.code {
            write!(f, "_code_{code}")?;
        }
        if let Some(status) = self.http_status {
            write!(f, "_http_{status}")?;
        }
        Ok(())
    }
}

impl std::error::Error for GrvtApiError {}

/// Parses an HTTP `Retry-After` header value into bounded seconds (`1..=600`, default `30`).
pub fn grvt_parse_retry_after_secs(raw: Option<&str>) -> u64 {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return GRVT_RATE_LIMIT_DEFAULT_WAIT_SECS;
    };
    let Some(dec) = parse_strict_decimal(trimmed) else {
        return GRVT_RATE_LIMIT_DEFAULT_WAIT_SECS;
    };
    if dec <= Decimal::ZERO {
        return GRVT_RATE_LIMIT_DEFAULT_WAIT_SECS;
    }
    let secs = dec
        .round()
        .normalize()
        .to_string()
        .parse::<u64>()
        .unwrap_or(GRVT_RATE_LIMIT_MAX_WAIT_SECS);
    secs.clamp(1, GRVT_RATE_LIMIT_MAX_WAIT_SECS)
}

/// Classifies a GRVT HTTP status and numeric error code.
///
/// Raw exchange `message` strings are intentionally NOT accepted.
pub fn grvt_classify_error(
    http_status: Option<u16>,
    code: Option<i64>,
    retry_after_header: Option<&str>,
) -> GrvtApiError {
    let kind = classify_kind(http_status, code, retry_after_header);
    GrvtApiError {
        kind,
        code,
        http_status,
    }
}

fn classify_kind(
    http_status: Option<u16>,
    code: Option<i64>,
    retry_after_header: Option<&str>,
) -> GrvtErrorKind {
    if http_status.is_some_and(|s| s >= 500) {
        return GrvtErrorKind::Unknown;
    }
    let Some(num) = code else {
        return GrvtErrorKind::Unknown;
    };
    match num {
        1002 | 1005 | 2012 | 2084 => GrvtErrorKind::Unknown,
        2090 => GrvtErrorKind::OpenOrdersLimit,
        2091 => GrvtErrorKind::AccountRestricted,
        1006 => GrvtErrorKind::RateLimited {
            retry_after_secs: grvt_parse_retry_after_secs(retry_after_header),
        },
        1000 | 1001 | 1008 | 1012 | 1400 | 2000 | 2003 | 2004 => GrvtErrorKind::Auth,
        2080 | 2081 | 2083 => GrvtErrorKind::InsufficientFunds,
        2060 | 2061 | 3000 => GrvtErrorKind::SymbolNotFound,
        1009 | 2101..=2105 | 2242 | 2450..=2453 | 3004..=3007 => GrvtErrorKind::NotSupported,
        1003
        | 2001
        | 2002
        | 2005..=2008
        | 2010
        | 2011
        | 2020
        | 2021
        | 2030..=2032
        | 2040..=2042
        | 2050
        | 2051
        | 2062..=2067
        | 2070
        | 2082
        | 2100
        | 2107
        | 2108
        | 2110..=2117
        | 2233..=2241
        | 2243..=2246
        | 2400..=2402
        | 3021
        | 7201
        | 7304
        | 7500..=7504
        | 7600..=7603 => GrvtErrorKind::InvalidOrder,
        _ => GrvtErrorKind::Unknown,
    }
}
