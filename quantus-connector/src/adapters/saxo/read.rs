//! Read-only Saxo OpenAPI client (`balances`, `positions`, `open_orders`, `order_status`, `rules`).
use std::fmt;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::{Map, Value};

use crate::{
    adapters::{
        digitalx::{auth::encode_form_params, parse::parse_id_string},
        ibkr::parse::parse_i64_value,
        saxo::{
            env::{reject_saxo_live_mode, reject_saxo_paper_network, require_saxo_loopback_origin},
            http::SaxoTransport,
            parse::{
                parse_saxo_balance, parse_saxo_last_activity, parse_saxo_order_row,
                parse_saxo_positions,
            },
            types::{
                SaxoBalance, SaxoCapabilities, SaxoConfig, SaxoOrderSnapshot, SaxoOrderStatus,
                SaxoPosition, SaxoRules, SaxoTokenState, SAXO_CLOSED_ASSET_TYPES,
            },
        },
    },
    core::ConnectorError,
};

/// Read-only Saxo OpenAPI client supporting US, SG, and FX market slots.
pub struct SaxoReadClient {
    transport: SaxoTransport,
}

impl fmt::Debug for SaxoReadClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaxoReadClient")
            .field("mode", &self.transport.mode)
            .field("origin", &self.transport.origin)
            .field("base_path", &self.transport.base_path)
            .finish()
    }
}

impl SaxoReadClient {
    pub fn new(config: SaxoConfig) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: SaxoTransport::new_for_read_only(config)?,
        })
    }

    pub fn capabilities(&self) -> SaxoCapabilities {
        SaxoCapabilities {
            supports_amend: true,
            markets: self.transport.markets.clone(),
            asset_types: self.transport.asset_types.clone(),
            asset_types_closed: SAXO_CLOSED_ASSET_TYPES.to_vec(),
        }
    }

    pub fn rules(&self, symbol: &str) -> Result<SaxoRules, ConnectorError> {
        let inst = self
            .transport
            .symbol_map
            .get(symbol)
            .ok_or_else(|| ConnectorError::unsupported("saxo_symbol_not_mapped"))?;
        Ok(SaxoRules {
            symbol: symbol.to_owned(),
            market: inst.market,
            currency: inst.market.default_currency().to_owned(),
            timezone: inst.market.timezone().to_owned(),
            session_verified: false,
        })
    }

    /// Explicit fail-closed stub: Saxo `infoprices` quotes are unimplemented.
    pub fn quote_unsupported(&self) -> ConnectorError {
        ConnectorError::unsupported("saxo_infoprices_quotes_not_implemented")
    }

    pub fn token_state(&self) -> Option<SaxoTokenState> {
        self.transport.token_state()
    }

    /// Manually rotates the OAuth refresh token (retrying once if `reload_stored_refresh` differs).
    pub async fn refresh_token<C, R>(
        &self,
        clock: &C,
        deadline: Deadline,
        reload_stored_refresh: R,
    ) -> Result<SaxoTokenState, ConnectorError>
    where
        C: Clock + ?Sized,
        R: FnMut() -> Option<String>,
    {
        self.transport
            .force_refresh(clock, deadline, reload_stored_refresh)
            .await
    }

    pub async fn balance<C: Clock + ?Sized>(
        &self,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<SaxoBalance>, ConnectorError> {
        match self
            .transport
            .read_json("/port/v1/balances/me", clock, deadline)
            .await?
        {
            Ok(data) => Ok(into_obs(parse_saxo_balance(&data))),
            Err(reason) => Ok(Observed::Unknown { reason }),
        }
    }

    pub async fn positions<C: Clock + ?Sized>(
        &self,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<SaxoPosition>>, ConnectorError> {
        match self
            .transport
            .read_rows("/port/v1/positions/me", clock, deadline)
            .await?
        {
            Ok(rows) => Ok(into_obs(parse_saxo_positions(&self.transport, &rows))),
            Err(reason) => Ok(Observed::Unknown { reason }),
        }
    }

    /// Returns unfilled working orders only (Rule 4: drops Filled/Cancelled/Rejected and `remaining == 0`).
    pub async fn list_open_orders<C: Clock + ?Sized>(
        &self,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<SaxoOrderSnapshot>>, ConnectorError> {
        let wanted = match symbol {
            Some(sym) => {
                let inst = self
                    .transport
                    .symbol_map
                    .get(sym)
                    .ok_or_else(|| ConnectorError::unsupported("saxo_symbol_not_mapped"))?;
                Some((inst.uic, inst.asset_type.as_wire_str()))
            }
            None => None,
        };
        let rows = match self
            .transport
            .read_rows("/port/v1/orders/me", clock, deadline)
            .await?
        {
            Ok(r) => r,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        let mut out = Vec::new();
        for row in &rows {
            if let Some((w_uic, w_asset)) = wanted {
                let u = parse_i64_value(row.get("Uic"));
                let a = row.get("AssetType").and_then(Value::as_str);
                if u != Some(w_uic) || a != Some(w_asset) {
                    continue;
                }
            }
            let parsed = match parse_saxo_order_row(&self.transport, row) {
                Ok(o) => o,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            if !parsed.status.is_terminal() && !parsed.remaining.is_zero() {
                out.push(parsed);
            }
        }
        Ok(Observed::Known(out))
    }

    /// Resolves order status: working list -> `?Status=All` -> `/cs/v1/audit/orderactivities EntryType=Last`.
    /// Never concludes filled/cancelled from absence alone. Restricted to loopback/mock origins
    /// while `SAXO_UNVERIFIED_ASSUMPTIONS` (`Status=All` and last activity) remain unverified.
    pub async fn order_status<C: Clock + ?Sized>(
        &self,
        order_id: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<SaxoOrderSnapshot>, ConnectorError> {
        resolve_saxo_order_status(&self.transport, order_id, clock, deadline).await
    }
}

pub(crate) async fn find_saxo_order_row<C: Clock + ?Sized>(
    transport: &SaxoTransport,
    order_id: &str,
    closed_too: bool,
    clock: &C,
    deadline: Deadline,
) -> Result<Result<Option<Map<String, Value>>, String>, ConnectorError> {
    let path = if closed_too {
        reject_saxo_paper_network(transport.mode)?;
        reject_saxo_live_mode(transport.mode)?;
        require_saxo_loopback_origin(
            &transport.origin,
            "saxo_unverified_status_all_requires_loopback",
        )?;
        "/port/v1/orders/me?Status=All"
    } else {
        "/port/v1/orders/me"
    };
    let rows = match transport.read_rows(path, clock, deadline).await? {
        Ok(r) => r,
        Err(reason) => return Ok(Err(reason)),
    };
    let matches: Vec<Map<String, Value>> = rows
        .into_iter()
        .filter(|r| parse_id_string(r.get("OrderId")).as_deref() == Some(order_id))
        .collect();
    if matches.len() > 1 {
        return Ok(Err("saxo_duplicate_order_id_in_list".to_owned()));
    }
    Ok(Ok(matches.into_iter().next()))
}

pub(crate) async fn closed_by_last_activity<C: Clock + ?Sized>(
    transport: &SaxoTransport,
    order_id: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Result<Option<SaxoOrderSnapshot>, String>, ConnectorError> {
    reject_saxo_paper_network(transport.mode)?;
    reject_saxo_live_mode(transport.mode)?;
    require_saxo_loopback_origin(
        &transport.origin,
        "saxo_unverified_order_activity_requires_loopback",
    )?;
    let query = encode_form_params(&[
        ("AccountKey", transport.auth.account_key()),
        ("OrderId", order_id),
        ("EntryType", "Last"),
    ]);
    let path = format!("/cs/v1/audit/orderactivities?{query}");
    let rows = match transport.read_rows(&path, clock, deadline).await? {
        Ok(r) => r,
        Err(reason) => return Ok(Err(reason)),
    };
    Ok(parse_saxo_last_activity(transport, order_id, &rows))
}

pub(crate) async fn resolve_saxo_order_status<C: Clock + ?Sized>(
    transport: &SaxoTransport,
    order_id: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<SaxoOrderSnapshot>, ConnectorError> {
    reject_saxo_paper_network(transport.mode)?;
    reject_saxo_live_mode(transport.mode)?;
    require_saxo_loopback_origin(
        &transport.origin,
        "saxo_unverified_order_status_requires_loopback",
    )?;
    let working = match find_saxo_order_row(transport, order_id, false, clock, deadline).await? {
        Ok(opt) => opt,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if let Some(row) = working {
        return Ok(into_obs(parse_saxo_order_row(transport, &row)));
    }
    if let Ok(Some(row)) = find_saxo_order_row(transport, order_id, true, clock, deadline).await? {
        return Ok(into_obs(parse_saxo_order_row(transport, &row)));
    }
    match closed_by_last_activity(transport, order_id, clock, deadline).await? {
        Ok(Some(done)) if done.status != SaxoOrderStatus::Unknown => Ok(Observed::Known(done)),
        Ok(_) => Ok(Observed::Unknown {
            reason: "saxo_order_absent_no_final_activity".to_owned(),
        }),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn into_obs<T>(res: Result<T, String>) -> Observed<T> {
    match res {
        Ok(v) => Observed::Known(v),
        Err(reason) => Observed::Unknown { reason },
    }
}
