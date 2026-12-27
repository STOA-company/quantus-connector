//! Serialized NH response envelopes and KR/US order inquiry rows.
use serde::Serialize;

#[derive(Serialize)]
pub struct NhMessageBlock {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usr_msg: Option<&'static str>,
}

#[derive(Serialize)]
pub struct NhEnvelope<O0, O1 = ()> {
    pub rsp_cd: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rsp_msg: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<NhMessageBlock>,
    #[serde(rename = "Output_0", skip_serializing_if = "Option::is_none")]
    pub output_0: Option<O0>,
    #[serde(rename = "Output_1", skip_serializing_if = "Option::is_none")]
    pub output_1: Option<O1>,
}

impl<O0> NhEnvelope<O0, ()> {
    pub fn ok_out0(output_0: O0) -> Self {
        Self::with_code_out0("00000", output_0)
    }

    pub fn with_code_out0(rsp_cd: &'static str, output_0: O0) -> Self {
        Self {
            rsp_cd,
            rsp_msg: None,
            message: None,
            output_0: Some(output_0),
            output_1: None,
        }
    }
}

impl<O1> NhEnvelope<(), O1> {
    pub fn ok_out1(output_1: O1) -> Self {
        Self {
            rsp_cd: "00000",
            rsp_msg: None,
            message: None,
            output_0: None,
            output_1: Some(output_1),
        }
    }
}

impl<O0, O1> NhEnvelope<O0, O1> {
    pub fn empty(rsp_cd: &'static str, rsp_msg: &'static str) -> Self {
        Self {
            rsp_cd,
            rsp_msg: Some(rsp_msg),
            message: None,
            output_0: None,
            output_1: None,
        }
    }
}

#[derive(Serialize)]
pub struct NhKrOrderRow {
    pub itg_orr_no: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_itg_orr_no: Option<&'static str>,
    pub iem_cd: &'static str,
    pub sby_dit_cd_nm: &'static str,
    pub nmn_pr_tp_cd_nm: &'static str,
    pub orr_qty: &'static str,
    pub tot_cns_qty: &'static str,
    pub can_qty: &'static str,
    pub ny_cns_qty: &'static str,
    pub orr_pr: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cns_avg_uit_pr: Option<&'static str>,
    pub rmt_mkt_cd: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orr_rjt_rsn_cd_nm: Option<&'static str>,
}

impl NhKrOrderRow {
    pub fn kr_limit(
        itg_orr_no: &'static str,
        iem_cd: &'static str,
        side: &'static str,
        [qty, filled, cancelled, remaining]: [&'static str; 4],
        price: &'static str,
        fill_price: Option<&'static str>,
    ) -> Self {
        Self {
            itg_orr_no,
            org_itg_orr_no: Some("0"),
            iem_cd,
            sby_dit_cd_nm: side,
            nmn_pr_tp_cd_nm: "지정가",
            orr_qty: qty,
            tot_cns_qty: filled,
            can_qty: cancelled,
            ny_cns_qty: remaining,
            orr_pr: price,
            cns_avg_uit_pr: fill_price,
            rmt_mkt_cd: "KRX",
            orr_rjt_rsn_cd_nm: None,
        }
    }
}

#[derive(Serialize)]
pub struct NhUsOrderRow {
    pub fc_sec_trd_nat_cd: &'static str,
    pub orr_no: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_orr_no: Option<&'static str>,
    pub iem_cd: &'static str,
    pub oss_sby_dit_cd: &'static str,
    pub ahi_nmn_pr_tp_cd: &'static str,
    pub orr_qty: &'static str,
    pub cns_qty: &'static str,
    pub can_qty: &'static str,
    pub ny_cns_orr_qty: &'static str,
    pub fc_orr_uit_pr: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rjt_rsn_cts: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oss_ato_orr_sts_cd: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cor_can_dit_cd: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cor_can_dit_nm: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orr_sts_nm: Option<&'static str>,
}

impl NhUsOrderRow {
    pub fn us_limit(
        orr_no: &'static str,
        iem_cd: &'static str,
        [qty, filled, cancelled, remaining]: [&'static str; 4],
        price: &'static str,
    ) -> Self {
        Self {
            fc_sec_trd_nat_cd: "200",
            orr_no,
            org_orr_no: Some("0"),
            iem_cd,
            oss_sby_dit_cd: "2",
            ahi_nmn_pr_tp_cd: "00",
            orr_qty: qty,
            cns_qty: filled,
            can_qty: cancelled,
            ny_cns_orr_qty: remaining,
            fc_orr_uit_pr: price,
            rjt_rsn_cts: None,
            oss_ato_orr_sts_cd: None,
            cor_can_dit_cd: None,
            cor_can_dit_nm: None,
            orr_sts_nm: None,
        }
    }
}
