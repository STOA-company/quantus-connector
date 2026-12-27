//! Strict NH `cts_flag` and `cts` pagination header parsing helpers.
use qb_http_client::header::{HeaderMap, HeaderName};

use crate::adapters::nh::errors::NH_CONTINUATION_CODES;

pub(crate) const CTS_HEADER: HeaderName = HeaderName::from_static("cts");
pub(crate) const CTS_FLAG_HEADER: HeaderName = HeaderName::from_static("cts_flag");

pub(crate) fn parse_cts_flag(headers: &HeaderMap) -> Result<Option<&'static str>, String> {
    let Some(raw) = single_header_str(headers, &CTS_FLAG_HEADER, "cts_flag")? else {
        return Ok(None);
    };
    if raw.chars().any(char::is_control) {
        return Err("nh_invalid_cts_flag".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else if trimmed.eq_ignore_ascii_case("Y") {
        Ok(Some("Y"))
    } else if trimmed.eq_ignore_ascii_case("N") {
        Ok(Some("N"))
    } else {
        Err("nh_invalid_cts_flag".to_owned())
    }
}

pub(crate) fn parse_continuation_state(
    headers: &HeaderMap,
    rsp_cd: &str,
) -> Result<(bool, Option<String>), String> {
    let flag = parse_cts_flag(headers)?;
    let continuing_code = NH_CONTINUATION_CODES.contains(&rsp_cd);
    if flag == Some("N") && continuing_code {
        return Err("nh_continuation_signal_conflict".to_owned());
    }
    let more = flag == Some("Y") || (flag.is_none() && continuing_code);
    if !more {
        return Ok((true, None));
    }
    let raw_cts = single_header_str(headers, &CTS_HEADER, "cts")?
        .ok_or_else(|| "nh_missing_cts_cursor".to_owned())?;
    if raw_cts.chars().any(char::is_control) {
        return Err("nh_invalid_cts_header".to_owned());
    }
    let next_cts = raw_cts.trim();
    if next_cts.is_empty() {
        return Err("nh_missing_cts_cursor".to_owned());
    }
    Ok((false, Some(next_cts.to_owned())))
}

fn single_header_str<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
    label: &str,
) -> Result<Option<&'a str>, String> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(format!("nh_duplicate_{label}_header"));
    }
    first
        .to_str()
        .map(Some)
        .map_err(|_| format!("nh_invalid_{label}_header"))
}
