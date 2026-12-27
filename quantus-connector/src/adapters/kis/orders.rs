//! KIS single-POST order placement client (`NoRetry::send`, 0 retries).
use std::fmt;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Price, Qty,
};
use rust_decimal::Decimal;
use serde_json::json;

use crate::{
    adapters::kis::{
        cancel::{self, KisCancelReceipt, KisCancelRequest, KisOpenOrderRef},
        order_gate::{
            check_existing_kis_write, claim_kis_write, kis_order_fingerprint, record_kis_dispatch,
            send_authorized_post, KisAuthorizedWrite, KisClaimSlot, KisDispatchGrant,
            KisWriteError, KisWriteGuard, KisWriteOutcome,
        },
        us_ledger::KisUsLedgerWindow,
        wire::{
            is_valid_kr_symbol, is_valid_us_symbol, parse_kis_envelope, validate_mock_scope,
            KisTransport,
        },
        write_policy::{
            authorize_kis_write, compute_order_notional, extract_ack_odno, parse_whole_order_qty,
            resolve_us_venue, validate_kis_write_guard_basics,
        },
        KisAckStatus, KisConfig, KisOrderType, KisUsVenue,
    },
    core::{parse_strict_decimal, ConnectorError, Market, Scope},
    order::{OrderLedgerPort, OrderSide},
};

const KR_ORDER_PATH: &str = "/uapi/domestic-stock/v1/trading/order-cash";
const US_ORDER_PATH: &str = "/uapi/overseas-stock/v1/trading/order";
const KR_BUY_MOCK_TR_ID: &str = "VTTC0802U";
const KR_SELL_MOCK_TR_ID: &str = "VTTC0801U";
const US_BUY_MOCK_TR_ID: &str = "VTTT1002U";
const US_SELL_MOCK_TR_ID: &str = "VTTT1006U";

/// Single-POST KIS order placement request (whole shares only; US requires limit + venue).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: KisOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub us_venue: Option<KisUsVenue>,
}

/// Receipt proving KIS accepted a single order POST (`rt_cd == "0"` and `ODNO` present).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisOrderReceipt {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: OrderSide,
    pub order_type: KisOrderType,
    pub quantity: Qty,
    pub price: Option<Price>,
    pub status: KisAckStatus,
    pub observed_at: UtcInstant,
}

/// Dedicated KIS single-POST order/cancel client separated from `Broker<ReadOnly>`.
pub struct KisOrderClient {
    transport: KisTransport,
}

impl fmt::Debug for KisOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KisOrderClient")
            .field("origin", &self.transport.origin)
            .field("us_venue", &self.transport.us_venue)
            .finish()
    }
}

impl KisOrderClient {
    pub fn new(config: KisConfig) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: KisTransport::new(config)?,
        })
    }

    /// Enforces policy, approval, token binding, and atomic ledger claim before dispatching at
    /// most one HTTP `POST` for a KR or US mock/paper order (zero retries).
    pub async fn place_order<L, C>(
        &self,
        guard: &KisWriteGuard<'_>,
        request: &KisOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KisWriteOutcome<KisOrderReceipt>, KisWriteError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_kis_write_guard_basics(guard)?;
        if guard.intent_key.instrument_id != request.symbol {
            return Err(KisWriteError::invalid_config("kis_intent_symbol_mismatch"));
        }
        if guard.intent_key.side != request.side {
            return Err(KisWriteError::invalid_config("kis_intent_side_mismatch"));
        }
        let prepared = prepare_order_post(&self.transport, guard.scope, request)?;
        let (notional, order_currency) =
            compute_order_notional(guard.scope, request, guard.market_reference_price)?;
        let fingerprint = kis_order_fingerprint(
            guard.scope,
            guard.intent_key,
            request,
            guard.market_reference_price,
        )?;
        let now = clock.now().map_err(|_| KisWriteError::ClockFailure)?;
        let auth = authorize_kis_write(guard, fingerprint, notional, order_currency, now)?;
        if let Err(reason) = self.transport.check_token_valid(now) {
            return Err(KisWriteError::invalid_config(reason));
        }

        let grant = match claim_kis_write(ledger, auth, &request.quantity).await? {
            KisClaimSlot::Acquired(grant) => grant,
            KisClaimSlot::Existing(record) => {
                return Ok(KisWriteOutcome::AlreadyRecorded { record });
            }
        };
        let outcome = dispatch_order_post(
            &self.transport,
            &grant,
            guard.scope.market,
            request,
            prepared,
            clock,
            deadline,
        )
        .await;
        let accepted = match &outcome {
            Observed::Known(receipt) => Some((
                receipt.order_id.clone(),
                receipt.quantity.clone(),
                receipt.observed_at,
            )),
            Observed::Unknown { .. } => None,
        };
        Ok(record_kis_dispatch(ledger, *grant, outcome, accepted, clock).await)
    }

    /// Enforces policy and approval, checks the ledger for an existing intent before reading open
    /// orders over `GET`, verifies exact `(odno, pdno)` match, US venue, quantity bound, and
    /// branch code, confirms token validity, then atomically claims the ledger and dispatches at
    /// most one cancel `POST` (zero retries).
    pub async fn cancel_order<L, C>(
        &self,
        guard: &KisWriteGuard<'_>,
        request: &KisCancelRequest,
        us_window: Option<&KisUsLedgerWindow>,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KisWriteOutcome<KisCancelReceipt>, KisWriteError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let auth = cancel::authorize_cancel(&self.transport, guard, request, clock)?;
        if let Some(record) = check_existing_kis_write(ledger, &auth).await? {
            return Ok(KisWriteOutcome::AlreadyRecorded { record });
        }
        let open_rows = cancel::load_open_orders_for_cancel(
            &self.transport,
            guard.scope,
            request,
            us_window,
            clock,
            deadline,
        )
        .await?;
        self.cancel_order_against_rows(auth, request, &open_rows, ledger, clock, deadline)
            .await
    }

    /// Crate-private cancel dispatch against GET-verified open-order rows after write authorization.
    pub(crate) async fn cancel_order_against_rows<L, C>(
        &self,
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
        cancel::cancel_order_against_rows(
            &self.transport,
            auth,
            request,
            open_rows,
            ledger,
            clock,
            deadline,
        )
        .await
    }
}

async fn dispatch_order_post<C: Clock + ?Sized>(
    transport: &KisTransport,
    grant: &KisDispatchGrant,
    market: Market,
    request: &KisOrderRequest,
    prepared: PreparedPost,
    clock: &C,
    deadline: Deadline,
) -> Observed<KisOrderReceipt> {
    let resp = match send_authorized_post(transport, grant, prepared, deadline).await {
        Ok(resp) => resp,
        Err(reason) => return Observed::Unknown { reason },
    };
    let envelope = match parse_kis_envelope(&resp) {
        Ok(map) => map,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Some(order_id) = extract_ack_odno(&envelope) else {
        return Observed::Unknown {
            reason: "kis_order_missing_odno".to_owned(),
        };
    };
    let Ok(observed_at) = clock.now() else {
        return Observed::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    Observed::Known(KisOrderReceipt {
        order_id,
        symbol: request.symbol.clone(),
        market,
        side: request.side,
        order_type: request.order_type,
        quantity: request.quantity.clone(),
        price: request.price.clone(),
        status: KisAckStatus::Accepted,
        observed_at,
    })
}

pub(crate) struct PreparedPost {
    pub(crate) path: &'static str,
    pub(crate) tr_id: &'static str,
    pub(crate) body: Vec<u8>,
}

fn prepare_order_post(
    transport: &KisTransport,
    scope: &Scope,
    request: &KisOrderRequest,
) -> Result<PreparedPost, ConnectorError> {
    match scope.market {
        Market::Kr => {
            validate_mock_scope(scope, Market::Kr)?;
            let qty_u64 = parse_whole_order_qty(&request.quantity)?;
            prepare_kr_order_post(transport, request, qty_u64)
        }
        Market::Us => {
            validate_mock_scope(scope, Market::Us)?;
            let qty_u64 = parse_whole_order_qty(&request.quantity)?;
            prepare_us_order_post(transport, request, qty_u64)
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

fn prepare_kr_order_post(
    transport: &KisTransport,
    request: &KisOrderRequest,
    qty: u64,
) -> Result<PreparedPost, ConnectorError> {
    if !is_valid_kr_symbol(&request.symbol) {
        return Err(ConnectorError::unsupported("invalid_kr_stock_symbol"));
    }
    let (ord_dvsn, ord_unpr) = match request.order_type {
        KisOrderType::Limit => {
            let Some(price) = &request.price else {
                return Err(ConnectorError::invalid_config("kis_limit_price_required"));
            };
            if price.currency().as_str() != "KRW" {
                return Err(ConnectorError::unsupported("unsupported_currency"));
            }
            let dec = parse_positive_price_dec(price)?;
            if !dec.fract().is_zero() {
                return Err(ConnectorError::invalid_config(
                    "kis_kr_price_must_be_whole_won",
                ));
            }
            let whole = u64::try_from(dec)
                .map_err(|_| ConnectorError::invalid_config("kis_kr_price_overflow"))?;
            ("00", whole.to_string())
        }
        KisOrderType::Market => {
            if request.price.is_some() {
                return Err(ConnectorError::invalid_config(
                    "kis_market_order_must_not_specify_price",
                ));
            }
            ("01", "0".to_owned())
        }
        KisOrderType::AfterHoursClose => {
            if request.price.is_some() {
                return Err(ConnectorError::invalid_config(
                    "kis_close_order_must_not_specify_price",
                ));
            }
            ("06", "0".to_owned())
        }
    };
    let tr_id = match request.side {
        OrderSide::Buy => KR_BUY_MOCK_TR_ID,
        OrderSide::Sell => KR_SELL_MOCK_TR_ID,
    };
    let payload = json!({
        "CANO": transport.account.cano,
        "ACNT_PRDT_CD": transport.account.acnt_prdt_cd,
        "PDNO": request.symbol,
        "ORD_DVSN": ord_dvsn,
        "ORD_QTY": qty.to_string(),
        "ORD_UNPR": ord_unpr,
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|_| ConnectorError::invalid_config("kis_order_body_serialize_failed"))?;
    Ok(PreparedPost {
        path: KR_ORDER_PATH,
        tr_id,
        body,
    })
}

fn prepare_us_order_post(
    transport: &KisTransport,
    request: &KisOrderRequest,
    qty: u64,
) -> Result<PreparedPost, ConnectorError> {
    if !is_valid_us_symbol(&request.symbol) {
        return Err(ConnectorError::unsupported("invalid_us_stock_symbol"));
    }
    match request.order_type {
        KisOrderType::Limit => {}
        KisOrderType::Market => {
            return Err(ConnectorError::unsupported(
                "kis_us_market_order_unsupported",
            ));
        }
        KisOrderType::AfterHoursClose => {
            return Err(ConnectorError::unsupported(
                "kis_us_close_order_unsupported",
            ));
        }
    }
    let venue = resolve_us_venue(transport.us_venue, request.us_venue)?;
    let Some(price) = &request.price else {
        return Err(ConnectorError::invalid_config("kis_limit_price_required"));
    };
    if price.currency().as_str() != "USD" {
        return Err(ConnectorError::unsupported("unsupported_currency"));
    }
    let price_dec = parse_positive_price_dec(price)?;
    let tr_id = match request.side {
        OrderSide::Buy => US_BUY_MOCK_TR_ID,
        OrderSide::Sell => US_SELL_MOCK_TR_ID,
    };
    let payload = json!({
        "CANO": transport.account.cano,
        "ACNT_PRDT_CD": transport.account.acnt_prdt_cd,
        "OVRS_EXCG_CD": venue.as_order_excg_cd(),
        "PDNO": request.symbol,
        "ORD_QTY": qty.to_string(),
        "ORD_DVSN": "00",
        "OVRS_ORD_UNPR": price_dec.normalize().to_string(),
        "ORD_SVR_DVSN_CD": "0",
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|_| ConnectorError::invalid_config("kis_order_body_serialize_failed"))?;
    Ok(PreparedPost {
        path: US_ORDER_PATH,
        tr_id,
        body,
    })
}

fn parse_positive_price_dec(price: &Price) -> Result<Decimal, ConnectorError> {
    let Some(dec) = parse_strict_decimal(&price.amount()) else {
        return Err(ConnectorError::invalid_config("kis_invalid_order_price"));
    };
    if dec <= Decimal::ZERO {
        return Err(ConnectorError::invalid_config(
            "kis_non_positive_order_price",
        ));
    }
    Ok(dec)
}
