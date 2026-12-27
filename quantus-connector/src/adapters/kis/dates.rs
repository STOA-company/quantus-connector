//! Pure integer civil calendar validation and KST / US Eastern (DST-aware) date windows.
use qb_types::time::UtcInstant;

pub(crate) fn validate_yyyymmdd(date: &str) -> bool {
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut digits = date.bytes().map(|b| u32::from(b - b'0'));
    let (Some(y0), Some(y1), Some(y2), Some(y3)) =
        (digits.next(), digits.next(), digits.next(), digits.next())
    else {
        return false;
    };
    let (Some(m0), Some(m1), Some(d0), Some(d1)) =
        (digits.next(), digits.next(), digits.next(), digits.next())
    else {
        return false;
    };
    let year = y0 * 1000 + y1 * 100 + y2 * 10 + y3;
    let month = m0 * 10 + m1;
    let day = d0 * 10 + d1;
    if !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    day <= max_day
}

pub(crate) fn kst_today_yyyymmdd(instant: UtcInstant) -> String {
    let kst_secs = instant.utc().unix_timestamp() + 9 * 3600;
    format_yyyymmdd(kst_secs.div_euclid(86_400))
}

pub(crate) fn us_eastern_ledger_window(instant: UtcInstant) -> (String, String) {
    let unix_secs = instant.utc().unix_timestamp();
    let utc_days = unix_secs.div_euclid(86_400);
    let (year, _, _) = civil_from_days(utc_days);
    let mar1 = days_from_civil(year, 3, 1);
    let w_mar1 = (mar1 + 4).rem_euclid(7);
    let dst_start_day = mar1 + (7 - w_mar1).rem_euclid(7) + 7;
    let dst_start_utc = dst_start_day * 86_400 + 7 * 3600;
    let nov1 = days_from_civil(year, 11, 1);
    let w_nov1 = (nov1 + 4).rem_euclid(7);
    let dst_end_day = nov1 + (7 - w_nov1).rem_euclid(7);
    let dst_end_utc = dst_end_day * 86_400 + 6 * 3600;
    let offset = if unix_secs >= dst_start_utc && unix_secs < dst_end_utc {
        -4 * 3600
    } else {
        -5 * 3600
    };
    let local_days = (unix_secs + offset).div_euclid(86_400);
    (format_yyyymmdd(local_days - 1), format_yyyymmdd(local_days))
}

fn format_yyyymmdd(unix_days: i64) -> String {
    let (year, month, day) = civil_from_days(unix_days);
    format!("{year:04}{month:02}{day:02}")
}

fn civil_from_days(unix_days: i64) -> (i64, i64, i64) {
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
