//! Pure UTC to US Eastern (`America/New_York`) DST conversion and fractional session window check.
use qb_types::time::UtcInstant;

const SECS_PER_DAY: i64 = 86_400;
const SECS_PER_HOUR: i64 = 3_600;
const EST_OFFSET_SECS: i64 = -5 * SECS_PER_HOUR;
const EDT_OFFSET_SECS: i64 = -4 * SECS_PER_HOUR;
const SESSION_START_SECS: i64 = 9 * SECS_PER_HOUR + 30 * 60;
const SESSION_END_SECS: i64 = 15 * SECS_PER_HOUR;

/// Returns `true` iff `now` falls within Toss US fractional regular-session orderable hours:
/// weekdays (`Mon..=Fri`) in `America/New_York`, `09:30:00 <= local < 15:00:00`.
///
/// Implements exact US Energy Policy Act DST rules (2nd Sunday of March 02:00 EST -> EDT;
/// 1st Sunday of November 02:00 EDT -> EST) using pure integer civil arithmetic.
pub fn in_toss_us_fractional_session(now: UtcInstant) -> bool {
    let unix_secs = now.utc().unix_timestamp();
    let Some(et_secs) = utc_to_us_eastern_secs(unix_secs) else {
        return false;
    };
    let et_days = et_secs.div_euclid(SECS_PER_DAY);
    let sec_of_day = et_secs.rem_euclid(SECS_PER_DAY);
    // 1970-01-01 was Thursday (index 3 when Monday = 0, ..., Saturday = 5, Sunday = 6).
    let weekday_mon0 = (et_days + 3).rem_euclid(7);
    if weekday_mon0 >= 5 {
        return false;
    }
    (SESSION_START_SECS..SESSION_END_SECS).contains(&sec_of_day)
}

/// Converts a UTC Unix timestamp (seconds) into US Eastern local Unix seconds (`America/New_York`).
pub(crate) fn utc_to_us_eastern_secs(unix_secs: i64) -> Option<i64> {
    let utc_days = unix_secs.div_euclid(SECS_PER_DAY);
    let (year, _, _) = civil_from_days(utc_days)?;
    let dst_start_utc = dst_start_utc_secs(year)?;
    let dst_end_utc = dst_end_utc_secs(year)?;
    let offset = if unix_secs >= dst_start_utc && unix_secs < dst_end_utc {
        EDT_OFFSET_SECS
    } else {
        EST_OFFSET_SECS
    };
    unix_secs.checked_add(offset)
}

/// 2nd Sunday of March at 02:00 EST (= 07:00 UTC).
fn dst_start_utc_secs(year: i64) -> Option<i64> {
    let mar1 = days_from_civil(year, 3, 1)?;
    // 1970-01-01 was Thursday (index 4 when Sunday = 0, ..., Saturday = 6).
    let mar1_sun0 = (mar1 + 4).rem_euclid(7);
    let first_sun_offset = (7 - mar1_sun0) % 7;
    let second_sun_days = mar1.checked_add(first_sun_offset)?.checked_add(7)?;
    second_sun_days
        .checked_mul(SECS_PER_DAY)?
        .checked_add(7 * SECS_PER_HOUR)
}

/// 1st Sunday of November at 02:00 EDT (= 06:00 UTC).
fn dst_end_utc_secs(year: i64) -> Option<i64> {
    let nov1 = days_from_civil(year, 11, 1)?;
    let nov1_sun0 = (nov1 + 4).rem_euclid(7);
    let first_sun_offset = (7 - nov1_sun0) % 7;
    let first_sun_days = nov1.checked_add(first_sun_offset)?;
    first_sun_days
        .checked_mul(SECS_PER_DAY)?
        .checked_add(6 * SECS_PER_HOUR)
}

/// Howard Hinnant's civil-from-days algorithm in pure checked `i64` arithmetic.
pub(crate) fn civil_from_days(days_since_epoch: i64) -> Option<(i64, i64, i64)> {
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

/// Howard Hinnant's days-from-civil algorithm in pure checked `i64` arithmetic.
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
