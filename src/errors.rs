//! Flowy AIPC 错误分类：`{code,data,msg}` 信封里 code != 0 视为业务失败；
//! 401 / 登录态相关文案归 token_expired，积分不足归 quota_limited。

use agent2api_wasm_sdk::{json, Error, Value};

pub fn message(body: &Value) -> String {
    if let Some(raw) = body
        .as_str()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        return raw.chars().take(3000).collect();
    }
    if let Some(error) = body.get("error") {
        if let Some(raw) = error.as_str().map(str::trim).filter(|raw| !raw.is_empty()) {
            return raw.chars().take(3000).collect();
        }
        for key in ["message", "msg", "Message"] {
            if let Some(raw) = error[key]
                .as_str()
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
            {
                return raw.chars().take(3000).collect();
            }
        }
    }
    for key in ["msg", "message", "Message"] {
        if let Some(raw) = body[key]
            .as_str()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            return raw.chars().take(3000).collect();
        }
    }
    "上游错误".to_string()
}

pub fn code_of(body: &Value) -> Option<i64> {
    body.get("code")
        .or_else(|| body.get("error").and_then(|error| error.get("code")))
        .and_then(|code| {
            code.as_i64()
                .or_else(|| code.as_str().and_then(|text| text.trim().parse().ok()))
        })
}

fn looks_auth(lower: &str) -> bool {
    ["unauthorized", "invalid token", "token expired", "登录态", "not logged in", "未登录", "token无效"]
        .iter()
        .any(|marker| lower.contains(marker))
}

fn looks_api_key_not_allowed(lower: &str) -> bool {
    lower.contains("api_key.not_allowed") || lower.contains("api key") && lower.contains("not allowed")
}

fn looks_quota(lower: &str) -> bool {
    ["积分", "额度", "余额", "quota", "insufficient", "credit", "limit exceeded", "usage limit"]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// `{code != 200}` 的业务回包统一转成插件错误（成功码是 200，见 client.rs）。
pub fn api_error(payload: &Value, operation: &str) -> Error {
    let code = code_of(payload);
    let raw = message(payload);
    let lower = raw.to_ascii_lowercase();
    let error_key = payload["error_key"].as_str().unwrap_or("").to_ascii_lowercase();
    let signature = format!("{lower} {error_key}");
    if code == Some(429) || signature.contains("rate_limited") || signature.contains("too many requests") {
        return Error::http(
            429,
            format!("{operation}失败：{raw}（Flowy 请求过于频繁，请约 1 分钟后再试）"),
        )
        .with_code("flowyaipc_rate_limited");
    }
    if looks_auth(&signature) || matches!(code, Some(401)) {
        return Error::http(401, format!("{operation}失败：{raw}（Flowy 登录态已失效，请重新登录）"))
            .with_code("flowyaipc_token_expired");
    }
    // 验证码错误/过期：上游 msg 是英文 `Invalid or expired verification code`，映射成中文。
    if signature.contains("invalid or expired verification code")
        || signature.contains("verification code")
        || signature.contains("invalid code")
    {
        return Error::http(400, "验证码错误或已过期，请重新获取").with_code("flowyaipc_invalid_code");
    }
    if looks_api_key_not_allowed(&signature) {
        // 免费账号建 API Key 会 403；提示用户走网页登录 JWT，不用 API Key。
        return Error::http(
            403,
            format!("{operation}失败：{raw}（免费账号不能用 API Key，请用网页登录，插件直接用 JWT 对话）"),
        )
        .with_code("flowyaipc_api_key_not_allowed");
    }
    Error::http(400, format!("{operation}失败：{raw}"))
        .with_code(format!("flowyaipc_{}", code.unwrap_or(0)))
}

pub fn classify(status: u16, body: &Value) -> Value {
    let raw = message(body);
    let code = code_of(body);
    let lower = format!(
        "{} {}",
        raw.to_ascii_lowercase(),
        body["error_key"].as_str().unwrap_or("").to_ascii_lowercase()
    );
    let message = format!("上游返回 {status}: {raw}");
    let reset_at: Option<i64> = None;
    let (kind, message) = if status == 401 || looks_auth(&lower) {
        (
            "token_expired",
            format!("{message}；Flowy 登录态已失效，请重新登录"),
        )
    } else if status == 429 || lower.contains("rate_limited") || lower.contains("too many requests") {
        ("quota_limited", "验证码发送过于频繁，请约 1 分钟后再试".to_string())
    } else if lower.contains("invalid or expired verification code")
        || lower.contains("verification code")
        || lower.contains("invalid code")
    {
        ("fatal", "验证码错误或已过期，请重新获取".to_string())
    } else if looks_quota(&lower) {
        ("quota_limited", format!("{message}；Flowy 积分可能已用完"))
    } else if ["content policy", "content filter", "content blocked", "safety", "violat", "违规", "内容安全", "敏感"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        ("content_blocked", format!("{message}；内容被上游策略拒绝，不是账号问题"))
    } else {
        ("fatal", message)
    };
    json!({ "kind": kind, "status": status, "message": message,
        "upstream_code": code, "reset_at": reset_at })
}

pub fn http_error(status: u16, body: &Value) -> Error {
    let status = if (400..600).contains(&status) { status } else { 502 };
    let class = classify(status, body);
    let mut error = Error::http(status, class["message"].as_str().unwrap_or("Flowy 上游错误"))
        .with_code("flowyaipc_upstream")
        .with_reset(class["reset_at"].as_i64());
    if class["kind"] == "token_expired" {
        error.status = Some(401);
        error.code = Some("flowyaipc_token_expired".to_string());
    } else if status == 429 {
        error.code = Some("flowyaipc_rate_limited".to_string());
    } else if status == 400
        && class["message"].as_str().is_some_and(|m| m.contains("验证码"))
    {
        error.code = Some("flowyaipc_invalid_code".to_string());
    }
    error
}

pub fn from_bytes(status: u16, bytes: &[u8]) -> Error {
    let body = serde_json::from_slice(bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(bytes) }));
    http_error(status, &body)
}

pub fn event(error: &Error) -> Value {
    json!({ "error": { "message": error.message, "status": error.status.unwrap_or(502),
        "type": "upstream_error", "code": error.code, "reset_at": error.reset_at } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_auth_code_to_token_expired() {
        let class = classify(401, &json!({ "msg": "Unauthorized" }));
        assert_eq!(class["kind"], "token_expired");
    }

    #[test]
    fn parses_string_and_int_code() {
        assert_eq!(code_of(&json!({ "code": 0 })), Some(0));
        assert_eq!(code_of(&json!({ "code": 200 })), Some(200));
        assert_eq!(code_of(&json!({ "code": "401" })), Some(401));
        assert_eq!(code_of(&json!({})), None);
    }

    #[test]
    fn api_error_on_business_code_not_allowed() {
        // 免费账号建 API Key 的 403 业务码，要转成明确的提示而不是泛化错误。
        let error = api_error(
            &json!({ "code": 403, "msg": "error.api_key.not_allowed" }),
            "创建 API Key",
        );
        assert_eq!(error.code.as_deref(), Some("flowyaipc_api_key_not_allowed"));
    }

    #[test]
    fn api_error_maps_auth_text_to_token_expired() {
        let error = api_error(&json!({ "code": 401, "msg": "登录态已失效" }), "读取账号");
        assert_eq!(error.status, Some(401));
        assert_eq!(error.code.as_deref(), Some("flowyaipc_token_expired"));
    }

    #[test]
    fn invalid_code_maps_to_chinese() {
        let error = api_error(
            &json!({ "code": 400, "msg": "Invalid or expired verification code" }),
            "邮箱验证码登录",
        );
        assert_eq!(error.status, Some(400));
        assert_eq!(error.code.as_deref(), Some("flowyaipc_invalid_code"));
        assert!(error.message.contains("验证码错误或已过期"));
    }

    #[test]
    fn invalid_code_real_response_shape() {
        // 2026-12-26 真跑 doLoginByEmail 的 400 响应原文结构。
        let error = api_error(
            &json!({
                "code": 400,
                "error_key": "error.auth.invalid_or_expired_verification_code",
                "msg": "Invalid or expired verification code"
            }),
            "邮箱验证码登录",
        );
        assert_eq!(error.code.as_deref(), Some("flowyaipc_invalid_code"));
    }

    #[test]
    fn classify_invalid_code_via_http_400() {
        // HTTP 400 + 英文验证码 msg 走 http_error 时要给中文。
        let error = http_error(
            400,
            &json!({
                "code": 400,
                "error_key": "error.auth.invalid_or_expired_verification_code",
                "msg": "Invalid or expired verification code"
            }),
        );
        assert_eq!(error.code.as_deref(), Some("flowyaipc_invalid_code"));
        assert_eq!(error.message, "验证码错误或已过期，请重新获取");
    }
}
