//! Deterministic US equity 24/5 session calendar and per-venue order guard.
//!
//! Each instant belongs to one trade date: the Eastern day that starts at 20:00 the evening
//! before. A weekend or holiday trade date is closed for its whole 24 hours, including its
//! overnight session. Dates outside the holiday table return an error, never an open session.
use qb_types::time::UtcInstant;

use crate::adapters::toss::session::{civil_from_days, utc_to_us_eastern_secs};

pub const US_SESSION_CALENDAR_UNAVAILABLE: &str = "us_session_calendar_unavailable";
pub const US_SESSION_CLOSED: &str = "us_session_closed";
pub const US_SESSION_NOT_SUPPORTED: &str = "us_session_not_supported";
pub const US_SESSION_LIMIT_ONLY: &str = "us_session_limit_only";

const DAY: i64 = 86_400;
const HOUR: i64 = 3_600;

/// The only year with a holiday table. Extend both tables below together with this value.
const CALENDAR_YEAR: i64 = 2026;
/// Full closures by `(month, day)`. Reference: <https://www.nyse.com/trade/hours-calendars>.
const HOLIDAYS: &[(i64, i64)] = &[
    (1, 1),
    (1, 19),
    (2, 16),
    (4, 3),
    (5, 25),
    (6, 19),
    (7, 3),
    (9, 7),
    (11, 26),
    (12, 25),
];
/// 13:00 ET closes; after-hours trading then ends at 17:00 ET.
const EARLY_CLOSES: &[(i64, i64)] = &[(11, 27), (12, 24)];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsSession {
    Overnight,
    PreMarket,
    Regular,
    AfterHours,
    Closed,
}

impl UsSession {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overnight => "overnight",
            Self::PreMarket => "pre_market",
            Self::Regular => "regular",
            Self::AfterHours => "after_hours",
            Self::Closed => "closed",
        }
    }

    /// Normal-day Eastern hours, start inclusive and end exclusive.
    pub fn hours_et(self) -> Option<&'static str> {
        match self {
            Self::Overnight => Some("20:00-04:00"),
            Self::PreMarket => Some("04:00-09:30"),
            Self::Regular => Some("09:30-16:00"),
            Self::AfterHours => Some("16:00-20:00"),
            Self::Closed => None,
        }
    }

    pub fn limit_only(self) -> bool {
        self != Self::Regular
    }
}

const ALL_SESSIONS: &[UsSession] = &[
    UsSession::Overnight,
    UsSession::PreMarket,
    UsSession::Regular,
    UsSession::AfterHours,
];
const REGULAR_ONLY: &[UsSession] = &[UsSession::Regular];

/// Classifies `now`, or reports that the holiday table does not cover its trade date.
pub fn classify_us_session(now: UtcInstant) -> Result<UsSession, &'static str> {
    // Shifting Eastern time by four hours makes 20:00 the start of the trade date.
    let shifted = utc_to_us_eastern_secs(now.utc().unix_timestamp())
        .and_then(|et| et.checked_add(4 * HOUR))
        .ok_or(US_SESSION_CALENDAR_UNAVAILABLE)?;
    let day = shifted.div_euclid(DAY);
    // 1970-01-01 was a Thursday (Monday = 0).
    if (day + 3).rem_euclid(7) >= 5 {
        return Ok(UsSession::Closed);
    }
    let (year, month, date) = civil_from_days(day).ok_or(US_SESSION_CALENDAR_UNAVAILABLE)?;
    if year != CALENDAR_YEAR {
        return Err(US_SESSION_CALENDAR_UNAVAILABLE);
    }
    if HOLIDAYS.contains(&(month, date)) {
        return Ok(UsSession::Closed);
    }
    let (close, late_end) = if EARLY_CLOSES.contains(&(month, date)) {
        (17 * HOUR, 21 * HOUR)
    } else {
        (20 * HOUR, DAY)
    };
    let second = shifted.rem_euclid(DAY);
    Ok(if second < 8 * HOUR {
        UsSession::Overnight
    } else if second < 13 * HOUR + HOUR / 2 {
        UsSession::PreMarket
    } else if second < close {
        UsSession::Regular
    } else if second < late_end {
        UsSession::AfterHours
    } else {
        UsSession::Closed
    })
}

/// Sessions the gateway may use per venue. Only IBKR is specified for all four sessions.
/// Other US brokers stay regular-only until their extended-hours order terms are verified;
/// Kiwoom, LS, KB and Meritz are mounted for Korean stocks only.
pub fn venue_us_sessions(venue: &str) -> &'static [UsSession] {
    match venue {
        "ibkr" => ALL_SESSIONS,
        "saxo" | "kis" | "toss" | "nh" | "dbfi" => REGULAR_ONLY,
        _ => &[],
    }
}

pub fn venue_supports_us_session(venue: &str, session: UsSession) -> bool {
    venue_us_sessions(venue).contains(&session)
}

/// Checks session and order type only. Passing it never authorizes dispatch.
pub fn check_us_session_order(
    venue: &str,
    order_type: &str,
    now: UtcInstant,
) -> Result<UsSession, &'static str> {
    let session = classify_us_session(now)?;
    if session == UsSession::Closed {
        return Err(US_SESSION_CLOSED);
    }
    if !venue_supports_us_session(venue, session) {
        return Err(US_SESSION_NOT_SUPPORTED);
    }
    if session.limit_only() && order_type != "limit" {
        return Err(US_SESSION_LIMIT_ONLY);
    }
    Ok(session)
}

#[cfg(test)]
#[path = "us_session_tests.rs"]
mod tests;
