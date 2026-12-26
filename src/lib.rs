//! Flowy AIPC（server.flowyaipc.com）提供商插件。
//!
//! 凭证是网页登录拿到的 JWT（约 30 天有效，**无续期**）。免费账号**不能建 API Key**
//! （403 `error.api_key.not_allowed`），但对话接口可以直接用网页 JWT 做 `Authorization: Bearer`，
//! 不需要 API Key —— 这是本插件相对旧版（靠 API Key、写死 .cn 域名）的核心修复。
//!
//! 能力：邮箱验证码登录（窗口内填邮箱+验证码，不跳网页）、`/claw/user/me` 身份校验、
//! 模型目录 `availableListClaw`、积分余额 `credits/balance`、签到 `credits/checkin`（是否开放待实测）、
//! OpenAI 兼容 SSE 对话（含推理，tools/reasoning 原样透传，`sse_model_rewrite` 把上游 `deepseek-flash`
//! 之类的名字改回请求名）。

mod account;
mod balance;
mod chat;
mod client;
mod errors;
mod login;
mod login_state;
mod models;
mod util;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::attach;
    let meta = json!({
        "id": "flowyaipc",
        "label": "Flowy AIPC",
        "order": 255,
        "capabilities": {
            "chat": true,
            "stateful": false,
            "refresh": false,
            "model_refresh": true,
            "usage": true,
            "checkin": true,
            "claims": false,
            "web_login": false,
            "sse_model_rewrite": true,
            "sse_strip_newline_chunks": false,
            "anonymous_default_session": false,
            "system_proxy_when_unset": false,
            "refresh_uses_account": true,
            "supports_default_model": true,
            "env_credentials": false
        },
        "login_methods": [
            {
                "kind": "browser",
                "button": "邮箱验证码登录",
                "hint": "填邮箱 → 收验证码 → 填码，全程在窗口内完成，不跳转网页。",
                "fields": [
                    { "key": "email", "type": "text", "label": "邮箱", "required": true, "placeholder": "you@example.com" }
                ]
            },
            {
                "kind": "token",
                "label": "粘贴登录令牌",
                "placeholder": "eyJ...",
                "extra_fields": []
            }
        ],
        "account_features": {
            "usage": true,
            "credit_detail": false,
            "identifier": ["userId"],
            "expiry": ["expiresAt"],
            "long_lived": false
        },
        "checkin": {
            "daily": true,
            "modes": ["checkin"],
            "description": "每日签到领积分（北京时间自然日）；返回今日已签到或 +N 积分。"
        }
    });
    attach(meta, vec![], vec![])
}

fn handle(method: &str, params: Value) -> Result<Value> {
    if params
        .get("provider")
        .is_some_and(|provider| provider != "flowyaipc")
    {
        return Err(errors::http_error(400, &json!({ "message": "provider 不匹配" })));
    }
    match method {
        "init" => Ok(json!([metadata()])),
        "ping" => Ok(json!(true)),
        "provider.info" => Ok(metadata()),
        "settings.schema" => Ok(Value::Null),
        "admin.action" if params["action"] == "auth.methods" => Ok(login_methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "login.start" => login::start(&params),
        "login.submit" => login::submit(&params),
        "login.poll" => login::poll(&params),
        "login.cancel" => {
            login_state::flow(&params)?;
            login_state::cancel()
        }
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(&params["secret"])?)),
        "token.ensure" => Ok(json!(account::ensure()?)),
        "token.refresh" => Err(Error::http(
            400,
            "Flowy 登录令牌没有续期接口（约 30 天有效），请重新登录",
        )
        .with_code("refresh_unsupported")),
        "token.expiring" => Ok(json!(account::expiring(&params)?)),
        "models.list" => models::list(&params),
        "models.refresh" => models::refresh(&params),
        "usage.query" => balance::query(),
        "checkin.claim" => balance::claim(),
        "conversation" => {
            chat::forward(params.clone())?;
            Ok(Value::Null)
        }
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        "classify" => Ok(errors::classify(
            params["status"]
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .unwrap_or(502),
            &params["body"],
        )),
        "is_error_response" => Ok(json!(
            params["status"].as_u64().unwrap_or(200) >= 400
                || params["body"]
                    .get("error")
                    .is_some_and(|value| !value.is_null())
                // 注意：Flowyaipc 信封成功码是 200（不是 0），这里必须按 200 判，
                // 否则 `{"code":200,...}` 的成功回包会被误判成错误响应。
                || params["body"]
                    .get("code")
                    .and_then(|value| value.as_i64())
                    .is_some_and(|code| code != 200)
        )),
        "error.policy" => Ok(Value::Null),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "refusal_markers" => Ok(json!({ "finishes": ["content_filter"], "markers": [] })),
        "reasoning_patch" => Ok(json!({
            "action": "skip",
            "reason": "Flowy 插件在请求体里把 reasoning_effort 直接透传给上游（模型声明的档位）"
        })),
        _ => Err(Error::unsupported()),
    }
}

fn login_methods(locale: &str) -> Value {
    let english = locale.starts_with("en");
    let email_label = if english { "Email code sign-in" } else { "邮箱验证码登录" };
    let token_label = if english { "Paste login token" } else { "粘贴登录令牌" };
    let token_instr = if english {
        "Sign in at server.flowyaipc.com in a browser, then copy the JWT (Authorization Bearer token) and paste it here (valid about 30 days, no auto-renewal). Do NOT paste an API Key — free accounts cannot create one."
    } else {
        "先在浏览器登录 server.flowyaipc.com，按 F12 从网络请求的 Authorization 头复制 Bearer 后面的 JWT 粘到这里（令牌约 30 天有效，无自动续期）。不要粘贴 API Key —— 免费账号无法创建。"
    };
    json!({
        "methods": [
            {
                "methodIndex": 0,
                "type": "oauth",
                "label": email_label,
                "prompts": [],
                "browserMode": "none",
                "manualCallback": false,
                "callbackInput": "url",
                "embeddedOnly": false,
                "validatesCallback": false,
                "instructions": if english {
                    "Enter your Flowy email; a verification code will be sent to that inbox."
                } else {
                    "填写注册 Flowy 用的邮箱，会收到一封带验证码的邮件，填下一步的验证码即可登录。"
                }
            },
            {
                "methodIndex": 1,
                "type": "api",
                "label": token_label,
                "prompts": [
                    { "key": "token", "type": "text", "label": "登录令牌", "secret": true, "placeholder": "eyJ..." }
                ],
                "instructions": token_instr
            }
        ]
    })
}
