//! Crate-private raw wire dispatch methods for [`BinanceOrderClient`] (unreachable outside crate).
use qb_http_client::Method;
use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::binance::{
        order_client::BinanceOrderClient,
        order_fingerprint::map_connector_error,
        order_gate::{verify_binance_token_binding, BinanceDispatchGrant},
        order_outcomes::{
            BinanceAlgoDispatchOutcome, BinanceCancelAlgoOutcome, BinanceCancelOutcome,
            BinanceOrderDispatchOutcome, BinanceOrderError,
        },
        order_reply::{
            parse_attached_exit_response, parse_cancel_algo_response, parse_cancel_order_response,
            parse_create_order_response,
        },
        order_wire::{
            verify_attached_exit_wire, verify_cancel_algo_wire, verify_cancel_order_wire,
            verify_new_order_wire, PreparedAlgoExitWire, PreparedCancelAlgoWire,
            PreparedCancelWire, PreparedNewOrderWire,
        },
    },
    core::Scope,
};

impl BinanceOrderClient {
    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: BinanceDispatchGrant,
        scope: &Scope,
        prepared: PreparedNewOrderWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceOrderDispatchOutcome, BinanceOrderError> {
        self.guard_client_pre_send(scope)?;
        verify_binance_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_new_order_wire(&prepared)?;
        let refs: Vec<(&str, &str)> = prepared
            .params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        match self
            .transport
            .send_signed_write_raw(scope, Method::POST, prepared.path, &refs, clock, deadline)
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_create_order_response(
                resp.status,
                &resp.body,
                &prepared.expected_native,
                &prepared.expected_client_order_id,
            )),
            Err(err) => Ok(BinanceOrderDispatchOutcome::Unknown { reason: err.reason }),
        }
    }

    pub(crate) async fn dispatch_cancel_order_wire<C: Clock + ?Sized>(
        &self,
        grant: BinanceDispatchGrant,
        scope: &Scope,
        prepared: PreparedCancelWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceCancelOutcome, BinanceOrderError> {
        self.guard_client_pre_send(scope)?;
        verify_binance_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_cancel_order_wire(&prepared)?;
        let refs: Vec<(&str, &str)> = prepared
            .params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        match self
            .transport
            .send_signed_write_raw(scope, Method::DELETE, prepared.path, &refs, clock, deadline)
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_cancel_order_response(
                resp.status,
                &resp.body,
                &prepared.expected_native,
                &prepared.expected_order_id,
            )),
            Err(err) => Ok(BinanceCancelOutcome::Unknown { reason: err.reason }),
        }
    }

    pub(crate) async fn dispatch_attached_exit_wire<C: Clock + ?Sized>(
        &self,
        grant: BinanceDispatchGrant,
        scope: &Scope,
        prepared: PreparedAlgoExitWire,
        parent_client_order_id: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceAlgoDispatchOutcome, BinanceOrderError> {
        self.guard_client_pre_send(scope)?;
        verify_binance_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_attached_exit_wire(&prepared)?;
        let refs: Vec<(&str, &str)> = prepared
            .params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        match self
            .transport
            .send_signed_write_raw(scope, Method::POST, prepared.path, &refs, clock, deadline)
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_attached_exit_response(
                resp.status,
                &resp.body,
                &prepared.expected_client_algo_id,
                parent_client_order_id,
            )),
            Err(err) => Ok(BinanceAlgoDispatchOutcome::Unknown { reason: err.reason }),
        }
    }

    pub(crate) async fn dispatch_cancel_algo_wire<C: Clock + ?Sized>(
        &self,
        grant: BinanceDispatchGrant,
        scope: &Scope,
        prepared: PreparedCancelAlgoWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceCancelAlgoOutcome, BinanceOrderError> {
        self.guard_client_pre_send(scope)?;
        verify_binance_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_cancel_algo_wire(&prepared)?;
        let refs: Vec<(&str, &str)> = prepared
            .params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        match self
            .transport
            .send_signed_write_raw(scope, Method::DELETE, prepared.path, &refs, clock, deadline)
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_cancel_algo_response(
                resp.status,
                &resp.body,
                &prepared.expected_algo_id,
            )),
            Err(err) => Ok(BinanceCancelAlgoOutcome::Unknown { reason: err.reason }),
        }
    }
}
