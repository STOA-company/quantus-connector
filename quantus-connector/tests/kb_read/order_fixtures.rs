use qb_types::time::UtcInstant;
use quantus_connector::{
    Broker, BrokerConfig, KbConfig, Market, McpPolicySnapshot, McpServer, StaticMcpPolicy, Venue,
};
use serde_json::{json, Map, Value};
use time::OffsetDateTime;

use crate::server::{kb_ok, MockReply, FIXED_UNIX_SECS, TEST_ACCOUNT};

pub fn ptr<'a>(val: &'a Value, path: &str) -> Result<&'a Value, String> {
    val.pointer(path)
        .ok_or_else(|| format!("missing pointer {path} in {val}"))
}

pub fn build_mcp(cfg: KbConfig) -> Result<McpServer<StaticMcpPolicy>, Box<dyn std::error::Error>> {
    let broker = Broker::read_only(BrokerConfig::new().with_kb(cfg))?;
    let expiry = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS + 3600)?;
    let policy = McpPolicySnapshot {
        allowed_venues: vec![Venue::Kb],
        allowed_account_refs: vec![TEST_ACCOUNT.to_owned()],
        revoked: false,
        expires_at: Some(UtcInstant::from_offset(expiry)?),
        policy_generation: 1,
    };
    Ok(McpServer::new(broker, StaticMcpPolicy::new(policy)))
}

pub fn call_mcp_tool(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<StaticMcpPolicy>,
    clk: &qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
    tool: &str,
    market: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let payload = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": { "venue": "kb", "market": market, "account_ref": TEST_ACCOUNT }
        }
    });
    let line = rt
        .block_on(server.handle_jsonrpc_line(&payload.to_string(), clk, dl))
        .ok_or("missing mcp reply")?;
    Ok(serde_json::from_str(&line)?)
}

pub fn kr_row(id: &str, qty: &str, filled: &str, rem: &str, extra: &[(&str, &str)]) -> Value {
    let mut m = Map::new();
    for (k, v) in [
        ("ordr_no", id),
        ("stnd_is_no", "005930"),
        ("ordr_q", qty),
        ("tl_ccls_q", filled),
        ("nccls_q", rem),
        ("ordr_uprc", "70000"),
    ] {
        m.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    for (k, v) in extra {
        m.insert((*k).to_owned(), Value::String((*v).to_owned()));
    }
    Value::Object(m)
}

pub fn us_row(id: &str, qty: &str, filled: &str, rem: &str, extra: &[(&str, &str)]) -> Value {
    let mut m = Map::new();
    for (k, v) in [
        ("crncy_cd", "USD"),
        ("frex_ccd", "NAS"),
        ("shrt_is_cd", "AAPL"),
        ("ordr_no", id),
        ("etc_trd_ccd", "02"),
        ("frgn_ordr_q_p6", qty),
        ("ccls_q_p6", filled),
        ("nccls_q_p6", rem),
    ] {
        m.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    for (k, v) in extra {
        m.insert((*k).to_owned(), Value::String((*v).to_owned()));
    }
    Value::Object(m)
}

pub fn with_raw_field(mut row: Value, field: &str, raw: Value) -> Value {
    if let Some(obj) = row.as_object_mut() {
        obj.insert(field.to_owned(), raw);
    }
    row
}

pub fn single_order_payload(market: Market, row: Value) -> Value {
    let count_key = if market == Market::Kr {
        "grid_cnt1"
    } else {
        "grid_cnt"
    };
    json!({ count_key: "1", "nxt_key": "", "Record1": [row] })
}

pub fn kr_balance_and_pos_replies() -> Vec<MockReply> {
    vec![
        kb_ok(json!({"ordr_psbl_csh": "2500000"})),
        kb_ok(json!({"grid_cnt1": "0", "tl_data_cnt": "0", "Record1": []})),
        kb_ok(json!({"grid_cnt1": "0", "tl_data_cnt": "0", "Record1": []})),
    ]
}

pub fn us_balance_and_pos_replies() -> Vec<MockReply> {
    let funding = json!({
        "grid_cnt": "001",
        "Record1": [{"crncy_cd": "USD", "ntn_nm": "미국", "fcrncy_tfnd": "1000.00", "fcrncy_use_psbl_amt_p2": "900.00"}]
    });
    let empty_holdings = json!({
        "grid_cnt2": "0000", "nxt_key": "", "Record2": [], "Record1": [],
        "tl_scrts_exch_val_amt": "0", "tl_krw_val_amt": "0", "tl_asts_exch_val_amt": "0", "asts_val_amt": "0"
    });
    vec![
        kb_ok(funding),
        kb_ok(empty_holdings.clone()),
        kb_ok(empty_holdings),
    ]
}

fn kr_cancel(id: &str, parent: &str, qty: &str, status_field: &str, status: &str) -> Value {
    kr_row(
        id,
        qty,
        "0",
        "0",
        &[
            ("orgn_ordr_no", parent),
            ("cncl_q", qty),
            (status_field, status),
            ("rfsl_rsn_nm", ""),
            ("crct_q", "0"),
        ],
    )
}

fn us_cancel(id: &str, parent: &str, qty: &str, status: &str) -> Value {
    us_row(
        id,
        qty,
        "0.000000",
        "0.000000",
        &[
            ("orgn_ordr_no", parent),
            ("ordr_st_nm", status),
            ("dl_clsf_nm", "매수취소"),
            ("rfsl_rsn", ""),
        ],
    )
}

pub fn kr_matrix_payload() -> Value {
    let rows = vec![
        kr_row("0009001", "5", "0", "5", &[]),
        kr_row("0009002", "5", "2", "3", &[]),
        kr_row("0009003", "5", "0", "2", &[]),
        kr_cancel("0009004", "0009003", "3", "ordr_st_nm", "취소확인"),
        kr_row("0009005", "3", "3", "0", &[]),
        kr_row("0009006", "4", "1", "0", &[]),
        kr_cancel("0009007", "0009006", "3", "ordr_st_nm", "취소확인"),
        kr_row("0009008", "4", "0", "0", &[("rfsl_rsn_nm", "증거금 부족")]),
        kr_row(
            "0009009",
            "2",
            "0",
            "0",
            &[("ordr_st_nm", "주문거부"), ("rfsl_rsn_nm", "")],
        ),
        kr_cancel("0009010", "0009001", "5", "crct_cncl_nm", "취소거부"),
        kr_row(
            "0009011",
            "3",
            "0",
            "0",
            &[("ordr_st_nm", "접수"), ("rfsl_rsn_nm", "")],
        ),
        kr_row("0009012", "4", "1", "3", &[("rfsl_rsn_nm", "거부")]),
        kr_row("0009013", "4", "1", "0", &[("ordr_st_nm", "거절")]),
    ];
    json!({ "grid_cnt1": "13", "nxt_key": "", "Record1": rows })
}

pub fn us_matrix_payload() -> Value {
    let (z, q5, q4, q3, q2, q1) = (
        "0.000000", "5.000000", "4.000000", "3.000000", "2.000000", "1.000000",
    );
    let rows = vec![
        us_row("00001001", q5, z, q5, &[]),
        us_row("00001002", q5, q2, q3, &[]),
        us_row("00001003", q5, z, q2, &[]),
        us_cancel("00001004", "00001003", q3, "취소확인"),
        us_row("00001005", q2, q2, z, &[]),
        us_row("00001006", q4, q1, z, &[]),
        us_cancel("00001007", "00001006", q3, "취소확인"),
        us_row(
            "00001008",
            q4,
            z,
            z,
            &[("rfsl_rsn", "Insufficient buying power")],
        ),
        us_row(
            "00001009",
            q2,
            z,
            z,
            &[("ordr_st_nm", "거부"), ("rfsl_rsn", "")],
        ),
        us_cancel("00001010", "00001001", q5, "취소거절"),
        us_row(
            "00001011",
            q3,
            z,
            z,
            &[("ordr_st_nm", "접수"), ("rfsl_rsn", "")],
        ),
        us_row("00001012", q4, q1, q3, &[("rfsl_rsn", "거부")]),
        us_row("00001013", q4, q1, z, &[("ordr_st_nm", "주문거부")]),
    ];
    json!({ "grid_cnt": "13", "nxt_key": "", "Record1": rows })
}

pub fn unknown_nonzero_replies() -> Vec<MockReply> {
    let mut replies = Vec::new();
    replies.extend(kr_balance_and_pos_replies());
    replies.push(kb_ok(json!({
        "grid_cnt1": "2", "nxt_key": "",
        "Record1": [
            kr_row("0009101", "2", "0", "2", &[]),
            kr_row("0009102", "5", "1", "1", &[]),
        ]
    })));
    replies.extend(kr_balance_and_pos_replies());
    replies.push(kb_ok(json!({
        "grid_cnt1": "1", "nxt_key": "",
        "Record1": [kr_row("0009103", "5", "0", "2", &[("rfsl_rsn_nm", "거부")])]
    })));
    replies.extend(us_balance_and_pos_replies());
    replies.push(kb_ok(json!({
        "grid_cnt": "2", "nxt_key": "",
        "Record1": [
            us_row("00001101", "2.000000", "0.000000", "2.000000", &[]),
            us_row("00001102", "5.000000", "1.000000", "1.000000", &[]),
        ]
    })));
    replies.extend(us_balance_and_pos_replies());
    replies.push(kb_ok(json!({
        "grid_cnt": "1", "nxt_key": "",
        "Record1": [us_row("00001103", "5.000000", "0.000000", "2.000000", &[("rfsl_rsn", "Order rejected")])]
    })));
    replies
}
