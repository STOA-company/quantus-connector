//! Typed, sanitized error taxonomy for the Hyperliquid adapter.
use std::fmt;

use crate::core::ConnectorError;

/// Canonical Hyperliquid error category (never embeds secrets or raw credentials).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlErrorKind {
    FeatureDisabled,
    LiveModeForbidden,
    BuilderNotConfigured,
    InvalidOrderSpec,
    PrecisionViolation,
    MinNotionalViolation,
    LeverageLimitExceeded,
    InvalidAddress,
    InvalidCloid,
    ForbiddenAction,
    ForbiddenHost,
    ForbiddenPath,
    HttpError,
    SignatureError,
    ParseError,
    ExchangeRejected,
    RateLimited,
    IdempotencyConflict,
    LedgerError,
    ClockFailure,
    Unknown,
}

impl HlErrorKind {
    pub const fn as_tag(self) -> &'static str {
        match self {
            Self::FeatureDisabled => "hl_feature_disabled",
            Self::LiveModeForbidden => "hl_live_mode_forbidden",
            Self::BuilderNotConfigured => "hl_builder_not_configured",
            Self::InvalidOrderSpec => "hl_invalid_order_spec",
            Self::PrecisionViolation => "hl_precision_violation",
            Self::MinNotionalViolation => "hl_min_notional_violation",
            Self::LeverageLimitExceeded => "hl_leverage_limit_exceeded",
            Self::InvalidAddress => "hl_invalid_address",
            Self::InvalidCloid => "hl_invalid_cloid",
            Self::ForbiddenAction => "hl_forbidden_action",
            Self::ForbiddenHost => "hl_forbidden_host",
            Self::ForbiddenPath => "hl_forbidden_path",
            Self::HttpError => "hl_http_error",
            Self::SignatureError => "hl_signature_error",
            Self::ParseError => "hl_parse_error",
            Self::ExchangeRejected => "hl_exchange_rejected",
            Self::RateLimited => "hl_rate_limited",
            Self::IdempotencyConflict => "hl_idempotency_conflict",
            Self::LedgerError => "hl_ledger_error",
            Self::ClockFailure => "hl_clock_failure",
            Self::Unknown => "hl_unknown",
        }
    }
}

/// Structured Hyperliquid adapter error carrying category, sanitized reason, and optional HTTP status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlError {
    pub kind: HlErrorKind,
    pub reason: String,
    pub http_status: Option<u16>,
}

impl HlError {
    pub fn new(kind: HlErrorKind, reason: impl Into<String>) -> Self {
        Self {
            kind,
            reason: reason.into(),
            http_status: None,
        }
    }

    pub fn with_status(kind: HlErrorKind, reason: impl Into<String>, status: u16) -> Self {
        Self {
            kind,
            reason: reason.into(),
            http_status: Some(status),
        }
    }

    pub fn feature_disabled(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::FeatureDisabled, reason)
    }

    pub fn live_mode_forbidden(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::LiveModeForbidden, reason)
    }

    pub fn builder_not_configured(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::BuilderNotConfigured, reason)
    }

    pub fn invalid_order(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::InvalidOrderSpec, reason)
    }

    pub fn precision(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::PrecisionViolation, reason)
    }

    pub fn min_notional(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::MinNotionalViolation, reason)
    }

    pub fn leverage_limit(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::LeverageLimitExceeded, reason)
    }

    pub fn signature(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::SignatureError, reason)
    }

    pub fn parse(reason: impl Into<String>) -> Self {
        Self::new(HlErrorKind::ParseError, reason)
    }

    pub fn into_connector_error(self) -> ConnectorError {
        match self.kind {
            HlErrorKind::FeatureDisabled | HlErrorKind::LiveModeForbidden => {
                ConnectorError::unsupported(self.reason)
            }
            HlErrorKind::ClockFailure => ConnectorError::ClockFailure,
            HlErrorKind::BuilderNotConfigured
            | HlErrorKind::InvalidOrderSpec
            | HlErrorKind::PrecisionViolation
            | HlErrorKind::MinNotionalViolation
            | HlErrorKind::LeverageLimitExceeded
            | HlErrorKind::InvalidAddress
            | HlErrorKind::InvalidCloid
            | HlErrorKind::ForbiddenAction
            | HlErrorKind::ForbiddenHost
            | HlErrorKind::ForbiddenPath
            | HlErrorKind::HttpError
            | HlErrorKind::SignatureError
            | HlErrorKind::ParseError
            | HlErrorKind::ExchangeRejected
            | HlErrorKind::RateLimited
            | HlErrorKind::IdempotencyConflict
            | HlErrorKind::LedgerError
            | HlErrorKind::Unknown => ConnectorError::invalid_config(self.reason),
        }
    }
}

impl fmt::Display for HlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind.as_tag(), self.reason)?;
        if let Some(status) = self.http_status {
            write!(f, " (http={status})")?;
        }
        Ok(())
    }
}

impl std::error::Error for HlError {}
