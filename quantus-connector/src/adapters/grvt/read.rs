//! GRVT read-only adapter query operations (`quote`, `balances`, `perp_state`,
//! `order_status`, `open_orders`, and `lookup_client_order_strict`).
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use serde_json::{json, Value};

pub use crate::adapters::grvt::read_types::{
    GrvtInstrumentSpec, GrvtMarginMode, GrvtOrderLookup, GrvtOrderStatusSnapshot, GrvtPerpPosition,
    GrvtPerpState, GrvtPositionSide,
};
use crate::{
    adapters::grvt::{
        env::{normalize_grvt_perp_instrument, reject_grvt_live_mode, GrvtEnv},
        http::{GrvtHttpClient, GrvtHttpError},
        read_orders_parse::{
            is_empty_grvt_order_id, parse_open_orders_list, verify_single_order_reply,
        },
        read_parse::{
            parse_account_summary_balances, parse_leverage_row, parse_perp_pending_ids,
            parse_perp_positions, parse_ticker_quote,
        },
        GrvtAdapter,
    },
    core::{
        is_clean_text, BalanceSnapshot, ConnectorError, Instrument, Market, Product, Quote, Scope,
        Venue,
    },
};

pub(crate) enum GrvtClientOrderLookupResult {
    Found(Box<GrvtOrderStatusSnapshot>),
    NotFound1004,
    Ambiguous(String),
}

pub(crate) fn validate_grvt_read_scope(scope: &Scope, env: GrvtEnv) -> Result<(), ConnectorError> {
    reject_grvt_live_mode(scope.mode, env)?;
    if scope.venue != Venue::Grvt {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if scope.market != Market::Crypto {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported("unsupported_grvt_product"));
    }
    Ok(())
}

impl GrvtAdapter {
    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        validate_grvt_read_scope(scope, self.http().env())?;
        if instrument.market != Market::Crypto || instrument.product != Product::Linear {
            return Err(ConnectorError::unsupported("unsupported_grvt_instrument"));
        }
        let parsed = normalize_grvt_perp_instrument(&instrument.symbol)
            .map_err(ConnectorError::unsupported)?;
        let clock_now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let payload = json!({ "instrument": parsed.native });
        match self
            .http()
            .post_public("/full/v1/ticker", &payload, deadline)
            .await
        {
            Ok(reply) => Ok(parse_ticker_quote(&reply, &parsed.native, clock_now)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        validate_grvt_read_scope(scope, self.http().env())?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if let Err(err) = self.ensure_session(deadline).await {
            return Ok(Observed::Unknown {
                reason: err.to_string(),
            });
        }
        let payload = json!({ "sub_account_id": self.sub_account_id() });
        match self
            .http()
            .post_authed("/full/v1/account_summary", &payload, deadline)
            .await
        {
            Ok(reply) => Ok(parse_account_summary_balances(
                &reply,
                self.sub_account_id(),
                observed_at,
            )),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    pub(crate) async fn perp_state<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<GrvtPerpState>, ConnectorError> {
        validate_grvt_read_scope(scope, self.http().env())?;
        let parsed = normalize_grvt_perp_instrument(symbol).map_err(ConnectorError::unsupported)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if let Err(err) = self.ensure_session(deadline).await {
            return Ok(Observed::Unknown {
                reason: err.to_string(),
            });
        }
        let lev_reply = match self
            .http()
            .post_authed(
                "/full/v1/get_all_initial_leverage",
                &json!({ "sub_account_id": self.sub_account_id() }),
                deadline,
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                });
            }
        };
        let (leverage, max_leverage, margin_mode) =
            match parse_leverage_row(&lev_reply, &parsed.native) {
                Ok(row) => row,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
        let filter = json!({
            "sub_account_id": self.sub_account_id(),
            "kind": ["PERPETUAL"],
            "base": [parsed.base],
            "quote": [parsed.quote],
        });
        let pos_reply = match self
            .http()
            .post_authed("/full/v1/positions", &filter, deadline)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                });
            }
        };
        let position = match parse_perp_positions(&pos_reply, &parsed.native, margin_mode) {
            Ok(pos) => pos,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        let open_reply = match self
            .http()
            .post_authed("/full/v1/open_orders", &filter, deadline)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                });
            }
        };
        let pending_order_ids = match parse_perp_pending_ids(&open_reply, &parsed.native) {
            Ok(ids) => ids,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        Ok(Observed::Known(GrvtPerpState {
            instrument: parsed.native,
            leverage,
            max_leverage,
            margin_mode,
            position,
            pending_order_ids,
            observed_at,
        }))
    }

    pub(crate) async fn order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &GrvtOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<GrvtOrderStatusSnapshot>, ConnectorError> {
        validate_grvt_read_scope(scope, self.http().env())?;
        let native = validate_order_lookup(lookup)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if let Err(err) = self.ensure_session(deadline).await {
            return Ok(Observed::Unknown {
                reason: err.to_string(),
            });
        }
        let payload = build_order_lookup_body(self.sub_account_id(), lookup);
        match self
            .http()
            .post_authed("/full/v1/order", &payload, deadline)
            .await
        {
            Ok(reply) => Ok(verify_single_order_reply(
                &reply,
                &native,
                lookup,
                observed_at,
            )),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<GrvtOrderStatusSnapshot>>, ConnectorError> {
        validate_grvt_read_scope(scope, self.http().env())?;
        let filter = match instrument {
            Some(sym) => {
                Some(normalize_grvt_perp_instrument(sym).map_err(ConnectorError::unsupported)?)
            }
            None => None,
        };
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if let Err(err) = self.ensure_session(deadline).await {
            return Ok(Observed::Unknown {
                reason: err.to_string(),
            });
        }
        let body = match &filter {
            Some(inst) => json!({
                "sub_account_id": self.sub_account_id(),
                "kind": ["PERPETUAL"],
                "base": [inst.base],
                "quote": [inst.quote],
            }),
            None => json!({
                "sub_account_id": self.sub_account_id(),
                "kind": ["PERPETUAL"],
            }),
        };
        match self
            .http()
            .post_authed("/full/v1/open_orders", &body, deadline)
            .await
        {
            Ok(reply) => Ok(parse_open_orders_list(
                &reply,
                filter.as_ref().map(|f| f.native.as_str()),
                observed_at,
            )),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }
}

pub(crate) async fn lookup_client_order_strict(
    http: &GrvtHttpClient,
    sub_account_id: &str,
    expected_native: &str,
    client_order_id: &str,
    observed_at: UtcInstant,
    deadline: Deadline,
) -> GrvtClientOrderLookupResult {
    let payload = json!({
        "sub_account_id": sub_account_id,
        "client_order_id": client_order_id,
    });
    let reply = match http.post_authed("/full/v1/order", &payload, deadline).await {
        Ok(body) => body,
        Err(GrvtHttpError::Api(api)) if api.is_not_found_1004() => {
            return GrvtClientOrderLookupResult::NotFound1004;
        }
        Err(err) => return GrvtClientOrderLookupResult::Ambiguous(err.to_string()),
    };
    let lookup = GrvtOrderLookup::by_client_order_id(expected_native, client_order_id);
    match verify_single_order_reply(&reply, expected_native, &lookup, observed_at) {
        Observed::Known(snap) => {
            if is_empty_grvt_order_id(snap.order_id.as_deref()) {
                GrvtClientOrderLookupResult::Ambiguous("grvt_lookup_missing_order_id".to_owned())
            } else {
                GrvtClientOrderLookupResult::Found(Box::new(snap))
            }
        }
        Observed::Unknown { reason } => GrvtClientOrderLookupResult::Ambiguous(reason),
    }
}

fn validate_order_lookup(lookup: &GrvtOrderLookup) -> Result<String, ConnectorError> {
    let parsed =
        normalize_grvt_perp_instrument(&lookup.instrument).map_err(ConnectorError::unsupported)?;
    if lookup.order_id.is_none() && lookup.client_order_id.is_none() {
        return Err(ConnectorError::invalid_config(
            "grvt_order_lookup_requires_id",
        ));
    }
    if let Some(oid) = &lookup.order_id {
        if is_empty_grvt_order_id(Some(oid)) || !is_clean_text(oid) {
            return Err(ConnectorError::invalid_config("grvt_invalid_order_id"));
        }
    }
    if let Some(cid) = &lookup.client_order_id {
        if cid.is_empty() || !cid.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ConnectorError::invalid_config(
                "grvt_invalid_client_order_id",
            ));
        }
    }
    Ok(parsed.native)
}

fn build_order_lookup_body(sub_account_id: &str, lookup: &GrvtOrderLookup) -> Value {
    match (&lookup.order_id, &lookup.client_order_id) {
        (Some(oid), _) => json!({ "sub_account_id": sub_account_id, "order_id": oid }),
        (None, Some(cid)) => json!({ "sub_account_id": sub_account_id, "client_order_id": cid }),
        (None, None) => json!({ "sub_account_id": sub_account_id }),
    }
}
