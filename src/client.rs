//! 所有 HTTP 都经宿主发出（插件无网络能力），只访问白名单里的 server.flowyaipc.com。
//!
//! `/claw/*` 接口是统一信封 `{code,data,msg}` —— **注意成功时 `code` 是 200（不是 0）**，
//! 实测 `{"code":200,"msg":"Success",...}`；错误时 `code` 是 401/429/404 等。
//! 判定成功用「`code == 200`」，其余算业务失败。`chat/completions` 是标准 OpenAI 格式，
//! **没有外层信封**，不能套用。
//!
//! 直连 `.com` 不稳定（偶发 10s 超时），所以 GET/POST 都带指数退避重试（800ms→1600ms）；
//! 但 **429 是限流，不自动重试**（发码 429 直接抛给上层提示用户）。

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use super::errors;

pub const BASE: &str = "https://server.flowyaipc.com";
pub const V1: &str = "https://server.flowyaipc.com/claw/v1";

/// 上游登录用的渠道与应用标识。gmktec 变体只需把这两个常量改成 `gmk`（见 t39）。
pub const CHANNEL: &str = "flowy";
pub const APP: &str = "flowymes";

/// 重试次数（含首次），即最多尝试 3 次；退避 800ms→1600ms。
const RETRIES: usize = 3;
const BACKOFF_MS: [u64; 2] = [800, 1600];

/// 公共请求头：Origin/Referer 固定，Authorization 视是否带令牌而定。
pub fn headers(token: Option<&str>, accept: &str) -> Value {
    let mut headers = json!({
        "Accept": accept,
        "Origin": BASE,
        "Referer": format!("{BASE}/")
    });
    if let Some(token) = token.filter(|value| !value.trim().is_empty()) {
        headers["Authorization"] = json!(format!("Bearer {}", token.trim()));
    }
    headers
}

/// 判定是否需要重试：连接失败/超时（status 0 或 5xx）才重试；4xx（含 429）不重试。
fn retryable(status: u16) -> bool {
    status == 0 || status >= 500
}

fn is_timeout_or_conn(error: &Error) -> bool {
    // 宿主 http 连接失败时常给 code "timeout"/"aborted" 或无 status。
    let code = error.code.as_deref().unwrap_or("");
    matches!(code, "timeout" | "aborted" | "transport" | "io" | "connect")
        || error.status.is_none()
}

pub fn get_json(token: Option<&str>, path: &str, operation: &str) -> Result<Value> {
    request_with_retry(
        "GET",
        token,
        path,
        None,
        operation,
        20_000,
        8 * 1024 * 1024,
    )
}

pub fn post_json(
    token: Option<&str>,
    path: &str,
    body: &Value,
    operation: &str,
    timeout_ms: u64,
) -> Result<Value> {
    request_with_retry(
        "POST",
        token,
        path,
        Some(body),
        operation,
        timeout_ms,
        8 * 1024 * 1024,
    )
}

/// 带退避重试的请求：仅对连接失败/超时/5xx 重试，4xx（含 429）立刻返回。
fn request_with_retry(
    method: &str,
    token: Option<&str>,
    path: &str,
    body: Option<&Value>,
    operation: &str,
    timeout_ms: u64,
    limit: usize,
) -> Result<Value> {
    let mut attempt = 0usize;
    loop {
        let mut headers = headers(token, "application/json");
        if body.is_some() {
            headers["Content-Type"] = json!("application/json");
        }
        let url = format!("{BASE}{path}");
        let result = http::open_timeout(method, &url, headers, body, timeout_ms)
            .and_then(|response| read_json(response, operation, limit));
        match result {
            Ok(payload) => return Ok(payload),
            Err(error) => {
                let status = error.status.unwrap_or(0);
                let retry = (retryable(status) || is_timeout_or_conn(&error)) && attempt + 1 < RETRIES;
                if !retry {
                    return Err(error);
                }
                sdk::sleep(BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)])?;
                attempt += 1;
            }
        }
    }
}

pub fn read_json(response: http::Response, operation: &str, limit: usize) -> Result<Value> {
    let status = response.status;
    let bytes = response.bytes(limit)?;
    let payload: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(&bytes).to_string() }));
    if !(200..300).contains(&status) {
        let mut error = errors::http_error(status, &payload);
        error.message = format!("{operation}失败：{}", error.message);
        return Err(error);
    }
    if let Some(code) = errors::code_of(&payload) {
        // 成功码是 200（不是 0）；错误码 401/429/404 等一律算业务失败。
        if code != 200 {
            let mut error = errors::api_error(&payload, operation);
            error.message = format!("{operation}失败：{}", error.message);
            return Err(error);
        }
    }
    Ok(payload)
}

/// 取外层信封的 `data`；没有 `data` 就直接用整个回包。
pub fn data(payload: &Value) -> &Value {
    payload.get("data").filter(|value| !value.is_null()).unwrap_or(payload)
}
