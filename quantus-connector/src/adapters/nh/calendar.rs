//! Pure integer calendar date formatting for KST (`UTC+9`) and US Eastern (`America/New_York`).
use qb_types::time::UtcInstant;

const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_HOUR: i64 = 3_600;
const KST_OFFSET_SECS: i64 = 9 * SECS_PER_HOUR;
const EST_OFFSET_SECS: i64 = -5 * SECS_PER_HOUR;
const EDT_OFFSET_SECS: i64 = -4 * SECS_PER_HOUR;

/// Formats `instant` as today's KST (`UTC+9`) calendar date `YYYYMMDD` in pure checked arithmetic.
pub(crate) fn kst_today_yyyymmdd(instant: UtcInstant) -> Option<String> {
    let kst_secs = instant
        .utc()
        .unix_timestamp()
        .checked_add(KST_OFFSET_SECS)?;
    let (year, month, day) = civil_from_days(kst_secs.div_euclid(SECS_PER_DAY))?;
    Some(format!("{year:04}{month:02}{day:02}"))
}

/// Formats `instant` as today's US Eastern (`America/New_York`, DST-aware) `YYYYMMDD` date.
pub(crate) fn us_eastern_today_yyyymmdd(instant: UtcInstant) -> Option<String> {
    let unix_secs = instant.utc().unix_timestamp();
    let utc_days = unix_secs.div_euclid(SECS_PER_DAY);
    let (year, _, _) = civil_from_days(utc_days)?;
    let dst_start = dst_start_utc_secs(year)?;
    let dst_end = dst_end_utc_secs(year)?;
    let offset = if unix_secs >= dst_start && unix_secs < dst_end {
        EDT_OFFSET_SECS
    } else {
        EST_OFFSET_SECS
    };
    let et_secs = unix_secs.checked_add(offset)?;
    let (ey, em, ed) = civil_from_days(et_secs.div_euclid(SECS_PER_DAY))?;
    Some(format!("{ey:04}{em:02}{ed:02}"))
}

fn dst_start_utc_secs(year: i64) -> Option<i64> {
    let mar1 = days_from_civil(year, 3, 1)?;
    let mar1_sun0 = (mar1 + 4).rem_euclid(7);
    let second_sun = mar1.checked_add((7 - mar1_sun0) % 7)?.checked_add(7)?;
    second_sun
        .checked_mul(SECS_PER_DAY)?
        .checked_add(7 * SECS_PER_HOUR)
}

fn dst_end_utc_secs(year: i64) -> Option<i64> {
    let nov1 = days_from_civil(year, 11, 1)?;
    let nov1_sun0 = (nov1 + 4).rem_euclid(7);
    let first_sun = nov1.checked_add((7 - nov1_sun0) % 7)?;
    first_sun
        .checked_mul(SECS_PER_DAY)?
        .checked_add(6 * SECS_PER_HOUR)
}

fn civil_from_days(days_since_epoch: i64) -> Option<(i64, i64, i64)> {
    let z = days_since_epoch.checked_add(719_468)?;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.checked_add(era.checked_mul(400)?)?;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y.checked_add(1)? } else { y };
    Some((year, month, day))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    let y = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

/// Validates a real Gregorian calendar `YYYYMMDD` date string (e.g. rejects `20260231`, `20260229`, `20260431`).
pub(crate) fn is_valid_yyyymmdd(raw: &str) -> bool {
    if raw.len() != 8 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let (Some(year), Some(month), Some(day)) = (
        raw.get(0..4).and_then(|s| s.parse::<u32>().ok()),
        raw.get(4..6).and_then(|s| s.parse::<u32>().ok()),
        raw.get(6..8).and_then(|s| s.parse::<u32>().ok()),
    ) else {
        return false;
    };
    if !(2000..=2100).contains(&year) || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return false,
    };
    day <= max_day
}

#[cfg(test)]
mod tests {
    use super::is_valid_yyyymmdd;

    #[test]
    fn yyyymmdd_matches_real_calendar_dates() {
        for ok in ["20261127", "20240229", "20000229"] {
            assert!(is_valid_yyyymmdd(ok));
        }
        for bad in [
            "20260231", "20260229", "21000229", "20260431", "20260001", "20261301",
        ] {
            assert!(!is_valid_yyyymmdd(bad));
        }
        for (raw, y, m, d) in [
            ("20260231", 2026, 2_u8, 31_u8),
            ("20260229", 2026, 2, 29),
            ("20240229", 2024, 2, 29),
            ("20260431", 2026, 4, 31),
            ("20261127", 2026, 11, 27),
        ] {
            let cal_ok = time::Month::try_from(m)
                .ok()
                .and_then(|month| time::Date::from_calendar_date(y, month, d).ok())
                .is_some();
            assert_eq!(is_valid_yyyymmdd(raw), cal_ok);
        }
    }
}
