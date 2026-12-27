use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;
/// `(days since 2026-01-01, hour, minute, second)` in UTC.
type Utc = (i64, i64, i64, i64);

fn at((day, hour, minute, second): Utc) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    const YEAR_START: i64 = 1_767_225_600;
    Ok(UtcInstant::from_unix_timestamp(
        YEAR_START + day * DAY + hour * HOUR + minute * 60 + second,
    )?)
}

fn check(cases: &[(Utc, &str, UsSession)]) -> TestResult {
    for &(utc, label, want) in cases {
        let now = at(utc)?;
        let text = now.rfc3339_utc();
        assert!(text.starts_with(label), "{label} vs {text}");
        assert_eq!(classify_us_session(now), Ok(want), "{label}");
    }
    Ok(())
}

#[test]
fn winter_boundaries_use_est() -> TestResult {
    use UsSession::{AfterHours, Closed, Overnight, PreMarket, Regular};
    check(&[
        // Sunday 2026-01-11 19:59:59 ET, then the week opens.
        ((11, 0, 59, 59), "2026-01-12T00:59:59", Closed),
        ((11, 1, 0, 0), "2026-01-12T01:00:00", Overnight),
        ((11, 8, 59, 59), "2026-01-12T08:59:59", Overnight),
        ((11, 9, 0, 0), "2026-01-12T09:00:00", PreMarket),
        ((11, 14, 29, 59), "2026-01-12T14:29:59", PreMarket),
        ((11, 14, 30, 0), "2026-01-12T14:30:00", Regular),
        ((11, 20, 59, 59), "2026-01-12T20:59:59", Regular),
        ((11, 21, 0, 0), "2026-01-12T21:00:00", AfterHours),
        ((12, 0, 59, 59), "2026-01-13T00:59:59", AfterHours),
        ((12, 1, 0, 0), "2026-01-13T01:00:00", Overnight),
        // Friday 2026-01-16 20:00 ET closes the week.
        ((16, 0, 59, 59), "2026-01-17T00:59:59", AfterHours),
        ((16, 1, 0, 0), "2026-01-17T01:00:00", Closed),
    ])
}

#[test]
fn daylight_saving_switches_on_exact_sundays() -> TestResult {
    use UsSession::{Closed, Overnight, PreMarket, Regular};
    check(&[
        // Friday before and Monday after the 2026-03-08 switch.
        ((64, 13, 30, 0), "2026-03-06T13:30:00", PreMarket),
        ((66, 23, 59, 59), "2026-03-08T23:59:59", Closed),
        ((67, 0, 0, 0), "2026-03-09T00:00:00", Overnight),
        ((67, 13, 29, 59), "2026-03-09T13:29:59", PreMarket),
        ((67, 13, 30, 0), "2026-03-09T13:30:00", Regular),
        // Friday before and Monday after the 2026-11-01 switch.
        ((302, 13, 30, 0), "2026-10-30T13:30:00", Regular),
        ((305, 0, 59, 59), "2026-11-02T00:59:59", Closed),
        ((305, 1, 0, 0), "2026-11-02T01:00:00", Overnight),
        ((305, 14, 29, 59), "2026-11-02T14:29:59", PreMarket),
        ((305, 14, 30, 0), "2026-11-02T14:30:00", Regular),
    ])?;
    // The switch hour itself, on the closed Sunday.
    for (utc, offset) in [
        ((66, 6, 59, 59), 5),
        ((66, 7, 0, 0), 4),
        ((304, 5, 59, 59), 4),
        ((304, 6, 0, 0), 5),
    ] {
        let unix = at(utc)?.utc().unix_timestamp();
        assert_eq!(utc_to_us_eastern_secs(unix), Some(unix - offset * HOUR));
    }
    Ok(())
}

#[test]
fn holidays_and_early_closes() -> TestResult {
    use UsSession::{AfterHours, Closed, Overnight, Regular};
    // 15:00 UTC is before the close in both offsets, so only the holiday table closes it.
    let mut closed = Vec::new();
    for day in 0..365 {
        let weekday = (day + 3) % 7 < 5;
        if weekday && classify_us_session(at((day, 15, 0, 0))?) == Ok(Closed) {
            closed.push(day);
        }
    }
    assert_eq!(closed, [0, 18, 46, 92, 144, 169, 183, 249, 329, 358]);
    check(&[
        // Christmas Day is closed from 20:00 ET on the 24th, which itself closes early.
        ((357, 17, 59, 59), "2026-12-24T17:59:59", Regular),
        ((357, 18, 0, 0), "2026-12-24T18:00:00", AfterHours),
        ((357, 22, 0, 0), "2026-12-24T22:00:00", Closed),
        ((358, 1, 0, 0), "2026-12-25T01:00:00", Closed),
        // Thanksgiving evening opens Friday's session, which closes early.
        ((330, 1, 0, 0), "2026-11-27T01:00:00", Overnight),
        ((330, 18, 0, 0), "2026-11-27T18:00:00", AfterHours),
    ])
}

#[test]
fn dates_outside_the_table_fail_closed() -> TestResult {
    // 2026-12-31 20:00 ET belongs to the uncovered 2027-01-01 trade date.
    for utc in [(-1, 15, 0, 0), (365, 1, 0, 0), (368, 15, 0, 0)] {
        assert_eq!(
            check_us_session_order("ibkr", "limit", at(utc)?),
            Err(US_SESSION_CALENDAR_UNAVAILABLE)
        );
    }
    Ok(())
}

#[test]
fn venue_and_order_type_matrix() -> TestResult {
    let sessions = [
        (at((11, 1, 0, 0))?, UsSession::Overnight),
        (at((11, 9, 0, 0))?, UsSession::PreMarket),
        (at((11, 15, 0, 0))?, UsSession::Regular),
        (at((11, 21, 0, 0))?, UsSession::AfterHours),
    ];
    for (now, session) in sessions {
        assert_eq!(check_us_session_order("ibkr", "limit", now), Ok(session));
        let regular = session == UsSession::Regular;
        for order_type in ["market", "stop", "", "LIMIT"] {
            let want = if regular {
                Ok(session)
            } else {
                Err(US_SESSION_LIMIT_ONLY)
            };
            assert_eq!(check_us_session_order("ibkr", order_type, now), want);
        }
        for venue in ["saxo", "kis", "toss", "nh", "dbfi"] {
            assert_eq!(venue_supports_us_session(venue, session), regular);
        }
        for venue in ["kiwoom", "ls", "kb", "meritz", "okx", ""] {
            assert_eq!(
                check_us_session_order(venue, "limit", now),
                Err(US_SESSION_NOT_SUPPORTED)
            );
        }
    }
    assert_eq!(
        check_us_session_order("ibkr", "limit", at((9, 15, 0, 0))?),
        Err(US_SESSION_CLOSED)
    );
    Ok(())
}
