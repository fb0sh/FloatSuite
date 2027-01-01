//! Rust-native `floatsuite.ai.*` (and `fs.ai.*`) host AI capability bridge for plugins.
//!
//! Security & design invariants:
//! - Plugins NEVER receive the user's raw `api_key` or arbitrary endpoint override capability;
//!   they strictly borrow FloatSuite's configured AI endpoint and credentials while being able
//!   to inspect sanitized model profiles (`floatsuite.ai.config()` / `listModels()`) and select
//!   a model / reasoning tier / temperature / token budget per call or in their Settings UI.
//! - Read-only config inspection (`isConfigured`, `config`, `listModels`) is safe in `render()`.
//! - Inference calls (`_chatRaw`, wrapped by `chat` / `json` / `agent`) are blocked in fast/UI
//!   hooks (`render`, `onRequest`, `onResponse`, `onSearch`, `load`) and run cleanly inside
//!   `onTask` (plus short bounded `onEvent` / `onAction` calls) with cooperative cancellation.
//! - In `DryRun` mode (`check_plugin`), real network calls are never made; queued `test_ai`
//!   mocks (`PluginStateStore::pop_dry_run_ai_mock`) are consumed deterministically.

use std::collections::HashSet;
use std::time::Instant;

use floatsuite_core::workspace::AiModelProfile;
use rquickjs::function::Opt;
use rquickjs::{Ctx, Function, Object, Result, Value};
use serde_json::{Value as JsonValue, json};

use crate::host_api::{
    ActiveInvocationContext, HookKind, PluginAiHostConfig, PluginStateStore, throw_err,
};
use crate::net_api::{AiStreamEvent, spawn_plugin_ai_http_post_stream};

const DEFAULT_AI_TIMEOUT_MS: u64 = 120_000;
const MAX_AI_TIMEOUT_MS: u64 = 600_000;
const MAX_INTERACTIVE_AI_TIMEOUT_MS: u64 = 30_000;

/// Extracts a safe `host[:port]` display label from `base_url` without exposing paths, query
/// parameters, or embedded credentials.
pub(crate) fn sanitize_base_url_host(base_url: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority)
        .to_owned()
}

/// Resolves the OpenAI-compatible Chat Completions endpoint URL from a configured `base_url`.
pub(crate) fn build_chat_completions_url(base_url: &str) -> std::result::Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("AI base_url 未配置，请先在 FloatSuite 设置中配置 AI 服务".to_owned());
    }
    let low = trimmed.to_ascii_lowercase();
    if !low.starts_with("http://") && !low.starts_with("https://") {
        return Err(format!(
            "AI base_url 必须以 http:// 或 https:// 开头: {trimmed}"
        ));
    }
    if low.ends_with("/chat/completions") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("{trimmed}/chat/completions"))
    }
}

fn effective_host_ai_config(state: &PluginStateStore) -> (PluginAiHostConfig, bool) {
    let cfg = state.ai_config();
    if state.is_dry_run() && !cfg.is_configured() {
        let synthetic = PluginAiHostConfig {
            base_url: "https://dry-run.local/v1".to_owned(),
            api_key: "dry-run-stub".to_owned(),
            model: "mock-model".to_owned(),
            reasoning_effort: String::new(),
            temperature: None,
            max_tokens: 4096,
            context_window: 128_000,
            max_tool_rounds: 16,
            models: vec![AiModelProfile {
                id: "mock-model".to_owned(),
                name: "Mock Model (Dry-Run)".to_owned(),
                context_window: 128_000,
                max_output_tokens: 4096,
                input_text: true,
                input_image: false,
                reasoning_enabled: true,
                reasoning_levels: AiModelProfile::default_reasoning_levels(),
            }],
            discovered_models: Vec::new(),
        };
        return (synthetic, true);
    }
    let configured = cfg.is_configured() || (state.is_dry_run() && state.has_dry_run_ai_mocks());
    (cfg, configured)
}

fn build_sanitized_models_json(cfg: &PluginAiHostConfig) -> Vec<JsonValue> {
    let default_id = cfg.model.trim();
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for prof in &cfg.models {
        let id = prof.id.trim();
        if id.is_empty() {
            continue;
        }
        let key = id.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let levels: Vec<String> = if prof.reasoning_enabled {
            if prof.reasoning_levels.is_empty() {
                vec!["low".to_owned(), "high".to_owned(), "max".to_owned()]
            } else {
                prof.reasoning_levels
                    .iter()
                    .map(|m| m.level.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            }
        } else {
            Vec::new()
        };
        out.push(json!({
            "id": id,
            "name": prof.display_name(),
            "isDefault": !default_id.is_empty() && id.eq_ignore_ascii_case(default_id),
            "source": "profile",
            "contextWindow": prof.context_window,
            "maxOutputTokens": prof.max_output_tokens,
            "inputText": prof.input_text,
            "inputImage": prof.input_image,
            "reasoningEnabled": prof.reasoning_enabled,
            "reasoningLevels": levels,
        }));
    }

    if !default_id.is_empty() && seen.insert(default_id.to_ascii_lowercase()) {
        let reasoning_enabled = !cfg.reasoning_effort.trim().is_empty()
            && !cfg.reasoning_effort.trim().eq_ignore_ascii_case("none");
        let levels: Vec<String> = if reasoning_enabled {
            vec!["low".to_owned(), "high".to_owned(), "max".to_owned()]
        } else {
            Vec::new()
        };
        out.push(json!({
            "id": default_id,
            "name": default_id,
            "isDefault": true,
            "source": "default",
            "contextWindow": cfg.context_window,
            "maxOutputTokens": cfg.max_tokens,
            "inputText": true,
            "inputImage": true,
            "reasoningEnabled": reasoning_enabled,
            "reasoningLevels": levels,
        }));
    }

    for discovered in &cfg.discovered_models {
        let id = discovered.trim();
        if id.is_empty() {
            continue;
        }
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        out.push(json!({
            "id": id,
            "name": id,
            "isDefault": !default_id.is_empty() && id.eq_ignore_ascii_case(default_id),
            "source": "discovered",
            "contextWindow": 0,
            "maxOutputTokens": 0,
            "inputText": true,
            "inputImage": true,
            "reasoningEnabled": false,
            "reasoningLevels": [],
        }));
    }

    out
}

fn build_sanitized_config_json(state: &PluginStateStore) -> JsonValue {
    let (cfg, configured) = effective_host_ai_config(state);
    let models = build_sanitized_models_json(&cfg);
    json!({
        "configured": configured,
        "baseUrlHost": sanitize_base_url_host(&cfg.base_url),
        "defaultModel": cfg.model.trim(),
        "defaultReasoning": cfg.reasoning_effort.trim(),
        "defaultTemperature": cfg.temperature,
        "defaultMaxTokens": cfg.max_tokens,
        "defaultContextWindow": cfg.context_window,
        "defaultMaxToolRounds": cfg.max_tool_rounds,
        "models": models,
    })
}

fn find_matching_profile<'a>(
    cfg: &'a PluginAiHostConfig,
    requested_model: &str,
) -> Option<&'a AiModelProfile> {
    let wanted = requested_model.trim();
    if wanted.is_empty() {
        return None;
    }
    cfg.models
        .iter()
        .find(|p| p.id.trim().eq_ignore_ascii_case(wanted))
        .or_else(|| {
            cfg.models
                .iter()
                .find(|p| !p.name.trim().is_empty() && p.name.trim().eq_ignore_ascii_case(wanted))
        })
}

#[derive(Debug, Default)]
struct ParsedAiCompletion {
    content: String,
    reasoning: String,
    tool_calls: Vec<ParsedToolCall>,
    finish_reason: String,
    model: String,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

#[derive(Debug, Clone, Default)]
struct ParsedToolCall {
    id: String,
    name: String,
    arguments: String,
}

fn extract_reasoning_text(val: &JsonValue) -> String {
    let mut out = String::new();
    for key in ["reasoning_content", "reasoning"] {
        if let Some(s) = val.get(key).and_then(JsonValue::as_str) {
            out.push_str(s);
        }
    }
    if let Some(details) = val.get("reasoning_details").and_then(JsonValue::as_array) {
        for item in details {
            if let Some(text) = item.get("text").and_then(JsonValue::as_str) {
                out.push_str(text);
            } else if let Some(summary) = item.get("summary").and_then(JsonValue::as_str) {
                out.push_str(summary);
            }
        }
    }
    out
}

fn extract_content_text(val: Option<&JsonValue>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = v.as_array() {
        let mut out = String::new();
        for part in arr {
            if let Some(text) = part.get("text").and_then(JsonValue::as_str) {
                out.push_str(text);
            } else if let Some(s) = part.as_str() {
                out.push_str(s);
            }
        }
        return out;
    }
    String::new()
}

fn apply_usage(out: &mut ParsedAiCompletion, usage: &JsonValue) {
    if let Some(p) = usage.get("prompt_tokens").and_then(JsonValue::as_u64) {
        out.prompt_tokens = p;
    }
    if let Some(c) = usage.get("completion_tokens").and_then(JsonValue::as_u64) {
        out.completion_tokens = c;
    }
    if let Some(t) = usage.get("total_tokens").and_then(JsonValue::as_u64) {
        out.total_tokens = t;
    }
    if out.total_tokens == 0 && (out.prompt_tokens > 0 || out.completion_tokens > 0) {
        out.total_tokens = out.prompt_tokens.saturating_add(out.completion_tokens);
    }
}

/// Parses either a Server-Sent Events (`text/event-stream`) chat completions stream or a standard
/// non-streaming JSON chat completions response.
fn parse_openai_chat_response(
    content_type: &str,
    body: &str,
    fallback_model: &str,
) -> std::result::Result<ParsedAiCompletion, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("AI 服务返回空响应".to_owned());
    }
    let looks_sse = content_type.to_ascii_lowercase().contains("text/event-stream")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("event:")
        || trimmed.starts_with(": ");

    if !looks_sse
        && let Ok(doc) = serde_json::from_str::<JsonValue>(trimmed)
    {
        return parse_non_streaming_json(&doc, fallback_model);
    }

    let mut out = ParsedAiCompletion {
        model: fallback_model.to_owned(),
        ..Default::default()
    };
    let mut tool_acc: Vec<ParsedToolCall> = Vec::new();
    let mut parsed_any_chunk = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(':') || line.starts_with("event:") {
            continue;
        }
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<JsonValue>(data) else {
            continue;
        };
        parsed_any_chunk = true;
        if let Some(err) = chunk.get("error") {
            let msg = err
                .get("message")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| err.to_string());
            return Err(format!("AI 流式返回错误: {msg}"));
        }
        if let Some(m) = chunk.get("model").and_then(JsonValue::as_str)
            && !m.trim().is_empty()
        {
            out.model = m.trim().to_owned();
        }
        if let Some(u) = chunk.get("usage")
            && u.is_object()
        {
            apply_usage(&mut out, u);
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(JsonValue::as_array)
            .and_then(|arr| arr.first())
        else {
            continue;
        };
        if let Some(fr) = choice.get("finish_reason").and_then(JsonValue::as_str)
            && !fr.is_empty()
        {
            out.finish_reason = fr.to_owned();
        }
        let delta = choice.get("delta").or_else(|| choice.get("message"));
        if let Some(d) = delta {
            let text = extract_content_text(d.get("content"));
            if !text.is_empty() {
                out.content.push_str(&text);
            }
            let r = extract_reasoning_text(d);
            if !r.is_empty() {
                out.reasoning.push_str(&r);
            }
            if let Some(tcs) = d.get("tool_calls").and_then(JsonValue::as_array) {
                for (pos, tc) in tcs.iter().enumerate() {
                    let idx = tc
                        .get("index")
                        .and_then(JsonValue::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(pos);
                    if idx >= tool_acc.len() {
                        tool_acc.resize_with(idx + 1, ParsedToolCall::default);
                    }
                    let slot = &mut tool_acc[idx];
                    if let Some(id) = tc.get("id").and_then(JsonValue::as_str)
                        && !id.is_empty()
                    {
                        slot.id = id.to_owned();
                    }
                    if let Some(func) = tc.get("function") {
                        if let Some(name) = func.get("name").and_then(JsonValue::as_str)
                            && !name.is_empty()
                        {
                            slot.name.push_str(name);
                        }
                        if let Some(args) = func.get("arguments").and_then(JsonValue::as_str) {
                            slot.arguments.push_str(args);
                        }
                    }
                }
            }
        }
    }

    if !parsed_any_chunk {
        if let Ok(doc) = serde_json::from_str::<JsonValue>(trimmed) {
            return parse_non_streaming_json(&doc, fallback_model);
        }
        return Err(format!(
            "无法解析 AI 响应: {}",
            trimmed.chars().take(240).collect::<String>()
        ));
    }

    for (i, tc) in tool_acc.into_iter().enumerate() {
        if tc.name.is_empty() && tc.arguments.is_empty() {
            continue;
        }
        let id = if tc.id.is_empty() {
            format!("call_{}", i + 1)
        } else {
            tc.id
        };
        out.tool_calls.push(ParsedToolCall {
            id,
            name: tc.name,
            arguments: tc.arguments,
        });
    }
    if out.finish_reason.is_empty() {
        out.finish_reason = if out.tool_calls.is_empty() {
            "stop".to_owned()
        } else {
            "tool_calls".to_owned()
        };
    }
    Ok(out)
}

fn parse_non_streaming_json(
    doc: &JsonValue,
    fallback_model: &str,
) -> std::result::Result<ParsedAiCompletion, String> {
    if let Some(err) = doc.get("error") {
        let msg = err
            .get("message")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err.to_string());
        return Err(format!("AI 服务返回错误: {msg}"));
    }
    let mut out = ParsedAiCompletion {
        model: doc
            .get("model")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback_model)
            .to_owned(),
        ..Default::default()
    };
    if let Some(u) = doc.get("usage")
        && u.is_object()
    {
        apply_usage(&mut out, u);
    }
    let Some(choice) = doc
        .get("choices")
        .and_then(JsonValue::as_array)
        .and_then(|arr| arr.first())
    else {
        return Err("AI 响应缺少 choices 字段".to_owned());
    };
    out.finish_reason = choice
        .get("finish_reason")
        .and_then(JsonValue::as_str)
        .unwrap_or("stop")
        .to_owned();
    if let Some(msg) = choice.get("message") {
        out.content = extract_content_text(msg.get("content"));
        out.reasoning = extract_reasoning_text(msg);
        if let Some(tcs) = msg.get("tool_calls").and_then(JsonValue::as_array) {
            for (i, tc) in tcs.iter().enumerate() {
                let id = tc
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("call_{}", i + 1));
                let name = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned();
                let arguments = match tc.get("function").and_then(|f| f.get("arguments")) {
                    Some(JsonValue::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => "{}".to_owned(),
                };
                if !name.is_empty() {
                    out.tool_calls.push(ParsedToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
            }
        }
    }
    Ok(out)
}

fn completion_to_json_value(
    comp: ParsedAiCompletion,
    elapsed_ms: u64,
) -> JsonValue {
    let tool_calls: Vec<JsonValue> = comp
        .tool_calls
        .into_iter()
        .map(|tc| {
            let parsed_args = serde_json::from_str::<JsonValue>(&tc.arguments)
                .unwrap_or_else(|_| JsonValue::Object(serde_json::Map::new()));
            json!({
                "id": tc.id,
                "name": tc.name,
                "arguments": tc.arguments,
                "parsedArgs": parsed_args,
            })
        })
        .collect();
    json!({
        "ok": true,
        "content": comp.content,
        "reasoning": comp.reasoning,
        "toolCalls": tool_calls,
        "finishReason": comp.finish_reason,
        "model": comp.model,
        "usage": {
            "promptTokens": comp.prompt_tokens,
            "completionTokens": comp.completion_tokens,
            "totalTokens": comp.total_tokens,
        },
        "elapsedMs": elapsed_ms,
        "error": JsonValue::Null,
    })
}

fn error_result_json(model: &str, elapsed_ms: u64, err: String) -> JsonValue {
    json!({
        "ok": false,
        "content": "",
        "reasoning": "",
        "toolCalls": [],
        "finishReason": "error",
        "model": model,
        "usage": {
            "promptTokens": 0,
            "completionTokens": 0,
            "totalTokens": 0,
        },
        "elapsedMs": elapsed_ms,
        "error": err,
    })
}

fn extract_http_error_message(status: u16, body: &str) -> String {
    if let Ok(doc) = serde_json::from_str::<JsonValue>(body.trim())
        && let Some(msg) = doc
            .get("error")
            .and_then(|e| e.get("message").and_then(JsonValue::as_str).or_else(|| e.as_str()))
            .or_else(|| doc.get("message").and_then(JsonValue::as_str))
    {
        return format!("HTTP {status}: {msg}");
    }
    let snippet: String = body.trim().chars().take(320).collect();
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {snippet}")
    }
}

fn combined_messages_text(messages: &[JsonValue]) -> String {
    let mut out = String::new();
    for msg in messages {
        let content = extract_content_text(msg.get("content"));
        if !content.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&content);
        }
    }
    out
}

fn normalize_response_format(val: Option<&JsonValue>) -> Option<JsonValue> {
    let v = val?;
    if v.is_null() {
        return None;
    }
    if let Some(s) = v.as_str() {
        let low = s.trim().to_ascii_lowercase();
        if low == "json" || low == "json_object" {
            return Some(json!({ "type": "json_object" }));
        }
        return None;
    }
    if v.is_object() {
        return Some(v.clone());
    }
    None
}

#[derive(Default)]
struct CompatFlags {
    use_max_completion_tokens: bool,
    include_stream_usage: bool,
    send_reasoning: bool,
    send_response_format: bool,
    send_temperature: bool,
}

/// Incremental UTF-8-safe SSE line splitter that yields complete lines without corrupting
/// multi-byte UTF-8 sequences split across TCP chunks.
#[derive(Default)]
struct IncrementalSseDecoder {
    pending: Vec<u8>,
}

impl IncrementalSseDecoder {
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let mut lines = Vec::new();
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.pending.drain(..=pos).collect();
            let s = String::from_utf8_lossy(&line_bytes).into_owned();
            lines.push(s);
        }
        lines
    }

    fn finish(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let rest = std::mem::take(&mut self.pending);
        Some(String::from_utf8_lossy(&rest).into_owned())
    }
}

fn invoke_js_delta<'js>(
    ctx: &Ctx<'js>,
    on_delta: Option<&Function<'js>>,
    kind: &str,
    delta: &str,
    content: &str,
    reasoning: &str,
    model: &str,
) {
    let Some(cb) = on_delta else {
        return;
    };
    if delta.is_empty() {
        return;
    }
    let payload = json!({
        "type": kind,
        "delta": delta,
        "content": content,
        "reasoning": reasoning,
        "model": model,
    });
    if let Ok(text) = serde_json::to_string(&payload)
        && let Ok(js_val) = ctx.json_parse(text)
    {
        let _ = cb.call::<_, Value<'js>>((js_val,));
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_sse_line<'js>(
    ctx: &Ctx<'js>,
    raw_line: &str,
    out: &mut ParsedAiCompletion,
    tool_acc: &mut Vec<ParsedToolCall>,
    parsed_any_chunk: &mut bool,
    on_delta: Option<&Function<'js>>,
) -> std::result::Result<(), String> {
    let line = raw_line.trim();
    if line.is_empty() || line.starts_with(':') || line.starts_with("event:") {
        return Ok(());
    }
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(());
    };
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(());
    }
    let Ok(chunk) = serde_json::from_str::<JsonValue>(data) else {
        return Ok(());
    };
    *parsed_any_chunk = true;
    if let Some(err) = chunk.get("error") {
        let msg = err
            .get("message")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err.to_string());
        return Err(format!("AI 流式返回错误: {msg}"));
    }
    if let Some(m) = chunk.get("model").and_then(JsonValue::as_str)
        && !m.trim().is_empty()
    {
        out.model = m.trim().to_owned();
    }
    if let Some(u) = chunk.get("usage")
        && u.is_object()
    {
        apply_usage(out, u);
    }
    let Some(choice) = chunk
        .get("choices")
        .and_then(JsonValue::as_array)
        .and_then(|arr| arr.first())
    else {
        return Ok(());
    };
    if let Some(fr) = choice.get("finish_reason").and_then(JsonValue::as_str)
        && !fr.is_empty()
    {
        out.finish_reason = fr.to_owned();
    }
    let delta = choice.get("delta").or_else(|| choice.get("message"));
    if let Some(d) = delta {
        let r = extract_reasoning_text(d);
        if !r.is_empty() {
            out.reasoning.push_str(&r);
            invoke_js_delta(
                ctx,
                on_delta,
                "reasoning",
                &r,
                &out.content,
                &out.reasoning,
                &out.model,
            );
        }
        let text = extract_content_text(d.get("content"));
        if !text.is_empty() {
            out.content.push_str(&text);
            invoke_js_delta(
                ctx,
                on_delta,
                "content",
                &text,
                &out.content,
                &out.reasoning,
                &out.model,
            );
        }
        if let Some(tcs) = d.get("tool_calls").and_then(JsonValue::as_array) {
            for (pos, tc) in tcs.iter().enumerate() {
                let idx = tc
                    .get("index")
                    .and_then(JsonValue::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(pos);
                if idx >= tool_acc.len() {
                    tool_acc.resize_with(idx + 1, ParsedToolCall::default);
                }
                let slot = &mut tool_acc[idx];
                if let Some(id) = tc.get("id").and_then(JsonValue::as_str)
                    && !id.is_empty()
                {
                    slot.id = id.to_owned();
                }
                if let Some(func) = tc.get("function") {
                    if let Some(name) = func.get("name").and_then(JsonValue::as_str)
                        && !name.is_empty()
                    {
                        slot.name.push_str(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(JsonValue::as_str) {
                        slot.arguments.push_str(args);
                    }
                }
            }
        }
    }
    Ok(())
}

fn finalize_streamed_completion(
    mut out: ParsedAiCompletion,
    tool_acc: Vec<ParsedToolCall>,
) -> ParsedAiCompletion {
    for (i, tc) in tool_acc.into_iter().enumerate() {
        if tc.name.is_empty() && tc.arguments.is_empty() {
            continue;
        }
        let id = if tc.id.is_empty() {
            format!("call_{}", i + 1)
        } else {
            tc.id
        };
        out.tool_calls.push(ParsedToolCall {
            id,
            name: tc.name,
            arguments: tc.arguments,
        });
    }
    if out.finish_reason.is_empty() {
        out.finish_reason = if out.tool_calls.is_empty() {
            "stop".to_owned()
        } else {
            "tool_calls".to_owned()
        };
    }
    out
}

fn execute_ai_chat_raw<'js>(
    ctx: &Ctx<'js>,
    opts: &JsonValue,
    on_delta: Option<&Function<'js>>,
    inv: &ActiveInvocationContext,
    state: &PluginStateStore,
) -> std::result::Result<JsonValue, String> {
    let hook = inv.hook_kind();
    match hook {
        HookKind::Render => {
            return Err(
                "floatsuite.ai.chat/json/agent cannot be called inside render(); use floatsuite.task.spawn()".to_owned(),
            );
        }
        HookKind::Search => {
            return Err(
                "floatsuite.ai.chat/json/agent cannot be called inside onSearch()".to_owned(),
            );
        }
        HookKind::Load => {
            return Err(
                "floatsuite.ai.chat/json/agent cannot be called during plugin load; call inside onTask()".to_owned(),
            );
        }
        HookKind::Request | HookKind::Response | HookKind::WsMessage => {
            return Err(
                "floatsuite.ai.chat/json/agent cannot be called inside onRequest/onResponse (would stall proxy forwarding); use floatsuite.task.spawn()".to_owned(),
            );
        }
        HookKind::Task | HookKind::Event | HookKind::Action | HookKind::Lifecycle => {}
    }

    let started = Instant::now();
    let throw_on_error = opts
        .get("throwOnError")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let messages = opts
        .get("messages")
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        return Err("floatsuite.ai.chat requires non-empty messages or prompt".to_owned());
    }

    let (cfg, configured) = effective_host_ai_config(state);
    let requested_model = opts
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.model.trim());
    let matched_profile = find_matching_profile(&cfg, requested_model);
    let wire_model = matched_profile
        .map(|p| p.id.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| (!requested_model.is_empty()).then_some(requested_model))
        .unwrap_or("gpt-4.1-mini")
        .to_owned();

    if state.is_dry_run() {
        let combined = combined_messages_text(&messages);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if let Some(mock) = state.pop_dry_run_ai_mock(&wire_model, &combined) {
            if let Some(err) = mock.error {
                if throw_on_error {
                    return Err(err);
                }
                return Ok(error_result_json(&wire_model, elapsed_ms, err));
            }
            let tool_calls = mock
                .tool_calls
                .into_iter()
                .enumerate()
                .map(|(i, tc)| ParsedToolCall {
                    id: tc.id.unwrap_or_else(|| format!("mock_call_{}", i + 1)),
                    name: tc.name,
                    arguments: match tc.arguments {
                        JsonValue::String(s) => s,
                        other => other.to_string(),
                    },
                })
                .collect::<Vec<_>>();
            let finish_reason = if tool_calls.is_empty() {
                "stop".to_owned()
            } else {
                "tool_calls".to_owned()
            };
            let comp = ParsedAiCompletion {
                content: mock.content.unwrap_or_default(),
                reasoning: mock.reasoning.unwrap_or_default(),
                tool_calls,
                finish_reason,
                model: mock.model.unwrap_or(wire_model),
                prompt_tokens: 64,
                completion_tokens: 32,
                total_tokens: 96,
            };
            if !comp.reasoning.is_empty() {
                invoke_js_delta(
                    ctx,
                    on_delta,
                    "reasoning",
                    &comp.reasoning,
                    "",
                    &comp.reasoning,
                    &comp.model,
                );
            }
            if !comp.content.is_empty() {
                invoke_js_delta(
                    ctx,
                    on_delta,
                    "content",
                    &comp.content,
                    &comp.content,
                    &comp.reasoning,
                    &comp.model,
                );
            }
            return Ok(completion_to_json_value(comp, elapsed_ms));
        }
        let default_content = if normalize_response_format(opts.get("responseFormat")).is_some() {
            "{}".to_owned()
        } else {
            "[dry-run] AI response stub".to_owned()
        };
        let comp = ParsedAiCompletion {
            content: default_content,
            reasoning: String::new(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_owned(),
            model: wire_model,
            prompt_tokens: 16,
            completion_tokens: 8,
            total_tokens: 24,
        };
        if !comp.content.is_empty() {
            invoke_js_delta(
                ctx,
                on_delta,
                "content",
                &comp.content,
                &comp.content,
                "",
                &comp.model,
            );
        }
        return Ok(completion_to_json_value(comp, elapsed_ms));
    }

    if !configured {
        let err = "FloatSuite 尚未配置 AI 服务（请先在「设置 -> AI」填写 Base URL 与 API Key）"
            .to_owned();
        if throw_on_error {
            return Err(err);
        }
        return Ok(error_result_json(
            &wire_model,
            started.elapsed().as_millis() as u64,
            err,
        ));
    }

    let endpoint_url = match build_chat_completions_url(&cfg.base_url) {
        Ok(u) => u,
        Err(err) => {
            if throw_on_error {
                return Err(err);
            }
            return Ok(error_result_json(
                &wire_model,
                started.elapsed().as_millis() as u64,
                err,
            ));
        }
    };

    let api_key = cfg.api_key.trim();
    if api_key.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        let err = "AI API Key 包含非法控制字符".to_owned();
        if throw_on_error {
            return Err(err);
        }
        return Ok(error_result_json(
            &wire_model,
            started.elapsed().as_millis() as u64,
            err,
        ));
    }

    let requested_timeout = opts
        .get("timeoutMs")
        .and_then(JsonValue::as_u64)
        .unwrap_or(DEFAULT_AI_TIMEOUT_MS)
        .clamp(1_000, MAX_AI_TIMEOUT_MS);
    let capped_timeout = if matches!(hook, HookKind::Event | HookKind::Action) {
        requested_timeout.min(MAX_INTERACTIVE_AI_TIMEOUT_MS)
    } else {
        requested_timeout
    };
    let (effective_timeout, _clamped, _hk) = inv.remaining_timeout_detailed(capped_timeout)?;

    let max_tokens = opts
        .get("maxTokens")
        .and_then(JsonValue::as_u64)
        .filter(|&v| v > 0)
        .or_else(|| {
            matched_profile
                .filter(|p| p.max_output_tokens > 0)
                .map(|p| p.max_output_tokens)
        })
        .or_else(|| (cfg.max_tokens > 0).then_some(cfg.max_tokens))
        .unwrap_or(0);

    let temperature = opts
        .get("temperature")
        .and_then(JsonValue::as_f64)
        .filter(|v| v.is_finite() && (0.0..=2.0).contains(v))
        .or(cfg.temperature);

    let requested_reasoning = match opts.get("reasoning").and_then(JsonValue::as_str) {
        Some(explicit) => {
            let t = explicit.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("off") {
                None
            } else {
                Some(t.to_owned())
            }
        }
        None => {
            let t = cfg.reasoning_effort.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(t.to_owned())
            }
        }
    };
    let resolved_reasoning = match (requested_reasoning, matched_profile) {
        (Some(lvl), Some(prof)) => prof.resolve_reasoning_api_value(&lvl),
        (Some(lvl), None) => Some(lvl),
        (None, _) => None,
    };

    let response_format = normalize_response_format(opts.get("responseFormat"));
    let tools = opts
        .get("tools")
        .and_then(JsonValue::as_array)
        .filter(|a| !a.is_empty())
        .cloned();
    let tool_choice = opts.get("toolChoice").filter(|v| !v.is_null()).cloned();

    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "text/event-stream, application/json".to_owned()),
    ];
    if !api_key.is_empty() {
        headers.push(("Authorization".to_owned(), format!("Bearer {api_key}")));
    }

    let mut compat = CompatFlags {
        use_max_completion_tokens: false,
        include_stream_usage: true,
        send_reasoning: resolved_reasoning.is_some(),
        send_response_format: response_format.is_some(),
        send_temperature: temperature.is_some(),
    };

    let cancel = inv.cancel_flag();
    let deadline = Instant::now() + effective_timeout;

    for attempt in 0..4 {
        let now = Instant::now();
        if now >= deadline {
            let err = format!("AI 请求超时 ({}ms)", effective_timeout.as_millis());
            if throw_on_error {
                return Err(err);
            }
            return Ok(error_result_json(
                &wire_model,
                started.elapsed().as_millis() as u64,
                err,
            ));
        }
        let rem = deadline.saturating_duration_since(now);

        let mut payload = json!({
            "model": wire_model,
            "messages": messages,
            "stream": true,
        });
        if compat.include_stream_usage {
            payload["stream_options"] = json!({ "include_usage": true });
        }
        if max_tokens > 0 {
            let key = if compat.use_max_completion_tokens {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            payload[key] = json!(max_tokens);
        }
        if compat.send_temperature
            && let Some(t) = temperature
        {
            payload["temperature"] = json!(t);
        }
        if compat.send_reasoning
            && let Some(ref effort) = resolved_reasoning
        {
            payload["reasoning_effort"] = json!(effort);
        }
        if compat.send_response_format
            && let Some(ref rf) = response_format
        {
            payload["response_format"] = rf.clone();
        }
        if let Some(ref tool_arr) = tools {
            payload["tools"] = JsonValue::Array(tool_arr.clone());
            if let Some(ref tc) = tool_choice {
                payload["tool_choice"] = tc.clone();
            } else {
                payload["tool_choice"] = json!("auto");
            }
        }

        let body_bytes = serde_json::to_vec(&payload)
            .map_err(|e| format!("序列化 AI 请求失败: {e}"))?;

        let rx = spawn_plugin_ai_http_post_stream(
            endpoint_url.clone(),
            headers.clone(),
            body_bytes,
            rem,
            cancel.clone(),
            state.clone(),
        );

        let mut status: Option<u16> = None;
        let mut content_type = String::new();
        let mut raw_body = Vec::new();
        let mut sse_decoder = IncrementalSseDecoder::default();
        let mut streamed_out = ParsedAiCompletion {
            model: wire_model.clone(),
            ..Default::default()
        };
        let mut tool_acc: Vec<ParsedToolCall> = Vec::new();
        let mut parsed_any_sse = false;
        let mut stream_err: Option<String> = None;

        while let Ok(ev) = rx.recv() {
            match ev {
                AiStreamEvent::Head {
                    status: st_code,
                    content_type: ct,
                } => {
                    status = Some(st_code);
                    content_type = ct;
                }
                AiStreamEvent::BodyChunk(bytes) => {
                    raw_body.extend_from_slice(&bytes);
                    if status.is_some_and(|s| (200..300).contains(&s)) {
                        for line in sse_decoder.push(&bytes) {
                            if let Err(e) = apply_sse_line(
                                ctx,
                                &line,
                                &mut streamed_out,
                                &mut tool_acc,
                                &mut parsed_any_sse,
                                on_delta,
                            ) {
                                stream_err = Some(e);
                                break;
                            }
                        }
                        if stream_err.is_some() {
                            break;
                        }
                    }
                }
                AiStreamEvent::Done => break,
                AiStreamEvent::Error(e) => {
                    stream_err = Some(e);
                    break;
                }
            }
        }

        if let Some(err) = stream_err {
            if throw_on_error {
                return Err(err);
            }
            return Ok(error_result_json(
                &wire_model,
                started.elapsed().as_millis() as u64,
                err,
            ));
        }

        let resp_status = status.unwrap_or(0);
        if (200..300).contains(&resp_status) {
            if let Some(tail) = sse_decoder.finish()
                && let Err(err) = apply_sse_line(
                    ctx,
                    &tail,
                    &mut streamed_out,
                    &mut tool_acc,
                    &mut parsed_any_sse,
                    on_delta,
                )
            {
                if throw_on_error {
                    return Err(err);
                }
                return Ok(error_result_json(
                    &wire_model,
                    started.elapsed().as_millis() as u64,
                    err,
                ));
            }
            if parsed_any_sse {
                let comp = finalize_streamed_completion(streamed_out, tool_acc);
                return Ok(completion_to_json_value(
                    comp,
                    started.elapsed().as_millis() as u64,
                ));
            }
            let body_text = String::from_utf8_lossy(&raw_body);
            return match parse_openai_chat_response(&content_type, &body_text, &wire_model) {
                Ok(comp) => {
                    if !comp.reasoning.is_empty() {
                        invoke_js_delta(
                            ctx,
                            on_delta,
                            "reasoning",
                            &comp.reasoning,
                            "",
                            &comp.reasoning,
                            &comp.model,
                        );
                    }
                    if !comp.content.is_empty() {
                        invoke_js_delta(
                            ctx,
                            on_delta,
                            "content",
                            &comp.content,
                            &comp.content,
                            &comp.reasoning,
                            &comp.model,
                        );
                    }
                    Ok(completion_to_json_value(
                        comp,
                        started.elapsed().as_millis() as u64,
                    ))
                }
                Err(err) => {
                    if throw_on_error {
                        Err(err)
                    } else {
                        Ok(error_result_json(
                            &wire_model,
                            started.elapsed().as_millis() as u64,
                            err,
                        ))
                    }
                }
            };
        }

        let resp_body_text = String::from_utf8_lossy(&raw_body);
        // Compatibility retries for OpenAI-compatible gateways that reject optional fields on 400.
        if resp_status == 400 && attempt < 3 {
            let low = resp_body_text.to_ascii_lowercase();
            let mut adjusted = false;
            if !compat.use_max_completion_tokens
                && max_tokens > 0
                && low.contains("max_completion_tokens")
            {
                compat.use_max_completion_tokens = true;
                adjusted = true;
            }
            if compat.include_stream_usage && low.contains("stream_options") {
                compat.include_stream_usage = false;
                adjusted = true;
            }
            if compat.send_reasoning && low.contains("reasoning_effort") {
                compat.send_reasoning = false;
                adjusted = true;
            }
            if compat.send_response_format && low.contains("response_format") {
                compat.send_response_format = false;
                adjusted = true;
            }
            if compat.send_temperature && low.contains("temperature") {
                compat.send_temperature = false;
                adjusted = true;
            }
            if adjusted {
                continue;
            }
        }

        let err = extract_http_error_message(resp_status, &resp_body_text);
        if throw_on_error {
            return Err(err);
        }
        return Ok(error_result_json(
            &wire_model,
            started.elapsed().as_millis() as u64,
            err,
        ));
    }

    let err = "AI 请求在多次兼容性重试后仍失败".to_owned();
    if throw_on_error {
        Err(err)
    } else {
        Ok(error_result_json(
            &wire_model,
            started.elapsed().as_millis() as u64,
            err,
        ))
    }
}

/// Installs the Rust-native `floatsuite.ai` (and `fs.ai`) namespace onto `api_obj`.
pub(crate) fn install_ai_api<'js>(
    ctx: &Ctx<'js>,
    api_obj: &Object<'js>,
    active_plugin: ActiveInvocationContext,
    state_store: PluginStateStore,
) -> Result<()> {
    let ai_obj = Object::new(ctx.clone())?;

    {
        let st = state_store.clone();
        ai_obj.set(
            "isConfigured",
            Function::new(ctx.clone(), move || -> Result<bool> {
                let (_, configured) = effective_host_ai_config(&st);
                Ok(configured)
            })?,
        )?;
    }

    {
        let st = state_store.clone();
        ai_obj.set(
            "config",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                let text = serde_json::to_string(&build_sanitized_config_json(&st))
                    .map_err(|e| throw_err(&ctx, e.to_string()))?;
                ctx.json_parse(text)
            })?,
        )?;
    }

    {
        let st = state_store.clone();
        ai_obj.set(
            "listModels",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>> {
                let (cfg, _) = effective_host_ai_config(&st);
                let text = serde_json::to_string(&build_sanitized_models_json(&cfg))
                    .map_err(|e| throw_err(&ctx, e.to_string()))?;
                ctx.json_parse(text)
            })?,
        )?;
    }

    {
        let inv = active_plugin.clone();
        ai_obj.set(
            "_isCancelled",
            Function::new(ctx.clone(), move || -> Result<bool> {
                Ok(inv.is_cancelled())
            })?,
        )?;
    }

    {
        let inv = active_plugin;
        let st = state_store;
        ai_obj.set(
            "_chatRaw",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      opts_val: Opt<Value<'js>>,
                      on_delta_val: Opt<Value<'js>>|
                      -> Result<Value<'js>> {
                    let opts_json = match opts_val.0 {
                        Some(v) if !v.is_undefined() && !v.is_null() => {
                            let s = ctx
                                .json_stringify(v)?
                                .and_then(|js| js.to_string().ok())
                                .ok_or_else(|| throw_err(&ctx, "AI options 无法序列化为 JSON"))?;
                            serde_json::from_str::<JsonValue>(&s)
                                .map_err(|e| throw_err(&ctx, format!("AI options 解析失败: {e}")))?
                        }
                        _ => JsonValue::Object(serde_json::Map::new()),
                    };
                    let on_delta_fn = on_delta_val.0.and_then(|v| v.into_function());
                    let out =
                        execute_ai_chat_raw(&ctx, &opts_json, on_delta_fn.as_ref(), &inv, &st)
                            .map_err(|e| throw_err(&ctx, e))?;
                    let text = serde_json::to_string(&out)
                        .map_err(|e| throw_err(&ctx, e.to_string()))?;
                    ctx.json_parse(text)
                },
            )?,
        )?;
    }

    api_obj.set("ai", ai_obj)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use crate::host_api::{PluginHostMode, install_host_api};
    use crate::runtime::LogSink;
    use floatsuite_core::workspace::AiReasoningTierMapping;
    use rquickjs::{Context, Runtime};

    fn run_js_with_state<T: for<'js> rquickjs::FromJs<'js>>(
        state: PluginStateStore,
        hook: HookKind,
        timeout_ms: u64,
        script: &str,
    ) -> std::result::Result<T, String> {
        let rt = Runtime::new().expect("rt");
        let ctx = Context::full(&rt).expect("ctx");
        let inv = ActiveInvocationContext::default();
        inv.begin("ai-test", hook, timeout_ms, None);
        let log_sink: LogSink = Arc::new(|_, _, _| {});
        ctx.with(|c| {
            install_host_api(&c, inv.clone(), log_sink, state).expect("install");
            let res: rquickjs::Result<T> = c.eval(script);
            res.map_err(|e| {
                let exc = c.catch();
                if let Some(obj) = exc.as_object()
                    && let Ok(msg) = obj.get::<_, String>("message")
                {
                    return msg;
                }
                e.to_string()
            })
        })
    }

    fn spawn_http_mock_server(
        responses: Vec<(u16, &'static str, String)>,
    ) -> (String, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ai server");
        let addr = listener.local_addr().expect("local_addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hits_bg = Arc::clone(&hits);
        let bodies_bg = Arc::clone(&bodies);
        thread::spawn(move || {
            for (status, ctype, resp_body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len: usize = 0;
                let mut header_end = None;
                loop {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                let req_str = String::from_utf8_lossy(&buf).into_owned();
                bodies_bg.lock().unwrap().push(req_str);
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let status_text = if status == 200 { "OK" } else { "Bad Request" };
                let wire = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(wire.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/v1"), hits, bodies)
    }

    #[test]
    fn ai_config_never_leaks_api_key_and_exposes_profiles_and_options() {
        let state = PluginStateStore::new();
        state.set_ai_config(PluginAiHostConfig {
            base_url: "https://user:pass@api.example.com/v1?token=secret".to_owned(),
            api_key: "sk-super-secret-do-not-leak".to_owned(),
            model: "deepseek-chat".to_owned(),
            reasoning_effort: "high".to_owned(),
            temperature: Some(0.3),
            max_tokens: 4096,
            context_window: 128_000,
            max_tool_rounds: 16,
            models: vec![AiModelProfile {
                id: "deepseek-chat".to_owned(),
                name: "DeepSeek Chat".to_owned(),
                context_window: 128_000,
                max_output_tokens: 8192,
                input_text: true,
                input_image: false,
                reasoning_enabled: true,
                reasoning_levels: vec![
                    AiReasoningTierMapping {
                        level: "low".to_owned(),
                        api_value: "low".to_owned(),
                    },
                    AiReasoningTierMapping {
                        level: "high".to_owned(),
                        api_value: "xhigh".to_owned(),
                    },
                ],
            }],
            discovered_models: vec!["deepseek-chat".to_owned(), "gpt-4.1-mini".to_owned()],
        });

        let out: String = run_js_with_state(
            state,
            HookKind::Render,
            5_000,
            r#"
            const cfg = floatsuite.ai.config();
            const opts = floatsuite.ai.modelOptions();
            const rOpts = floatsuite.ai.reasoningOptions("deepseek-chat");
            JSON.stringify({ configured: floatsuite.ai.isConfigured(), cfg, opts, rOpts });
            "#,
        )
        .expect("ai.config must work inside render()");

        assert!(
            !out.contains("sk-super-secret") && !out.contains("token=secret") && !out.contains("user:pass"),
            "must never leak api_key or URL credentials: {out}"
        );
        let v: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(v["configured"], true);
        assert_eq!(v["cfg"]["baseUrlHost"], "api.example.com");
        assert_eq!(v["cfg"]["defaultModel"], "deepseek-chat");
        assert_eq!(v["cfg"]["models"].as_array().unwrap().len(), 2);
        assert_eq!(v["opts"].as_array().unwrap().len(), 3); // default + 2 models
        assert!(v["rOpts"].as_array().unwrap().iter().any(|o| o["value"] == "high"));
    }

    #[test]
    fn ai_chat_blocks_fast_and_render_hooks() {
        let state = PluginStateStore::new();
        state.set_mode(PluginHostMode::DryRun);
        for hook in [HookKind::Render, HookKind::Request, HookKind::Response, HookKind::Search] {
            let err = run_js_with_state::<String>(
                state.clone(),
                hook,
                5_000,
                r#"floatsuite.ai.chat({ prompt: "hi" }).content"#,
            )
            .expect_err("must reject ai.chat in fast/render hooks");
            assert!(err.contains("cannot be called"), "unexpected error for {hook:?}: {err}");
        }
    }

    #[test]
    fn ai_chat_sse_compat_retry_json_and_agent_tool_loop_end_to_end() {
        let sse_step1 = concat!(
            "data: {\"id\":\"1\",\"model\":\"deepseek-r1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"先拉取入口 JS\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"1\",\"model\":\"deepseek-r1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_js_1\",\"type\":\"function\",\"function\":{\"name\":\"fetch_js\",\"arguments\":\"{\\\"url\\\":\\\"https://app.test\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"1\",\"model\":\"deepseek-r1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"/bundle.js\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"id\":\"1\",\"model\":\"deepseek-r1\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":40,\"total_tokens\":140}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_owned();
        let json_step2 = json!({
            "id": "2",
            "model": "deepseek-r1",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "```json\n{\"endpoints\":[{\"method\":\"POST\",\"path\":\"/api/v2/users/export\",\"auth\":\"Bearer\"}]}\n```"
                },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 180, "completion_tokens": 50, "total_tokens": 230 }
        })
        .to_string();

        // First request returns 400 demanding max_completion_tokens; client must retry automatically!
        let (base_url, hits, req_bodies) = spawn_http_mock_server(vec![
            (
                400,
                "application/json",
                r#"{"error":{"message":"Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead."}}"#.to_owned(),
            ),
            (200, "text/event-stream", sse_step1),
            (200, "application/json", json_step2),
        ]);

        let state = PluginStateStore::new();
        state.set_ai_config(PluginAiHostConfig {
            base_url,
            api_key: "sk-live-secret".to_owned(),
            model: "deepseek-r1".to_owned(),
            reasoning_effort: "high".to_owned(),
            temperature: Some(0.1),
            max_tokens: 2048,
            context_window: 128_000,
            max_tool_rounds: 8,
            models: vec![AiModelProfile {
                id: "deepseek-r1".to_owned(),
                name: "DeepSeek R1".to_owned(),
                context_window: 128_000,
                max_output_tokens: 4096,
                input_text: true,
                input_image: false,
                reasoning_enabled: true,
                reasoning_levels: vec![AiReasoningTierMapping {
                    level: "high".to_owned(),
                    api_value: "reasoning_high_custom".to_owned(),
                }],
            }],
            discovered_models: Vec::new(),
        });

        let out: String = run_js_with_state(
            state,
            HookKind::Task,
            15_000,
            r#"
            const stepsSeen = [];
            const res = floatsuite.ai.agent({
              model: "DeepSeek R1",
              reasoning: "high",
              system: "你是 JS API 测绘专家",
              prompt: "测绘 https://app.test",
              outputFormat: "json",
              maxSteps: 5,
              tools: [
                {
                  name: "fetch_js",
                  description: "获取 JS 内容",
                  parameters: { type: "object", properties: { url: { type: "string" } }, required: ["url"] },
                  execute(args) {
                    return { url: args.url, code: "fetch('/api/v2/users/export', { method: 'POST' })" };
                  }
                }
              ],
              onStep(info) {
                stepsSeen.push(info.phase + ":" + (info.toolName || info.step));
              }
            });
            JSON.stringify({ res, stepsSeen });
            "#,
        )
        .expect("agent workflow must succeed");

        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let captured = req_bodies.lock().unwrap();
        assert!(captured[0].contains("Bearer sk-live-secret"));
        assert!(captured[0].contains("\"reasoning_effort\":\"reasoning_high_custom\""));
        assert!(captured[1].contains("\"max_completion_tokens\":4096"));
        assert!(captured[2].contains("/api/v2/users/export"));

        let parsed: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["res"]["ok"], true);
        assert_eq!(parsed["res"]["stoppedReason"], "completed");
        assert_eq!(parsed["res"]["steps"], 2);
        assert_eq!(parsed["res"]["usage"]["totalTokens"], 370);
        assert_eq!(
            parsed["res"]["data"]["endpoints"][0]["path"],
            "/api/v2/users/export"
        );
        assert_eq!(parsed["res"]["toolHistory"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["res"]["toolHistory"][0]["name"], "fetch_js");
    }

    #[test]
    fn ai_agent_streams_chunked_sse_deltas_in_realtime_and_emits_tool_result_steps() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind streaming sse server");
        let addr = listener.local_addr().expect("local_addr");
        let server_handle = thread::spawn(move || {
            for round in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                // Drain request headers + body.
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = 0usize;
                let mut head_end = None;
                loop {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if head_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        head_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = head_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                stream.write_all(head.as_bytes()).unwrap();
                stream.flush().unwrap();

                let write_chunk = |s: &mut std::net::TcpStream, payload: &[u8]| {
                    let hdr = format!("{:x}\r\n", payload.len());
                    s.write_all(hdr.as_bytes()).unwrap();
                    s.write_all(payload).unwrap();
                    s.write_all(b"\r\n").unwrap();
                    s.flush().unwrap();
                };

                if round == 0 {
                    // Split a multi-byte UTF-8 SSE line right in the middle of a Chinese char across chunks!
                    let full_r = "data: {\"model\":\"stream-m\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"分析入口脚本\"}}]}\n\n".as_bytes();
                    let mid = full_r.len() - 18;
                    write_chunk(&mut stream, &full_r[..mid]);
                    thread::sleep(std::time::Duration::from_millis(25));
                    write_chunk(&mut stream, &full_r[mid..]);
                    thread::sleep(std::time::Duration::from_millis(25));
                    write_chunk(
                        &mut stream,
                        b"data: {\"model\":\"stream-m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_chunk\",\"arguments\":\"{\\\"file\\\":\\\"app.js\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
                    );
                } else {
                    write_chunk(
                        &mut stream,
                        b"data: {\"model\":\"stream-m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"{\\\"apis\\\":[\"}}]}\n\n",
                    );
                    thread::sleep(std::time::Duration::from_millis(25));
                    write_chunk(
                        &mut stream,
                        b"data: {\"model\":\"stream-m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\\\"/v1/login\\\"]}\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    );
                }
                stream.write_all(b"0\r\n\r\n").unwrap();
                stream.flush().unwrap();
            }
        });

        let state = PluginStateStore::new();
        state.set_ai_config(PluginAiHostConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-stream-test".to_owned(),
            model: "stream-m".to_owned(),
            ..Default::default()
        });

        let out: String = run_js_with_state(
            state,
            HookKind::Task,
            15_000,
            r#"
            const deltas = [];
            const phases = [];
            let toolResultSeen = null;
            const res = floatsuite.ai.agent({
              prompt: "测绘",
              outputFormat: "json",
              tools: [
                {
                  name: "read_chunk",
                  description: "read chunk",
                  execute(args) {
                    return { file: args.file, snippet: "POST /v1/login" };
                  },
                },
              ],
              onDelta(ev) {
                deltas.push({ step: ev.step, type: ev.type, delta: ev.delta, t: Date.now() });
              },
              onStep(info) {
                phases.push(info.phase);
                if (info.phase === "tool_result") {
                  toolResultSeen = {
                    toolName: info.toolName,
                    toolOk: info.toolOk,
                    preview: info.resultPreview,
                  };
                }
              },
            });
            JSON.stringify({ res, deltas, phases, toolResultSeen });
            "#,
        )
        .expect("streaming agent test must succeed");
        server_handle.join().expect("server thread");

        let parsed: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["res"]["ok"], true);
        assert_eq!(parsed["res"]["data"]["apis"][0], "/v1/login");

        let deltas = parsed["deltas"].as_array().unwrap();
        assert_eq!(deltas.len(), 3, "must receive 1 reasoning + 2 incremental content deltas: {deltas:?}");
        assert_eq!(deltas[0]["step"], 1);
        assert_eq!(deltas[0]["type"], "reasoning");
        assert_eq!(deltas[0]["delta"], "分析入口脚本");
        assert_eq!(deltas[1]["step"], 2);
        assert_eq!(deltas[1]["type"], "content");
        assert_eq!(deltas[1]["delta"], "{\"apis\":[");
        assert_eq!(deltas[2]["step"], 2);
        assert_eq!(deltas[2]["delta"], "\"/v1/login\"]}");
        // Verify incremental timing: second content chunk arrived at least 15ms after first chunk!
        let dt = deltas[2]["t"].as_i64().unwrap() - deltas[1]["t"].as_i64().unwrap();
        assert!(dt >= 15, "deltas must fire incrementally while streaming, got dt={dt}ms");

        let phases: Vec<&str> = parsed["phases"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(JsonValue::as_str)
            .collect();
        assert_eq!(
            phases,
            vec!["llm", "llm_done", "tool", "tool_result", "llm", "llm_done", "done"]
        );
        assert_eq!(parsed["toolResultSeen"]["toolName"], "read_chunk");
        assert_eq!(parsed["toolResultSeen"]["toolOk"], true);
        assert!(
            parsed["toolResultSeen"]["preview"]
                .as_str()
                .unwrap()
                .contains("/v1/login")
        );
    }
}
