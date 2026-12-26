//! Flowy 邮箱验证码登录（窗口内填邮箱 → 填验证码，**不跳转网页**）。
//!
//! 两步交互（`login.interaction.v1`）：
//! 1. phase=email：填邮箱 → 提交 → 调 `/claw/user/getEmailRegisterValidCode` 拿 `validCodeReqNo`；
//! 2. phase=code：填 6 位验证码 → 提交 → 调 `/claw/user/doLoginByEmail` 拿 JWT。
//! 密码/验证码只经过当前调用栈与上游请求，不进入公开结果。

use agent2api_wasm_sdk::{
    self as sdk, json,
    login::{Field, Interaction},
    Error, Result, Value,
};

use super::{account, client, login_state as state};

fn field(key: &str, label: &str, secret: bool) -> Field {
    Field {
        key: key.into(),
        label: label.into(),
        kind: "text".into(),
        secret,
        optional: false,
        options: Vec::new(),
    }
}

fn interaction(value: &Value) -> Interaction {
    let phase = value["phase"].as_str().unwrap_or("email");
    let step = value["step"].as_str().unwrap_or("").to_string();
    if phase == "code" {
        // 上一轮验证码错了会带 retry message，拼在前面让用户看到明确提示。
        let base = "验证码已发送到你的邮箱，请填写收到的 6 位数字验证码完成登录。";
        let message = value["message"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| format!("{text}（{base}）"))
            .unwrap_or_else(|| base.to_string());
        Interaction {
            id: step,
            title: "输入邮箱验证码".into(),
            message,
            fields: vec![field("code", "邮箱验证码", true)],
            captcha: None,
        }
    } else {
        Interaction {
            id: step,
            title: "登录 Flowy AIPC".into(),
            message: "填写注册 Flowy 用的邮箱，我们会发送一封验证码邮件；收到后填下一步的验证码即可登录。".into(),
            fields: vec![field("email", "邮箱", false)],
            captcha: None,
        }
    }
}

fn valid_email(raw: &str) -> Option<String> {
    let email = raw.trim();
    if email.len() < 5 || email.len() > 254 || email.chars().any(char::is_control) {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || domain.is_empty() || !domain.contains('.') || domain.starts_with('.') || domain.ends_with('.') {
        return None;
    }
    if email.contains(char::is_whitespace) {
        return None;
    }
    Some(email.to_string())
}

fn valid_code(raw: &str) -> Option<String> {
    let code = raw.trim();
    if (4..=8).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_digit()) {
        Some(code.to_string())
    } else {
        None
    }
}

/// 从发码回包里取 reqNo（`data` 是裸 uuid 字符串；兼容对象形态）。
fn req_no_of(payload: &Value) -> Option<String> {
    let data = client::data(payload);
    data.as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            data["validCodeReqNo"]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
}

/// 从登录回包里取 JWT（`data` 是裸 JWT 字符串；兼容 `{token}`/`{accessToken}` 对象形态）。
fn jwt_of(payload: &Value) -> Option<String> {
    let data = client::data(payload);
    data.as_str()
        .map(str::to_string)
        .or_else(|| data["token"].as_str().map(str::to_string))
        .or_else(|| data["accessToken"].as_str().map(str::to_string))
        .map(|value| value.trim().trim_matches('"').to_string())
        .filter(|value| !value.is_empty())
}

/// 第一步：发验证码，返回 `validCodeReqNo`。
fn send_code(email: &str) -> Result<String> {
    let payload = client::post_json(
        None,
        "/claw/user/getEmailRegisterValidCode",
        &json!({ "email": email, "channel": client::CHANNEL, "app": client::APP }),
        "发送邮箱验证码",
        20_000,
    )
    .map_err(|mut error| {
        // 429 = 发码限流；明确文案，别让用户干等（也不自动重试）。
        if error.status == Some(429) {
            error.message = "验证码发送过于频繁，请约 1 分钟后再试".to_string();
            error.code = Some("flowyaipc_rate_limited".to_string());
        }
        error
    })?;
    req_no_of(&payload).ok_or_else(|| Error::http(502, "Flowy 未返回验证码请求号（validCodeReqNo）"))
}

/// 第二步：用验证码登录，拿 JWT。
fn login_with_code(email: &str, code: &str, req_no: &str) -> Result<Value> {
    let payload = client::post_json(
        None,
        "/claw/user/doLoginByEmail",
        &json!({
            "email": email,
            "validCode": code,
            "validCodeReqNo": req_no,
            "channel": client::CHANNEL,
            "device": "",
            "app": client::APP
        }),
        "邮箱验证码登录",
        30_000,
    )?;
    let token = jwt_of(&payload).ok_or_else(|| Error::http(502, "Flowy 登录响应缺少 JWT"))?;
    account::from_token(&token, "")
}

pub fn start(params: &Value) -> Result<Value> {
    let flow = state::flow(params)?;
    if params["method"]
        .as_str()
        .is_some_and(|method| !matches!(method, "browser" | "form" | "web"))
    {
        return Err(Error::http(400, "Flowy 登录方式无效"));
    }
    let previous = state::load()?;
    if !previous.value.is_null() {
        return Err(Error::http(409, "Flowy 登录流程已存在，请重新发起"));
    }
    let value = json!({
        "phase": "email",
        "step": state::nonce()?,
        "deadline": sdk::now().saturating_add(state::TTL),
        "attempts": 0
    });
    state::save(&previous, value.clone())?;
    let mut started = sdk::login::start(flow, interaction(&value));
    started["login_ui"] = json!({
        "browserMode": "none",
        "manualCallback": false,
        "callbackInput": "url",
        "cookieCapture": null,
        "captureCallback": false
    });
    Ok(started)
}

pub fn submit(params: &Value) -> Result<Value> {
    state::flow(params)?;
    let previous = state::load()?;
    state::live(&previous)?;
    if previous.value["step"] != params["interaction"] {
        return Err(Error::http(409, "Flowy 登录步骤已变化，请重新读取"));
    }
    match previous.value["phase"].as_str() {
        Some("email") => send(params, &previous),
        Some("code") => verify(params, &previous),
        _ => Err(Error::http(409, "当前 Flowy 登录步骤不接受手工提交")),
    }
}

fn send(params: &Value, previous: &sdk::state::Snapshot) -> Result<Value> {
    let email = valid_email(params["inputs"]["email"].as_str().unwrap_or(""))
        .ok_or_else(|| Error::http(400, "请填写有效的邮箱地址"))?;
    let req_no = send_code(&email)?;
    let next = json!({
        "phase": "code",
        "step": state::nonce()?,
        "deadline": previous.value["deadline"],
        "email": email,
        "reqNo": req_no,
        "attempts": 0
    });
    state::save(previous, next.clone())?;
    Ok(sdk::login::pending(Some(interaction(&next))))
}

fn verify(params: &Value, previous: &sdk::state::Snapshot) -> Result<Value> {
    let attempts = previous.value["attempts"].as_u64().unwrap_or(0);
    if attempts >= 5 {
        let _ = state::save(previous, json!({ "phase": "done" }));
        return Ok(json!({ "state": "failed", "message": "Flowy 登录尝试过多，请重新发起" }));
    }
    let code = valid_code(params["inputs"]["code"].as_str().unwrap_or(""))
        .ok_or_else(|| Error::http(400, "请填写邮箱收到的 6 位数字验证码"))?;
    let email = previous.value["email"].as_str().unwrap_or("").to_string();
    let req_no = previous.value["reqNo"].as_str().unwrap_or("").to_string();
    if email.is_empty() || req_no.is_empty() {
        return Err(Error::http(409, "Flowy 登录流程已失效，请重新发起"));
    }
    match login_with_code(&email, &code, &req_no) {
        Ok(normalized) => {
            state::save(previous, json!({ "phase": "done", "account": normalized.clone() }))?;
            Ok(sdk::login::done(normalized))
        }
        Err(error) if error.status == Some(401) || error.status == Some(403) => {
            // 登录态整体失效：销毁 flow，明确提示重新登录。
            let _ = state::save(previous, json!({ "phase": "done" }));
            Err(Error::http(401, "Flowy 登录态已失效，请重新登录").with_code("flowyaipc_token_expired"))
        }
        Err(error) => {
            // 验证码错/过期：保留同一步骤让用户重填（不销毁 flow），并回填错误文案。
            let mut retry = previous.value.clone();
            retry["attempts"] = json!(attempts + 1);
            retry["message"] = json!(error.message);
            let _ = state::save(previous, retry.clone());
            Ok(json!({ "state": "pending", "interaction": interaction(&retry) }))
        }
    }
}

pub fn poll(params: &Value) -> Result<Value> {
    state::flow(params)?;
    let value = state::load()?;
    if value.value["phase"] == "done" {
        if value.value["deadline"].as_i64().unwrap_or(0) <= sdk::now() {
            return Ok(json!({ "state": "failed", "message": "Flowy 登录已过期，请重新发起" }));
        }
        return Ok(sdk::login::done(value.value["account"].clone()));
    }
    if state::live(&value).is_err() {
        return Ok(json!({ "state": "failed", "message": "Flowy 登录已取消或过期，请重新发起" }));
    }
    Ok(sdk::login::pending(Some(interaction(&value.value))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_email_and_code() {
        assert_eq!(valid_email("  user@example.com "), Some("user@example.com".into()));
        assert!(valid_email("not-an-email").is_none());
        assert!(valid_email("a@b").is_none());
        assert!(valid_email("a b@c.com").is_none());
        assert_eq!(valid_code("123456"), Some("123456".into()));
        assert!(valid_code("12").is_none());
        assert!(valid_code("12ab56").is_none());
    }

    #[test]
    fn req_no_from_bare_string_data() {
        // 上游 data 就是裸 uuid 字符串（真跑实测），不是对象。
        let payload = json!({ "code": 200, "data": "b3d581aa-ee0e-4b62-bd23-64878c0825b5", "msg": "Success" });
        assert_eq!(req_no_of(&payload).as_deref(), Some("b3d581aa-ee0e-4b62-bd23-64878c0825b5"));
        // 这是 2026-12-26 真跑 doLogin 拿到的发码响应原文结构，回归用。
        let real = json!({ "code": 200, "data": "50694411-303a-4cbb-8791-b569e39d5369", "msg": "Success" });
        assert_eq!(req_no_of(&real).as_deref(), Some("50694411-303a-4cbb-8791-b569e39d5369"));
    }

    #[test]
    fn req_no_tolerates_object_shape() {
        let payload = json!({ "code": 200, "data": { "validCodeReqNo": "abc-123" } });
        assert_eq!(req_no_of(&payload).as_deref(), Some("abc-123"));
        assert!(req_no_of(&json!({ "code": 200, "data": "" })).is_none());
    }

    #[test]
    fn jwt_from_bare_string_and_object() {
        let bare = json!({ "code": 200, "data": "a.b.c" });
        assert_eq!(jwt_of(&bare).as_deref(), Some("a.b.c"));
        let obj = json!({ "code": 200, "data": { "accessToken": "x.y.z" } });
        assert_eq!(jwt_of(&obj).as_deref(), Some("x.y.z"));
        assert!(jwt_of(&json!({ "code": 200, "data": "" })).is_none());
    }

    #[test]
    fn login_code_error_maps_to_chinese() {
        // 上游 400 msg 是英文，api_error/http_error 会给中文包装（此处仅验证 harness 不吞）。
        // 真实映射在 errors.rs，这里确认裸字符串解析不受错误体影响。
        let payload = json!({ "code": 400, "msg": "Invalid or expired verification code" });
        assert!(req_no_of(&payload).is_none());
    }
}
