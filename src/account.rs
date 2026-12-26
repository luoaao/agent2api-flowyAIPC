//! Flowy AIPC 账号：网页登录拿到的 JWT（约 30 天有效，**没有续期接口**）。
//!
//! 关键结论（来自用户抓包报告 + 契约）：免费账号**不能建 API Key**（403
//! `error.api_key.not_allowed`），但对话接口**可以直接用网页登录 JWT 做
//! `Authorization: Bearer`**，不需要 API Key。所以主凭证就是这个 JWT。
//!
//! 值只落在 secret 里（宿主按 `secret:true` 处理），从不回显明文。

use agent2api_wasm_sdk::{json, Error, Result, Value};

use super::{client, util};

pub fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

/// 从用户输入里提取 JWT（兼容直接粘贴、`Authorization: Bearer xxx`、JSON 的 token 字段）。
fn token_from_payload(payload: &Value) -> String {
    let mut raw = text(payload, &["token", "accessToken", "access_token", "jwt", "bearer"]);
    while raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        raw = raw[7..].trim().to_string();
    }
    raw.trim().trim_matches('"').to_string()
}

pub fn token(secret: &Value) -> Result<String> {
    let token = token_from_payload(secret);
    if token.is_empty() {
        return Err(Error::http(401, "Flowy 账号缺少登录令牌，请重新登录"));
    }
    if token.len() > 8192
        || !token.is_ascii()
        || token
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(Error::http(
            400,
            "Flowy 登录令牌格式无效，请重新登录（不要粘贴 API Key，直接用网页登录）",
        ));
    }
    Ok(token)
}

/// 令牌尾 6 位，用于生成可读的账号名/标识。
fn token_tail(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    chars[chars.len().saturating_sub(6)..].iter().collect()
}

/// 从 `me` 回包里取一个可能为数字或字符串的标识字段（如 `id: 6914`）。
fn id_text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            let v = value.get(*key)?;
            v.as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
}

/// `/claw/user/me` 回包 → secret 的公共字段。
fn user_fields(me: &Value) -> Value {
    let data = client::data(me);
    json!({
        "userId": id_text(data, &["userId", "uid", "id"]),
        "name": text(data, &["nickName", "nickname", "name", "userName", "username"]),
        "email": text(data, &["email", "mail"]),
        "phone": text(data, &["phone", "mobile"])
    })
}

pub fn build_secret(token: &str, me: &Value, name_hint: &str) -> Value {
    let fields = user_fields(me);
    let email = fields["email"].as_str().unwrap_or("");
    let name_in_upstream = fields["name"].as_str().unwrap_or("");
    let phone = fields["phone"].as_str().unwrap_or("");
    let mut name = name_hint.trim().to_string();
    if name.is_empty() {
        name = name_in_upstream.to_string();
    }
    if name.is_empty() {
        name = email.to_string();
    }
    if name.is_empty() {
        name = phone.to_string();
    }
    if name.is_empty() || name.contains(token) {
        name = format!("Flowy {}", token_tail(token));
    }
    let expires = util::jwt_exp_ms(token).unwrap_or(0);
    json!({
        "token": token,
        "userId": fields["userId"],
        "email": email,
        "phone": phone,
        "expiresAt": expires,
        "name": name
    })
}

pub fn view(secret: &Value) -> Value {
    let token = token_from_payload(secret);
    let user_id = text(secret, &["userId", "uid"]);
    let name = text(secret, &["name"]);
    let name = if name.is_empty() {
        format!("Flowy {}", token_tail(&token))
    } else {
        name
    };
    let mut view = json!({
        "name": name,
        "uid": user_id,
        "userId": user_id,
        "tokenTail": token_tail(&token),
        "hasAccessToken": !token.is_empty(),
        "hasSession": !token.is_empty(),
        "hasApiKey": false,
        "canRefresh": false
    });
    if let Some(email) = secret.get("email").and_then(Value::as_str).filter(|v| !v.is_empty()) {
        view["email"] = json!(email);
    }
    if let Some(phone) = secret.get("phone").and_then(Value::as_str).filter(|v| !v.is_empty()) {
        view["phone"] = json!(phone);
    }
    if let Some(expires) = secret["expiresAt"].as_i64().filter(|value| *value > 0) {
        view["expiresAt"] = json!(expires);
    }
    view
}

pub fn identity(secret: &Value) -> Result<String> {
    let id = {
        let user_id = text(secret, &["userId", "uid"]);
        if user_id.is_empty() {
            token_tail(&token(secret)?)
        } else {
            user_id
        }
    };
    Ok(format!("flowyaipc-{id}"))
}

pub fn ensure() -> Result<String> {
    token(&sdk_account_secret())
}

fn sdk_account_secret() -> Value {
    agent2api_wasm_sdk::account()
        .map(|record| record["secret"].clone())
        .unwrap_or(Value::Null)
}

pub fn expiring(params: &Value) -> Result<bool> {
    let secret = sdk_account_secret();
    let token = token(&secret)?;
    let lead = agent2api_wasm_sdk::expiring_lead(params, 0);
    Ok(util::jwt_exp_ms(&token).is_some_and(|exp| exp.saturating_sub(agent2api_wasm_sdk::now()) <= lead))
}

fn account_result(secret: Value) -> Result<Value> {
    Ok(json!({
        "identity": identity(&secret)?,
        "public": view(&secret),
        "secret": secret,
        "desktop": false
    }))
}

/// 用 JWT 拉 `/claw/user/me` 做身份校验，失败即令牌无效。
pub fn from_token(raw: &str, name_hint: &str) -> Result<Value> {
    let cleaned = raw.trim().trim_matches('"');
    let token = token(&json!({ "token": cleaned })).map_err(|_| {
        Error::http(400, "Flowy 登录令牌格式无效，请重新登录")
    })?;
    let me = client::get_json(Some(&token), "/claw/user/me", "读取账号资料").map_err(|mut error| {
        if error.status == Some(401) {
            error.message = "Flowy 登录令牌无效或已过期，请重新登录".to_string();
        }
        error
    })?;
    account_result(build_secret(&token, &me, name_hint))
}

pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let name_hint = text(params, &["name"]);
    match source["kind"].as_str() {
        Some("manual") => {
            let payload = &source["payload"];
            if let Some(index) = payload.get("methodIndex").and_then(Value::as_u64) {
                if index != 0 && index != 1 {
                    return Err(Error::http(400, "Flowy 登录方式已变化，请重新选择"));
                }
            }
            let inputs = payload
                .get("inputs")
                .filter(|value| value.is_object())
                .unwrap_or(payload);
            let raw_token = token_from_payload(inputs);
            if !raw_token.is_empty() {
                return from_token(&raw_token, &text(inputs, &["name"]));
            }
            Err(Error::http(
                400,
                "Flowy 请使用邮箱验证码登录，或粘贴网页登录令牌",
            ))
        }
        Some("file_text") => {
            let raw = source["content"].as_str().unwrap_or("").trim();
            if raw.is_empty() {
                return Err(Error::http(400, "Flowy 凭据为空"));
            }
            if raw.starts_with('{') {
                let value: Value = serde_json::from_str(raw)
                    .map_err(|_| Error::http(400, "Flowy 凭据 JSON 解析失败"))?;
                let token = token_from_payload(&value);
                if token.is_empty() {
                    return Err(Error::http(400, "Flowy 凭据 JSON 缺少 token"));
                }
                return from_token(&token, &name_hint);
            }
            from_token(raw, &name_hint)
        }
        Some("file_base64") => Err(Error::http(
            400,
            "Flowy 不支持二进制文件导入，请粘贴登录令牌或使用邮箱验证码登录",
        )),
        Some("desktop") => Err(Error::http(
            400,
            "Flowy 不支持导入桌面端登录态，请使用邮箱验证码登录或粘贴登录令牌",
        )),
        _ => Err(Error::http(
            400,
            "Flowy 请使用邮箱验证码登录，或粘贴网页登录令牌",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bearer_and_tail() {
        assert_eq!(
            token_from_payload(&json!({ "token": "Bearer abc.def.ghi" })),
            "abc.def.ghi"
        );
        assert_eq!(token_tail("abcdef123456"), "123456");
    }

    #[test]
    fn rejects_bad_token() {
        assert!(token(&json!({ "token": "a b" })).is_err());
        assert!(token(&json!({})).is_err());
    }
}
