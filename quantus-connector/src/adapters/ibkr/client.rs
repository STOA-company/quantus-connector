//! Read-only IBKR Client Portal Web API option chain, snapshot, and history client.
use std::{collections::BTreeMap, fmt, sync::Mutex};

use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue},
    NoRetry,
};
use qb_types::time::{Clock, Deadline};
use rust_decimal::Decimal;
use serde_json::Map;

use crate::{
    adapters::ibkr::{
        env::parse_and_validate_ibkr_read_base,
        http::{
            build_ask_fields, dedup_field_nums, dedup_i64, has_any_requested_field, ibkr_get_json,
            join_i64, merge_snapshot_rows, refuse_past_month, today_from_clock, IbkrEndpoint,
        },
        parse::{
            parse_history_bars, parse_secdef_info, parse_secdef_search, parse_secdef_strikes,
            parse_snapshot_quote, parse_unsubscribe_all,
        },
        types::{
            IbkrHistoryBar, IbkrHistorySource, IbkrOptionContract, IbkrOptionError,
            IbkrOptionQuote, IbkrOptionRight, IbkrOptionsConfig, IbkrStrikes,
            IBKR_DEFAULT_SNAPSHOT_FIELDS, IBKR_MAX_SNAPSHOT_CONIDS, IBKR_MAX_SNAPSHOT_FIELDS,
        },
    },
    core::{ConnectorError, Mode},
};

/// Strict read-only IBKR Client Portal option reader (zero order/write endpoints, zero login).
pub struct IbkrOptionsClient {
    origin: String,
    base_path: String,
    headers: HeaderMap,
    snapshot_retries: usize,
    snapshot_wait_ms: u64,
    http: NoRetry,
    months_cache: Mutex<BTreeMap<i64, Vec<String>>>,
    contracts_cache: Mutex<BTreeMap<i64, IbkrOptionContract>>,
}

impl fmt::Debug for IbkrOptionsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IbkrOptionsClient")
            .field("origin", &self.origin)
            .field("base_path", &self.base_path)
            .field("headers", &"[REDACTED]")
            .field("snapshot_retries", &self.snapshot_retries)
            .field("snapshot_wait_ms", &self.snapshot_wait_ms)
            .finish()
    }
}

impl IbkrOptionsClient {
    pub fn new(config: IbkrOptionsConfig) -> Result<Self, ConnectorError> {
        let (origin, base_path) = parse_and_validate_ibkr_read_base(
            &config.base_url,
            config.allow_approved_external_read_hosts,
        )?;
        let mut headers = HeaderMap::new();
        for (name, secret_val) in config.session_headers.entries {
            let h_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| ConnectorError::invalid_config("ibkr_invalid_header_name"))?;
            let h_val = HeaderValue::from_str(secret_val.expose())
                .map_err(|_| ConnectorError::invalid_config("ibkr_invalid_header_value"))?;
            headers.insert(h_name, h_val);
        }
        let http =
            NoRetry::new().map_err(|_| ConnectorError::invalid_config("ibkr_http_init_failed"))?;
        Ok(Self {
            origin,
            base_path,
            headers,
            snapshot_retries: config.snapshot_retries,
            snapshot_wait_ms: config.snapshot_wait_ms,
            http,
            months_cache: Mutex::new(BTreeMap::new()),
            contracts_cache: Mutex::new(BTreeMap::new()),
        })
    }

    fn endpoint(&self) -> IbkrEndpoint<'_> {
        IbkrEndpoint {
            http: &self.http,
            origin: &self.origin,
            base_path: &self.base_path,
            headers: &self.headers,
        }
    }

    pub async fn find_underlying(
        &self,
        mode: Mode,
        symbol: &str,
        deadline: Deadline,
    ) -> Result<i64, IbkrOptionError> {
        let body = ibkr_get_json(
            &self.endpoint(),
            mode,
            "/iserver/secdef/search",
            &[("symbol", symbol), ("secType", "STK")],
            deadline,
        )
        .await?;
        let (conid, months) = parse_secdef_search(symbol, &body)?;
        if let Ok(mut guard) = self.months_cache.lock() {
            guard.insert(conid, months);
        }
        Ok(conid)
    }

    pub fn expiry_months(&self, conid: i64) -> Result<Vec<String>, IbkrOptionError> {
        let guard = self
            .months_cache
            .lock()
            .map_err(|_| IbkrOptionError::InvalidResponse {
                reason: "months cache lock poisoned".to_owned(),
            })?;
        guard
            .get(&conid)
            .cloned()
            .ok_or_else(|| IbkrOptionError::InvalidInput {
                reason: "call find_underlying first (IB strikes/info require prior search)"
                    .to_owned(),
            })
    }

    pub async fn strikes<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        conid: i64,
        month: &str,
        exchange: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<IbkrStrikes, IbkrOptionError> {
        refuse_past_month(month, today_from_clock(clock)?)?;
        let cid = conid.to_string();
        let body = ibkr_get_json(
            &self.endpoint(),
            mode,
            "/iserver/secdef/strikes",
            &[
                ("conid", cid.as_str()),
                ("sectype", "OPT"),
                ("month", month),
                ("exchange", exchange),
            ],
            deadline,
        )
        .await?;
        parse_secdef_strikes(conid, month, &body)
    }

    pub async fn option_contracts<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        conid: i64,
        spec: (&str, Decimal, IbkrOptionRight),
        clock: &C,
        deadline: Deadline,
    ) -> Result<Vec<IbkrOptionContract>, IbkrOptionError> {
        let (month, strike, right) = spec;
        let today = today_from_clock(clock)?;
        refuse_past_month(month, today)?;
        let cid = conid.to_string();
        let strike_s = strike.normalize().to_string();
        let body = ibkr_get_json(
            &self.endpoint(),
            mode,
            "/iserver/secdef/info",
            &[
                ("conid", cid.as_str()),
                ("sectype", "OPT"),
                ("month", month),
                ("strike", strike_s.as_str()),
                ("right", right.as_wire_str()),
            ],
            deadline,
        )
        .await?;
        let contracts = parse_secdef_info(conid, month, strike, right, &body)?;
        if let Ok(mut cache) = self.contracts_cache.lock() {
            for c in &contracts {
                cache.insert(c.conid, c.clone());
            }
        }
        if contracts
            .iter()
            .all(|c| c.maturity.is_some_and(|m| m < today))
        {
            return Err(IbkrOptionError::ExpiredContract {
                reason: format!("contracts expired for conid {conid} month {month}"),
            });
        }
        Ok(contracts)
    }

    pub async fn snapshot_with_wait<F>(
        &self,
        mode: Mode,
        conids: &[i64],
        fields: Option<&[&str]>,
        mut on_wait_ms: F,
        deadline: Deadline,
    ) -> Result<Vec<IbkrOptionQuote>, IbkrOptionError>
    where
        F: FnMut(u64),
    {
        let ids = dedup_i64(conids);
        let nums = dedup_field_nums(fields.unwrap_or(&IBKR_DEFAULT_SNAPSHOT_FIELDS));
        if ids.is_empty()
            || nums.is_empty()
            || ids.len() > IBKR_MAX_SNAPSHOT_CONIDS
            || nums.len() > IBKR_MAX_SNAPSHOT_FIELDS
        {
            return Err(IbkrOptionError::InvalidInput {
                reason: "need 1..=100 conids and 1..=50 fields".to_owned(),
            });
        }
        let ask = build_ask_fields(&nums);
        let mut merged = BTreeMap::new();
        let mut pending = ids.clone();
        for attempt in 0..=self.snapshot_retries {
            if attempt > 0 {
                on_wait_ms(self.snapshot_wait_ms);
            }
            let csv = join_i64(&pending);
            let body = ibkr_get_json(
                &self.endpoint(),
                mode,
                "/iserver/marketdata/snapshot",
                &[("conids", csv.as_str()), ("fields", ask.as_str())],
                deadline,
            )
            .await?;
            merge_snapshot_rows(&body, &mut merged)?;
            pending = ids
                .iter()
                .copied()
                .filter(|c| !has_any_requested_field(merged.get(c), &nums))
                .collect();
            if pending.is_empty() {
                break;
            }
        }
        let empty = Map::new();
        let quotes: Vec<IbkrOptionQuote> = ids
            .iter()
            .map(|c| parse_snapshot_quote(*c, merged.get(c).unwrap_or(&empty)))
            .collect();
        if quotes.iter().all(|q| {
            q.availability
                .as_deref()
                .is_some_and(|a| a.starts_with('N'))
                && !q.has_data
        }) {
            return Err(IbkrOptionError::MarketDataNotSubscribed { conids: ids });
        }
        Ok(quotes)
    }

    pub async fn history<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        conid: i64,
        window: (&str, &str, &IbkrHistorySource, bool),
        clock: &C,
        deadline: Deadline,
    ) -> Result<Vec<IbkrHistoryBar>, IbkrOptionError> {
        let (period, bar, source, outside_rth) = window;
        let today = today_from_clock(clock)?;
        let expired = self.contracts_cache.lock().ok().is_some_and(|cache| {
            cache
                .get(&conid)
                .and_then(|c| c.maturity)
                .is_some_and(|m| m < today)
        });
        if expired {
            return Err(IbkrOptionError::ExpiredContract {
                reason: format!("conid {conid} expired; IB returns no history"),
            });
        }
        let cid = conid.to_string();
        let rth = if outside_rth { "true" } else { "false" };
        let body = ibkr_get_json(
            &self.endpoint(),
            mode,
            "/iserver/marketdata/history",
            &[
                ("conid", cid.as_str()),
                ("period", period),
                ("bar", bar),
                ("source", source.as_wire_str()),
                ("outsideRth", rth),
            ],
            deadline,
        )
        .await?;
        parse_history_bars(&body, source)
    }

    pub async fn unsubscribe_all(
        &self,
        mode: Mode,
        deadline: Deadline,
    ) -> Result<bool, IbkrOptionError> {
        let body = ibkr_get_json(
            &self.endpoint(),
            mode,
            "/iserver/marketdata/unsubscribeall",
            &[],
            deadline,
        )
        .await?;
        parse_unsubscribe_all(&body)
    }
}
