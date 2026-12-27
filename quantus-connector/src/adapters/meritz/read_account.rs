//! Read-only Meritz KR (`/accounts/v1/me/deposit`) and US (`/trading/v1/overseas/orders/estimate`) cash balances.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed,
};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::meritz::{
        env::validate_meritz_read_scope,
        http::{extract_data_rows, MeritzTransport},
        parse::{currency_for_market, decimal_to_money, parse_non_negative_decimal},
    },
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError, Market, Scope,
        Venue,
    },
};

pub(crate) async fn fetch_balances<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    fetch_cash(transport, scope, clock, deadline).await
}

pub(crate) async fn fetch_cash<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_meritz_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_bound_account(scope) {
        return Ok(Observed::Unknown { reason });
    }
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    match scope.market {
        Market::Kr => fetch_kr_balance(transport, scope, now, clock, deadline).await,
        Market::Us => fetch_us_balance(transport, scope, now, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_balance<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    now: UtcInstant,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    let env = match transport
        .get_read_object("/accounts/v1/me/deposit", &[], now, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let Some(data) = env.get("data").and_then(Value::as_object) else {
        return Ok(Observed::Unknown {
            reason: "meritz_kr_deposit_missing_data".to_owned(),
        });
    };
    let able =
        match parse_non_negative_decimal(data.get("oder_able_cash_amt"), "oder_able_cash_amt") {
            Ok(d) => d,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
    let tfam = match parse_non_negative_decimal(data.get("tfam"), "tfam") {
        Ok(d) => d,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let krw = currency_for_market(Market::Kr).map_err(ConnectorError::invalid_config)?;
    Ok(build_cash_balance(scope, &krw, able, tfam, observed_at))
}

async fn fetch_us_balance<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    now: UtcInstant,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    let params = [("intg_marg_iqry_yn", "N".to_owned())];
    let env = match transport
        .get_read_object(
            "/trading/v1/overseas/orders/estimate",
            &params,
            now,
            deadline,
        )
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let rows = match extract_data_rows(&env) {
        Ok(rows) => rows,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let usd_rows: Vec<&Map<String, Value>> = rows
        .iter()
        .filter(|row| row.get("crcd").and_then(Value::as_str) == Some("USD"))
        .collect();
    let [usd_row] = usd_rows.as_slice() else {
        return Ok(Observed::Unknown {
            reason: "meritz_us_estimate_requires_single_usd_row".to_owned(),
        });
    };
    let able = match parse_non_negative_decimal(
        usd_row.get("oder_crnc_oder_able_camt"),
        "oder_crnc_oder_able_camt",
    ) {
        Ok(d) => d,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let stnd = match parse_non_negative_decimal(usd_row.get("stnd_deps_camt"), "stnd_deps_camt") {
        Ok(d) => d,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let usd = currency_for_market(Market::Us).map_err(ConnectorError::invalid_config)?;
    Ok(build_cash_balance(scope, &usd, able, stnd, observed_at))
}

fn build_cash_balance(
    scope: &Scope,
    currency: &Currency,
    orderable: Decimal,
    total_cash: Decimal,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let free_dec = orderable.min(total_cash);
    let locked_dec = (total_cash - free_dec).max(Decimal::ZERO);
    let free = match decimal_to_money(free_dec, currency, "free") {
        Ok(m) => m,
        Err(reason) => return Observed::Unknown { reason },
    };
    let locked = match decimal_to_money(locked_dec, currency, "locked") {
        Ok(m) => m,
        Err(reason) => return Observed::Unknown { reason },
    };
    Observed::Known(BalanceSnapshot {
        provider: Venue::Meritz,
        market: scope.market,
        product: scope.product,
        entries: vec![AssetBalance {
            asset: currency.clone(),
            free,
            locked,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}
