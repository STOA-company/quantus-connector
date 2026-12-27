//! Serializable response schemas for the LS TR fields exercised by the test server.
use serde::{ser::SerializeMap, Serialize, Serializer};

use crate::harness::{json_ok, MockReply};

#[derive(Clone, Copy)]
pub enum AckTr {
    KrOrder,
    KrCancel,
    UsOrderOrCancel,
}

impl AckTr {
    fn output_block(self) -> &'static str {
        match self {
            Self::KrOrder => "CSPAT00601OutBlock2",
            Self::KrCancel => "CSPAT00801OutBlock2",
            Self::UsOrderOrCancel => "COSAT00301OutBlock2",
        }
    }
}

#[derive(Serialize)]
struct OrderAck<'a> {
    #[serde(rename = "OrdNo")]
    order_no: &'a str,
}

struct AckReply<'a> {
    tr: AckTr,
    order_no: &'a str,
}

impl Serialize for AckReply<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut reply = serializer.serialize_map(Some(3))?;
        reply.serialize_entry("rsp_cd", "00000")?;
        reply.serialize_entry("rsp_msg", "OK")?;
        reply.serialize_entry(
            self.tr.output_block(),
            &OrderAck {
                order_no: self.order_no,
            },
        )?;
        reply.end()
    }
}

pub fn ack(tr: AckTr, order_no: &str) -> MockReply {
    json_ok(serde_json::json!(AckReply { tr, order_no }).to_string())
}

#[derive(Clone, Copy, Serialize)]
#[serde(untagged)]
pub enum WireId<'a> {
    Text(&'a str),
    Number(u64),
}

impl<'a> From<&'a str> for WireId<'a> {
    fn from(value: &'a str) -> Self {
        Self::Text(value)
    }
}

impl From<u64> for WireId<'_> {
    fn from(value: u64) -> Self {
        Self::Number(value)
    }
}

#[derive(Clone, Serialize)]
pub struct KrHistoryRow<'a> {
    #[serde(rename = "ordno")]
    order: WireId<'a>,
    #[serde(rename = "orgordno")]
    parent: WireId<'a>,
    #[serde(rename = "expcode")]
    symbol: &'a str,
    qty: u64,
    #[serde(rename = "cheqty")]
    filled: u64,
    #[serde(rename = "ordrem")]
    remaining: u64,
    price: u64,
    #[serde(rename = "cfmqty")]
    confirmed: u64,
}

pub fn kr_row<'a>(
    order: impl Into<WireId<'a>>,
    parent: impl Into<WireId<'a>>,
    symbol: &'a str,
    (qty, filled, remaining, price, confirmed): (u64, u64, u64, u64, u64),
) -> KrHistoryRow<'a> {
    KrHistoryRow {
        order: order.into(),
        parent: parent.into(),
        symbol,
        qty,
        filled,
        remaining,
        price,
        confirmed,
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct UsHistoryRow<'a> {
    ord_no: WireId<'a>,
    org_ord_no: WireId<'a>,
    ord_ptn_code: &'a str,
    ord_mkt_code: &'a str,
    shtn_isu_no: &'a str,
    crcy_code: &'static str,
    ord_qty: u64,
    all_exec_qty: u64,
    unerc_qty: u64,
    cnf_qty: u64,
    acnt_no: &'a str,
}

pub fn us_row<'a>(
    order: impl Into<WireId<'a>>,
    parent: impl Into<WireId<'a>>,
    (kind, market, symbol, account): (&'a str, &'a str, &'a str, &'a str),
    (qty, filled, remaining, confirmed): (u64, u64, u64, u64),
) -> UsHistoryRow<'a> {
    UsHistoryRow {
        ord_no: order.into(),
        org_ord_no: parent.into(),
        ord_ptn_code: kind,
        ord_mkt_code: market,
        shtn_isu_no: symbol,
        crcy_code: "USD",
        ord_qty: qty,
        all_exec_qty: filled,
        unerc_qty: remaining,
        cnf_qty: confirmed,
        acnt_no: account,
    }
}

#[derive(Serialize)]
pub struct KrHistoryPage<T> {
    rsp_cd: &'static str,
    rsp_msg: &'static str,
    #[serde(rename = "t0425OutBlock")]
    continuation: KrContinuation<T>,
    #[serde(rename = "t0425OutBlock1")]
    rows: serde_json::Value,
}

#[derive(Serialize)]
struct KrContinuation<T> {
    cts_ordno: T,
}

pub fn kr_page(cts_ordno: &str, rows: serde_json::Value) -> String {
    serde_json::json!(KrHistoryPage {
        rsp_cd: "00000",
        rsp_msg: "OK",
        continuation: KrContinuation { cts_ordno },
        rows,
    })
    .to_string()
}

#[derive(Serialize)]
struct UsHistoryPage {
    rsp_cd: &'static str,
    rsp_msg: &'static str,
    #[serde(rename = "COSAQ00102OutBlock3")]
    rows: serde_json::Value,
}

pub fn us_page(rows: serde_json::Value) -> String {
    serde_json::json!(UsHistoryPage {
        rsp_cd: "00136",
        rsp_msg: "OK",
        rows
    })
    .to_string()
}

#[derive(Serialize)]
struct KrAccountReply<'a> {
    rsp_cd: &'static str,
    rsp_msg: &'static str,
    #[serde(rename = "CSPAQ12200OutBlock1")]
    input_echo: KrAccount<'a>,
    #[serde(rename = "CSPAQ12200OutBlock2")]
    amounts: KrBalance,
}

#[derive(Serialize)]
struct KrAccount<'a> {
    #[serde(rename = "AcntNo")]
    account_no: &'a str,
}

#[derive(Serialize)]
struct KrBalance {
    #[serde(rename = "Dps")]
    deposit: u64,
    #[serde(rename = "DpsastTotamt")]
    total: u64,
    #[serde(rename = "MnyOrdAbleAmt")]
    orderable: u64,
}

pub fn kr_account(account_no: &str) -> MockReply {
    json_ok(
        serde_json::json!(KrAccountReply {
            rsp_cd: "00000",
            rsp_msg: "OK",
            input_echo: KrAccount { account_no },
            amounts: KrBalance {
                deposit: 1,
                total: 1,
                orderable: 1
            },
        })
        .to_string(),
    )
}
