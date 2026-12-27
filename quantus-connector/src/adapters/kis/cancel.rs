//! KIS verified single-order cancellation (`NoRetry::send` single POST, zero retries).
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Qty,
};
use rust_decimal::Decimal;
use serde_json::json;

use crate::{
    adapters::kis::{
        daily_orders::{reconcile_daily_orders, KisDailyOrderQuery},
        order_gate::{
            claim_kis_write, kis_cancel_fingerprint, record_kis_dispatch, send_authorized_post,
            KisAuthorizedWrite, KisClaimSlot, KisDispatchGrant, KisWriteError, KisWriteGuard,
            KisWriteOutcome,
        },
        orders::PreparedPost,
        us_ledger::{fetch_us_mock_open_orders, KisUsLedgerWindow},
        wire::{
            is_valid_kr_symbol, is_valid_us_symbol, kst_today_yyyymmdd, parse_kis_envelope,
            validate_mock_scope, validate_yyyymmdd, KisTransport,
        },
        write_policy::{
            authorize_kis_write, extract_ack_odno, market_currency, parse_whole_order_qty,
            parse_whole_qty, resolve_us_venue, validate_kis_write_guard_basics,
        },
        KisAckStatus, KisOrderStatus, KisUsVenue,
    },
    core::{ConnectorError, Market, Scope},
    order::OrderLedgerPort,
};

const KR_CANCEL_PATH: &str = "/uapi/domestic-stock/v1/trading/order-rvsecncl";
const US_CANCEL_PATH: &str = "/uapi/overseas-stock/v1/trading/order-rvsecncl";
const KR_CANCEL_MOCK_TR_ID: &str = "VTTC0803U";
const US_CANCEL_MOCK_TR_ID: &str = "VTTT1004U";

/// Single-order cancellation request against a verified open ledger row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisCancelRequest {
    pub order_id: String,
    pub symbol: String,
    pub quantity: Qty,
    pub trade_date: Option<String>,
    pub us_venue: Option<KisUsVenue>,
}

/// Sealed open-order ledger identity row constructed exclusively from broker GET responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisOpenOrderRef {
    order_id: String,
    symbol: String,
    remaining_qty: u64,
    branch_code: Option<String>,
    exchange_code: Option<String>,
}

/// Receipt proving KIS accepted a cancellation POST (NEVER proves original order cancellation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisCancelReceipt {
    pub original_order_id: String,
    pub cancel_order_id: String,
    pub symbol: String,
    pub market: Market,
    pub quantity: Qty,
    pub status: KisAckStatus,
    pub observed_at: UtcInstant,
}

struct VerifiedCancelTarget {
    branch_code: String,
}

pub(crate) fn authorize_cancel<C: Clock + ?Sized>(
    transport: &KisTransport,
    guard: &KisWriteGuard<'_>,
    request: &KisCancelRequest,
    clock: &C,
) -> Result<KisAuthorizedWrite, KisWriteError> {
    validate_kis_write_guard_basics(guard)?;
    if guard.intent_key.instrument_id != request.symbol {
        return Err(KisWriteError::invalid_config("kis_intent_symbol_mismatch"));
    }
    if guard.market_reference_price.is_some() {
        return Err(KisWriteError::invalid_config(
            "kis_cancel_forbids_reference_price",
        ));
    }
    let now = clock.now().map_err(|_| KisWriteError::ClockFailure)?;
    let _ = validate_cancel_preflight(transport, guard.scope, request, now)?;
    let fingerprint = kis_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
    let order_currency = market_currency(guard.scope.market)?;
    authorize_kis_write(guard, fingerprint, Decimal::ZERO, order_currency, now)
}

pub(crate) async fn cancel_order_against_rows<L, C>(
    transport: &KisTransport,
    auth: KisAuthorizedWrite,
    request: &KisCancelRequest,
    open_rows: &[KisOpenOrderRef],
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<KisWriteOutcome<KisCancelReceipt>, KisWriteError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let market = auth.permit.market;
    let cancel_qty = parse_whole_order_qty(&request.quantity)?;
    let matched = select_exact_open_row(open_rows, market, request, cancel_qty)?;
    if let Err(reason) = transport.check_token_valid(auth.now) {
        return Err(KisWriteError::invalid_config(reason));
    }
    let prepared = prepare_cancel_post(transport, market, request, cancel_qty, &matched)?;

    let grant = match claim_kis_write(ledger, auth, &request.quantity).await? {
        KisClaimSlot::Acquired(grant) => grant,
        KisClaimSlot::Existing(record) => {
            return Ok(KisWriteOutcome::AlreadyRecorded { record });
        }
    };
    let outcome = dispatch_cancel_post(
        transport, &grant, market, request, prepared, clock, deadline,
    )
    .await;
    let accepted = match &outcome {
        Observed::Known(receipt) => Some((
            receipt.cancel_order_id.clone(),
            receipt.quantity.clone(),
            receipt.observed_at,
        )),
        Observed::Unknown { .. } => None,
    };
    Ok(record_kis_dispatch(ledger, *grant, outcome, accepted, clock).await)
}

async fn dispatch_cancel_post<C: Clock + ?Sized>(
    transport: &KisTransport,
    grant: &KisDispatchGrant,
    market: Market,
    request: &KisCancelRequest,
    prepared: PreparedPost,
    clock: &C,
    deadline: Deadline,
) -> Observed<KisCancelReceipt> {
    let resp = match send_authorized_post(transport, grant, prepared, deadline).await {
        Ok(resp) => resp,
        Err(reason) => return Observed::Unknown { reason },
    };
    let envelope = match parse_kis_envelope(&resp) {
        Ok(map) => map,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Some(cancel_order_id) = extract_ack_odno(&envelope) else {
        return Observed::Unknown {
            reason: "kis_cancel_missing_odno".to_owned(),
        };
    };
    let Ok(observed_at) = clock.now() else {
        return Observed::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    Observed::Known(KisCancelReceipt {
        original_order_id: request.order_id.clone(),
        cancel_order_id,
        symbol: request.symbol.clone(),
        market,
        quantity: request.quantity.clone(),
        status: KisAckStatus::Accepted,
        observed_at,
    })
}

pub(crate) async fn load_open_orders_for_cancel<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    request: &KisCancelRequest,
    us_window: Option<&KisUsLedgerWindow>,
    clock: &C,
    deadline: Deadline,
) -> Result<Vec<KisOpenOrderRef>, KisWriteError> {
    match scope.market {
        Market::Kr => {
            let trade_date = match &request.trade_date {
                Some(d) => d.clone(),
                None => kst_today_yyyymmdd(clock.now().map_err(|_| KisWriteError::ClockFailure)?),
            };
            let query =
                KisDailyOrderQuery::all_for_date(trade_date).with_symbol(request.symbol.clone());
            match reconcile_daily_orders(transport, scope, &query, clock, deadline).await? {
                Observed::Unknown { reason } => Err(KisWriteError::ledger_unavailable(reason)),
                Observed::Known(report) => {
                    let mut refs = Vec::new();
                    for row in report.orders {
                        if matches!(row.status, KisOrderStatus::Open | KisOrderStatus::Partial) {
                            let rem = parse_whole_qty(&row.remaining_qty)
                                .map_err(|()| KisWriteError::invalid_config("invalid_rem"))?;
                            refs.push(KisOpenOrderRef {
                                order_id: row.order_id,
                                symbol: row.symbol,
                                remaining_qty: rem,
                                branch_code: row.branch_code,
                                exchange_code: None,
                            });
                        }
                    }
                    Ok(refs)
                }
            }
        }
        Market::Us => {
            match fetch_us_mock_open_orders(
                transport,
                scope,
                Some(&request.symbol),
                us_window,
                clock,
                deadline,
            )
            .await?
            {
                Observed::Unknown { reason } => Err(KisWriteError::ledger_unavailable(reason)),
                Observed::Known(snapshot) => {
                    let mut refs = Vec::new();
                    for row in snapshot.orders {
                        let rem = parse_whole_qty(&row.remaining_qty)
                            .map_err(|()| KisWriteError::invalid_config("invalid_rem"))?;
                        let trimmed_excg = row.exchange_code.trim();
                        let exchange_code =
                            (!trimmed_excg.is_empty()).then(|| trimmed_excg.to_owned());
                        refs.push(KisOpenOrderRef {
                            order_id: row.order_id,
                            symbol: row.symbol,
                            remaining_qty: rem,
                            branch_code: row.branch_code,
                            exchange_code,
                        });
                    }
                    Ok(refs)
                }
            }
        }
        Market::Crypto => Err(KisWriteError::unsupported("unsupported_market")),
    }
}

fn validate_cancel_preflight(
    transport: &KisTransport,
    scope: &Scope,
    request: &KisCancelRequest,
    now: UtcInstant,
) -> Result<u64, ConnectorError> {
    match scope.market {
        Market::Kr => {
            validate_mock_scope(scope, Market::Kr)?;
            if !is_valid_kr_symbol(&request.symbol) {
                return Err(ConnectorError::unsupported("invalid_kr_stock_symbol"));
            }
            if let Some(date) = &request.trade_date {
                if !validate_yyyymmdd(date) {
                    return Err(ConnectorError::invalid_config("invalid_kis_trade_date"));
                }
                if date != &kst_today_yyyymmdd(now) {
                    return Err(ConnectorError::unsupported(
                        "kis_cancel_non_today_trade_date",
                    ));
                }
            }
        }
        Market::Us => {
            validate_mock_scope(scope, Market::Us)?;
            if !is_valid_us_symbol(&request.symbol) {
                return Err(ConnectorError::unsupported("invalid_us_stock_symbol"));
            }
            let _ = resolve_us_venue(transport.us_venue, request.us_venue)?;
        }
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    }
    if request.order_id.trim().is_empty() || request.order_id.trim() != request.order_id {
        return Err(ConnectorError::invalid_config("invalid_kis_order_id"));
    }
    parse_whole_order_qty(&request.quantity)
}

fn select_exact_open_row(
    open_rows: &[KisOpenOrderRef],
    market: Market,
    request: &KisCancelRequest,
    cancel_qty: u64,
) -> Result<VerifiedCancelTarget, KisWriteError> {
    let matches: Vec<&KisOpenOrderRef> = open_rows
        .iter()
        .filter(|row| row.order_id == request.order_id && row.symbol == request.symbol)
        .collect();
    let row = match matches.as_slice() {
        [] => {
            return Err(KisWriteError::unsupported(
                "kis_cancel_open_order_not_found",
            ));
        }
        [only] => *only,
        _ => {
            return Err(KisWriteError::unsupported(
                "kis_cancel_ambiguous_open_order",
            ));
        }
    };
    if market == Market::Us {
        let Some(req_venue) = request.us_venue else {
            return Err(KisWriteError::unsupported("kis_us_venue_required"));
        };
        let expected_excg = req_venue.as_order_excg_cd();
        let venue_matches = row
            .exchange_code
            .as_deref()
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .is_some_and(|code| code.eq_ignore_ascii_case(expected_excg));
        if !venue_matches {
            return Err(KisWriteError::unsupported("kis_cancel_us_venue_mismatch"));
        }
    }
    if cancel_qty > row.remaining_qty {
        return Err(KisWriteError::unsupported(
            "kis_cancel_qty_exceeds_remaining",
        ));
    }
    let Some(branch) = row
        .branch_code
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
    else {
        return Err(KisWriteError::ledger_unavailable(
            "kis_cancel_missing_branch_id",
        ));
    };
    Ok(VerifiedCancelTarget {
        branch_code: branch.to_owned(),
    })
}

fn prepare_cancel_post(
    transport: &KisTransport,
    market: Market,
    request: &KisCancelRequest,
    cancel_qty: u64,
    target: &VerifiedCancelTarget,
) -> Result<PreparedPost, ConnectorError> {
    match market {
        Market::Kr => {
            let payload = json!({
                "CANO": transport.account.cano,
                "ACNT_PRDT_CD": transport.account.acnt_prdt_cd,
                "KRX_FWDG_ORD_ORGNO": target.branch_code,
                "ORGN_ODNO": request.order_id,
                "ORD_DVSN": "00",
                "RVSE_CNCL_DVSN_CD": "02",
                "ORD_QTY": cancel_qty.to_string(),
                "ORD_UNPR": "0",
                "QTY_ALL_ORD_YN": "N",
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| ConnectorError::invalid_config("kis_cancel_body_serialize_failed"))?;
            Ok(PreparedPost {
                path: KR_CANCEL_PATH,
                tr_id: KR_CANCEL_MOCK_TR_ID,
                body,
            })
        }
        Market::Us => {
            let venue = resolve_us_venue(transport.us_venue, request.us_venue)?;
            let payload = json!({
                "CANO": transport.account.cano,
                "ACNT_PRDT_CD": transport.account.acnt_prdt_cd,
                "KRX_FWDG_ORD_ORGNO": target.branch_code,
                "ORGN_ODNO": request.order_id,
                "PDNO": request.symbol,
                "ORD_DVSN": "00",
                "RVSE_CNCL_DVSN_CD": "02",
                "ORD_QTY": cancel_qty.to_string(),
                "OVRS_ORD_UNPR": "0",
                "OVRS_EXCG_CD": venue.as_order_excg_cd(),
                "ORD_SVR_DVSN_CD": "0",
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| ConnectorError::invalid_config("kis_cancel_body_serialize_failed"))?;
            Ok(PreparedPost {
                path: US_CANCEL_PATH,
                tr_id: US_CANCEL_MOCK_TR_ID,
                body,
            })
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}
