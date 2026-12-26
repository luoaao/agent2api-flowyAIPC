//! Flowy 邮箱验证码登录的可信 flow 限定状态；无全局缓存，取消写墓碑，CAS 阻止迟到回包复活流程。

use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{Scope, Snapshot},
    Error, Result, Value,
};

const KEY: &str = "flowyaipc-login";
pub const TTL: i64 = 600_000;

pub fn flow(params: &Value) -> Result<&str> {
    params["flow"]
        .as_str()
        .filter(|value| {
            value.len() <= 256
                && !value.chars().any(char::is_control)
                && value.starts_with("login_")
        })
        .ok_or_else(|| {
            Error::http(400, "主程序未提供可信 Flowy 登录流程").with_code("login_flow_required")
        })
}

pub fn load() -> Result<Snapshot> {
    let state = sdk::state::get(Scope::Login, KEY, 1)?;
    if !state.compatible {
        return Err(Error::http(409, "Flowy 登录状态版本已变化，请重新发起"));
    }
    Ok(state)
}

pub fn save(previous: &Snapshot, value: Value) -> Result<()> {
    if previous.value["deadline"]
        .as_i64()
        .is_some_and(|at| at <= sdk::now())
    {
        let _ = sdk::state::compare_exchange(
            Scope::Login,
            KEY,
            1,
            previous.revision,
            json!({ "phase": "cancelled" }),
            TTL,
        );
        return Err(Error::http(409, "Flowy 登录已过期，未保存迟到结果"));
    }
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, previous.revision, value, TTL)? {
        return Err(Error::http(409, "Flowy 登录状态已变化，未覆盖新的步骤"));
    }
    Ok(())
}

pub fn nonce() -> Result<String> {
    let value = sdk::host("random.bytes", json!({ "length": 16 }))?;
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.as_str().unwrap_or(""))
        .map_err(|_| Error::http(502, "主程序随机数返回格式异常"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn live(state: &Snapshot) -> Result<()> {
    if state.value["phase"] == "cancelled"
        || state.value["phase"] == "done"
        || state.value["deadline"]
            .as_i64()
            .is_none_or(|at| at <= sdk::now())
    {
        return Err(Error::http(409, "Flowy 登录已结束或过期，请重新发起"));
    }
    Ok(())
}

pub fn cancel() -> Result<Value> {
    for _ in 0..3 {
        let previous = load()?;
        if sdk::state::compare_exchange(
            Scope::Login,
            KEY,
            1,
            previous.revision,
            json!({ "phase": "cancelled" }),
            TTL,
        )? {
            return Ok(Value::Null);
        }
    }
    Err(Error::http(409, "Flowy 登录状态仍在变化，请稍后取消"))
}
