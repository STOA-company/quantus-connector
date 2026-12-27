//! NH read-only paginated KR (`balance`) and US (`balance` + `margin`) conservative cash balances.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::{
    adapters::nh::{
        env::validate_nh_read_scope,
        http::NhTransport,
        json::{NhJson, NhJsonObject},
        read_parse::{currency_for_market, decimal_to_money, parse_non_negative_decimal},
    },
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError, Market, Product,
        Scope, Venue,
    },
};

pub(crate) const KR_BALANCE_PATH: &str = "/krstock/inquiry/v1/balance";
pub(crate) const US_BALANCE_PATH: &str = "/gbstock/inquiry/v1/balance";
const US_MARGIN_PATH: &str = "/gbstock/inquiry/v1/margin";

#[derive(Serialize)]
pub(crate) struct KrBalanceInput<'a> {
    act_no: &'a str,
    bnc_bse_cd: &'static str,
    ltg_aot_dit_cd: &'static str,
    aet_bse: &'static str,
    qut_dit_cd: &'static str,
    aly_qut_cd: &'static str,
}

#[derive(Serialize)]
pub(crate) struct UsBalanceInput<'a> {
    act_no: &'a str,
    qut_iqr_dit_cd: &'static str,
    fc_sec_trd_nat_cd: &'static str,
    cur_cd: &'static str,
    xns_dit_cd: &'static str,
}

#[derive(Serialize)]
struct UsMarginInput<'a> {
    act_no: &'a str,
}

/// Queries paginated NH KR (`balance`) or US (`balance` + `margin`) conservative cash balances.
pub(crate) async fn balances<C: Clock + ?Sized>(
    transport: &NhTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    cash(transport, scope, clock, deadline).await
}

pub(crate) async fn cash<C: Clock + ?Sized>(
    transport: &NhTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_nh_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_account_ref(scope) {
        return Ok(Observed::Unknown { reason });
    }
    match scope.market {
        Market::Kr => fetch_kr_balances(transport, clock, deadline).await,
        Market::Us => fetch_us_balances(transport, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) fn kr_balance_input(transport: &NhTransport) -> KrBalanceInput<'_> {
    KrBalanceInput {
        act_no: transport.account_no(),
        bnc_bse_cd: "5",
        ltg_aot_dit_cd: "9",
        aet_bse: "1",
        qut_dit_cd: transport.kr_venue.as_wire_str(),
        aly_qut_cd: "2",
    }
}

pub(crate) fn us_balance_input(transport: &NhTransport) -> UsBalanceInput<'_> {
    UsBalanceInput {
        act_no: transport.account_no(),
        qut_iqr_dit_cd: "1",
        fc_sec_trd_nat_cd: "200",
        cur_cd: "USD",
        xns_dit_cd: "0",
    }
}

async fn fetch_kr_balances<C: Clock + ?Sized>(
    transport: &NhTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    let collected = match transport
        .collect_paginated_pages(
            false,
            KR_BALANCE_PATH,
            &kr_balance_input(transport),
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    for (page, _) in &collected.items {
        if let Some(out1) = page.get("Output_1") {
            if !out1.is_array() {
                return Ok(Observed::Unknown {
                    reason: "nh_kr_balance_invalid_output_1".to_owned(),
                });
            }
        }
    }
    let Some((last_page, _)) = collected.items.last() else {
        return Ok(Observed::Unknown {
            reason: "nh_kr_balance_empty_pages".to_owned(),
        });
    };
    let Some(summary) = last_page.get("Output_0").and_then(NhJson::as_object) else {
        return Ok(Observed::Unknown {
            reason: "nh_kr_balance_missing_output_0".to_owned(),
        });
    };
    match build_kr_balance_snapshot(summary, collected.last_observed_at) {
        Ok(snap) => Ok(Observed::Known(snap)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn build_kr_balance_snapshot(
    summary: &NhJsonObject,
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    let dca = parse_non_negative_decimal(summary.get("dca"), "dca")?;
    let mut cash = dca;
    let mut has_orderable = false;
    for key in ["orr_pbl_amt4", "orr_pbl_amt"] {
        if let Some(val) = summary.get(key) {
            let dec = parse_non_negative_decimal(Some(val), key)?;
            cash = cash.min(dec);
            has_orderable = true;
        }
    }
    if !has_orderable {
        return Err("nh_kr_balance_missing_orderable_cash".to_owned());
    }
    let _ = parse_non_negative_decimal(summary.get("tot_eal_amt"), "tot_eal_amt")?;
    let krw = currency_for_market(Market::Kr)?;
    Ok(BalanceSnapshot {
        provider: Venue::Nh,
        market: Market::Kr,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: krw.clone(),
            free: decimal_to_money(cash, &krw, "cash_available")?,
            locked: decimal_to_money(Decimal::ZERO, &krw, "locked")?,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

async fn fetch_us_balances<C: Clock + ?Sized>(
    transport: &NhTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    let bal_pages = match transport
        .collect_paginated_pages(
            false,
            US_BALANCE_PATH,
            &us_balance_input(transport),
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let Some((last_bal, _)) = bal_pages.items.last() else {
        return Ok(Observed::Unknown {
            reason: "nh_us_balance_empty_pages".to_owned(),
        });
    };
    let Some(summary) = last_bal.get("Output_0").and_then(NhJson::as_object) else {
        return Ok(Observed::Unknown {
            reason: "nh_us_balance_missing_output_0".to_owned(),
        });
    };
    if let Err(reason) = parse_non_negative_decimal(summary.get("fc_eal_amt"), "fc_eal_amt") {
        return Ok(Observed::Unknown { reason });
    }
    let margin_pages = match transport
        .collect_paginated_pages(
            false,
            US_MARGIN_PATH,
            &UsMarginInput {
                act_no: transport.account_no(),
            },
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    match build_us_balance_snapshot(&margin_pages.items, margin_pages.last_observed_at) {
        Ok(snap) => Ok(Observed::Known(snap)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn build_us_balance_snapshot(
    margin_pages: &[(NhJsonObject, String)],
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    let mut usd_rows = Vec::new();
    for (page, rsp_cd) in margin_pages {
        let rows = match page.get("Output_0") {
            Some(NhJson::Array(arr)) => arr.as_slice(),
            None | Some(NhJson::Null) if rsp_cd == "13578" => &[],
            _ => return Err("nh_us_margin_invalid_output_0".to_owned()),
        };
        for item in rows {
            let Some(row) = item.as_object() else {
                return Err("nh_us_margin_invalid_row".to_owned());
            };
            if row.get("cur_cd").and_then(NhJson::as_str) == Some("USD") {
                usd_rows.push(row);
            }
        }
    }
    let [usd_row] = usd_rows.as_slice() else {
        return Err("nh_us_usd_cash_absent_or_ambiguous".to_owned());
    };
    let fc_dca = parse_non_negative_decimal(usd_row.get("fc_dca"), "fc_dca")?;
    let fc_drn = parse_non_negative_decimal(usd_row.get("fc_drn_pbl_amt"), "fc_drn_pbl_amt")?;
    let cash = fc_dca.min(fc_drn);
    let usd = currency_for_market(Market::Us)?;
    Ok(BalanceSnapshot {
        provider: Venue::Nh,
        market: Market::Us,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: usd.clone(),
            free: decimal_to_money(cash, &usd, "cash_available")?,
            locked: decimal_to_money(Decimal::ZERO, &usd, "locked")?,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}
