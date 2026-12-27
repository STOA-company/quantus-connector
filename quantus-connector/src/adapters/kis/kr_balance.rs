//! KIS domestic KR mock/paper cash balance read (`GET inquire-balance`, `VTTC8434R`).
use qb_http_client::StatusCode;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Money, Observed,
};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::kis::{
        env::require_allowed_kis_read_origin,
        json::{validate_json_object_reject_duplicate_keys, StrictJsonError},
        wire::{
            parse_kis_envelope, parse_non_negative_decimal, validate_mock_scope, KisHttpResponse,
            KisTransport,
        },
    },
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError, Market, Product,
        Scope, Venue,
    },
};

const KR_BALANCE_PATH: &str = "/uapi/domestic-stock/v1/trading/inquire-balance";
pub(crate) const KR_BALANCE_MOCK_TR_ID: &str = "VTTC8434R";
const DUPLICATE_JSON_KEY_REASON: &str = "kis_kr_balance_duplicate_json_key";

/// Queries KIS domestic KR cash balance (`VTTC8434R`, `Mode::Paper | Mode::Demo` only, 0-HTTP on
/// `Live` or any origin outside loopback/mock/pinned official KIS mock HTTPS allowlist).
pub(crate) async fn fetch_kr_mock_balance_snapshot<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_mock_scope(scope, Market::Kr)?;
    require_allowed_kis_read_origin(
        transport.origin(),
        transport.allow_approved_external_read_hosts(),
    )?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown { reason });
    }
    let target = build_kr_balance_target(transport);
    let resp = match transport
        .send_get(&target, KR_BALANCE_MOCK_TR_ID, None, deadline)
        .await
    {
        Ok(resp) => resp,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let envelope = match parse_kr_balance_envelope(&resp) {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_kr_balance_output2(&envelope, observed_at))
}

/// Validates raw response bytes against duplicate JSON object keys at every depth BEFORE
/// `parse_kis_envelope` decodes into `serde_json::Value` (fail-closed, zero bypass).
pub(crate) fn parse_kr_balance_envelope(
    resp: &KisHttpResponse,
) -> Result<Map<String, Value>, String> {
    let strict = validate_json_object_reject_duplicate_keys(&resp.body);
    if resp.status != StatusCode::OK {
        return match strict {
            Err(StrictJsonError::DuplicateKey) => Err(DUPLICATE_JSON_KEY_REASON.to_owned()),
            Ok(()) => parse_kis_envelope(resp),
            Err(StrictJsonError::InvalidJson | StrictJsonError::NonObject) => {
                Err(format!("kis_http_status_{}", resp.status.as_u16()))
            }
        };
    }
    match strict {
        Ok(()) => parse_kis_envelope(resp),
        Err(StrictJsonError::DuplicateKey) => Err(DUPLICATE_JSON_KEY_REASON.to_owned()),
        Err(StrictJsonError::InvalidJson) => Err("kis_invalid_json".to_owned()),
        Err(StrictJsonError::NonObject) => Err("kis_non_object_json".to_owned()),
    }
}

pub(crate) fn build_kr_balance_target(transport: &KisTransport) -> String {
    format!(
        "{KR_BALANCE_PATH}?CANO={}&ACNT_PRDT_CD={}&AFHR_FLPR_YN=N&OFL_YN=&INQR_DVSN=02&UNPR_DVSN=01&FUND_STTL_ICLD_YN=N&FNCG_AMT_AUTO_RDPT_YN=N&PRCS_DVSN=00&CTX_AREA_FK100=&CTX_AREA_NK100=",
        transport.account.cano, transport.account.acnt_prdt_cd,
    )
}

fn parse_kr_balance_output2(
    envelope: &Map<String, Value>,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    match parse_kr_balance_inner(envelope, observed_at) {
        Ok(snapshot) => Observed::Known(snapshot),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_kr_balance_inner(
    envelope: &Map<String, Value>,
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    let rows = envelope
        .get("output2")
        .and_then(Value::as_array)
        .ok_or_else(|| "kis_kr_balance_missing_output2".to_owned())?;
    let row_val = match rows.as_slice() {
        [] => return Err("kis_kr_balance_missing_output2_row".to_owned()),
        [only] => only,
        _ => return Err("kis_kr_balance_duplicate_output2_row".to_owned()),
    };
    let row = row_val
        .as_object()
        .ok_or_else(|| "kis_kr_balance_non_object_row".to_owned())?;

    let dnca_tot = parse_non_negative_decimal(row.get("dnca_tot_amt"), "dnca_tot_amt")?;
    let nxdy_excc = parse_non_negative_decimal(row.get("nxdy_excc_amt"), "nxdy_excc_amt")?;
    let prvs_rcdl =
        parse_optional_non_negative_decimal(row.get("prvs_rcdl_excc_amt"), "prvs_rcdl_excc_amt")?;

    let mut free_dec = dnca_tot.min(nxdy_excc);
    if let Some(d2_dec) = prvs_rcdl {
        free_dec = free_dec.min(d2_dec);
    }
    let locked_dec = dnca_tot
        .checked_sub(free_dec)
        .ok_or_else(|| "kis_kr_cash_sub_failed".to_owned())?;

    let krw = Currency::new("KRW").map_err(|_| "invalid_currency".to_owned())?;
    let free = Money::parse(&format_non_negative_decimal(free_dec), krw.clone())
        .map_err(|_| "kis_kr_cash_money_parse_failed".to_owned())?;
    let locked = Money::parse(&format_non_negative_decimal(locked_dec), krw.clone())
        .map_err(|_| "kis_kr_cash_money_parse_failed".to_owned())?;

    Ok(BalanceSnapshot {
        provider: Venue::Kis,
        market: Market::Kr,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: krw,
            free,
            locked,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

fn parse_optional_non_negative_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Option<Decimal>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let text = val
        .as_str()
        .map(str::trim)
        .ok_or_else(|| format!("kis_missing_or_non_string_{field}"))?;
    if text.is_empty() {
        return Ok(None);
    }
    parse_non_negative_decimal(Some(val), field).map(Some)
}

fn format_non_negative_decimal(value: Decimal) -> String {
    let norm = value.normalize();
    if norm.is_zero() {
        "0".to_owned()
    } else {
        norm.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use qb_types::{
        time::{Deadline, FixedClock, UtcInstant},
        Secret,
    };
    use time::OffsetDateTime;

    use super::fetch_kr_mock_balance_snapshot;
    use crate::{
        adapters::kis::{
            env::{KIS_APPROVED_EXTERNAL_READ_ORIGIN, KIS_FORBIDDEN_ORIGIN_REASON},
            wire::KisTransport,
            KisAccount, KisConfig, KisCredentials,
        },
        core::{ConnectorError, Market, Mode, Product, Scope, Venue},
    };

    #[test]
    fn pre_send_guard_rejects_unapproved_origin_with_zero_http() -> Result<(), String> {
        let cfg = KisConfig::new(
            "http://127.0.0.1:9",
            KisCredentials::new(
                Secret::new("tok".to_owned()),
                Secret::new("key".to_owned()),
                Secret::new("sec".to_owned()),
            ),
            KisAccount::new("00000000", "01"),
        );
        let mut transport = KisTransport::new_for_read_only(cfg).map_err(|e| e.to_string())?;
        let ts = OffsetDateTime::from_unix_timestamp(1_795_320_000)
            .map_err(|_| "ts".to_owned())
            .and_then(|dt| UtcInstant::from_offset(dt).map_err(|_| "utc".to_owned()))?;
        let clock = FixedClock(ts);
        let deadline = Deadline::after(Duration::from_secs(2)).ok_or("deadline")?;
        let scope = Scope {
            venue: Venue::Kis,
            account_ref: "acct-kis-pre-send".to_owned(),
            market: Market::Kr,
            product: Product::Spot,
            mode: Mode::Paper,
            request_id: "req-kis-pre-send".to_owned(),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;

        for origin in [
            KIS_APPROVED_EXTERNAL_READ_ORIGIN,
            "https://evil.example.com",
            "https://openapi.koreainvestment.com:9443",
            "http://openapivts.koreainvestment.com:29443",
        ] {
            transport.origin = origin.to_owned();
            let res = rt.block_on(fetch_kr_mock_balance_snapshot(
                &transport, &scope, &clock, deadline,
            ));
            assert_eq!(
                res,
                Err(ConnectorError::invalid_config(KIS_FORBIDDEN_ORIGIN_REASON)),
                "pre-send guard must reject {origin}"
            );
        }
        Ok(())
    }
}
