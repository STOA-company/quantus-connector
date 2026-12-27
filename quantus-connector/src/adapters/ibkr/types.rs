//! IBKR Client Portal Web API read-only option models, field map, and session headers.
use std::{collections::BTreeMap, fmt};

use qb_types::{time::UtcInstant, Secret};
use rust_decimal::Decimal;

use crate::core::ConnectorError;

/// OpenAPI 2.41.0 snapshot field numbers.
pub const IBKR_FIELD_LAST: &str = "31";
pub const IBKR_FIELD_BID: &str = "84";
pub const IBKR_FIELD_ASK_SIZE: &str = "85";
pub const IBKR_FIELD_ASK: &str = "86";
pub const IBKR_FIELD_VOLUME: &str = "87";
pub const IBKR_FIELD_BID_SIZE: &str = "88";
pub const IBKR_FIELD_DELTA: &str = "7308";
pub const IBKR_FIELD_IV_PCT: &str = "7633";
pub const IBKR_FIELD_OPEN_INTEREST: &str = "7638";
/// Market Data Availability; leading `'N'` means Not Subscribed.
pub const IBKR_FIELD_AVAILABILITY: &str = "6509";

pub const IBKR_DEFAULT_SNAPSHOT_FIELDS: [&str; 5] = ["last", "bid", "ask", "iv_pct", "delta"];
pub const IBKR_MAX_SNAPSHOT_CONIDS: usize = 100;
pub const IBKR_MAX_SNAPSHOT_FIELDS: usize = 50;
pub const IBKR_DEFAULT_SNAPSHOT_RETRIES: usize = 3;
pub const IBKR_DEFAULT_SNAPSHOT_WAIT_MS: u64 = 500;

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];

/// Resolves a symbolic field name (e.g. `"iv_pct"`) to its OpenAPI number (`"7633"`).
pub(crate) fn resolve_field_number(field: &str) -> &str {
    match field {
        "last" => IBKR_FIELD_LAST,
        "bid" => IBKR_FIELD_BID,
        "ask" => IBKR_FIELD_ASK,
        "ask_size" => IBKR_FIELD_ASK_SIZE,
        "bid_size" => IBKR_FIELD_BID_SIZE,
        "volume" => IBKR_FIELD_VOLUME,
        "iv_pct" => IBKR_FIELD_IV_PCT,
        "delta" => IBKR_FIELD_DELTA,
        "open_interest" => IBKR_FIELD_OPEN_INTEREST,
        other => other,
    }
}

/// Pure UTC calendar date `(year, month 1..=12, day 1..=31)` without external date crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IbkrCalendarDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl IbkrCalendarDate {
    pub fn from_utc_instant(instant: UtcInstant) -> Self {
        let d = instant.utc().date();
        Self {
            year: d.year(),
            month: u8::from(d.month()),
            day: d.day(),
        }
    }

    /// Parses `"YYYYMMDD"` strictly; returns `None` when absent or malformed.
    pub fn parse_yyyymmdd(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let year = s.get(0..4)?.parse::<i32>().ok()?;
        let month = s.get(4..6)?.parse::<u8>().ok()?;
        let day = s.get(6..8)?.parse::<u8>().ok()?;
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let max_day = days_in_month(year, month);
        if day > max_day {
            return None;
        }
        Some(Self { year, month, day })
    }

    /// Parses `"JAN24"` -> `(2024, 1, 1)`; `None` if not that exact shape.
    pub fn parse_mmm_yy(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_uppercase();
        if s.len() != 5 {
            return None;
        }
        let m_part = s.get(0..3)?;
        let y_part = s.get(3..5)?;
        if !y_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let month_idx = MONTHS.iter().position(|m| *m == m_part)?;
        let month = u8::try_from(month_idx.checked_add(1)?).ok()?;
        let yy = y_part.parse::<i32>().ok()?;
        let year = 2000i32.checked_add(yy)?;
        Some(Self {
            year,
            month,
            day: 1,
        })
    }
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap {
                29
            } else {
                28
            }
        }
        _ => 31,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IbkrOptionRight {
    Call,
    Put,
}

impl IbkrOptionRight {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Call => "C",
            Self::Put => "P",
        }
    }
}

/// Historical bar data source for `/iserver/marketdata/history`.
///
/// Only `Last` emits meaningful bar `volume`. For `BidAsk` (`"Bid_Ask"`), `Midpoint`, and all
/// other non-`Last` sources, OpenAPI documents `v` as "Always returns 0" (= no value), so
/// [`IbkrHistoryBar::volume`] is strictly `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IbkrHistorySource {
    Last,
    BidAsk,
    Midpoint,
    Other(String),
}

impl IbkrHistorySource {
    pub fn as_wire_str(&self) -> &str {
        match self {
            Self::Last => "Last",
            Self::BidAsk => "Bid_Ask",
            Self::Midpoint => "Midpoint",
            Self::Other(custom) => custom.as_str(),
        }
    }

    pub fn has_volume(&self) -> bool {
        self.as_wire_str() == "Last"
    }
}

/// Pre-authenticated session headers (e.g. `Cookie` / `Authorization`) injected by the caller.
/// This adapter never logs in or signs OAuth flows; values are always `[REDACTED]` in `Debug`.
#[derive(Default)]
pub struct IbkrSessionHeaders {
    pub(crate) entries: Vec<(String, Secret<String>)>,
}

impl IbkrSessionHeaders {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(mut self, name: impl Into<String>, value: Secret<String>) -> Self {
        self.entries.push((name.into(), value));
        self
    }
}

impl fmt::Debug for IbkrSessionHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.entries.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("IbkrSessionHeaders")
            .field("header_names", &names)
            .field("values", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug)]
pub struct IbkrOptionsConfig {
    pub base_url: String,
    pub session_headers: IbkrSessionHeaders,
    pub snapshot_retries: usize,
    pub snapshot_wait_ms: u64,
    /// Opt-in flag allowing official `api.ibkr.com` / `qa.interactivebrokers.com` for reads only.
    pub allow_approved_external_read_hosts: bool,
}

impl IbkrOptionsConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            session_headers: IbkrSessionHeaders::new(),
            snapshot_retries: IBKR_DEFAULT_SNAPSHOT_RETRIES,
            snapshot_wait_ms: IBKR_DEFAULT_SNAPSHOT_WAIT_MS,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_session_headers(mut self, headers: IbkrSessionHeaders) -> Self {
        self.session_headers = headers;
        self
    }

    pub fn with_snapshot_retries(mut self, retries: usize) -> Self {
        self.snapshot_retries = retries;
        self
    }

    pub fn with_snapshot_wait_ms(mut self, wait_ms: u64) -> Self {
        self.snapshot_wait_ms = wait_ms;
        self
    }

    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IbkrStrikes {
    pub call: Vec<Decimal>,
    pub put: Vec<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IbkrOptionContract {
    pub conid: i64,
    pub symbol: String,
    pub right: IbkrOptionRight,
    pub strike: Decimal,
    pub maturity: Option<IbkrCalendarDate>,
    pub maturity_raw: Option<String>,
    pub exchange: Option<String>,
    pub currency: Option<String>,
}

/// One IBKR snapshot row (`None` = IB sent no value; never replaced by `0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IbkrOptionQuote {
    pub conid: i64,
    pub last: Option<Decimal>,
    /// Field `31` leading `'C'` prefix (previous close).
    pub last_is_prev_close: bool,
    /// Field `31` leading `'H'` prefix (halted).
    pub halted: bool,
    pub bid: Option<Decimal>,
    pub ask: Option<Decimal>,
    pub bid_size: Option<Decimal>,
    pub ask_size: Option<Decimal>,
    pub volume: Option<Decimal>,
    pub open_interest: Option<Decimal>,
    pub iv_pct: Option<Decimal>,
    pub delta: Option<Decimal>,
    pub availability: Option<String>,
    pub has_data: bool,
    /// Field numbers whose text has no OpenAPI-backed parse (e.g. `"1.2K"`); kept in `raw`.
    pub unverified: Vec<String>,
    pub raw: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IbkrHistoryBar {
    /// Start of bar in Unix milliseconds UTC (`t`).
    pub time_unix_ms: i64,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    /// `Some(v)` strictly for `source == Last`; `None` for `Bid_Ask`, `Midpoint`, etc.
    pub volume: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IbkrOptionError {
    NotAuthenticated,
    RequestError { status: u16, detail: String },
    UnderlyingNotFound { symbol: String },
    NoOptionSection { symbol: String },
    NoStrikes { conid: i64, month: String },
    ContractNotFound { conid: i64, month: String },
    ExpiredContract { reason: String },
    MarketDataNotSubscribed { conids: Vec<i64> },
    InvalidInput { reason: String },
    InvalidResponse { reason: String },
    Transport { reason: String },
    Connector(ConnectorError),
}

impl fmt::Display for IbkrOptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAuthenticated => f.write_str("IB session is not authenticated"),
            Self::RequestError { status, detail } => {
                write!(f, "IB rejected request (HTTP {status}): {detail}")
            }
            Self::UnderlyingNotFound { symbol } => write!(f, "IB underlying not found: {symbol}"),
            Self::NoOptionSection { symbol } => write!(f, "IB has no OPT section for {symbol}"),
            Self::NoStrikes { conid, month } => {
                write!(f, "IB lists no strikes for conid {conid} month {month}")
            }
            Self::ContractNotFound { conid, month } => {
                write!(f, "IB contract not found for conid {conid} month {month}")
            }
            Self::ExpiredContract { reason } => write!(f, "IB contract expired: {reason}"),
            Self::MarketDataNotSubscribed { conids } => {
                write!(f, "IB market data not subscribed for {conids:?}")
            }
            Self::InvalidInput { reason } => write!(f, "IB invalid input: {reason}"),
            Self::InvalidResponse { reason } => write!(f, "IB invalid response: {reason}"),
            Self::Transport { reason } => write!(f, "IB transport error: {reason}"),
            Self::Connector(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for IbkrOptionError {}
