use serde_json::{json, Value};

pub fn t1101_quote(bid: &str, ask: &str) -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "정상처리되었습니다.",
        "t1101OutBlock": {
            "shcode": "005930",
            "hname": "삼성전자",
            "price": 72500,
            "bidho1": bid,
            "offerho1": ask,
            "bidrem1": 1200,
            "offerrem1": 900,
            "volume": 1234567
        }
    })
    .to_string()
}

pub fn t1102_rules() -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "OK",
        "t1102OutBlock": {
            "shcode": "005930",
            "hname": "삼성전자",
            "price": 72500,
            "uplmtprice": 94200,
            "dnlmtprice": 50800,
            "recprice": 72500
        }
    })
    .to_string()
}

pub fn g3101_us_quote(price: &str, suspend: &str, sellonly: &str) -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "OK",
        "g3101OutBlock": {
            "symbol": "AAPL",
            "currency": "USD",
            "exchcd": "82",
            "price": price,
            "suspend": suspend,
            "sellonly": sellonly
        }
    })
    .to_string()
}

pub fn g3104_us_info(pcls: &str) -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "OK",
        "g3104OutBlock": {
            "symbol": "AAPL",
            "currency": "USD",
            "exchcd": "82",
            "keysymbol": "82AAPL",
            "pcls": pcls
        }
    })
    .to_string()
}

pub fn cspaq12200_balance(acnt: &str) -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "OK",
        "CSPAQ12200OutBlock1": { "AcntNo": acnt },
        "CSPAQ12200OutBlock2": {
            "Dps": 10_000_000,
            "BalEvalAmt": 15_000_000,
            "DpsastTotamt": 25_000_000,
            "MnyOrdAbleAmt": 8_500_000
        }
    })
    .to_string()
}

pub fn cosoq00201_us_balance(rsp_cd: &str, holdings: Value) -> String {
    json!({
        "rsp_cd": rsp_cd,
        "rsp_msg": "조회완료",
        "COSOQ00201OutBlock3": [{
            "CrcyCode": "USD",
            "FcurrDps": "12500.50",
            "FcurrOrdAbleAmt": "10000.25",
            "FcurrEvalAmt": "15000.75"
        }],
        "COSOQ00201OutBlock4": holdings
    })
    .to_string()
}

pub fn cosoq02701_verify(acnt: &str) -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "OK",
        "COSOQ02701OutBlock1": { "AcntNo": acnt }
    })
    .to_string()
}

pub fn t0424_positions_page(cts: &str, rows: Value) -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "OK",
        "t0424OutBlock": { "cts_expcode": cts },
        "t0424OutBlock1": rows
    })
    .to_string()
}

pub fn t0425_orders_page(cts: &str, rows: Value) -> String {
    json!({
        "rsp_cd": "00000",
        "rsp_msg": "OK",
        "t0425OutBlock": { "cts_ordno": cts },
        "t0425OutBlock1": rows
    })
    .to_string()
}

pub fn cosaq00102_us_orders(rsp_cd: &str, rows: Value) -> String {
    json!({
        "rsp_cd": rsp_cd,
        "rsp_msg": "조회완료",
        "COSAQ00102OutBlock3": rows
    })
    .to_string()
}
