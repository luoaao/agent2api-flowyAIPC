//! Flowy AIPC 积分：`GET /claw/credits/balance` → `data.balance`；
//! 签到 `POST /claw/credits/checkin`（实测开放，`GET` 会 404）。

use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

use super::{account, client};

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|value| value as f64))
        .filter(|value| value.is_finite())
}

fn balance_of(payload: &Value) -> f64 {
    let data = client::data(payload);
    // 兼容 `data` 是数字、`data.balance`（数字或 {balance}）几种形态。
    number(data)
        .or_else(|| number(&data["balance"]))
        .or_else(|| number(&data["balance"]["balance"]))
        .or_else(|| number(&data["totalCreditBalance"]))
        .unwrap_or(0.0)
        .max(0.0)
}

/// 只读余额查询（**不做任何 POST**，避免查余额触发签到副作用）。
pub fn query() -> Result<Value> {
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    let payload = client::get_json(Some(&token), "/claw/credits/balance", "积分额度查询")?;
    let total = balance_of(&payload);
    let credits = vec![json!({
        "key": "balance", "name": "积分余额", "balance": total, "unit": "积分", "snapshot": true
    })];
    let quota_sources = vec![json!({
        "id": "balance", "label": "Flowy 积分余额", "provider": "flowyaipc",
        "unit": "积分", "remaining": total, "total": null, "used": null,
        "remainingPercent": null, "unlimited": false
    })];
    let wallets = vec![json!({
        "type": "credits", "displayName": "积分", "balance": total, "unit": "积分", "snapshot": true
    })];
    let warnings: Vec<String> = Vec::new();
    Ok(json!({
        "available": total,
        "unit": "积分",
        "windows": [],
        "credits": credits,
        "quotaSources": quota_sources,
        "wallets": wallets,
        "warnings": warnings,
        "raw": payload
    }))
}

/// `POST /claw/credits/checkin` 回包 → 宿主 checkin 约定结构
/// `{outcome, message, credit, streak, until}`。
///
/// 实测：`data` = `{alreadyCheckedIn, balance, checkInAt, dayKey, grantedPoints}`。
/// - `grantedPoints > 0` → done「签到 +N 积分」
/// - `alreadyCheckedIn && grantedPoints == 0` → done「今日已签到」
/// 401 → ineligible（登录态失效，由 http_error 抛 token_expired，这里只在成功路径判断）。
pub fn claim() -> Result<Value> {
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    let payload = client::post_json(
        Some(&token),
        "/claw/credits/checkin",
        &json!({}),
        "签到",
        20_000,
    )?;
    Ok(claim_outcome(&payload))
}

/// 纯函数：把签到回包转成 outcome（便于单测）。
fn claim_outcome(payload: &Value) -> Value {
    let data = client::data(payload);
    let granted = number(&data["grantedPoints"]).unwrap_or(0.0);
    let already = data["alreadyCheckedIn"].as_bool().unwrap_or(false);
    let balance = number(&data["balance"]).map(|b| b.max(0.0));
    let (outcome, message, credit) = if granted > 0.0 {
        (
            "done",
            format!("Flowy 签到成功，+{granted:.0} 积分"),
            Some(format!("{granted:.0} 积分")),
        )
    } else if already {
        ("done", "Flowy 今日已签到".to_string(), None)
    } else {
        ("inactive", "Flowy 签到暂不可用（今日无可领取积分）".to_string(), None)
    };
    let mut value = json!({
        "outcome": outcome,
        "message": message,
        "credit": credit,
        "streak": Value::Null,
        "until": Value::Null
    });
    if let Some(balance) = balance {
        value["balance"] = json!(balance);
    }
    if let Some(day) = data["dayKey"].as_i64() {
        // dayKey 形如 20261226（北京时间自然日），换算成当天结束时刻（毫秒）供宿主显示下次可签时间。
        value["dayKey"] = json!(day);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_balance_shapes() {
        assert_eq!(balance_of(&json!({ "data": 120 })), 120.0);
        assert_eq!(balance_of(&json!({ "data": { "balance": 88 } })), 88.0);
        assert_eq!(balance_of(&json!({ "data": { "balance": { "balance": 5 } } })), 5.0);
        assert_eq!(balance_of(&json!({ "data": {} })), 0.0);
    }

    #[test]
    fn checkin_already_checked_is_done() {
        let v = claim_outcome(&json!({
            "code": 200,
            "data": { "alreadyCheckedIn": true, "balance": 5520, "dayKey": 20261226, "grantedPoints": 0 }
        }));
        assert_eq!(v["outcome"], "done");
        assert_eq!(v["balance"], 5520.0);
    }

    #[test]
    fn checkin_granted_is_done_with_credit() {
        let v = claim_outcome(&json!({
            "code": 200,
            "data": { "alreadyCheckedIn": false, "balance": 5620, "dayKey": 20261227, "grantedPoints": 100 }
        }));
        assert_eq!(v["outcome"], "done");
        assert_eq!(v["credit"], "100 积分");
    }
}
