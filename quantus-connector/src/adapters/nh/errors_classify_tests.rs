//! A retry is a new decision after a definite rejection, never a second POST on timeout.
use super::*;
use crate::adapters::nh::errors::{classify_read_envelope, NhOrderError};

fn verdict(status: StatusCode, body: &[u8]) -> NhWriteResponseVerdict {
    classify_write_http_response(status, body, "mkt_orr_no")
}

#[test]
fn explicit_rate_limits_are_definite_rejections() {
    for body in [
        b"".as_slice(),
        b"{}",
        b"Too Many Requests",
        br#"{"message":"Too many requests"}"#,
    ] {
        assert!(matches!(
            verdict(StatusCode::TOO_MANY_REQUESTS, body),
            NhWriteResponseVerdict::Rejected { .. }
        ));
    }
    for code in ["IGW42901", "IGW42902", "IGW42903"] {
        let body = format!(r#"{{"rsp_cd":"{code}","rsp_msg":"호출 거래건수를 초과하였습니다."}}"#);
        for status in [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS] {
            assert_eq!(
                verdict(status, body.as_bytes()),
                NhWriteResponseVerdict::Rejected {
                    code: code.to_owned()
                }
            );
        }
    }
    assert!(matches!(
        verdict(
            StatusCode::FORBIDDEN,
            br#"{"rsp_cd":"IGW40301","rsp_msg":"permission denied"}"#
        ),
        NhWriteResponseVerdict::Rejected { .. }
    ));
}

#[test]
fn rate_limit_with_contradictions_never_releases_the_account() {
    for body in [
        r#"{"rsp_cd":"00000","rsp_msg":"ok"}"#,
        r#"{"rsp_cd":"IGW42902","rsp_msg":"초과","Output_0":{"mkt_orr_no":123}}"#,
        r#"{"rsp_cd":"IGW42901","rsp_msg":"초과","Output_0":{"itg_orr_no":"0001"}}"#,
        r#"{"rsp_cd":"IGW42903","rsp_msg":"초과","message":{"usr_msg":"접수 지연"}}"#,
        r#"{"rsp_cd":"IGW42902","rsp_msg":"accepted"}"#,
        r#"{"mkt_orr_no":123}"#,
        r#"{"message":"Too many requests","order_id":123}"#,
        r#"{"status":"accepted","id":"123"}"#,
        r#"{"rsp_cd":"IGW42901","status":"accepted"}"#,
        r#"{"Output_1":{"orr_no":"1"}}"#,
        r#"{"rsp_cd":"IGW42902","rsp_msg":"정상처리되었습니다."}"#,
        r#"{"rsp_cd":"IGW50012","rsp_msg":"timeout"}"#,
        r#"{"rsp_cd":"IGW42902","rsp_cd":"00000"}"#,
        r#"{"rsp_cd":"IGW42902""#,
    ] {
        assert!(matches!(
            verdict(StatusCode::TOO_MANY_REQUESTS, body.as_bytes()),
            NhWriteResponseVerdict::Unknown { .. }
        ));
    }
    for status in [
        StatusCode::BAD_GATEWAY,
        StatusCode::REQUEST_TIMEOUT,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        assert!(matches!(
            verdict(status, br#"{"rsp_cd":"IGW42902","rsp_msg":"limited"}"#),
            NhWriteResponseVerdict::Unknown { .. }
        ));
    }
}

#[test]
fn unknown_code_and_vendor_messages_never_enter_debug_or_ledger_reasons() -> Result<(), String> {
    let body = br#"{"rsp_cd":"echoed_app_key","rsp_msg":"private_message","Output_0":{"secret":"private_body"}}"#;
    let write = verdict(StatusCode::OK, body);
    let read = classify_read_envelope(&parse_json_reject_duplicate_keys(body)?);
    let error = NhOrderError::ledger_unavailable("private_ledger");
    for value in [
        "echoed_app_key",
        "private_message",
        "private_body",
        "private_ledger",
    ] {
        assert!(!format!("{write:?} {read:?} {error:?}").contains(value));
    }
    Ok(())
}
