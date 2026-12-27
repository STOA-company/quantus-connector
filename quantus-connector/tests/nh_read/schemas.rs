//! Typed `#[derive(Serialize)]` NH API contract schema builders (`Input_0`/`Output_0`/`Output_1`).
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

#[derive(Serialize)]
#[serde(untagged)]
pub enum NhWireVal {
    Str(&'static str),
    Int(u64),
    Raw(Box<RawValue>),
}

impl NhWireVal {
    pub fn raw(token: &str) -> Result<Self, serde_json::Error> {
        RawValue::from_string(token.to_owned()).map(Self::Raw)
    }
}

#[derive(Serialize)]
pub struct NhTokenResp {
    pub access_token: &'static str,
    pub token_type: &'static str,
    pub expires_in: u64,
}

impl NhTokenResp {
    pub fn bearer(access_token: &'static str, expires_in: u64) -> Self {
        Self {
            access_token,
            token_type: "Bearer",
            expires_in,
        }
    }
}

#[derive(Serialize)]
pub struct NhTokenErrResp {
    pub error: &'static str,
}

#[path = "../common/nh_order_schemas.rs"]
mod order_schemas;

pub use order_schemas::{NhEnvelope, NhKrOrderRow, NhMessageBlock, NhUsOrderRow};

impl<O0, O1> NhEnvelope<O0, O1> {
    pub fn with_outputs(rsp_cd: &'static str, output_0: O0, output_1: O1) -> Self {
        Self {
            rsp_cd,
            rsp_msg: None,
            message: None,
            output_0: Some(output_0),
            output_1: Some(output_1),
        }
    }
}

#[derive(Serialize)]
pub struct NhAcctInfoRow {
    pub acct_no: &'static str,
    pub acct_type: &'static str,
}

#[derive(Serialize)]
pub struct NhKrQuoteOutput0 {
    pub iem_cd: &'static str,
    pub stck_prpr: NhWireVal,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stck_prdy_clpr: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stck_mxpr: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stck_llam: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bidp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub askp: Option<u64>,
}

impl NhKrQuoteOutput0 {
    pub fn last(iem_cd: &'static str, stck_prpr: NhWireVal) -> Self {
        Self {
            iem_cd,
            stck_prpr,
            stck_prdy_clpr: None,
            stck_mxpr: None,
            stck_llam: None,
            bidp: None,
            askp: None,
        }
    }
}

#[derive(Serialize)]
pub struct NhUsQuoteOutput0 {
    pub iem_cd: &'static str,
    pub trdprc: NhWireVal,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hst_trdprc: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_bid1: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_ask1: Option<&'static str>,
}

impl NhUsQuoteOutput0 {
    pub fn last(iem_cd: &'static str, trdprc: &'static str) -> Self {
        Self::with_val(iem_cd, NhWireVal::Str(trdprc))
    }

    pub fn raw_last(iem_cd: &'static str, trdprc: &str) -> Result<Self, serde_json::Error> {
        Ok(Self::with_val(iem_cd, NhWireVal::raw(trdprc)?))
    }

    fn with_val(iem_cd: &'static str, trdprc: NhWireVal) -> Self {
        Self {
            iem_cd,
            trdprc,
            hst_trdprc: None,
            best_bid1: None,
            best_ask1: None,
        }
    }
}

#[derive(Serialize, Default)]
pub struct NhKrBalanceOutput0 {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dca: Option<NhWireVal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orr_pbl_amt4: Option<NhWireVal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orr_pbl_amt: Option<NhWireVal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tot_eal_amt: Option<NhWireVal>,
}

impl NhKrBalanceOutput0 {
    pub fn summary(
        dca: &'static str,
        orr_pbl_amt4: &'static str,
        orr_pbl_amt: Option<&'static str>,
        tot_eal_amt: &'static str,
    ) -> Self {
        Self {
            dca: Some(NhWireVal::Str(dca)),
            orr_pbl_amt4: Some(NhWireVal::Str(orr_pbl_amt4)),
            orr_pbl_amt: orr_pbl_amt.map(NhWireVal::Str),
            tot_eal_amt: Some(NhWireVal::Str(tot_eal_amt)),
        }
    }

    pub fn raw_summary(
        dca: &str,
        orr_pbl_amt4: &str,
        tot_eal_amt: &str,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self {
            dca: Some(NhWireVal::raw(dca)?),
            orr_pbl_amt4: Some(NhWireVal::raw(orr_pbl_amt4)?),
            orr_pbl_amt: None,
            tot_eal_amt: Some(NhWireVal::raw(tot_eal_amt)?),
        })
    }
}

#[derive(Serialize)]
pub struct NhKrPositionRow {
    pub iem_cd: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iem_nm: Option<&'static str>,
    pub itg_bnc_qty: &'static str,
    pub phs_pr: &'static str,
    pub now_pr: &'static str,
    pub eal_amt: &'static str,
}

impl NhKrPositionRow {
    pub fn new(
        iem_cd: &'static str,
        iem_nm: Option<&'static str>,
        itg_bnc_qty: &'static str,
        phs_pr: &'static str,
        now_pr: &'static str,
        eal_amt: &'static str,
    ) -> Self {
        Self {
            iem_cd,
            iem_nm,
            itg_bnc_qty,
            phs_pr,
            now_pr,
            eal_amt,
        }
    }
}

#[derive(Serialize)]
pub struct NhKrSellableOutput0 {
    pub iem_cd: &'static str,
    pub sll_pbl_qty: &'static str,
}

#[derive(Serialize, Default)]
pub struct NhUsBalanceOutput0 {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fc_eal_amt: Option<&'static str>,
}

#[derive(Serialize)]
pub struct NhUsPositionRow {
    pub fc_sec_trd_nat_cd: &'static str,
    pub cur_cd: &'static str,
    pub iem_cd: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iem_nm: Option<&'static str>,
    pub cns_bse_bnc_qty: &'static str,
    pub sll_pbl_qty1: &'static str,
    pub fc_phs_uit_pr: &'static str,
    pub fc_sec_end_pr: &'static str,
    pub fc_eal_amt: &'static str,
}

impl NhUsPositionRow {
    pub fn usd(
        iem_cd: &'static str,
        iem_nm: &'static str,
        qty: &'static str,
        sellable: &'static str,
        avg: &'static str,
        last: &'static str,
        val: &'static str,
    ) -> Self {
        Self {
            fc_sec_trd_nat_cd: "200",
            cur_cd: "USD",
            iem_cd,
            iem_nm: Some(iem_nm),
            cns_bse_bnc_qty: qty,
            sll_pbl_qty1: sellable,
            fc_phs_uit_pr: avg,
            fc_sec_end_pr: last,
            fc_eal_amt: val,
        }
    }
}

#[derive(Serialize)]
pub struct NhUsMarginRow {
    pub cur_cd: &'static str,
    pub fc_dca: &'static str,
    pub fc_drn_pbl_amt: &'static str,
}

#[derive(Deserialize)]
pub struct CapturedInputEnvelope<T> {
    #[serde(rename = "Input_0")]
    pub input_0: T,
}

#[derive(Deserialize)]
pub struct CapturedKrQuoteInput {
    pub market_cd: String,
    pub iem_cd: String,
}

#[derive(Deserialize)]
pub struct CapturedUsBalanceInput {
    pub act_no: String,
    pub fc_sec_trd_nat_cd: String,
    pub cur_cd: String,
}
