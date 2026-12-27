//! Fixed GET endpoints for the a coin order-history consumer. Keep its page, state and date
//! filters, and the fee/timestamp columns used by UpbitHistory.
use super::{errors::UPBIT_ERROR_POLICY, read::UpbitReadClient};
use crate::{
    adapters::krw_common::{
        env::validate_krw_read_scope,
        idempotency::{
            is_valid_exchange_order_id, is_valid_upbit_identifier, parse_krw_v1_native_symbol,
        },
        json::KrwJson,
        v1_read::v1_unknown_200,
        KrwObserved, KrwScope, KrwVenue,
    },
    core::ConnectorError,
};
use qb_types::time::{Clock, Deadline};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ListKind {
    Orders,
    Open,
    Closed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpbitListQuery {
    kind: ListKind,
    filters: Vec<(String, String)>,
}

fn valid_filter(name: &str, value: &str) -> bool {
    if value.is_empty() || value.len() > 128 {
        return false;
    }
    match name {
        "market" => parse_krw_v1_native_symbol(value).is_ok(),
        "state" | "states[]" => matches!(value, "wait" | "watch" | "done" | "cancel"),
        "order_by" => matches!(value, "asc" | "desc"),
        "page" => value.parse::<u32>().is_ok_and(|v| v > 0),
        "limit" => value.parse::<u32>().is_ok_and(|v| (1..=1000).contains(&v)),
        "start_time" | "end_time" => value
            .bytes()
            .all(|b| b.is_ascii_digit() || b"T:Z+.-".contains(&b)),
        "identifiers[]" => is_valid_upbit_identifier(value),
        "uuids[]" => is_valid_exchange_order_id(value),
        _ => false,
    }
}

type HistoryRow = BTreeMap<&'static str, String>;

fn history_row(row: &KrwJson, market: Option<&str>) -> Option<HistoryRow> {
    let returned = row.get("market")?.as_str()?;
    if market.is_some_and(|m| m != returned)
        || parse_krw_v1_native_symbol(returned).is_err()
        || !is_valid_exchange_order_id(row.get("uuid")?.as_str()?)
        || !matches!(row.get("side")?.as_str()?, "bid" | "ask")
        || !valid_filter("state", row.get("state")?.as_str()?)
        || row.get("executed_volume")?.as_decimal()?.is_sign_negative()
    {
        return None;
    }
    let fields = [
        "market",
        "uuid",
        "identifier",
        "side",
        "state",
        "ord_type",
        "created_at",
        "price",
        "volume",
        "remaining_volume",
        "paid_fee",
        "executed_volume",
        "executed_funds",
        "reserved_fee",
        "remaining_fee",
        "locked",
        "prevented_volume",
        "prevented_locked",
        "trades_count",
    ];
    Some(
        fields
            .into_iter()
            .filter_map(|k| Some((k, row.get(k)?.as_scalar_str()?.to_owned())))
            .collect(),
    )
}

impl UpbitReadClient {
    pub async fn fetch_order_page<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        query: &UpbitListQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<HistoryRow>>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Upbit, scope)?;
        let path = match query.kind {
            ListKind::Orders => "/v1/orders",
            ListKind::Closed => "/v1/orders/closed",
            ListKind::Open => "/v1/orders/open",
        };
        if query.filters.len() > 110 || !query.filters.iter().all(|(k, v)| valid_filter(k, v)) {
            return Err(ConnectorError::invalid_config("invalid_upbit_list_filter"));
        }
        let params: Vec<_> = query
            .filters
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let market = params
            .iter()
            .find_map(|&(k, v)| (k == "market").then_some(v));
        let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let payload = match self
            .private_get(scope, path, &params, now, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        Ok(
            match payload
                .as_array()
                .and_then(|rows| rows.iter().map(|row| history_row(row, market)).collect())
            {
                Some(rows) => KrwObserved::Known(rows),
                None => v1_unknown_200(UPBIT_ERROR_POLICY, "invalid_upbit_order_page"),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn filters_allow_only_known_parameters() {
        for (name, value) in [
            ("states[]", "done"),
            ("start_time", "2026-12-12T00:00:00Z"),
            ("limit", "1000"),
        ] {
            assert!(super::valid_filter(name, value));
        }
        for (name, value) in [
            ("url", "https://other"),
            ("states[]", "refund"),
            ("market", "KRW-BTC&state=done"),
            ("limit", "1001"),
            ("start_time", "Z&state=cancel"),
        ] {
            assert!(!super::valid_filter(name, value));
        }
    }
}
