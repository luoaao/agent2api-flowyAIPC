//! Flowy AIPC 模型目录：`GET /claw/model/availableListClaw?category=1`（需登录令牌）。
//!
//! 回包 `data.cloud[]`，每项 `{id, name, extra}`：`id` 带 `AIPC-` 前缀（对话时用的就是这个 id），
//! `name` 是展示名，`extra` 是 **JSON 字符串**，解析出 `input` / `reasoning` /
//! `max_tokens` / `context_window` / `reasoning_effort` 等能力位与上限。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

use super::account;
use super::client;

const TTL_MS: i64 = 10 * 60 * 1000;

fn empty() -> Value {
    json!({ "models": [], "meta": { "remote": false, "refreshed_at": 0 } })
}

/// 实测真 token 拉到的 12 个模型（首刷失败时的兜底清单）。
/// `input` 决定是否支持图片；除 qwen3.8-flash 外均有 [low,medium,xhigh] 档位。
const FALLBACK_ROWS: &[(&str, &str, &str, u64, u64, bool)] = &[
    // (id, name, input, context_window, max_tokens, has_effort)
    ("AIPC-deepseek-v4-flash", "Deepseek-v4-flash", "text", 1_000_000, 384_000, true),
    ("AIPC-deepseek-v4-pro", "Deepseek-v4-pro", "text", 1_000_000, 384_000, true),
    ("AIPC-deepseek-v4.1-flash", "Deepseek-v4.1-flash", "text,image", 1_000_000, 384_000, true),
    ("AIPC-glm-5", "GLM-5", "text", 202_752, 16_384, true),
    ("AIPC-glm-5.2", "GLM-5.2", "text", 1_000_000, 128_000, true),
    ("AIPC-Kimi-K2.5", "Kimi-K2.5", "text,image", 262_144, 262_144, true),
    ("AIPC-Kimi-K2.6", "Kimi-K2.6", "text,image", 262_144, 262_144, true),
    ("AIPC-Minimax-M2.7", "Minimax-M2.7", "text", 204_800, 131_100, true),
    ("AIPC-Minimax-M3", "Minimax-M3", "text,image", 1_000_000, 128_000, true),
    ("AIPC-qwen3.7-max", "Qwen3.7-max", "text,image", 1_000_000, 65_536, true),
    ("AIPC-qwen3.7-plus", "Qwen3.7-plus", "text,image", 1_000_000, 65_536, true),
    ("AIPC-qwen3.8-flash", "qwen3.8-flash", "text,image", 1_000_000, 128_000, false),
];

fn fallback_models() -> Vec<Value> {
    let mut models = Vec::new();
    for (index, (id, name, input, context, max_tokens, has_effort)) in FALLBACK_ROWS.iter().enumerate() {
        let mut model = json!({
            "id": id, "name": name, "kind": "chat",
            "supportsToolCall": true, "toolCallEmulated": false,
            "supportsReasoning": true,
            "supportsImages": input.contains("image"),
            "maxInputTokens": context, "maxOutputTokens": max_tokens,
            "isDefault": index == 0,
            "catalogSource": "flowyaipc_fallback"
        });
        if *has_effort {
            model["reasoningEffortLevels"] = json!(["low", "medium", "xhigh"]);
            model["reasoningSource"] = json!("fallback_declared");
        }
        models.push(model);
    }
    models
}

fn cached() -> Result<Value> {
    let value = sdk::catalog::cached()?;
    if value["models"].is_array() && value["meta"].is_object() {
        if value["models"].as_array().is_some_and(|models| !models.is_empty()) {
            return Ok(value);
        }
    }
    // 缓存为空（首刷还没成功）时给兜底清单，至少能用。
    Ok(json!({ "models": fallback_models(), "meta": { "remote": false, "refreshed_at": 0 } }))
}

pub fn list(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(empty());
    }
    cached()
}

fn outcome(mut list: Value, refreshed: bool, message: Option<String>) -> Value {
    list["refreshed"] = json!(refreshed);
    list["count"] = json!(list["models"].as_array().map(Vec::len).unwrap_or(0));
    if let Some(message) = message {
        list["message"] = json!(message);
    }
    list
}

fn fetch_rows(token: &str) -> Result<Vec<Value>> {
    let payload = client::get_json(
        Some(token),
        "/claw/model/availableListClaw?category=1",
        "模型目录查询",
    )?;
    client::data(&payload)["cloud"]
        .as_array()
        .cloned()
        .ok_or_else(|| Error::http(502, "Flowy 模型目录缺少 data.cloud"))
}

/// `extra` 通常是 JSON **字符串**（要先 `from_str`），也可能上游塞成对象；解析失败返回 None。
fn extra_of(row: &Value) -> Option<Value> {
    match row.get("extra") {
        Some(Value::String(text)) => serde_json::from_str(text).ok(),
        Some(Value::Object(_)) => Some(row["extra"].clone()),
        // 没有 extra 字段就当作空能力位（不算坏行）。
        None | Some(Value::Null) => Some(json!({})),
        _ => None,
    }
}

fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|v| u64::try_from(v).ok()))
        .filter(|value| *value > 0)
}

fn flag(extra: &Value, key: &str) -> bool {
    extra[key]
        .as_bool()
        .unwrap_or_else(|| extra[key].as_i64().is_some_and(|value| value != 0))
}

/// `extra.input` 是数组（如 `["text","image"]`）或逗号分隔字符串；判断是否含 image。
fn input_supports_image(extra: &Value) -> bool {
    match &extra["input"] {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str())
            .any(|kind| kind.eq_ignore_ascii_case("image")),
        Value::String(text) => text
            .split(',')
            .any(|kind| kind.trim().eq_ignore_ascii_case("image")),
        _ => false,
    }
}

fn reasoning_levels(extra: &Value) -> Vec<String> {
    let mut levels: Vec<String> = Vec::new();
    let raw = &extra["reasoning_effort"];
    let push = |levels: &mut Vec<String>, value: &str| {
        let value = value.trim();
        if !value.is_empty() && !levels.iter().any(|existing| existing == value) {
            levels.push(value.to_string());
        }
    };
    match raw {
        Value::Array(items) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    push(&mut levels, text);
                }
            }
        }
        Value::String(text) => {
            for item in text.split(',') {
                push(&mut levels, item);
            }
        }
        _ => {}
    }
    levels
}

fn to_models(rows: &[Value]) -> (Vec<Value>, Vec<String>) {
    let mut models: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for row in rows {
        let Some(id) = row["id"].as_str().map(str::trim).filter(|id| !id.is_empty()) else {
            continue;
        };
        if models
            .iter()
            .any(|model: &Value| model["id"].as_str() == Some(id))
        {
            continue;
        }
        // extra 解析失败的模型跳过（记 warning），不让整批失败。
        let Some(extra) = extra_of(row) else {
            warnings.push(format!("模型 {id} 的 extra 无法解析，已跳过"));
            continue;
        };
        let name = row["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        let levels = reasoning_levels(&extra);
        let supports_reasoning = flag(&extra, "reasoning") || !levels.is_empty();
        let supports_images = input_supports_image(&extra);
        let mut model = json!({
            "id": id,
            "name": name,
            "kind": "chat",
            "supportsToolCall": true,
            "toolCallEmulated": false,
            "supportsReasoning": supports_reasoning,
            "supportsImages": supports_images,
            "isDefault": false,
            "catalogSource": "flowyaipc_models"
        });
        // 上限：优先读上游，缺省给保守值（不瞎写死大值）。
        model["maxInputTokens"] = json!(number(&extra["context_window"]).unwrap_or(64_000));
        model["maxOutputTokens"] = json!(number(&extra["max_tokens"]).unwrap_or(8_192));
        if !levels.is_empty() {
            model["reasoningEffortLevels"] = json!(levels);
            model["reasoningSource"] = json!("upstream_declared");
        }
        models.push(model);
    }
    (models, warnings)
}

pub fn refresh(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(outcome(empty(), false, None));
    }
    let previous = cached()?;
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    if params["force"].as_bool() != Some(true) {
        let age = sdk::now().saturating_sub(previous["meta"]["refreshed_at"].as_i64().unwrap_or(0));
        if previous["meta"]["remote"] == true && (0..TTL_MS).contains(&age) {
            return Ok(outcome(previous, false, None));
        }
    }
    let rows = match fetch_rows(&token) {
        Ok(rows) => rows,
        Err(error) => return Ok(outcome(previous, false, Some(error.message))),
    };
    let (mut models, warnings) = to_models(&rows);
    if models.is_empty() {
        let message = if warnings.is_empty() {
            "Flowy 模型目录为空，保留现有清单".to_string()
        } else {
            format!("Flowy 模型目录解析失败，保留现有清单：{}", warnings.join("；"))
        };
        return Ok(outcome(previous, false, Some(message)));
    }
    // 第一个模型设为默认（上游没有明确 default，取目录首项）。
    if let Some(first) = models.first_mut() {
        first["isDefault"] = json!(true);
    }
    let refreshed = sdk::catalog::refreshed(models);
    if refreshed.to_string().len() > 256 * 1024 {
        return Ok(outcome(
            previous,
            false,
            Some("Flowy 模型目录超过宿主限额，保留现有清单".to_string()),
        ));
    }
    let message = if warnings.is_empty() {
        None
    } else {
        Some(format!("部分模型已跳过：{}", warnings.join("；")))
    };
    Ok(outcome(refreshed, true, message))
}

/// 把用户请求的 reasoning_effort 映射成该模型声明的档位（找不到就返回请求原值）。
pub fn reasoning_level(model_id: &str, requested: &str) -> String {
    let requested = requested.trim();
    if requested.is_empty() {
        return String::new();
    }
    let cached = sdk::catalog::cached().ok();
    let levels: Vec<String> = cached
        .as_ref()
        .and_then(|value| value["models"].as_array())
        .and_then(|models| {
            models
                .iter()
                .find(|model| model["id"].as_str() == Some(model_id))
                .and_then(|model| model["reasoningEffortLevels"].as_array())
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|level| level.as_str().map(str::to_string))
                        .collect()
                })
        })
        .unwrap_or_default();
    if levels.iter().any(|level| level == requested) {
        return requested.to_string();
    }
    requested.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extra_string_json_with_input_array() {
        let rows = vec![json!({
            "id": "AIPC-deepseek-v4.1-flash",
            "name": "Deepseek-v4.1-flash",
            "extra": "{\"input\":[\"text\",\"image\"],\"reasoning\":true,\"max_tokens\":384000,\"context_window\":1000000,\"reasoning_effort\":[\"low\",\"medium\",\"xhigh\"]}"
        })];
        let (models, warnings) = to_models(&rows);
        assert!(warnings.is_empty());
        assert_eq!(models[0]["id"], "AIPC-deepseek-v4.1-flash");
        assert_eq!(models[0]["supportsReasoning"], true);
        assert_eq!(models[0]["supportsImages"], true);
        assert_eq!(models[0]["toolCallEmulated"], false);
        assert_eq!(models[0]["maxInputTokens"], 1000000);
        assert_eq!(models[0]["maxOutputTokens"], 384000);
        assert_eq!(models[0]["reasoningEffortLevels"], json!(["low", "medium", "xhigh"]));
    }

    #[test]
    fn text_only_input_means_no_image() {
        let rows = vec![json!({
            "id": "AIPC-glm-5", "name": "GLM-5",
            "extra": "{\"input\":[\"text\"],\"reasoning\":true,\"max_tokens\":16384,\"context_window\":202752,\"reasoning_effort\":[\"low\",\"medium\",\"xhigh\"]}"
        })];
        let (models, _) = to_models(&rows);
        assert_eq!(models[0]["supportsImages"], false);
        assert_eq!(models[0]["maxInputTokens"], 202752);
    }

    #[test]
    fn tolerates_extra_as_object_and_string_effort() {
        let rows = vec![json!({
            "id": "AIPC-x", "name": "X",
            "extra": { "input": "text,image", "context_window": 64000, "reasoning_effort": "medium,high" }
        })];
        let (models, _) = to_models(&rows);
        assert_eq!(models[0]["maxInputTokens"], 64000);
        assert_eq!(models[0]["supportsImages"], true);
        assert_eq!(models[0]["reasoningEffortLevels"], json!(["medium", "high"]));
    }

    #[test]
    fn defaults_when_extra_missing_limits() {
        let rows = vec![json!({
            "id": "AIPC-qwen3.8-flash", "name": "qwen3.8-flash",
            "extra": "{\"input\":[\"text\",\"image\"],\"reasoning\":true,\"max_tokens\":128000,\"context_window\":1000000}"
        })];
        let (models, _) = to_models(&rows);
        // 没有 reasoning_effort → 无档位，但仍支持 reasoning。
        assert!(models[0].get("reasoningEffortLevels").is_none());
        assert_eq!(models[0]["supportsReasoning"], true);
    }

    #[test]
    fn bad_extra_skips_model_with_warning() {
        let rows = vec![
            json!({ "id": "AIPC-bad", "name": "Bad", "extra": "{not-json" }),
            json!({ "id": "AIPC-ok", "name": "Ok", "extra": "{\"context_window\":1000}" }),
        ];
        let (models, warnings) = to_models(&rows);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "AIPC-ok");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("AIPC-bad"));
    }

    #[test]
    fn fallback_has_12_models_with_prefix_and_image_flags() {
        let models = fallback_models();
        assert_eq!(models.len(), 12);
        assert!(models.iter().all(|m| m["id"].as_str().unwrap().starts_with("AIPC-")));
        assert_eq!(models[0]["id"], "AIPC-deepseek-v4-flash");
        assert_eq!(models[0]["maxInputTokens"], 1_000_000);
        assert_eq!(models[0]["maxOutputTokens"], 384_000);
        // 图片支持：v4.1-flash 有 image，v4-flash 无。
        let v41 = models.iter().find(|m| m["id"] == "AIPC-deepseek-v4.1-flash").unwrap();
        assert_eq!(v41["supportsImages"], true);
        assert_eq!(models[0]["supportsImages"], false);
        // qwen3.8-flash 无档位。
        let q38 = models.iter().find(|m| m["id"] == "AIPC-qwen3.8-flash").unwrap();
        assert!(q38.get("reasoningEffortLevels").is_none());
        assert_eq!(q38["supportsReasoning"], true);
    }
}
