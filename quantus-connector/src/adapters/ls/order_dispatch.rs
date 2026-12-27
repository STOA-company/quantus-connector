//! Final grant and wire verification at the LS POST boundary.
use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::ls::{
        http::LsPostError,
        order::{LsCancelDispatchOutcome, LsNewOrderRequest, LsOrderDispatchOutcome},
        order_client::LsOrderClient,
        order_gate::{verify_grant_before_send, LsDispatchGrant},
        order_wire::{parse_new_order_wire_response, verify_new_order_wire, PreparedLsOrderWire},
        order_wire_cancel::{
            parse_cancel_wire_response, verify_cancel_order_wire, PreparedLsCancelWire,
        },
    },
    Scope,
};

impl LsOrderClient {
    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: LsDispatchGrant,
        scope: &Scope,
        request: &LsNewOrderRequest,
        mut prepared: PreparedLsOrderWire,
        clock: &C,
        deadline: Deadline,
    ) -> LsOrderDispatchOutcome {
        if let Err(err) =
            verify_grant_before_send(&grant, scope).and_then(|()| verify_new_order_wire(&prepared))
        {
            return LsOrderDispatchOutcome::NotSent {
                reason: err.to_string(),
            };
        }
        let resp = match self
            .transport
            .post_write(
                prepared.path,
                prepared.tr_cd,
                std::mem::take(&mut prepared.body),
                deadline,
            )
            .await
        {
            Ok(resp) => resp,
            Err(LsPostError::PreSend(reason)) => return LsOrderDispatchOutcome::NotSent { reason },
            Err(LsPostError::Transport(reason)) => {
                return LsOrderDispatchOutcome::Unknown { reason }
            }
        };
        let Ok(observed_at) = clock.now() else {
            return LsOrderDispatchOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
            };
        };
        parse_new_order_wire_response(resp.status, &resp.body, &prepared, request, observed_at)
    }

    pub(crate) async fn dispatch_cancel_order_wire<C: Clock + ?Sized>(
        &self,
        grant: LsDispatchGrant,
        scope: &Scope,
        quantity: &qb_types::Qty,
        mut prepared: PreparedLsCancelWire,
        clock: &C,
        deadline: Deadline,
    ) -> LsCancelDispatchOutcome {
        if let Err(err) = verify_grant_before_send(&grant, scope)
            .and_then(|()| verify_cancel_order_wire(&prepared))
        {
            return LsCancelDispatchOutcome::NotSent {
                reason: err.to_string(),
            };
        }
        let resp = match self
            .transport
            .post_write(
                prepared.path,
                prepared.tr_cd,
                std::mem::take(&mut prepared.body),
                deadline,
            )
            .await
        {
            Ok(resp) => resp,
            Err(LsPostError::PreSend(reason)) => {
                return LsCancelDispatchOutcome::NotSent { reason }
            }
            Err(LsPostError::Transport(reason)) => {
                return LsCancelDispatchOutcome::Unknown { reason };
            }
        };
        let Ok(observed_at) = clock.now() else {
            return LsCancelDispatchOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
            };
        };
        parse_cancel_wire_response(resp.status, &resp.body, &prepared, quantity, observed_at)
    }
}
