//! NH read/write response envelope classification and contradictory-wording fail-closed checks.
use qb_http_client::StatusCode;

use crate::adapters::nh::{
    errors::{
        extract_envelope_messages, sanitize_rsp_cd, NhWriteResponseVerdict,
        NH_DEFINITE_REJECT_CODES, NH_SUCCESS_CODES,
    },
    json::{parse_json_reject_duplicate_keys, NhJson, NhJsonObject},
    read_parse::parse_order_number_preserving_zeros,
};

const WRITE_NEGATIVE_KR_WORDS: &[&str] = &[
    "않",
    "미접수",
    "미처리",
    "안됨",
    "안됐",
    "안 됐",
    "못함",
    "못했",
    "없습니다",
    "불가",
    "실패",
    "오류",
    "거부",
    "거절",
    "에러",
    "초과",
    "잘못",
    "유효하지",
    "존재하지",
    "반려",
    "완료되지",
    "미완료",
    "불완료",
    "타임아웃",
    "지연",
];

const WRITE_NEGATIVE_COMPACT_WORDS: &[&str] = &[
    "처리중",
    "시간초과",
    "취소실패",
    "안됨",
    "안됐",
    "못함",
    "못했",
    "미접수",
    "미처리",
    "완료전",
];

const WRITE_NEGATIVE_EN_WORDS: &[&str] = &[
    "not ",
    "unaccepted",
    "fail",
    "error",
    "reject",
    "invalid",
    "denied",
    "unable",
    "timeout",
    "timed out",
    "exceed",
    "cannot",
    "n't",
];

const WRITE_POSITIVE_KR_WORDS: &[&str] = &[
    "정상",
    "완료",
    "성공",
    "접수되었",
    "접수됐",
    "처리되었",
    "처리됐",
];

const WRITE_POSITIVE_EN_TOKENS: &[&str] = &[
    "ok",
    "success",
    "successful",
    "succeeded",
    "accepted",
    "submitted",
];

// https://www.nhplug.com/llms-full.txt documents 429 as retryable flow control.
// https://www.nhplug.com/testbed-howto lists system, app and app+API limits.
// Neither specifies a 429 body, pairs these codes with an HTTP status or guarantees
// non-acceptance. Treating a clean limit response as rejection is a mock policy.
const RATE_LIMITS: &[&str] = &["IGW42901", "IGW42902", "IGW42903"];

/// Classifies an NH write POST response with strict pre-dispatch rejection rules and
/// fail-closed isolation of contradictory failure wording even when `rsp_cd == "00000"`.
pub(crate) fn classify_write_http_response(
    status: StatusCode,
    raw_body: &[u8],
    number_field: &str,
) -> NhWriteResponseVerdict {
    if status.is_redirection() {
        return NhWriteResponseVerdict::Unknown {
            reason: "nh_redirect_refused".to_owned(),
        };
    }
    let limited = status == StatusCode::TOO_MANY_REQUESTS;
    if limited
        && (raw_body.trim_ascii().is_empty()
            || raw_body
                .trim_ascii()
                .eq_ignore_ascii_case(b"too many requests"))
    {
        return NhWriteResponseVerdict::Rejected {
            code: "HTTP429".to_owned(),
        };
    }
    if !matches!(
        status,
        StatusCode::OK
            | StatusCode::BAD_REQUEST
            | StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::TOO_MANY_REQUESTS
    ) {
        return NhWriteResponseVerdict::Unknown {
            reason: format!("nh_http_status_{}", status.as_u16()),
        };
    }
    let obj = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(map) => map,
        Err(reason) => return NhWriteResponseVerdict::Unknown { reason },
    };
    if limited && plain_rate_limit(&obj) {
        return NhWriteResponseVerdict::Rejected {
            code: "HTTP429".to_owned(),
        };
    }
    let Some(raw_cd) = obj.get("rsp_cd").and_then(NhJson::as_str) else {
        return NhWriteResponseVerdict::Unknown {
            reason: "nh_missing_rsp_cd".to_owned(),
        };
    };
    let Some(code) = sanitize_rsp_cd(raw_cd) else {
        return NhWriteResponseVerdict::Unknown {
            reason: "nh_unknown_write_rsp_cd".to_owned(),
        };
    };
    let code = code.as_str();
    let (top_msg, usr_msg) = match extract_envelope_messages(&obj) {
        Ok(pair) => pair,
        Err(reason) => return NhWriteResponseVerdict::Unknown { reason },
    };
    let output = obj.get("Output_0");
    if is_definite_rejection(status, code, &obj)
        && no_acceptance_evidence([top_msg, usr_msg], output, limited)
    {
        return NhWriteResponseVerdict::Rejected {
            code: code.to_owned(),
        };
    }
    if status != StatusCode::OK || !NH_SUCCESS_CODES.contains(&code) {
        return NhWriteResponseVerdict::Unknown {
            reason: "nh_unknown_write_rsp_cd".to_owned(),
        };
    }
    accepted_ack(output, number_field, [top_msg, usr_msg])
}

fn is_definite_rejection(status: StatusCode, code: &str, obj: &NhJsonObject) -> bool {
    let limited = status == StatusCode::TOO_MANY_REQUESTS;
    let rate_limit = RATE_LIMITS.contains(&code);
    let matches_http = status == StatusCode::OK
        || (limited && rate_limit)
        || (status == StatusCode::BAD_REQUEST && code.starts_with("IGW400"))
        || (status == StatusCode::FORBIDDEN && code.starts_with("IGW403"))
        || (status == StatusCode::NOT_FOUND && code.starts_with("IGW404"));
    matches_http
        && (!rate_limit
            || obj
                .keys()
                .all(|k| matches!(k.as_str(), "rsp_cd" | "rsp_msg" | "message" | "Output_0")))
        && !obj.keys().any(|k| {
            matches!(k.as_str(), "mkt_orr_no" | "itg_orr_no" | "orr_no")
                || (k.starts_with("Output_") && k != "Output_0")
        })
        && (rate_limit || NH_DEFINITE_REJECT_CODES.contains(&code))
}

/// A bare HTTP rejection has no NH envelope. Unknown JSON shapes may contain
/// a receipt, so accept only the empty object or the literal HTTP reason.
fn plain_rate_limit(obj: &NhJsonObject) -> bool {
    obj.is_empty()
        || (obj.len() == 1
            && ["message", "error", "rsp_msg"].iter().any(|key| {
                obj.get(*key)
                    .and_then(NhJson::as_str)
                    .is_some_and(|text| text.trim().eq_ignore_ascii_case("too many requests"))
            }))
}

fn accepted_ack(
    output: Option<&NhJson>,
    number_field: &str,
    messages: [Option<&str>; 2],
) -> NhWriteResponseVerdict {
    for text in messages.into_iter().flatten() {
        if let Some(reason) = check_write_success_message(text) {
            return NhWriteResponseVerdict::Unknown {
                reason: reason.to_owned(),
            };
        }
    }
    let Some(out_obj) = output.and_then(NhJson::as_object) else {
        return NhWriteResponseVerdict::Unknown {
            reason: "nh_write_missing_output_0".to_owned(),
        };
    };
    let Some((order_no_raw, order_no_u64)) =
        parse_order_number_preserving_zeros(out_obj.get(number_field), 10)
    else {
        return NhWriteResponseVerdict::Unknown {
            reason: format!("nh_write_missing_or_invalid_{number_field}"),
        };
    };
    NhWriteResponseVerdict::Accepted {
        order_no_raw,
        order_no_u64,
    }
}

/// Reject contradictory acceptance evidence. Only an explicit HTTP 429 may lack a message.
fn no_acceptance_evidence(
    messages: [Option<&str>; 2],
    output: Option<&NhJson>,
    http_rate_limit: bool,
) -> bool {
    let non_empty: Vec<&str> = messages
        .into_iter()
        .flatten()
        .filter(|m| !m.trim().is_empty())
        .collect();
    if non_empty.is_empty() && !http_rate_limit {
        return false;
    }
    if non_empty.iter().any(|t| {
        t.contains("완료")
            || is_completed_phrase(t)
            || has_uncertain_wording(t)
            || t.contains("성공")
            || t.contains("정상처리")
            || t.contains("정상 처리")
            || t.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| {
                WRITE_POSITIVE_EN_TOKENS
                    .iter()
                    .any(|token| word.eq_ignore_ascii_case(token))
            })
    }) {
        return false;
    }
    match output {
        None | Some(NhJson::Null) => true,
        Some(NhJson::Object(map)) => {
            ["mkt_orr_no", "itg_orr_no", "orr_no"]
                .iter()
                .all(|key| match map.get(*key) {
                    None | Some(NhJson::Null) => true,
                    Some(NhJson::Number(num)) => num == "0",
                    Some(NhJson::String(s)) => s.trim_matches(|c| c == '0' || c == ' ').is_empty(),
                    Some(_) => false,
                })
        }
        Some(_) => false,
    }
}

fn check_write_success_message(text: &str) -> Option<&'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if WRITE_NEGATIVE_KR_WORDS
        .iter()
        .any(|word| trimmed.contains(word))
    {
        return Some("nh_write_contradictory_error_message");
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if WRITE_NEGATIVE_COMPACT_WORDS
        .iter()
        .any(|word| compact.contains(word))
    {
        return Some("nh_write_contradictory_error_message");
    }
    let lower = trimmed.to_ascii_lowercase();
    if WRITE_NEGATIVE_EN_WORDS
        .iter()
        .any(|word| lower.contains(word))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "not")
    {
        return Some("nh_write_contradictory_error_message");
    }
    let has_kr_positive = WRITE_POSITIVE_KR_WORDS
        .iter()
        .any(|word| trimmed.contains(word) || compact.contains(word));
    let has_en_positive = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| WRITE_POSITIVE_EN_TOKENS.contains(&tok));
    if !has_kr_positive && !has_en_positive {
        return Some("nh_write_unconfirmed_success_message");
    }
    None
}

fn is_completed_phrase(text: &str) -> bool {
    let trimmed = text.trim_end_matches(|c: char| c == '.' || c == '!' || c.is_whitespace());
    if trimmed.ends_with("정상처리되었습니다") || trimmed.ends_with("정상 처리되었습니다")
    {
        let prefix_len = if trimmed.ends_with("정상처리되었습니다") {
            trimmed.len() - "정상처리되었습니다".len()
        } else {
            trimmed.len() - "정상 처리되었습니다".len()
        };
        return prefix_len == 0
            || trimmed
                .get(..prefix_len)
                .is_some_and(|p| p.ends_with(char::is_whitespace));
    }
    for suffix in [
        "완료되었습니다",
        "완료됐습니다",
        "완료했습니다",
        "완료됨",
        "완료",
    ] {
        if let Some(before) = trimmed.strip_suffix(suffix) {
            let before_opt = before.trim_end();
            let head = before_opt.strip_suffix("조회").unwrap_or(before_opt);
            if head.is_empty() || head.ends_with(char::is_whitespace) {
                return true;
            }
        }
    }
    false
}

fn has_uncertain_wording(text: &str) -> bool {
    if text.contains("접수") || text.contains("지연") {
        return true;
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains("처리중") || compact.contains("시간초과") || compact.contains("타임아웃")
    {
        return true;
    }
    text.to_ascii_lowercase().contains("timeout")
}

#[cfg(test)]
#[path = "errors_classify_tests.rs"]
mod tests;
