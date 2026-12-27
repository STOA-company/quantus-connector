//! KB B2C REST response records for the checked SSQM2341, SPQM2204, and order ACK fields.
use serde::Serialize;

#[derive(Clone, Serialize)]
pub struct KrDayOrder<'a> {
    ordr_no: &'a str,
    stnd_is_no: &'a str,
    ordr_q: &'a str,
    tl_ccls_q: &'a str,
    nccls_q: &'a str,
    ordr_uprc: &'static str,
    ccls_uprc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    orgn_ordr_no: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ordr_st_nm: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    crct_q: Option<&'static str>,
    rfsl_rsn_nm: &'static str,
}

impl<'a> KrDayOrder<'a> {
    pub fn parent(id: &'a str, quantity: &'a str, filled: &'a str, remaining: &'a str) -> Self {
        Self {
            ordr_no: id,
            stnd_is_no: "005930",
            ordr_q: quantity,
            tl_ccls_q: filled,
            nccls_q: remaining,
            ordr_uprc: "70000",
            ccls_uprc: if filled == "0" { "0" } else { "70000" },
            orgn_ordr_no: None,
            ordr_st_nm: None,
            crct_q: None,
            rfsl_rsn_nm: "",
        }
    }

    pub fn with_isin(mut self, isin: &'a str) -> Self {
        self.stnd_is_no = isin;
        self
    }

    pub fn confirmed_cancel(id: &'a str, parent: &'a str, quantity: &'a str) -> Self {
        Self {
            orgn_ordr_no: Some(parent),
            ordr_st_nm: Some("취소확인"),
            crct_q: Some("0"),
            ..Self::parent(id, quantity, "0", "0")
        }
    }
}

#[derive(Clone, Serialize)]
pub struct UsDayOrder<'a> {
    ordr_no: &'a str,
    orgn_ordr_no: &'a str,
    crncy_cd: &'static str,
    frex_ccd: &'static str,
    shrt_is_cd: &'static str,
    frgn_ordr_q_p6: &'a str,
    ccls_q_p6: &'a str,
    nccls_q_p6: &'a str,
    frgn_ordr_prc_p6: &'a str,
    frgn_ccls_prc_p6: &'a str,
    etc_trd_ccd: &'static str,
    dl_clsf_nm: &'static str,
    ordr_st_nm: &'static str,
    rfsl_rsn: &'static str,
}

impl<'a> UsDayOrder<'a> {
    pub fn parent(
        id: &'a str,
        quantity: &'a str,
        filled: &'a str,
        remaining: &'a str,
        price: &'a str,
    ) -> Self {
        Self {
            ordr_no: id,
            orgn_ordr_no: "0000000000",
            crncy_cd: "USD",
            frex_ccd: "NAS",
            shrt_is_cd: "AAPL",
            frgn_ordr_q_p6: quantity,
            ccls_q_p6: filled,
            nccls_q_p6: remaining,
            frgn_ordr_prc_p6: price,
            frgn_ccls_prc_p6: if filled == "0.000000" {
                "0.000000"
            } else {
                price
            },
            etc_trd_ccd: "02",
            dl_clsf_nm: "매수",
            ordr_st_nm: "주문접수",
            rfsl_rsn: "",
        }
    }

    pub fn confirmed_cancel(id: &'a str, parent: &'a str, quantity: &'a str) -> Self {
        Self {
            orgn_ordr_no: parent,
            dl_clsf_nm: "매수취소",
            ordr_st_nm: "취소확인",
            ..Self::parent(id, quantity, "0.000000", "0.000000", "0.000000")
        }
    }
}

#[derive(Clone, Serialize)]
pub struct DayOrders<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    grid_cnt1: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid_cnt: Option<String>,
    nxt_key: &'static str,
    #[serde(rename = "Record1")]
    record1: Vec<T>,
}

pub fn kr_list(rows: Vec<KrDayOrder<'_>>) -> DayOrders<KrDayOrder<'_>> {
    DayOrders {
        grid_cnt1: Some(rows.len().to_string()),
        grid_cnt: None,
        nxt_key: "",
        record1: rows,
    }
}

pub fn us_list(rows: Vec<UsDayOrder<'_>>) -> DayOrders<UsDayOrder<'_>> {
    DayOrders {
        grid_cnt1: None,
        grid_cnt: Some(rows.len().to_string()),
        nxt_key: "",
        record1: rows,
    }
}

#[derive(Serialize)]
pub struct KrOrderAck<'a> {
    is_cd: &'static str,
    ordr_q: &'a str,
    ordr_no: &'a str,
}

impl<'a> KrOrderAck<'a> {
    pub fn new(ordr_no: &'a str, ordr_q: &'a str) -> Self {
        Self {
            is_cd: "005930",
            ordr_no,
            ordr_q,
        }
    }
}

#[derive(Serialize)]
pub struct KrCancelAck<'a> {
    orgn_ordr_no: &'a str,
    is_cd: &'static str,
    ordr_no: &'a str,
}

impl<'a> KrCancelAck<'a> {
    pub fn new(orgn_ordr_no: &'a str, ordr_no: &'a str) -> Self {
        Self {
            orgn_ordr_no,
            is_cd: "005930",
            ordr_no,
        }
    }
}

#[derive(Serialize)]
pub struct UsOrderAck<'a> {
    pub ordr_no: &'a str,
}

#[derive(Serialize)]
pub struct KrSymbolLookup {
    stnd_is_cd: &'static str,
    shrt_is_cd: &'static str,
}

impl KrSymbolLookup {
    pub fn new(stnd_is_cd: &'static str, shrt_is_cd: &'static str) -> Self {
        Self {
            stnd_is_cd,
            shrt_is_cd,
        }
    }
}
