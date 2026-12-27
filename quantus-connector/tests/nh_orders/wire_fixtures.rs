//! NH write ACK and parent-inquiry contract responses for loopback tests.
use serde::Serialize;

use crate::{
    order_schemas::{NhEnvelope, NhKrOrderRow, NhMessageBlock, NhUsOrderRow},
    server::{json_paged, json_reply, MockReply},
};

#[derive(Serialize)]
#[serde(untagged)]
pub enum OrderAck {
    Kr { mkt_orr_no: &'static str },
    Us { orr_no: &'static str },
}

pub fn kr_ack(order_no: &'static str) -> Result<MockReply, serde_json::Error> {
    json_reply(
        200,
        &NhEnvelope::ok_out0(OrderAck::Kr {
            mkt_orr_no: order_no,
        }),
    )
}

pub fn us_ack(order_no: &'static str) -> Result<MockReply, serde_json::Error> {
    json_reply(200, &NhEnvelope::ok_out0(OrderAck::Us { orr_no: order_no }))
}

pub fn kr_ack_message(
    code: &'static str,
    order_no: &'static str,
    rsp_msg: &'static str,
    usr_msg: Option<&'static str>,
) -> Result<MockReply, serde_json::Error> {
    let mut envelope = NhEnvelope::with_code_out0(
        code,
        OrderAck::Kr {
            mkt_orr_no: order_no,
        },
    );
    envelope.rsp_msg = Some(rsp_msg);
    envelope.message = usr_msg.map(|usr_msg| NhMessageBlock {
        usr_msg: Some(usr_msg),
    });
    json_reply(200, &envelope)
}

#[derive(Serialize)]
pub struct KrInquiryRow {
    #[serde(flatten)]
    pub order: NhKrOrderRow,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mkt_orr_no: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orr_dt: Option<&'static str>,
}

pub fn kr_parent_row(
    integrated_no: &'static str,
    market_no: Option<&'static str>,
    price: &'static str,
    quantities: [&'static str; 4],
) -> KrInquiryRow {
    KrInquiryRow {
        order: NhKrOrderRow::kr_limit(integrated_no, "005930", "매수", quantities, price, None),
        mkt_orr_no: market_no,
        orr_dt: None,
    }
}

pub fn kr_inquiry(rows: &[KrInquiryRow]) -> Result<MockReply, serde_json::Error> {
    json_paged(&NhEnvelope::ok_out1(rows), "N", None)
}

pub fn us_inquiry(rows: &[NhUsOrderRow]) -> Result<MockReply, serde_json::Error> {
    json_paged(&NhEnvelope::ok_out0(rows), "N", None)
}
