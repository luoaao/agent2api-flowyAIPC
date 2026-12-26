//! Flowy AIPC 对话转发：网页登录 JWT 直连 `POST /claw/v1/chat/completions`
//! （不需要 API Key），上游是 OpenAI 兼容 SSE。
//!
//! 插件职责：
//! - 强制 `stream:true` + `stream_options.include_usage:true`，把非流式 JSON 回包转成 chunk；
//! - 上游返回的 `model` 是 `deepseek-flash` 之类不带 `AIPC-` 前缀的名字，要改回请求的模型名
//!   （`sse_model_rewrite`，由插件在输出侧改写）；
//! - tools / reasoning 原样透传（上游原生支持 function calling，见 `extra` 的 `input`）；
//! - 给带 tool_calls 的 assistant 消息补空 `reasoning_content`（DeepSeek 思考模式要求回传）。

use agent2api_wasm_sdk::{self as sdk, http, json, sse::SseDecoder, Error, Result, Value};

use super::{account, client, errors, models};

const CHAT_TIMEOUT_MS: u64 = 300_000;

fn body(mut params: Value) -> Result<(Value, String)> {
    let reasoning_level = params["reasoning"].as_str().unwrap_or("").to_string();
    // 上游要用带 `AIPC-` 前缀的模型 id；`wire_model` 是宿主给的请求模型名，优先用它。
    let wire_model = params["wire_model"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string);
    let mut body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    if !body.is_object() {
        return Err(Error::http(400, "Flowy 请求体必须是 JSON 对象"));
    }
    let requested = wire_model
        .or_else(|| body["model"].as_str().map(str::to_string))
        .filter(|model| !model.is_empty())
        .ok_or_else(|| Error::http(400, "Flowy 请求缺少模型"))?;
    // 上游只认带 AIPC- 前缀的模型 id（契约：保留前缀，不剥）。
    body["model"] = json!(requested);
    body["stream"] = json!(true);
    if !body["stream_options"].is_object() {
        body["stream_options"] = json!({});
    }
    body["stream_options"]["include_usage"] = json!(true);
    // reasoning_effort 若模型声明了档位就透传；没声明就删掉避免上游报错。
    if !reasoning_level.is_empty() {
        let mapped = models::reasoning_level(&requested, &reasoning_level);
        if !mapped.is_empty() {
            body["reasoning_effort"] = json!(mapped);
        }
    }
    patch_reasoning(&mut body);
    Ok((body, requested))
}

/// 给带 tool_calls 的 assistant 消息补 `reasoning_content`（缺省为空串）。
fn patch_reasoning(body: &mut Value) {
    let Some(messages) = body["messages"].as_array_mut() else {
        return;
    };
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_tool_calls = object
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty());
        if !has_tool_calls {
            continue;
        }
        let has_reasoning = object
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty());
        if has_reasoning {
            continue;
        }
        let fallback = object
            .get("reasoning")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        object.insert("reasoning_content".to_string(), json!(fallback));
    }
}

#[derive(Default)]
struct Output {
    pending: Vec<String>,
    pending_bytes: usize,
    started: bool,
    meaningful: bool,
    complete: bool,
    requested_model: String,
}

/// 判断一个 chunk 是否「有意义」（content / reasoning / tool_calls / finish_reason 任一非空）。
fn chunk_is_meaningful(value: &Value) -> bool {
    let Some(choices) = value["choices"].as_array() else {
        return false;
    };
    choices.iter().any(|choice| {
        let delta = &choice["delta"];
        ["content", "reasoning_content", "reasoning"]
            .iter()
            .any(|key| delta[*key].as_str().is_some_and(|text| !text.is_empty()))
            || delta["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty())
            || delta["function_call"].is_object()
            || choice["finish_reason"].as_str().is_some()
    })
}

/// 校验 chunk 的分片级错误（error 对象 / content_filter），命中就返回对应插件错误。
fn chunk_error(value: &Value) -> Option<Error> {
    if value["error"].is_object() {
        return Some(errors::http_error(502, value));
    }
    for choice in value["choices"].as_array().into_iter().flatten() {
        if choice.get("error").is_some_and(|error| !error.is_null()) {
            return Some(errors::http_error(502, &json!({ "error": choice["error"] })));
        }
        if matches!(choice["finish_reason"].as_str(), Some("content_filter" | "safety")) {
            return Some(errors::http_error(403, &json!({ "message": "content_filter" })));
        }
    }
    None
}

/// 把上游 chunk 的 `model` 改回请求模型名（上游回 `deepseek-v4-flash` 这类裸名）。
fn rewrite_model(value: &mut Value, requested_model: &str) {
    if !requested_model.is_empty() && value["model"].is_string() {
        value["model"] = json!(requested_model);
    }
}

impl Output {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
        }
        for data in self.pending.drain(..) {
            sdk::stream_bytes(format!("data: {data}\n\n").as_bytes())?;
        }
        self.pending_bytes = 0;
        Ok(())
    }

    fn event(&mut self, data: &str) -> Result<()> {
        if self.complete {
            return Ok(());
        }
        // 上游偶发把两条 data 拼成一个事件（缺空行），按行拆开逐条处理。
        if data.contains('\n') {
            let parts: Vec<&str> = data
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            if parts.len() > 1 {
                for part in parts {
                    self.event(part)?;
                    if self.complete {
                        break;
                    }
                }
                return Ok(());
            }
        }
        if data.trim() == "[DONE]" {
            if !self.meaningful {
                return Err(Error::http(502, "Flowy 未返回有效内容或结束原因"));
            }
            self.start()?;
            sdk::stream_bytes(b"data: [DONE]\n\n")?;
            self.complete = true;
            return Ok(());
        }
        let mut value: Value = serde_json::from_str(data)
            .map_err(|_| Error::http(502, "Flowy 流式事件不是有效 JSON"))?;
        if let Some(error) = chunk_error(&value) {
            return Err(error);
        }
        if !value["choices"].is_array() {
            return Err(Error::http(502, "Flowy 流式事件缺少 choices"));
        }
        self.meaningful |= chunk_is_meaningful(&value);
        rewrite_model(&mut value, &self.requested_model);
        let text = value.to_string();
        if self.started {
            sdk::stream_bytes(format!("data: {text}\n\n").as_bytes())?;
        } else {
            self.pending_bytes = self.pending_bytes.saturating_add(text.len());
            if (self.pending_bytes > 64 * 1024 || self.pending.len() >= 128) && !self.meaningful {
                return Err(Error::http(502, "Flowy 流中未出现有效内容，前置事件超过限制"));
            }
            self.pending.push(text);
            if self.meaningful {
                self.start()?;
            }
        }
        Ok(())
    }

    fn consume(&mut self, mut response: http::Response) -> Result<()> {
        let content_type = response.headers["content-type"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("application/json") {
            let bytes = response.bytes(4 * 1024 * 1024)?;
            let mut value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| Error::http(502, "Flowy 未返回有效的模型响应"))?;
            if value["error"].is_object() {
                return Err(errors::http_error(502, &value));
            }
            let choices = value["choices"]
                .as_array()
                .ok_or_else(|| Error::http(502, "Flowy 模型响应缺少 choices"))?;
            let mut deltas = Vec::with_capacity(choices.len());
            for (index, choice) in choices.iter().enumerate() {
                if !choice.is_object() {
                    return Err(Error::http(502, "Flowy 模型响应格式无效"));
                }
                let mut delta = if choice["message"].is_object() {
                    choice["message"].clone()
                } else if choice["delta"].is_object() {
                    choice["delta"].clone()
                } else {
                    return Err(Error::http(502, "Flowy 模型响应缺少 message/delta"));
                };
                if let Some(calls) = delta["tool_calls"].as_array_mut() {
                    for (call_index, call) in calls.iter_mut().enumerate() {
                        if call.is_object() {
                            call["index"] = json!(call_index);
                        }
                    }
                }
                let mut next = choice.clone();
                next["delta"] = delta;
                if next["index"].is_null() {
                    next["index"] = json!(index);
                }
                if let Some(object) = next.as_object_mut() {
                    object.remove("message");
                }
                deltas.push(next);
            }
            value["object"] = json!("chat.completion.chunk");
            value["choices"] = json!(deltas);
            rewrite_model(&mut value, &self.requested_model);
            let text = value.to_string();
            self.meaningful = true;
            if self.started {
                sdk::stream_bytes(format!("data: {text}\n\n").as_bytes())?;
            } else {
                self.pending.push(text);
                self.start()?;
            }
            return self.event("[DONE]");
        }
        if content_type.contains("text/html") {
            return Err(Error::http(502, "Flowy 返回了网页而不是模型回答"));
        }
        let mut decoder = SseDecoder::default();
        while let Some(bytes) = response.read()? {
            for data in decoder.push(&bytes)? {
                self.event(&data)?;
            }
            if self.complete {
                return Ok(());
            }
        }
        for data in decoder.push(b"\n\n")? {
            self.event(&data)?;
        }
        if self.complete {
            Ok(())
        } else {
            Err(Error::http(502, "Flowy 上游流提前中断，未收到完整结束标记"))
        }
    }
}

pub fn forward(params: Value) -> Result<()> {
    let (body, requested_model) = body(params)?;
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    let mut headers = client::headers(Some(&token), "text/event-stream, application/json");
    headers["Content-Type"] = json!("application/json");
    let response = http::open_timeout(
        "POST",
        &format!("{}/chat/completions", client::V1),
        headers,
        Some(&body),
        CHAT_TIMEOUT_MS,
    )?;
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let bytes = response.bytes(1024 * 1024)?;
        let mut error = errors::from_bytes(status, &bytes);
        error.message = error.message.replace(&token, "[凭据已隐藏]");
        return Err(error);
    }
    let mut output = Output {
        requested_model,
        ..Output::default()
    };
    match output.consume(response) {
        Ok(()) => Ok(()),
        Err(mut error) => {
            error.message = error.message.replace(&token, "[凭据已隐藏]");
            if output.started {
                sdk::stream_event(&errors::event(&error))?;
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_missing_reasoning_content_only_for_tool_calls() {
        let mut body = json!({
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "c1", "type": "function", "function": { "name": "f", "arguments": "{}" } }
                ] },
                { "role": "tool", "tool_call_id": "c1", "content": "ok" }
            ]
        });
        patch_reasoning(&mut body);
        assert_eq!(body["messages"][1]["reasoning_content"], "");
        assert!(body["messages"][0].get("reasoning_content").is_none());
    }

    #[test]
    fn keeps_existing_reasoning_content() {
        let mut body = json!({
            "messages": [
                { "role": "assistant", "content": "", "reasoning_content": "think", "tool_calls": [
                    { "id": "c1", "type": "function", "function": { "name": "f", "arguments": "{}" } }
                ] }
            ]
        });
        patch_reasoning(&mut body);
        assert_eq!(body["messages"][0]["reasoning_content"], "think");
    }

    #[test]
    fn rewrites_upstream_model_to_request_name() {
        let mut chunk = json!({
            "model": "deepseek-v4-flash",
            "choices": [{ "delta": { "content": "你好" }, "index": 0 }]
        });
        rewrite_model(&mut chunk, "AIPC-deepseek-v4-flash");
        assert_eq!(chunk["model"], "AIPC-deepseek-v4-flash");
    }

    #[test]
    fn empty_choices_chunk_has_no_model_or_is_not_meaningful() {
        // 末尾纯 usage chunk（choices:[]）不算 meaningful。
        let chunk = json!({ "choices": [], "usage": { "total_tokens": 1 } });
        assert!(!chunk_is_meaningful(&chunk));
    }

    #[test]
    fn content_and_reasoning_are_meaningful() {
        assert!(chunk_is_meaningful(&json!({
            "choices": [{ "delta": { "content": "hi" }, "index": 0 }]
        })));
        assert!(chunk_is_meaningful(&json!({
            "choices": [{ "delta": { "reasoning_content": "think" }, "index": 0 }]
        })));
        assert!(chunk_is_meaningful(&json!({
            "choices": [{ "delta": { "tool_calls": [{ "index": 0 }] }, "index": 0 }]
        })));
        assert!(chunk_is_meaningful(&json!({
            "choices": [{ "delta": {}, "finish_reason": "stop", "index": 0 }]
        })));
    }

    #[test]
    fn error_chunk_and_content_filter_are_detected() {
        assert!(chunk_error(&json!({ "error": { "message": "boom" } })).is_some());
        assert!(chunk_error(&json!({
            "choices": [{ "delta": {}, "finish_reason": "content_filter", "index": 0 }]
        }))
        .is_some());
        assert!(chunk_error(&json!({
            "choices": [{ "delta": { "content": "ok" }, "finish_reason": null, "index": 0 }]
        }))
        .is_none());
    }
}
