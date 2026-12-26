use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::translate::{
    anthropic_stop_reason, gemini_finish_reason, gemini_parts, gemini_turn_ended, gemini_usage,
};
use crate::types::UsageData;

/// The state one antigravity stream carries between Gemini chunks: the id and
/// model every `chat.completion.chunk` names, whether the opening role delta
/// has gone out, and the next tool-call index.
pub struct AntigravityChunkState {
    id: String,
    model: String,
    started: bool,
    tool_index: i64,
}

impl AntigravityChunkState {
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            id: format!("chatcmpl_{}", uuid::Uuid::new_v4().simple()),
            model: model.into(),
            started: false,
            tool_index: 0,
        }
    }

    /// The Chat Completions chunk a Gemini chunk becomes, or `None` when the
    /// chunk carries nothing a client can use. The id is taken from the first
    /// chunk that names one, so a streamed reply and a whole one agree.
    pub fn chunk(&mut self, gemini: &Value) -> Option<Value> {
        if let Some(id) = gemini.get("responseId").and_then(Value::as_str) {
            self.id = id.to_string();
        }
        let (text, reasoning, tool_calls) = gemini_parts(gemini);
        let finish = gemini_turn_ended(gemini);
        let usage = gemini_usage(gemini.get("usageMetadata"));
        if text.is_empty()
            && reasoning.is_empty()
            && tool_calls.is_empty()
            && !finish
            && usage.is_none()
        {
            return None;
        }

        let mut delta = serde_json::Map::new();
        if !self.started {
            self.started = true;
            delta.insert("role".to_string(), json!("assistant"));
        }
        if !reasoning.is_empty() {
            delta.insert("reasoning_content".to_string(), json!(reasoning));
        }
        if !text.is_empty() {
            delta.insert("content".to_string(), json!(text));
        }
        if !tool_calls.is_empty() {
            let mut calls = Vec::new();
            for call in &tool_calls {
                calls.push(json!({
                    "index": self.tool_index,
                    "id": call.get("id").cloned().unwrap_or(Value::Null),
                    "type": "function",
                    "function": call.get("function").cloned().unwrap_or(Value::Null)
                }));
                self.tool_index += 1;
            }
            delta.insert("tool_calls".to_string(), Value::Array(calls));
        }

        let mut chunk = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": chrono::Utc::now().timestamp(),
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": Value::Object(delta),
                // Gemini may send the call and the finish in separate chunks;
                // the turn ended on a tool call if any chunk carried one.
                "finish_reason": finish.then(|| gemini_finish_reason(gemini, self.tool_index > 0))
            }]
        });
        if let Some(usage) = usage {
            chunk["usage"] = usage;
        }
        Some(chunk)
    }
}

#[derive(Debug, Clone)]
pub struct ChatStreamState {
    model: String,
    id: String,
    tool_block_indexes: BTreeMap<i64, i64>,
    tool_argument_delta_indexes: BTreeSet<i64>,
    has_tool_call: bool,
    usage: UsageData,
}

impl ChatStreamState {
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            id: format!("chatcmpl_{}", uuid::Uuid::new_v4().simple()),
            tool_block_indexes: BTreeMap::new(),
            tool_argument_delta_indexes: BTreeSet::new(),
            has_tool_call: false,
            usage: UsageData::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResponsesStreamState {
    id: String,
    next_output_index: i64,
    block_output_indexes: BTreeMap<i64, i64>,
    tool_calls: BTreeMap<i64, FunctionCall>,
    usage: UsageData,
    /// Chat-upstream bookkeeping (`chat_sse_to_responses`): whether
    /// `response.created` has gone out, which output item is open, and the
    /// text each item has accumulated. The Anthropic path keys off explicit
    /// block events instead, so it leaves these untouched.
    created: bool,
    chat_finish_status: Option<&'static str>,
    open_item: Option<ResponsesOpenItem>,
    message_text: String,
    reasoning_text: String,
    message_output_index: Option<i64>,
    reasoning_output_index: Option<i64>,
    tool_output_indexes: BTreeMap<i64, i64>,
}

/// The output item a translated chat stream currently has open. A chat
/// stream interleaves reasoning, text and tool calls in one `choices` delta,
/// so the Responses items they become have to be opened and closed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponsesOpenItem {
    Message,
    Reasoning,
}

impl ResponsesStreamState {
    #[must_use]
    pub fn new(_model: impl Into<String>) -> Self {
        Self {
            id: format!("resp_{}", uuid::Uuid::new_v4().simple()),
            next_output_index: 0,
            block_output_indexes: BTreeMap::new(),
            tool_calls: BTreeMap::new(),
            usage: UsageData::default(),
            created: false,
            chat_finish_status: None,
            open_item: None,
            message_text: String::new(),
            reasoning_text: String::new(),
            message_output_index: None,
            reasoning_output_index: None,
            tool_output_indexes: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnthropicStreamState {
    model: String,
    message_id: String,
    active_block: Option<BlockType>,
    next_index: i64,
    tool_call_blocks: BTreeMap<i64, i64>,
    has_tool_use: bool,
    /// What only one of the two inbound paths needs. Both build the same
    /// Messages events out of the fields above; each keeps its own
    /// bookkeeping here rather than in a struct where half the fields are
    /// dead whichever path is running.
    from_responses: ResponsesArrival,
    from_chat: ChatArrival,
    /// Whether `message_start` has gone out. The Responses dialect has an
    /// event that opens a message; Chat Completions has none, so the first
    /// chunk is what opens it.
    started: bool,
}

impl AnthropicStreamState {
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            message_id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            active_block: None,
            next_index: 0,
            tool_call_blocks: BTreeMap::new(),
            has_tool_use: false,
            from_responses: ResponsesArrival::default(),
            from_chat: ChatArrival::default(),
            started: false,
        }
    }
}

/// What the Responses arm carries between events: which output indexes
/// have already sent an argument delta, so a `done` event does not repeat
/// what a `delta` already said.
#[derive(Debug, Clone, Default)]
struct ResponsesArrival {
    tool_argument_delta_indexes: BTreeSet<i64>,
}

/// What the Chat Completions arm carries between events. This dialect
/// names no events, opens no message and closes none, so all four of these
/// exist because the arrival is unstructured where Responses is explicit.
#[derive(Debug, Clone, Default)]
struct ChatArrival {
    /// Tool calls by the `index` their chunks carry, held until the turn
    /// ends. See `flush_chat_tool_calls`.
    pending_tool_calls: BTreeMap<i64, PendingToolCall>,
    /// The stop reason the upstream gave, held until the stream ends so a
    /// trailing usage-only chunk can still be counted.
    pending_stop_reason: Option<String>,
    /// Whether `message_delta`/`message_stop` have gone out.
    closed: bool,
    /// The last usage the stream carried, from wherever it carried it.
    output_tokens: i64,
}

/// One Chat Completions tool call being assembled across chunks.
#[derive(Debug, Clone, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Clone)]
struct FunctionCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Clone, Default)]
struct ResponsesDrain {
    text_out: String,
    reasoning_out: String,
    tool_calls: BTreeMap<String, FunctionCall>,
    output_items: Vec<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockType {
    Text,
    Thinking,
    ToolUse,
    ServerToolUse,
}

/// Parse complete SSE events from byte chunks.
///
/// # Errors
///
/// Returns an error when the combined stream is not valid UTF-8.
pub fn parse_sse_events(chunks: &[&[u8]]) -> Result<Vec<(String, String)>> {
    let bytes = match chunks {
        [chunk] => Cow::Borrowed(*chunk),
        _ => Cow::Owned(chunks.concat()),
    };
    let text = std::str::from_utf8(&bytes)?;
    let text = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };
    Ok(text.split("\n\n").filter_map(parse_event).collect())
}

/// Drain complete SSE events from an incremental byte buffer.
///
/// # Errors
///
/// Returns an error when a complete event is not valid UTF-8.
pub fn drain_complete_sse_events(buffer: &mut Vec<u8>) -> Result<Vec<(String, String)>> {
    let mut events = Vec::new();
    while let Some((index, length)) = find_sse_separator_bytes(buffer) {
        let raw = buffer[..index].to_vec();
        buffer.drain(..index + length);
        let raw = std::str::from_utf8(&raw)?;
        if let Some(event) = parse_event(raw) {
            events.push(event);
        }
    }
    Ok(events)
}

/// Parse a final unterminated SSE event from a byte buffer.
///
/// # Errors
///
/// Returns an error when the final event is not valid UTF-8.
pub fn finish_sse_events(buffer: &mut Vec<u8>) -> Result<Vec<(String, String)>> {
    if buffer.iter().all(u8::is_ascii_whitespace) {
        buffer.clear();
        return Ok(Vec::new());
    }
    let raw = std::str::from_utf8(buffer)?;
    let events = parse_event(raw).into_iter().collect();
    buffer.clear();
    Ok(events)
}

#[must_use]
/// Encode one Server-Sent Event chunk.
///
/// # Panics
///
/// Panics only if serializing an in-memory `serde_json::Value` into a `String` fails.
pub fn sse(data: &Value, event: Option<&str>) -> String {
    let payload = if let Some(raw) = data.as_str() {
        raw.to_string()
    } else {
        serde_json::to_string(data).expect("SSE payload must serialize")
    };
    let mut lines = Vec::new();
    if let Some(event) = event {
        lines.push(format!("event: {event}"));
    }
    for line in payload.lines() {
        lines.push(format!("data: {line}"));
    }
    if payload.is_empty() {
        lines.push("data: ".to_string());
    }
    format!("{}\n\n", lines.join("\n"))
}

/// Drain Responses API SSE bytes into one Responses JSON payload.
///
/// # Errors
///
/// Returns an error when the SSE bytes are not valid UTF-8.
pub fn responses_sse_to_payload(chunks: &[&[u8]], model: &str) -> Result<Value> {
    observe_responses_sse(chunks, model, |_, _| {})
}

pub(crate) fn observe_responses_sse(
    chunks: &[&[u8]],
    model: &str,
    mut observe: impl FnMut(&str, &Value),
) -> Result<Value> {
    let mut drain = ResponsesDrain::default();
    let mut terminal = None;
    for (event, raw) in parse_sse_events(chunks)? {
        if raw == "[DONE]" {
            break;
        }
        let Ok(data) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        observe(&event, &data);
        let event = match event.as_str() {
            "message" | "" => data["type"].as_str().unwrap_or("message"),
            name => name,
        };
        let response = data.get("response").unwrap_or(&data);
        let error = [&response["error"], &data["error"]]
            .into_iter()
            .find(|error| !error.is_null());
        if matches!(event, "response.failed" | "error")
            || matches!(response["status"].as_str(), Some("failed" | "cancelled"))
            || error.is_some()
        {
            let error = error.unwrap_or(&data);
            let message = error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .or_else(|| data["message"].as_str())
                .unwrap_or("upstream error");
            terminal = Some(responses_error(message));
        } else if terminal.is_none() {
            match event {
                "response.completed" | "response.incomplete" | "response.done" => {
                    terminal = Some(response_payload_from_drain(&drain, model, event, response));
                }
                _ => update_responses_drain(&mut drain, event, &data),
            }
        }
    }
    Ok(terminal.unwrap_or_else(|| responses_error("stream terminated before completion")))
}

fn responses_error(message: &str) -> Value {
    json!({"error": {"message": message, "type": "upstream_error"}})
}

fn update_responses_drain(drain: &mut ResponsesDrain, event: &str, data: &Value) {
    match event {
        "response.output_text.delta" | "response.refusal.delta" => {
            drain
                .text_out
                .push_str(data.get("delta").and_then(Value::as_str).unwrap_or(""));
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            drain
                .reasoning_out
                .push_str(data.get("delta").and_then(Value::as_str).unwrap_or(""));
        }
        "response.output_item.done" => {
            let item = data.get("item").unwrap_or(&Value::Null);
            match item.get("type").and_then(Value::as_str) {
                Some("function_call") => {
                    store_function_call(
                        drain,
                        drain_key(item, data),
                        function_call_from_item(item),
                    );
                }
                Some("message" | "reasoning") | None => {}
                Some(_) => drain.output_items.push(item.clone()),
            }
        }
        "response.output_item.added" => {
            let item = data.get("item").unwrap_or(&Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                store_function_call(drain, drain_key(item, data), function_call_from_item(item));
            }
        }
        "response.function_call_arguments.delta" => {
            let key = data
                .get("item_id")
                .or_else(|| data.get("output_index"))
                .map(value_to_key)
                .unwrap_or_default();
            let call = drain.tool_calls.entry(key).or_insert(FunctionCall {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
            call.arguments
                .push_str(data.get("delta").and_then(Value::as_str).unwrap_or(""));
        }
        "response.function_call_arguments.done" => {
            let item = data.get("item").unwrap_or(data);
            store_function_call(drain, drain_key(item, data), function_call_from_item(item));
        }
        _ => {}
    }
}

fn response_payload_from_drain(
    drain: &ResponsesDrain,
    model: &str,
    event: &str,
    response: &Value,
) -> Value {
    let Some(mut payload) = response.as_object().cloned() else {
        return responses_error("invalid terminal response");
    };
    if payload
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "sequence_number"))
        || payload
            .get("status")
            .is_some_and(|status| status != "completed" && status != "incomplete")
    {
        return responses_error("invalid terminal response");
    }
    if event == "response.incomplete" {
        payload.insert("status".to_string(), json!("incomplete"));
        payload
            .entry("id")
            .or_insert_with(|| json!(format!("resp_{}", uuid::Uuid::new_v4().simple())));
        payload.entry("object").or_insert_with(|| json!("response"));
        payload
            .entry("created_at")
            .or_insert_with(|| json!(chrono::Utc::now().timestamp()));
        payload.entry("model").or_insert_with(|| json!(model));
        payload.entry("usage").or_insert_with(|| json!({}));
    }
    if payload.get("output").is_none_or(is_empty) {
        payload.insert("output".to_string(), Value::Array(output_from_drain(drain)));
    } else if payload
        .get("status")
        .is_some_and(|status| status == "incomplete")
        && !drain.text_out.is_empty()
        && let Some(Value::Array(items)) = payload.get_mut("output")
        && !items.iter().any(has_message_text)
    {
        items.push(drained_message(&drain.text_out));
    }
    if event == "response.incomplete" || !drain.text_out.is_empty() {
        payload
            .entry("output_text")
            .or_insert_with(|| Value::String(drain.text_out.clone()));
    }
    Value::Object(payload)
}

fn has_message_text(item: &Value) -> bool {
    item["type"] == "message"
        && item["content"].as_array().is_some_and(|blocks| {
            blocks.iter().any(|block| {
                matches!(block["type"].as_str(), Some("output_text" | "text"))
                    && block["text"].as_str().is_some_and(|text| !text.is_empty())
            })
        })
}

fn drained_message(text: &str) -> Value {
    json!({"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":text}]})
}

fn output_from_drain(drain: &ResponsesDrain) -> Vec<Value> {
    let mut output = drain.output_items.clone();
    if !drain.reasoning_out.is_empty() {
        output.push(json!({
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": drain.reasoning_out}]
        }));
    }
    if !drain.text_out.is_empty() {
        output.push(drained_message(&drain.text_out));
    }
    output.extend(drain.tool_calls.values().map(|call| {
        json!({
            "type": "function_call",
            "call_id": call.id,
            "name": call.name,
            "arguments": call.arguments
        })
    }));
    output
}

fn store_function_call(drain: &mut ResponsesDrain, key: String, call: FunctionCall) {
    drain.tool_calls.insert(key, call);
}

fn function_call_from_item(item: &Value) -> FunctionCall {
    FunctionCall {
        id: item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        name: item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        arguments: item
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

fn drain_key(item: &Value, data: &Value) -> String {
    item.get("id")
        .or_else(|| data.get("item_id"))
        .or_else(|| data.get("output_index"))
        .map(value_to_key)
        .unwrap_or_default()
}

fn value_to_key(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), ToOwned::to_owned)
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub fn anthropic_sse_to_chat(
    event: &str,
    data: &Value,
    state: &mut ChatStreamState,
) -> Vec<String> {
    match event {
        "message_start" => {
            if let Some(usage) = data.get("message").and_then(|message| message.get("usage")) {
                update_anthropic_usage(&mut state.usage, usage);
            }
            vec![sse(
                &json!({
                    "id": state.id,
                    "object": "chat.completion.chunk",
                    "created": chrono::Utc::now().timestamp(),
                    "model": state.model,
                    "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": Value::Null}]
                }),
                None,
            )]
        }
        "content_block_start" => {
            let block = data.get("content_block").unwrap_or(&Value::Null);
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                return Vec::new();
            }
            let block_index = int_field(data, "index");
            let tool_index = i64::try_from(state.tool_block_indexes.len()).unwrap_or(0);
            state.tool_block_indexes.insert(block_index, tool_index);
            state.has_tool_call = true;
            vec![chat_delta(
                state,
                &json!({
                    "tool_calls": [{
                        "index": tool_index,
                        "id": block.get("id").cloned().unwrap_or(Value::Null),
                        "type": "function",
                        "function": {
                            "name": block.get("name").cloned().unwrap_or(Value::Null),
                            "arguments": ""
                        }
                    }]
                }),
            )]
        }
        "content_block_delta" => {
            let delta = data.get("delta").unwrap_or(&Value::Null);
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => vec![chat_delta(
                    state,
                    &json!({"content": delta.get("text").and_then(Value::as_str).unwrap_or("")}),
                )],
                Some("thinking_delta") => vec![chat_delta(
                    state,
                    &json!({"reasoning_content": delta.get("thinking").and_then(Value::as_str).unwrap_or("")}),
                )],
                Some("input_json_delta") => {
                    // Only a block that opened a client tool call streams its input.
                    // A server tool's block never opened one, so its input (the
                    // query it runs upstream) has no call to extend.
                    let block_index = int_field(data, "index");
                    let Some(tool_index) = state.tool_block_indexes.get(&block_index).copied()
                    else {
                        return Vec::new();
                    };
                    vec![chat_delta(
                        state,
                        &json!({
                            "tool_calls": [{
                                "index": tool_index,
                                "function": {
                                    "arguments": delta.get("partial_json").and_then(Value::as_str).unwrap_or("")
                                }
                            }]
                        }),
                    )]
                }
                _ => Vec::new(),
            }
        }
        "message_delta" => {
            if let Some(usage) = data.get("usage") {
                update_anthropic_usage(&mut state.usage, usage);
            }
            let Some(stop_reason) = data
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(Value::as_str)
            else {
                return Vec::new();
            };
            vec![chat_done(state, anthropic_stop_reason_to_chat(stop_reason))]
        }
        "message_stop" => vec![
            sse(
                &json!({
                    "id": state.id,
                    "object": "chat.completion.chunk",
                    "created": chrono::Utc::now().timestamp(),
                    "model": state.model,
                    "choices": [],
                    "usage": chat_usage(&state.usage)
                }),
                None,
            ),
            "data: [DONE]\n\n".to_string(),
        ],
        // Anthropic stops sending after an error. Without a terminal chunk the
        // client waits for a [DONE] that never arrives.
        "error" => error_chunks(upstream_error(data.get("error"))),
        _ => Vec::new(),
    }
}

/// Extract a `{message, type}` pair from a vendor error object.
fn upstream_error(error: Option<&Value>) -> (String, String) {
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("upstream error")
        .to_string();
    let kind = error
        .and_then(|error| error.get("type").or_else(|| error.get("code")))
        .and_then(Value::as_str)
        .unwrap_or("api_error")
        .to_string();
    (message, kind)
}

/// Terminate an OpenAI-shaped stream with an error object rather than model text,
/// so a client cannot mistake the failure for content.
fn error_chunks((message, kind): (String, String)) -> Vec<String> {
    vec![
        sse(&json!({"error": {"message": message, "type": kind}}), None),
        "data: [DONE]\n\n".to_string(),
    ]
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub fn responses_sse_to_anthropic(
    event: &str,
    data: &Value,
    state: &mut AnthropicStreamState,
) -> Vec<String> {
    match event {
        "response.created" => vec![sse(
            &json!({
                "type": "message_start",
                "message": {
                    "id": state.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": state.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {"input_tokens": 0, "output_tokens": 0}
                }
            }),
            Some("message_start"),
        )],
        "response.output_text.delta" | "response.refusal.delta" => {
            let mut chunks = ensure_anthropic_block(state, BlockType::Text);
            chunks.push(sse(
                &json!({
                    "type": "content_block_delta",
                    "index": state.next_index - 1,
                    "delta": {"type": "text_delta", "text": data.get("delta").and_then(Value::as_str).unwrap_or("")}
                }),
                Some("content_block_delta"),
            ));
            chunks
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            let mut chunks = ensure_anthropic_block(state, BlockType::Thinking);
            chunks.push(sse(
                &json!({
                    "type": "content_block_delta",
                    "index": state.next_index - 1,
                    "delta": {"type": "thinking_delta", "thinking": data.get("delta").and_then(Value::as_str).unwrap_or("")}
                }),
                Some("content_block_delta"),
            ));
            chunks
        }
        "response.output_item.added" => {
            let item = data.get("item").unwrap_or(&Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                let mut chunks = stop_active_block(state);
                let index = state.next_index;
                state.next_index += 1;
                state.active_block = Some(BlockType::ToolUse);
                state.has_tool_use = true;
                let output_index = int_field(data, "output_index");
                state.tool_call_blocks.insert(output_index, index);
                chunks.push(sse(
                    &json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": {
                            "type": "tool_use",
                            "id": item.get("call_id").or_else(|| item.get("id")).cloned().unwrap_or(Value::Null),
                            "name": item.get("name").cloned().unwrap_or(Value::Null),
                            "input": {}
                        }
                    }),
                    Some("content_block_start"),
                ));
                return chunks;
            }
            if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
                return start_anthropic_server_tool_use(state, data);
            }
            Vec::new()
        }
        "response.output_item.done" => {
            let item = data.get("item").unwrap_or(&Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
                return start_anthropic_server_tool_use(state, data);
            }
            Vec::new()
        }
        "response.function_call_arguments.delta" => {
            let output_index = int_field(data, "output_index");
            state
                .from_responses
                .tool_argument_delta_indexes
                .insert(output_index);
            let block_index = state
                .tool_call_blocks
                .get(&output_index)
                .copied()
                .unwrap_or(state.next_index - 1);
            vec![sse(
                &json!({
                    "type": "content_block_delta",
                    "index": block_index,
                    "delta": {"type": "input_json_delta", "partial_json": data.get("delta").and_then(Value::as_str).unwrap_or("")}
                }),
                Some("content_block_delta"),
            )]
        }
        "response.function_call_arguments.done" => {
            let output_index = int_field(data, "output_index");
            if state
                .from_responses
                .tool_argument_delta_indexes
                .contains(&output_index)
            {
                return Vec::new();
            }
            let item = data.get("item").unwrap_or(data);
            let block_index = state
                .tool_call_blocks
                .get(&output_index)
                .copied()
                .unwrap_or(state.next_index - 1);
            vec![sse(
                &json!({
                    "type": "content_block_delta",
                    "index": block_index,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": item.get("arguments").and_then(Value::as_str).unwrap_or("")
                    }
                }),
                Some("content_block_delta"),
            )]
        }
        "response.completed" | "response.incomplete" => {
            let mut chunks = stop_active_block(state);
            let response = data.get("response").unwrap_or(data);
            let usage = response.get("usage").unwrap_or(&Value::Null);
            chunks.push(sse(
                &json!({
                    "type": "message_delta",
                    "delta": {
                        "stop_reason": if state.has_tool_use {
                            "tool_use"
                        } else if event == "response.incomplete" {
                            "max_tokens"
                        } else {
                            "end_turn"
                        },
                        "stop_sequence": Value::Null
                    },
                    "usage": {"output_tokens": int_field(usage, "output_tokens")}
                }),
                Some("message_delta"),
            ));
            chunks.push(sse(&json!({"type": "message_stop"}), Some("message_stop")));
            chunks
        }
        _ => Vec::new(),
    }
}

/// Take in one `tool_calls` entry from a chunk. Nothing is emitted here.
///
/// Messages content blocks do not interleave: one opens, takes its deltas,
/// and stops before the next may start. Chat Completions is under no such
/// rule — a gateway may announce every call in one chunk and only then
/// stream their arguments, keyed by `index`. Emitting a block per
/// announcement closed the first call before its own arguments arrived, so
/// a client finalizing on `content_block_stop` ran that tool with an empty
/// input. The calls are therefore assembled here and written out whole
/// when the turn ends.
fn record_chat_tool_call(call: &Value, position: i64, state: &mut AnthropicStreamState) {
    let function = call.get("function").unwrap_or(&Value::Null);
    let arguments = chat_tool_arguments(function);
    let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // An entry with nothing in it is not a tool call. Creating one anyway
    // produced a block with an empty id and name, and forced the turn's
    // stop reason to `tool_use` even where the upstream said `stop`.
    if id.is_empty() && name.is_empty() && arguments.is_empty() {
        return;
    }
    // `index` is what keys a call across chunks, but it is optional. Falling
    // back to 0 collapsed every unindexed call in a chunk into one, whose
    // arguments were then concatenated into unparseable JSON; the position
    // within the chunk keeps them apart.
    let key = call
        .get("index")
        .and_then(Value::as_i64)
        .unwrap_or(position);
    let entry = state.from_chat.pending_tool_calls.entry(key).or_default();
    state.has_tool_use = true;
    // Only what a chunk actually carries: the id and name arrive once, on
    // the chunk that opens the call, and later chunks leave them empty.
    if !id.is_empty() {
        entry.id = id.to_string();
    }
    if !name.is_empty() {
        entry.name = name.to_string();
    }
    entry.arguments.push_str(&arguments);
}

/// A tool call's arguments as the string this dialect nominally sends.
/// Several servers (vLLM, Ollama and proxies in front of them) send the
/// object itself instead, and reading only the string form dropped those
/// silently, leaving the tool to run with no input at all.
fn chat_tool_arguments(function: &Value) -> String {
    match function.get("arguments") {
        Some(Value::String(arguments)) => arguments.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Write the assembled tool calls out as content blocks, in the order
/// their indexes give, each one whole: start, its arguments, stop.
fn flush_chat_tool_calls(state: &mut AnthropicStreamState) -> Vec<String> {
    let pending = std::mem::take(&mut state.from_chat.pending_tool_calls);
    let mut chunks = Vec::new();
    for call in pending.into_values() {
        chunks.extend(stop_active_block(state));
        let index = state.next_index;
        state.next_index += 1;
        state.active_block = Some(BlockType::ToolUse);
        chunks.push(sse(
            &json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": {}
                }
            }),
            Some("content_block_start"),
        ));
        if !call.arguments.is_empty() {
            chunks.push(sse(
                &json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": call.arguments}
                }),
                Some("content_block_delta"),
            ));
        }
    }
    chunks
}

/// Translate a standalone Chat chunk, closing the response on its finish reason.
#[must_use]
pub fn chat_sse_to_responses(
    data: &Value,
    state: &mut ResponsesStreamState,
    model: &str,
) -> Vec<String> {
    let mut chunks = chat_response_delta(data, state, model);
    if state.chat_finish_status.is_some() {
        chunks.extend(finish_chat_response(state, model));
    }
    chunks
}

/// The relay waits for late usage or an error before sending the terminal event.
#[allow(clippy::too_many_lines)]
pub(crate) fn chat_response_delta(
    data: &Value,
    state: &mut ResponsesStreamState,
    model: &str,
) -> Vec<String> {
    let mut chunks = Vec::new();
    let choice = data
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .cloned()
        .unwrap_or(Value::Null);
    let delta = choice.get("delta").unwrap_or(&Value::Null);
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty());
    // Chunks carrying usage (usually the finish chunk) feed the completed
    // event's numbers; chunks without usage must not clobber what earlier
    // ones recorded.
    if let Some(usage) = data.get("usage").filter(|usage| !usage.is_null()) {
        update_chat_usage(&mut state.usage, usage);
    }

    if !state.created {
        state.created = true;
        chunks.push(sse(
            &json!({
                "type": "response.created",
                "response": {
                    "id": state.id,
                    "object": "response",
                    "created_at": chrono::Utc::now().timestamp(),
                    "status": "in_progress",
                    "model": model
                }
            }),
            Some("response.created"),
        ));
    }

    if let Some(reasoning) = delta_text(delta, "reasoning_content") {
        if state.open_item != Some(ResponsesOpenItem::Reasoning) {
            close_open_item(state, &mut chunks);
            let output_index = state.next_output_index;
            state.next_output_index += 1;
            state.reasoning_output_index = Some(output_index);
            state.reasoning_text.clear();
            state.open_item = Some(ResponsesOpenItem::Reasoning);
            chunks.push(sse(
                &json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": {"type": "reasoning", "summary": []}
                }),
                Some("response.output_item.added"),
            ));
        }
        state.reasoning_text.push_str(reasoning);
        chunks.push(sse(
            &json!({
                "type": "response.reasoning_text.delta",
                "output_index": state.reasoning_output_index,
                "delta": reasoning
            }),
            Some("response.reasoning_text.delta"),
        ));
    }

    if let Some(text) = delta_text(delta, "content") {
        if state.open_item != Some(ResponsesOpenItem::Message) {
            close_open_item(state, &mut chunks);
            let output_index = state.next_output_index;
            state.next_output_index += 1;
            state.message_output_index = Some(output_index);
            state.message_text.clear();
            state.open_item = Some(ResponsesOpenItem::Message);
            chunks.push(sse(
                &json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": {"type": "message", "role": "assistant", "content": []}
                }),
                Some("response.output_item.added"),
            ));
            chunks.push(sse(
                &json!({
                    "type": "response.content_part.added",
                    "item_id": state.id,
                    "output_index": output_index,
                    "content_index": 0,
                    "part": {"type": "output_text", "text": ""}
                }),
                Some("response.content_part.added"),
            ));
        }
        state.message_text.push_str(text);
        chunks.push(sse(
            &json!({
                "type": "response.output_text.delta",
                "output_index": state.message_output_index,
                "content_index": 0,
                "delta": text
            }),
            Some("response.output_text.delta"),
        ));
    }

    let tool_calls = delta.get("tool_calls").and_then(Value::as_array);
    for call in tool_calls.into_iter().flatten() {
        let chat_index = int_field(call, "index");
        let function = call.get("function").unwrap_or(&Value::Null);
        let is_new = !state.tool_calls.contains_key(&chat_index);
        if is_new {
            state.tool_calls.insert(
                chat_index,
                FunctionCall {
                    id: call
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string(),
                    name: function
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    arguments: String::new(),
                },
            );
            close_open_item(state, &mut chunks);
            let output_index = state.next_output_index;
            state.next_output_index += 1;
            state.tool_output_indexes.insert(chat_index, output_index);
            let item = response_function_item(&state.tool_calls[&chat_index]);
            chunks.push(sse(
                &json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": item
                }),
                Some("response.output_item.added"),
            ));
        }
        let partial = function
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !partial.is_empty() {
            if let Some(entry) = state.tool_calls.get_mut(&chat_index) {
                entry.arguments.push_str(partial);
            }
            let output_index = state.tool_output_indexes[&chat_index];
            let item = response_function_item(&state.tool_calls[&chat_index]);
            chunks.push(sse(
                &json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": item["id"],
                    "output_index": output_index,
                    "delta": partial
                }),
                Some("response.function_call_arguments.delta"),
            ));
        }
    }

    if let Some(reason) = finish_reason {
        state.chat_finish_status = Some(if reason == "length" {
            "incomplete"
        } else {
            "completed"
        });
    }
    chunks
}

pub(crate) fn finish_chat_response(state: &mut ResponsesStreamState, model: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let status = state.chat_finish_status.take().unwrap_or("completed");
    close_open_item(state, &mut chunks);
    // Tool-call items close with their final form; the arguments came in
    // pieces, so the done events carry the whole call.
    let done: Vec<(i64, i64)> = state
        .tool_output_indexes
        .iter()
        .map(|(chat_index, output_index)| (*chat_index, *output_index))
        .collect();
    for (chat_index, output_index) in done {
        if let Some(call) = state.tool_calls.get(&chat_index) {
            let item = response_function_item(call);
            chunks.push(sse(
                &json!({
                    "type": "response.function_call_arguments.done",
                    "output_index": output_index,
                    "item": item
                }),
                Some("response.function_call_arguments.done"),
            ));
            chunks.push(sse(
                &json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": item
                }),
                Some("response.output_item.done"),
            ));
        }
    }
    chunks.push(sse(
        &json!({
            "type": "response.completed",
            "response": {
                "id": state.id,
                "object": "response",
                "created_at": chrono::Utc::now().timestamp(),
                "status": status,
                "model": model,
                "usage": responses_usage(&state.usage)
            }
        }),
        Some("response.completed"),
    ));
    chunks
}

/// Close the item a translated chat stream has open, emitting the done
/// events its dialect owes: the accumulated text goes out with the item.
fn close_open_item(state: &mut ResponsesStreamState, chunks: &mut Vec<String>) {
    match state.open_item {
        Some(ResponsesOpenItem::Message) => {
            let output_index = state.message_output_index.unwrap_or(0);
            chunks.push(sse(
                &json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": state.message_text, "annotations": []}]
                    }
                }),
                Some("response.output_item.done"),
            ));
            state.message_text.clear();
        }
        Some(ResponsesOpenItem::Reasoning) => {
            let output_index = state.reasoning_output_index.unwrap_or(0);
            chunks.push(sse(
                &json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": {
                        "type": "reasoning",
                        "summary": [{"type": "summary_text", "text": state.reasoning_text}]
                    }
                }),
                Some("response.output_item.done"),
            ));
            state.reasoning_text.clear();
        }
        None => {}
    }
    state.open_item = None;
}

/// A chat delta's text field, when it carries a non-empty one. Both the
/// reasoning and the plain content live under their own names on the same
/// delta object.
fn delta_text<'a>(delta: &'a Value, field: &str) -> Option<&'a str> {
    delta
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

pub fn chat_sse_to_anthropic(data: &Value, state: &mut AnthropicStreamState) -> Vec<String> {
    let empty = Vec::new();
    let mut chunks = Vec::new();
    let usage = data.get("usage").unwrap_or(&Value::Null);

    if !state.started {
        state.started = true;
        chunks.push(sse(
            &json!({
                "type": "message_start",
                "message": {
                    "id": state.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": state.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {
                        "input_tokens": int_field(usage, "prompt_tokens"),
                        "output_tokens": 0
                    }
                }
            }),
            Some("message_start"),
        ));
    }

    let reported = int_field(usage, "completion_tokens");
    if reported > 0 {
        state.from_chat.output_tokens = reported;
    }

    let choices = data
        .get("choices")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let Some(choice) = choices.first() else {
        // A trailing usage-only chunk carries no content; its numbers were
        // taken above.
        return chunks;
    };
    let delta = choice.get("delta").unwrap_or(&Value::Null);

    if let Some(reasoning) = delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .and_then(Value::as_str)
        .filter(|reasoning| !reasoning.is_empty())
    {
        chunks.extend(ensure_anthropic_block(state, BlockType::Thinking));
        chunks.push(sse(
            &json!({
                "type": "content_block_delta",
                "index": state.next_index - 1,
                "delta": {"type": "thinking_delta", "thinking": reasoning}
            }),
            Some("content_block_delta"),
        ));
    }
    if let Some(text) = delta
        .get("content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        chunks.extend(ensure_anthropic_block(state, BlockType::Text));
        chunks.push(sse(
            &json!({
                "type": "content_block_delta",
                "index": state.next_index - 1,
                "delta": {"type": "text_delta", "text": text}
            }),
            Some("content_block_delta"),
        ));
    }

    for (position, call) in delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
        .iter()
        .enumerate()
    {
        record_chat_tool_call(call, i64::try_from(position).unwrap_or(0), state);
    }

    if let Some(finish) = choice.get("finish_reason").and_then(Value::as_str) {
        // The content is complete, so it is written out. The message is not
        // closed yet: a gateway commonly reports usage in a chunk after
        // this one, and closing here reported zero output tokens for every
        // streamed turn.
        chunks.extend(flush_chat_tool_calls(state));
        chunks.extend(stop_active_block(state));
        state.from_chat.pending_stop_reason =
            Some(anthropic_stop_reason(Some(finish), state.has_tool_use).to_string());
    }
    chunks
}

/// End a Messages stream whose upstream stopped before it finished the reply:
/// no `finish_reason` and no `[DONE]`. A `message_stop` here would tell the
/// client the turn is whole, so the stream ends with the `error` event the
/// dialect defines instead, and calls the upstream had not finished are not
/// handed over half-built.
#[must_use]
pub fn cut_chat_stream(state: &mut AnthropicStreamState) -> Vec<String> {
    // A stream that never started still ends with the reason, or the client
    // is left an empty body.
    if state.from_chat.closed {
        return Vec::new();
    }
    state.from_chat.closed = true;
    vec![sse(
        &json!({"type": "error", "error": {
            "type": "api_error",
            "message": "the upstream stream ended before the reply finished"
        }}),
        Some("error"),
    )]
}

impl AnthropicStreamState {
    /// Whether the chat stream named a `finish_reason`: the content is whole.
    #[must_use]
    pub const fn chat_finished(&self) -> bool {
        self.from_chat.pending_stop_reason.is_some()
    }
}

/// Close the message of a reply the upstream finished.
///
/// Called once when the stream ends with a `finish_reason` or `[DONE]`. A
/// gateway that ends on `[DONE]` alone, with no `finish_reason`, still has to
/// hand the client the tool calls it announced and a `message_stop`, or the
/// turn never closes and the content is lost. A stream cut before either is
/// [`cut_chat_stream`]'s.
#[must_use]
pub fn finish_chat_stream(state: &mut AnthropicStreamState) -> Vec<String> {
    if state.from_chat.closed {
        return Vec::new();
    }
    // A finished stream that carried no chunk (`[DONE]` alone) is an empty
    // reply: it still opens, as its first chunk would have, so it can close.
    let mut chunks = if state.started {
        Vec::new()
    } else {
        chat_sse_to_anthropic(&json!({"choices": []}), state)
    };
    state.from_chat.closed = true;
    chunks.extend(flush_chat_tool_calls(state));
    chunks.extend(stop_active_block(state));
    let stop_reason = state
        .from_chat
        .pending_stop_reason
        .clone()
        .unwrap_or_else(|| anthropic_stop_reason(None, state.has_tool_use).to_string());
    chunks.push(sse(
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": Value::Null},
            "usage": {"output_tokens": state.from_chat.output_tokens}
        }),
        Some("message_delta"),
    ));
    chunks.push(sse(&json!({"type": "message_stop"}), Some("message_stop")));
    chunks
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub fn anthropic_sse_to_responses(
    event: &str,
    data: &Value,
    state: &mut ResponsesStreamState,
    model: &str,
) -> Vec<String> {
    match event {
        "message_start" => {
            if let Some(usage) = data.get("message").and_then(|message| message.get("usage")) {
                update_anthropic_usage(&mut state.usage, usage);
            }
            vec![sse(
                &json!({
                    "type": "response.created",
                    "response": {
                        "id": state.id,
                        "object": "response",
                        "created_at": chrono::Utc::now().timestamp(),
                        "status": "in_progress",
                        "model": model
                    }
                }),
                Some("response.created"),
            )]
        }
        "content_block_start" => {
            let block = data.get("content_block").unwrap_or(&Value::Null);
            let block_index = int_field(data, "index");
            let output_index = responses_output_index(state, block_index);
            match block.get("type").and_then(Value::as_str) {
                Some("text") => vec![
                    sse(
                        &json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": {"type": "message", "role": "assistant", "content": []}
                        }),
                        Some("response.output_item.added"),
                    ),
                    sse(
                        &json!({
                            "type": "response.content_part.added",
                            "item_id": state.id,
                            "output_index": output_index,
                            "content_index": 0,
                            "part": {"type": "output_text", "text": ""}
                        }),
                        Some("response.content_part.added"),
                    ),
                ],
                Some("thinking") => vec![sse(
                    &json!({
                        "type": "response.output_item.added",
                        "output_index": output_index,
                        "item": {"type": "reasoning", "summary": []}
                    }),
                    Some("response.output_item.added"),
                )],
                Some("tool_use") => {
                    let call = FunctionCall {
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        arguments: block
                            .get("input")
                            .filter(|input| !input.as_object().is_some_and(MapExt::is_empty))
                            .map_or_else(String::new, |input| {
                                serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string())
                            }),
                    };
                    state.tool_calls.insert(block_index, call.clone());
                    vec![sse(
                        &json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": response_function_item(&call)
                        }),
                        Some("response.output_item.added"),
                    )]
                }
                Some("server_tool_use")
                    if block.get("name").and_then(Value::as_str) == Some("web_search") =>
                {
                    vec![sse(
                        &json!({
                            "type": "response.output_item.added",
                            "output_index": output_index,
                            "item": {
                                "type": "web_search_call",
                                "id": block.get("id").cloned().unwrap_or(Value::Null),
                                "status": "completed",
                                "action": {
                                    "type": "search",
                                    "query": block.get("input").and_then(|input| input.get("query")).and_then(Value::as_str).unwrap_or("")
                                }
                            }
                        }),
                        Some("response.output_item.added"),
                    )]
                }
                _ => Vec::new(),
            }
        }
        "content_block_delta" => {
            let delta = data.get("delta").unwrap_or(&Value::Null);
            let block_index = int_field(data, "index");
            let output_index = responses_output_index(state, block_index);
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => vec![sse(
                    &json!({
                        "type": "response.output_text.delta",
                        "output_index": output_index,
                        "content_index": 0,
                        "delta": delta.get("text").and_then(Value::as_str).unwrap_or("")
                    }),
                    Some("response.output_text.delta"),
                )],
                Some("thinking_delta") => vec![sse(
                    &json!({
                        "type": "response.reasoning_text.delta",
                        "output_index": output_index,
                        "delta": delta.get("thinking").and_then(Value::as_str).unwrap_or("")
                    }),
                    Some("response.reasoning_text.delta"),
                )],
                Some("input_json_delta") => {
                    let call = state.tool_calls.entry(block_index).or_insert(FunctionCall {
                        id: block_index.to_string(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                    let partial = delta
                        .get("partial_json")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    call.arguments.push_str(partial);
                    vec![sse(
                        &json!({
                            "type": "response.function_call_arguments.delta",
                            "item_id": call.id,
                            "output_index": output_index,
                            "delta": partial
                        }),
                        Some("response.function_call_arguments.delta"),
                    )]
                }
                _ => Vec::new(),
            }
        }
        "content_block_stop" => {
            let block_index = int_field(data, "index");
            let Some(call) = state.tool_calls.get(&block_index).cloned() else {
                return Vec::new();
            };
            let output_index = responses_output_index(state, block_index);
            let item = response_function_item(&call);
            vec![
                sse(
                    &json!({
                        "type": "response.function_call_arguments.done",
                        "output_index": output_index,
                        "item": item
                    }),
                    Some("response.function_call_arguments.done"),
                ),
                sse(
                    &json!({
                        "type": "response.output_item.done",
                        "output_index": output_index,
                        "item": item
                    }),
                    Some("response.output_item.done"),
                ),
            ]
        }
        "message_delta" => {
            if let Some(usage) = data.get("usage") {
                update_anthropic_usage(&mut state.usage, usage);
            }
            Vec::new()
        }
        "message_stop" => vec![sse(
            &json!({
                "type": "response.completed",
                "response": {
                    "id": state.id,
                    "object": "response",
                    "created_at": chrono::Utc::now().timestamp(),
                    "status": "completed",
                    "model": model,
                    "usage": responses_usage(&state.usage)
                }
            }),
            Some("response.completed"),
        )],
        _ => Vec::new(),
    }
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub fn responses_sse_to_chat(
    event: &str,
    data: &Value,
    state: &mut ChatStreamState,
) -> Vec<String> {
    match event {
        "response.created" => vec![sse(
            &json!({
                "id": state.id,
                "object": "chat.completion.chunk",
                "created": chrono::Utc::now().timestamp(),
                "model": state.model,
                "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": Value::Null}]
            }),
            None,
        )],
        "response.output_item.added" => {
            let item = data.get("item").unwrap_or(&Value::Null);
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Vec::new();
            }
            state.has_tool_call = true;
            vec![chat_delta(
                state,
                &json!({
                    "tool_calls": [{
                        "index": int_field(data, "output_index"),
                        "id": item.get("call_id").or_else(|| item.get("id")).cloned().unwrap_or(Value::Null),
                        "type": "function",
                        "function": {
                            "name": item.get("name").cloned().unwrap_or(Value::Null),
                            "arguments": item.get("arguments").cloned().unwrap_or_else(|| json!(""))
                        }
                    }]
                }),
            )]
        }
        "response.function_call_arguments.delta" => {
            state.has_tool_call = true;
            let output_index = int_field(data, "output_index");
            state.tool_argument_delta_indexes.insert(output_index);
            vec![chat_delta(
                state,
                &json!({
                    "tool_calls": [{
                        "index": output_index,
                        "function": {"arguments": data.get("delta").cloned().unwrap_or_else(|| json!(""))}
                    }]
                }),
            )]
        }
        "response.function_call_arguments.done" => {
            state.has_tool_call = true;
            let output_index = int_field(data, "output_index");
            if state.tool_argument_delta_indexes.contains(&output_index) {
                return Vec::new();
            }
            let item = data.get("item").unwrap_or(data);
            vec![chat_delta(
                state,
                &json!({
                    "tool_calls": [{
                        "index": output_index,
                        "function": {"arguments": item.get("arguments").and_then(Value::as_str).unwrap_or("")}
                    }]
                }),
            )]
        }
        "response.output_text.delta" | "response.refusal.delta" => vec![chat_delta(
            state,
            &json!({"content": data.get("delta").and_then(Value::as_str).unwrap_or("")}),
        )],
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            vec![chat_delta(
                state,
                &json!({"reasoning_content": data.get("delta").and_then(Value::as_str).unwrap_or("")}),
            )]
        }
        "response.completed" | "response.incomplete" => {
            let mut chunks = vec![chat_done(
                state,
                if state.has_tool_call {
                    "tool_calls"
                } else if event == "response.incomplete" {
                    "length"
                } else {
                    "stop"
                },
            )];
            let response = data.get("response").unwrap_or(data);
            if let Some(usage) = response.get("usage") {
                update_responses_usage(&mut state.usage, usage);
                chunks.push(sse(
                    &json!({
                        "id": state.id,
                        "object": "chat.completion.chunk",
                        "created": chrono::Utc::now().timestamp(),
                        "model": state.model,
                        "choices": [],
                        "usage": chat_usage(&state.usage)
                    }),
                    None,
                ));
            }
            chunks.push("data: [DONE]\n\n".to_string());
            chunks
        }
        // Codex stops sending after a failure; terminate rather than truncate.
        "response.failed" => error_chunks(upstream_error(
            data.get("response")
                .and_then(|response| response.get("error")),
        )),
        _ => Vec::new(),
    }
}

fn find_sse_separator_bytes(buffer: &[u8]) -> Option<(usize, usize)> {
    buffer.iter().enumerate().find_map(|(index, byte)| {
        let tail = &buffer[index..];
        match byte {
            b'\r' if tail.starts_with(b"\r\n\r\n") => Some((index, 4)),
            b'\r' if tail.starts_with(b"\r\r") => Some((index, 2)),
            b'\n' if tail.starts_with(b"\n\n") => Some((index, 2)),
            _ => None,
        }
    })
}

fn parse_event(raw: &str) -> Option<(String, String)> {
    let mut event = "message".to_string();
    let mut data = Vec::new();
    for line in raw.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value).to_string());
        }
    }
    (!data.is_empty()).then(|| (event, data.join("\n")))
}

fn ensure_anthropic_block(state: &mut AnthropicStreamState, block_type: BlockType) -> Vec<String> {
    if state.active_block == Some(block_type) {
        return Vec::new();
    }
    let mut chunks = stop_active_block(state);
    let index = state.next_index;
    state.next_index += 1;
    state.active_block = Some(block_type);
    let content_block = match block_type {
        BlockType::Text => json!({"type": "text", "text": ""}),
        BlockType::Thinking => json!({"type": "thinking", "thinking": ""}),
        BlockType::ToolUse => json!({"type": "tool_use", "input": {}}),
        BlockType::ServerToolUse => json!({"type": "server_tool_use", "input": {}}),
    };
    chunks.push(sse(
        &json!({
            "type": "content_block_start",
            "index": index,
            "content_block": content_block
        }),
        Some("content_block_start"),
    ));
    chunks
}

fn start_anthropic_server_tool_use(state: &mut AnthropicStreamState, data: &Value) -> Vec<String> {
    let output_index = int_field(data, "output_index");
    if state.tool_call_blocks.contains_key(&output_index) {
        return Vec::new();
    }

    let item = data.get("item").unwrap_or(&Value::Null);
    let mut chunks = stop_active_block(state);
    let index = state.next_index;
    state.next_index += 1;
    state.active_block = Some(BlockType::ServerToolUse);
    state.tool_call_blocks.insert(output_index, index);
    chunks.push(sse(
        &json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {
                "type": "server_tool_use",
                "id": item.get("id").cloned().unwrap_or(Value::Null),
                "name": "web_search",
                "input": {"query": web_search_query_from_action(item.get("action").unwrap_or(&Value::Null))}
            }
        }),
        Some("content_block_start"),
    ));
    chunks
}

fn stop_active_block(state: &mut AnthropicStreamState) -> Vec<String> {
    if state.active_block.is_none() {
        return Vec::new();
    }
    let index = state.next_index - 1;
    state.active_block = None;
    vec![sse(
        &json!({"type": "content_block_stop", "index": index}),
        Some("content_block_stop"),
    )]
}

fn responses_output_index(state: &mut ResponsesStreamState, block_index: i64) -> i64 {
    if let Some(output_index) = state.block_output_indexes.get(&block_index) {
        return *output_index;
    }
    let output_index = state.next_output_index;
    state.next_output_index += 1;
    state.block_output_indexes.insert(block_index, output_index);
    output_index
}

fn response_function_item(call: &FunctionCall) -> Value {
    json!({
        "type": "function_call",
        "id": call.id,
        "call_id": call.id,
        "name": call.name,
        "arguments": call.arguments
    })
}

fn chat_delta(state: &ChatStreamState, delta: &Value) -> String {
    sse(
        &json!({
            "id": state.id,
            "object": "chat.completion.chunk",
            "created": chrono::Utc::now().timestamp(),
            "model": state.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": Value::Null}]
        }),
        None,
    )
}

fn chat_done(state: &ChatStreamState, reason: &str) -> String {
    sse(
        &json!({
            "id": state.id,
            "object": "chat.completion.chunk",
            "created": chrono::Utc::now().timestamp(),
            "model": state.model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": reason}]
        }),
        None,
    )
}

fn anthropic_stop_reason_to_chat(stop_reason: &str) -> &'static str {
    match stop_reason {
        "tool_use" => "tool_calls",
        reason if crate::translate::is_cut(reason) => "length",
        _ => "stop",
    }
}

fn update_anthropic_usage(usage: &mut UsageData, payload: &Value) {
    if let Some(input_tokens) = payload.get("input_tokens").and_then(Value::as_i64) {
        usage.input_tokens = input_tokens;
    }
    if let Some(output_tokens) = payload.get("output_tokens").and_then(Value::as_i64) {
        usage.output_tokens = output_tokens;
    }
    if let Some(cache_creation_input_tokens) = payload
        .get("cache_creation_input_tokens")
        .and_then(Value::as_i64)
    {
        usage.cache_creation_input_tokens = cache_creation_input_tokens;
    }
    if let Some(cache_read_input_tokens) = payload
        .get("cache_read_input_tokens")
        .and_then(Value::as_i64)
    {
        usage.cache_read_input_tokens = cache_read_input_tokens;
    }
}

/// A chat usage map (`prompt_tokens` / `completion_tokens` with the two
/// detail objects) into the relay's usage record. Missing fields keep what
/// earlier chunks recorded.
fn update_chat_usage(usage: &mut UsageData, payload: &Value) {
    if let Some(input_tokens) = payload.get("prompt_tokens").and_then(Value::as_i64) {
        usage.input_tokens = input_tokens;
    }
    if let Some(output_tokens) = payload.get("completion_tokens").and_then(Value::as_i64) {
        usage.output_tokens = output_tokens;
    }
    if let Some(cache_read_input_tokens) = payload
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_i64)
    {
        usage.cache_read_input_tokens = cache_read_input_tokens;
    }
    if let Some(reasoning_output_tokens) = payload
        .get("completion_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_i64)
    {
        usage.reasoning_output_tokens = reasoning_output_tokens;
    }
}

fn update_responses_usage(usage: &mut UsageData, payload: &Value) {
    if let Some(input_tokens) = payload.get("input_tokens").and_then(Value::as_i64) {
        usage.input_tokens = input_tokens;
    }
    if let Some(output_tokens) = payload.get("output_tokens").and_then(Value::as_i64) {
        usage.output_tokens = output_tokens;
    }
    if let Some(cache_read_input_tokens) = payload
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_i64)
    {
        usage.cache_read_input_tokens = cache_read_input_tokens;
    }
    if let Some(reasoning_output_tokens) = payload
        .get("output_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_i64)
    {
        usage.reasoning_output_tokens = reasoning_output_tokens;
    }
}

fn chat_usage(usage: &UsageData) -> Value {
    json!({
        "prompt_tokens": usage.input_tokens,
        "completion_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens + usage.output_tokens,
        "prompt_tokens_details": {"cached_tokens": usage.cache_read_input_tokens},
        "completion_tokens_details": {"reasoning_tokens": usage.reasoning_output_tokens}
    })
}

fn responses_usage(usage: &UsageData) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens + usage.output_tokens,
        "input_tokens_details": {"cached_tokens": usage.cache_read_input_tokens},
        "output_tokens_details": {"reasoning_tokens": usage.reasoning_output_tokens}
    })
}

fn int_field(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

fn web_search_query_from_action(action: &Value) -> String {
    if let Some(query) = action.get("query").and_then(Value::as_str) {
        return query.to_string();
    }
    action
        .get("queries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(object) => object.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

trait MapExt {
    fn is_empty(&self) -> bool;
}

impl MapExt for serde_json::Map<String, Value> {
    fn is_empty(&self) -> bool {
        serde_json::Map::is_empty(self)
    }
}

#[cfg(test)]
mod antigravity_chunk_tests {
    use super::AntigravityChunkState;
    use serde_json::json;

    #[test]
    fn a_gemini_chunk_becomes_a_chat_completion_chunk() {
        let mut state = AntigravityChunkState::new("gemini-4-neon-high");
        let chunk = state
            .chunk(&json!({
                "responseId": "resp-1",
                "candidates": [{"content": {"role": "model", "parts": [
                    {"text": "thinking", "thought": true},
                    {"text": "hello"}
                ]}}],
                "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 2,
                                  "thoughtsTokenCount": 3, "totalTokenCount": 12}
            }))
            .expect("a chunk");

        assert_eq!(chunk["id"], "resp-1");
        assert_eq!(chunk["object"], "chat.completion.chunk");
        assert_eq!(chunk["model"], "gemini-4-neon-high");
        let delta = &chunk["choices"][0]["delta"];
        // The role opens the stream once, on the first chunk.
        assert_eq!(delta["role"], "assistant");
        assert_eq!(delta["reasoning_content"], "thinking");
        assert_eq!(delta["content"], "hello");
        assert_eq!(chunk["usage"]["prompt_tokens"], 7);
        assert_eq!(
            chunk["usage"]["completion_tokens_details"]["reasoning_tokens"],
            3
        );
    }

    #[test]
    fn a_finish_chunk_carries_the_stop_reason_and_no_role_delta() {
        let mut state = AntigravityChunkState::new("gemini-4-neon");
        let _ = state.chunk(&json!({"candidates": [{"content": {"parts": [{"text": "x"}]}}]}));
        let chunk = state
            .chunk(&json!({"candidates": [{"content": {"parts": []}, "finishReason": "STOP"}]}))
            .expect("finish chunk");
        assert_eq!(chunk["choices"][0]["finish_reason"], "stop");
        assert!(
            chunk["choices"][0]["delta"].get("role").is_none(),
            "the role goes out once"
        );
    }

    #[test]
    fn a_function_call_chunk_numbers_its_tool_calls() {
        let mut state = AntigravityChunkState::new("gemini-4-neon");
        let chunk = state
            .chunk(&json!({"candidates": [{"content": {"parts": [
                {"functionCall": {"name": "a", "args": {}}},
                {"functionCall": {"name": "b", "args": {}}}
            ]}}]}))
            .expect("chunk");
        assert_eq!(chunk["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        assert_eq!(chunk["choices"][0]["delta"]["tool_calls"][1]["index"], 1);
        assert_eq!(
            chunk["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            "a"
        );
    }

    /// F1: a streamed call hands the client an id that carries the signature,
    /// so the next turn can replay it.
    #[test]
    fn a_streamed_call_carries_its_thought_signature_in_the_id() {
        let mut state = AntigravityChunkState::new("gemini-4-neon-low");
        let chunk = state
            .chunk(&json!({"candidates": [{"content": {"parts": [{
                "thoughtSignature": "sig-bytes",
                "functionCall": {"name": "w", "args": {}, "id": "call_1"}
            }]}}]}))
            .expect("chunk");
        let id = chunk["choices"][0]["delta"]["tool_calls"][0]["id"]
            .as_str()
            .expect("id");
        assert!(id.starts_with("call_1__ags__"), "{id}");
    }

    /// L6: a blocked prompt in a stream ends it as a content filter.
    #[test]
    fn a_blocked_prompt_ends_the_stream_as_a_content_filter() {
        let mut state = AntigravityChunkState::new("m");
        let chunk = state
            .chunk(&json!({"promptFeedback": {"blockReason": "SAFETY"}}))
            .expect("a finish chunk");
        assert_eq!(chunk["choices"][0]["finish_reason"], "content_filter");
    }

    #[test]
    fn a_chunk_with_nothing_to_say_is_dropped() {
        let mut state = AntigravityChunkState::new("gemini-4-neon");
        assert!(
            state
                .chunk(&json!({"candidates": [{"content": {"parts": []}}]}))
                .is_none()
        );
    }
}
