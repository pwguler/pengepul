use pengepul::streaming::{
    AnthropicStreamState, ChatStreamState, ResponsesStreamState, anthropic_sse_to_chat,
    anthropic_sse_to_responses, chat_sse_to_anthropic, cut_chat_stream, finish_chat_stream,
    parse_sse_events, responses_sse_to_anthropic, responses_sse_to_chat, responses_sse_to_payload,
};
use serde_json::{Value, json};

fn payload(chunk: &str) -> Value {
    let data = chunk
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&data).expect("valid SSE JSON payload")
}

#[test]
fn sse_parser_handles_crlf_and_preserves_data_spacing() {
    let events = parse_sse_events(&[
        b"event: delta\r\n".as_slice(),
        b"data:  leading space\r\n\r\n".as_slice(),
        b"data: second\r\n\r\n".as_slice(),
    ])
    .expect("parse events");

    assert_eq!(
        events,
        [
            ("delta".to_string(), " leading space".to_string()),
            ("message".to_string(), "second".to_string()),
        ]
    );
}

#[test]
fn sse_parser_handles_mixed_line_endings_and_unterminated_tail() {
    let events = parse_sse_events(&[
        b": ping\r\revent: first\rdata: one\rdata:  two\r\r",
        b"data: three\n\r\nevent: last\r\ndata: four\r\n\rdata: five",
    ])
    .expect("parse events");

    assert_eq!(
        events,
        [
            ("first".to_string(), "one\n two".to_string()),
            ("message".to_string(), "three".to_string()),
            ("last".to_string(), "four".to_string()),
            ("message".to_string(), "five".to_string()),
        ]
    );
}

#[test]
fn sse_parser_accepts_chunk_boundaries_inside_utf8_and_crlf() {
    let bytes = "event: delta\r\ndata: café\r\n\r\n".as_bytes();
    let chunks = bytes.chunks(1).collect::<Vec<_>>();
    assert_eq!(
        parse_sse_events(&chunks).expect("valid UTF-8 stream"),
        [("delta".to_string(), "café".to_string())]
    );
    assert!(parse_sse_events(&[b"data: \xc3", b"\n\n"]).is_err());
}

#[test]
fn responses_stream_to_anthropic_switches_content_blocks() {
    let mut state = AnthropicStreamState::new("gpt-5");
    let mut chunks = Vec::new();
    chunks.extend(responses_sse_to_anthropic(
        "response.created",
        &json!({}),
        &mut state,
    ));
    chunks.extend(responses_sse_to_anthropic(
        "response.reasoning_text.delta",
        &json!({"delta": "think"}),
        &mut state,
    ));
    chunks.extend(responses_sse_to_anthropic(
        "response.output_text.delta",
        &json!({"delta": "answer"}),
        &mut state,
    ));
    chunks.extend(responses_sse_to_anthropic(
        "response.completed",
        &json!({"response": {"usage": {"output_tokens": 2}}}),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(
        payloads
            .iter()
            .map(|payload| payload["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
    );
    assert_eq!(payloads[1]["index"], 0);
    assert_eq!(payloads[1]["content_block"]["type"], "thinking");
    assert_eq!(payloads[4]["index"], 1);
    assert_eq!(payloads[4]["content_block"]["type"], "text");
}

#[test]
fn anthropic_stream_to_responses_streams_function_call() {
    let mut state = ResponsesStreamState::new("claude-sonnet-4-6");
    let mut chunks = Vec::new();
    chunks.extend(anthropic_sse_to_responses(
        "content_block_start",
        &json!({
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": "toolu_1",
                "name": "get_weather",
                "input": {}
            }
        }),
        &mut state,
        "claude-sonnet-4-6",
    ));
    chunks.extend(anthropic_sse_to_responses(
        "content_block_delta",
        &json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"SF\"}"}}),
        &mut state,
        "claude-sonnet-4-6",
    ));
    chunks.extend(anthropic_sse_to_responses(
        "content_block_stop",
        &json!({"index": 0}),
        &mut state,
        "claude-sonnet-4-6",
    ));

    let payloads = chunks
        .iter()
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(
        payloads,
        [
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "toolu_1",
                    "call_id": "toolu_1",
                    "name": "get_weather",
                    "arguments": ""
                }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "toolu_1",
                "output_index": 0,
                "delta": "{\"city\":\"SF\"}"
            }),
            json!({
                "type": "response.function_call_arguments.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "toolu_1",
                    "call_id": "toolu_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"SF\"}"
                }
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "id": "toolu_1",
                    "call_id": "toolu_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"SF\"}"
                }
            }),
        ]
    );
}

#[test]
fn anthropic_stream_to_responses_streams_server_web_search() {
    let mut state = ResponsesStreamState::new("claude-sonnet-4-6");
    let chunks = anthropic_sse_to_responses(
        "content_block_start",
        &json!({
            "index": 0,
            "content_block": {
                "type": "server_tool_use",
                "id": "srv_1",
                "name": "web_search",
                "input": {"query": "latest Rust release"}
            }
        }),
        &mut state,
        "claude-sonnet-4-6",
    );

    assert_eq!(
        payload(&chunks[0]),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "type": "web_search_call",
                "id": "srv_1",
                "status": "completed",
                "action": {"type": "search", "query": "latest Rust release"}
            }
        })
    );
}

#[test]
fn anthropic_stream_to_responses_uses_distinct_indexes_for_mixed_outputs() {
    let mut state = ResponsesStreamState::new("claude-sonnet-4-6");
    let mut chunks = Vec::new();
    chunks.extend(anthropic_sse_to_responses(
        "content_block_start",
        &json!({
            "index": 0,
            "content_block": {
                "type": "server_tool_use",
                "id": "srv_1",
                "name": "web_search",
                "input": {"query": "latest Rust release"}
            }
        }),
        &mut state,
        "claude-sonnet-4-6",
    ));
    chunks.extend(anthropic_sse_to_responses(
        "content_block_start",
        &json!({"index": 1, "content_block": {"type": "text", "text": ""}}),
        &mut state,
        "claude-sonnet-4-6",
    ));

    let payloads = chunks
        .iter()
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(payloads[0]["output_index"], 0);
    assert_eq!(payloads[1]["output_index"], 1);
    assert_eq!(payloads[2]["output_index"], 1);
}

#[test]
fn anthropic_stream_to_chat_streams_text_and_usage() {
    let mut state = ChatStreamState::new("claude-sonnet-4-6");
    let mut chunks = Vec::new();
    chunks.extend(anthropic_sse_to_chat(
        "message_start",
        &json!({"message": {"usage": {"input_tokens": 2}}}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "content_block_delta",
        &json!({"index": 0, "delta": {"type": "text_delta", "text": "pong"}}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "message_delta",
        &json!({"delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "message_stop",
        &json!({}),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .filter(|chunk| chunk.starts_with("data: {"))
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(payloads[0]["choices"][0]["delta"]["role"], "assistant");
    assert_eq!(payloads[1]["choices"][0]["delta"]["content"], "pong");
    assert_eq!(payloads[2]["choices"][0]["finish_reason"], "stop");
    assert_eq!(payloads[3]["choices"], json!([]));
    assert_eq!(payloads[3]["usage"]["prompt_tokens"], 2);
    assert_eq!(payloads[3]["usage"]["completion_tokens"], 3);
    assert!(chunks.iter().any(|chunk| chunk == "data: [DONE]\n\n"));
}

#[test]
fn anthropic_stream_to_chat_keeps_server_tool_blocks_out_of_tool_calls() {
    // A server tool runs upstream: the client must not see a call it would try to
    // dispatch, and the tool's streamed input has no tool call to extend.
    let mut state = ChatStreamState::new("claude-sonnet-4-6");
    let mut chunks = Vec::new();
    chunks.extend(anthropic_sse_to_chat(
        "message_start",
        &json!({}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "content_block_start",
        &json!({
            "index": 0,
            "content_block": {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {}}
        }),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "content_block_delta",
        &json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"query\":\"rust\"}"}}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "content_block_start",
        &json!({
            "index": 1,
            "content_block": {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []}
        }),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "content_block_delta",
        &json!({"index": 2, "delta": {"type": "text_delta", "text": "Rust 1.96"}}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "message_delta",
        &json!({"delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .filter(|chunk| chunk.starts_with("data: {"))
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert!(
        payloads
            .iter()
            .all(|p| p["choices"][0]["delta"].get("tool_calls").is_none()),
        "a server tool reached the client as a tool call: {payloads:?}"
    );
    assert!(
        payloads
            .iter()
            .any(|p| p["choices"][0]["delta"]["content"] == "Rust 1.96")
    );
    assert!(
        payloads
            .iter()
            .any(|p| p["choices"][0]["finish_reason"] == "stop")
    );
}

#[test]
fn anthropic_stream_to_chat_streams_tool_use() {
    let mut state = ChatStreamState::new("claude-sonnet-4-6");
    let mut chunks = Vec::new();
    chunks.extend(anthropic_sse_to_chat(
        "message_start",
        &json!({}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "content_block_start",
        &json!({
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": "toolu_1",
                "name": "get_weather",
                "input": {}
            }
        }),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "content_block_delta",
        &json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"SF\"}"}}),
        &mut state,
    ));
    chunks.extend(anthropic_sse_to_chat(
        "message_delta",
        &json!({"delta": {"stop_reason": "tool_use"}}),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(
        payloads[1]["choices"][0]["delta"]["tool_calls"],
        json!([{
            "index": 0,
            "id": "toolu_1",
            "type": "function",
            "function": {"name": "get_weather", "arguments": ""}
        }])
    );
    assert_eq!(
        payloads[2]["choices"][0]["delta"]["tool_calls"],
        json!([{"index": 0, "function": {"arguments": "{\"city\":\"SF\"}"}}])
    );
    assert_eq!(payloads[3]["choices"][0]["finish_reason"], "tool_calls");
}

#[test]
fn anthropic_stream_to_responses_streams_text_and_completion() {
    let mut state = ResponsesStreamState::new("claude-sonnet-4-6");
    let mut chunks = Vec::new();
    chunks.extend(anthropic_sse_to_responses(
        "message_start",
        &json!({"message": {"usage": {"input_tokens": 2}}}),
        &mut state,
        "claude-sonnet-4-6",
    ));
    chunks.extend(anthropic_sse_to_responses(
        "content_block_start",
        &json!({"index": 0, "content_block": {"type": "text", "text": ""}}),
        &mut state,
        "claude-sonnet-4-6",
    ));
    chunks.extend(anthropic_sse_to_responses(
        "content_block_delta",
        &json!({"index": 0, "delta": {"type": "text_delta", "text": "pong"}}),
        &mut state,
        "claude-sonnet-4-6",
    ));
    chunks.extend(anthropic_sse_to_responses(
        "message_delta",
        &json!({"usage": {"output_tokens": 3}}),
        &mut state,
        "claude-sonnet-4-6",
    ));
    chunks.extend(anthropic_sse_to_responses(
        "message_stop",
        &json!({}),
        &mut state,
        "claude-sonnet-4-6",
    ));

    let payloads = chunks
        .iter()
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(payloads[1]["type"], "response.output_item.added");
    assert_eq!(payloads[2]["type"], "response.content_part.added");
    assert_eq!(payloads[3]["type"], "response.output_text.delta");
    assert_eq!(payloads[3]["delta"], "pong");
    assert_eq!(payloads[4]["type"], "response.completed");
    assert_eq!(payloads[4]["response"]["usage"]["input_tokens"], 2);
    assert_eq!(payloads[4]["response"]["usage"]["output_tokens"], 3);
}

#[test]
fn responses_sse_to_payload_drains_text_tools_and_usage() {
    let payload = responses_sse_to_payload(
        &[concat!(
            "event: response.output_item.done\n",
            "data: {\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"query\":\"latest docs\"}}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"delta\":\"found it\"}\n\n",
            "event: response.function_call_arguments.done\n",
            "data: {\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"SF\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()],
        "gpt-5.4",
    )
    .expect("drain SSE");

    assert_eq!(payload["id"], "resp_1");
    assert_eq!(payload["output_text"], "found it");
    assert_eq!(
        payload["output"],
        json!([
            {
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
                "action": {"type": "search", "query": "latest docs"}
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "found it"}]
            },
            {
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": "{\"city\":\"SF\"}"
            }
        ])
    );
    assert_eq!(
        payload["usage"],
        json!({"input_tokens": 1, "output_tokens": 2})
    );
}

#[test]
fn responses_sse_to_payload_exposes_upstream_error_without_content() {
    let payload = responses_sse_to_payload(
        &[concat!(
            "event: response.failed\n",
            "data: {\"error\":{\"message\":\"model overloaded\"}}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()],
        "gpt-5.4",
    )
    .expect("drain SSE");

    assert_eq!(
        payload["error"],
        json!({"message": "model overloaded", "type": "upstream_error"})
    );
}

#[test]
fn responses_sse_to_payload_rejects_streams_without_a_valid_terminal() {
    for stream in [
        "",
        "data: [DONE]\n\n",
        "event: response.output_text.delta\ndata: {\"delta\":\"cut\"}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"delta\":\"{\"}\n\ndata: [DONE]\n\n",
        "event: response.completed\ndata: {\"response\":",
        "event: response.completed\ndata: {\"response\":null}",
        "event: response.completed\ndata: {}",
        r#"data: {"type":"response.completed","sequence_number":3}"#,
        "event: response.done\ndata: {\"response\":{\"status\":\"failed\"}}",
        "event: response.done\ndata: {\"response\":{\"status\":\"in_progress\"}}",
        "event: response.failed\ndata: {}",
    ] {
        let body = responses_sse_to_payload(&[stream.as_bytes()], "gpt-5").unwrap();
        assert_eq!(
            body["error"]["type"], "upstream_error",
            "{stream:?}: {body}"
        );
        assert!(body.get("status").is_none(), "{body}");
    }
}

#[test]
fn responses_sse_to_payload_accepts_flat_terminal_with_incomplete_status() {
    let body = responses_sse_to_payload(
        &[b"event: response.completed\ndata: {\"status\":\"incomplete\",\"id\":\"resp_3\"}"],
        "gpt-5",
    )
    .unwrap();
    assert_eq!(body["id"], "resp_3");
    assert_eq!(body["status"], "incomplete");
}

#[test]
fn responses_sse_to_payload_failure_overrides_partial_output() {
    let partial = concat!(
        "event: response.output_text.delta\ndata: {\"delta\":\"cut\"}\n\n",
        "event: response.output_item.done\ndata: {\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\"}}\n\n"
    );
    for failure in [
        "event: response.failed\ndata: {\"response\":{\"error\":{\"message\":\"overloaded\"}}}",
        "event: response.failed\ndata: {\"error\":\"overloaded\"}",
        "event: error\ndata: {\"message\":\"overloaded\"}",
        "event: error\ndata: {\"message\":\"overloaded\"}\n\nevent: response.completed\ndata: {\"status\":\"completed\"}",
        r#"data: {"type":"response.failed","error":{"message":"overloaded"}}"#,
        r#"data: {"error":{"message":"overloaded"}}"#,
        r#"data: {"type":"response.done","response":{"status":"failed","error":{"message":"overloaded"}}}"#,
    ] {
        let body = responses_sse_to_payload(&[partial.as_bytes(), failure.as_bytes()], "gpt-5")
            .expect("decode failure");
        assert_eq!(
            body,
            json!({"error": {"message": "overloaded", "type": "upstream_error"}}),
            "{failure}"
        );
    }
}

#[test]
fn responses_sse_to_payload_preserves_incomplete_response_and_partial_text() {
    let body = responses_sse_to_payload(
        &[concat!(
            "event: response.output_text.delta\ndata: {\"delta\":\"partial\"}\n\n",
            "event: response.incomplete\n",
            r#"data: {"response":{"id":"resp_cut","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":7}}}"#
        )
        .as_bytes()],
        "gpt-5",
    )
    .unwrap();
    assert_eq!(body["status"], "incomplete");
    assert_eq!(body["id"], "resp_cut");
    assert_eq!(body["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(body["usage"]["output_tokens"], 7);
    assert_eq!(body["output_text"], "partial");
}

#[test]
fn partial_text_survives_incomplete_output_with_reasoning_exactly_once() {
    use pengepul::translate::{responses_to_anthropic_message, responses_to_chat_completion};

    for has_text in [false, true] {
        let mut output = vec![json!({"type":"reasoning","summary":[{"text":"thinking"}]})];
        if has_text {
            output.push(
                json!({"type":"message","content":[{"type":"output_text","text":"partial"}]}),
            );
        }
        let raw = format!(
            "event: response.output_text.delta\ndata: {{\"delta\":\"partial\"}}\n\nevent: response.incomplete\ndata: {}\n\n",
            json!({"response":{"id":"cut","output":output}})
        );
        let body = responses_sse_to_payload(&[raw.as_bytes()], "gpt-5").unwrap();
        let chat = responses_to_chat_completion(&body, "gpt-5");
        assert_eq!(chat["choices"][0]["message"]["content"], "partial");
        let message = responses_to_anthropic_message(&body, "gpt-5");
        assert_eq!(
            message["content"],
            json!([{"type":"thinking","thinking":"thinking"},{"type":"text","text":"partial"}])
        );
        assert_eq!(message["stop_reason"], "max_tokens");
    }
}

#[test]
fn responses_sse_to_payload_recognizes_data_only_events_and_done() {
    let body = responses_sse_to_payload(
        &[concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
            r#"data: {"type":"response.done","response":{"id":"resp_2","status":"completed","error":null,"output":[{"id":"msg_2"}]}}"#
        )
        .as_bytes()],
        "gpt-5",
    )
    .unwrap();
    assert_eq!(body["id"], "resp_2");
    assert_eq!(body["output_text"], "ok");
    assert_eq!(body["output"], json!([{"id":"msg_2"}]));
}

#[test]
fn responses_stream_to_chat_streams_text_and_usage() {
    let mut state = ChatStreamState::new("gpt-5.4");
    let mut chunks = Vec::new();
    chunks.extend(responses_sse_to_chat(
        "response.created",
        &json!({}),
        &mut state,
    ));
    chunks.extend(responses_sse_to_chat(
        "response.output_text.delta",
        &json!({"delta": "ok"}),
        &mut state,
    ));
    chunks.extend(responses_sse_to_chat(
        "response.completed",
        &json!({"response": {"usage": {"input_tokens": 1, "output_tokens": 2}}}),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .filter(|chunk| chunk.starts_with("data: {"))
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(payloads[0]["choices"][0]["delta"]["role"], "assistant");
    assert_eq!(payloads[1]["choices"][0]["delta"]["content"], "ok");
    assert_eq!(payloads[2]["choices"][0]["finish_reason"], "stop");
    assert_eq!(payloads[3]["choices"], json!([]));
    assert_eq!(payloads[3]["usage"]["prompt_tokens"], 1);
    assert_eq!(payloads[3]["usage"]["completion_tokens"], 2);
    assert!(chunks.iter().any(|chunk| chunk == "data: [DONE]\n\n"));
}

#[test]
fn responses_stream_to_anthropic_streams_web_search_call() {
    let mut state = AnthropicStreamState::new("gpt-5.4");
    let chunks = responses_sse_to_anthropic(
        "response.output_item.added",
        &json!({
            "output_index": 0,
            "item": {
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
                "action": {"type": "search", "query": "latest Rust release"}
            }
        }),
        &mut state,
    );

    assert_eq!(
        payload(&chunks[0]),
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "server_tool_use",
                "id": "ws_1",
                "name": "web_search",
                "input": {"query": "latest Rust release"}
            }
        })
    );
}

#[test]
fn responses_stream_to_anthropic_preserves_web_search_queries() {
    let mut state = AnthropicStreamState::new("gpt-5.4");
    let chunks = responses_sse_to_anthropic(
        "response.output_item.added",
        &json!({
            "output_index": 0,
            "item": {
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
                "action": {
                    "type": "search",
                    "queries": ["latest Rust release", "Rust 1.95 docs"]
                }
            }
        }),
        &mut state,
    );

    assert_eq!(
        payload(&chunks[0])["content_block"]["input"],
        json!({"query": "latest Rust release\nRust 1.95 docs"})
    );
}

#[test]
fn responses_stream_to_anthropic_dedupes_web_search_done_after_added() {
    let mut state = AnthropicStreamState::new("gpt-5.4");
    let added = responses_sse_to_anthropic(
        "response.output_item.added",
        &json!({
            "output_index": 0,
            "item": {
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
                "action": {"type": "search", "query": "latest Rust release"}
            }
        }),
        &mut state,
    );
    let done = responses_sse_to_anthropic(
        "response.output_item.done",
        &json!({
            "output_index": 0,
            "item": {
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
                "action": {"type": "search", "query": "latest Rust release"}
            }
        }),
        &mut state,
    );

    assert_eq!(added.len(), 1);
    assert!(done.is_empty());
}

#[test]
fn responses_stream_to_chat_streams_function_call() {
    let mut state = ChatStreamState::new("gpt-5.4");
    let mut chunks = Vec::new();
    chunks.extend(responses_sse_to_chat(
        "response.created",
        &json!({}),
        &mut state,
    ));
    chunks.extend(responses_sse_to_chat(
        "response.output_item.added",
        &json!({
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": ""
            }
        }),
        &mut state,
    ));
    chunks.extend(responses_sse_to_chat(
        "response.function_call_arguments.delta",
        &json!({"output_index": 0, "delta": "{\"city\":\"SF\"}"}),
        &mut state,
    ));
    chunks.extend(responses_sse_to_chat(
        "response.completed",
        &json!({"response": {}}),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .filter(|chunk| chunk.starts_with("data: {"))
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(
        payloads[1]["choices"][0]["delta"]["tool_calls"],
        json!([{
            "index": 0,
            "id": "call_1",
            "type": "function",
            "function": {"name": "get_weather", "arguments": ""}
        }])
    );
    assert_eq!(
        payloads[2]["choices"][0]["delta"]["tool_calls"],
        json!([{"index": 0, "function": {"arguments": "{\"city\":\"SF\"}"}}])
    );
    assert_eq!(payloads[3]["choices"][0]["finish_reason"], "tool_calls");
}

#[test]
fn responses_stream_to_chat_uses_done_function_arguments_when_no_delta() {
    let mut state = ChatStreamState::new("gpt-5.4");
    let mut chunks = Vec::new();
    chunks.extend(responses_sse_to_chat(
        "response.output_item.added",
        &json!({
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": ""
            }
        }),
        &mut state,
    ));
    chunks.extend(responses_sse_to_chat(
        "response.function_call_arguments.done",
        &json!({
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": "{\"city\":\"SF\"}"
            }
        }),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(
        payloads[1]["choices"][0]["delta"]["tool_calls"],
        json!([{"index": 0, "function": {"arguments": "{\"city\":\"SF\"}"}}])
    );
}

#[test]
fn responses_stream_to_anthropic_uses_done_function_arguments_when_no_delta() {
    let mut state = AnthropicStreamState::new("gpt-5.4");
    let mut chunks = Vec::new();
    chunks.extend(responses_sse_to_anthropic(
        "response.output_item.added",
        &json!({
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": ""
            }
        }),
        &mut state,
    ));
    chunks.extend(responses_sse_to_anthropic(
        "response.function_call_arguments.done",
        &json!({
            "output_index": 0,
            "item": {
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": "{\"city\":\"SF\"}"
            }
        }),
        &mut state,
    ));

    let payloads = chunks
        .iter()
        .map(|chunk| payload(chunk))
        .collect::<Vec<_>>();
    assert_eq!(
        payloads[1],
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"SF\"}"}
        })
    );
}

#[test]
fn anthropic_mid_stream_error_terminates_the_chat_stream() {
    // Anthropic emits `event: error` and then stops. Without a terminal chunk an
    // OpenAI-shaped client waits forever for [DONE].
    let mut state = ChatStreamState::new("claude-sonnet-4-6");
    let out = anthropic_sse_to_chat(
        "error",
        &json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        &mut state,
    );

    let joined = out.join("");
    assert!(
        joined.contains("Overloaded"),
        "error text must reach the client: {joined}"
    );
    assert!(
        joined.contains("data: [DONE]"),
        "stream must terminate with the sentinel: {joined}"
    );
}

#[test]
fn codex_response_failed_terminates_the_chat_stream() {
    let mut state = ChatStreamState::new("gpt-5.4");
    let out = responses_sse_to_chat(
        "response.failed",
        &json!({"response": {"error": {"code": "server_error", "message": "boom"}}}),
        &mut state,
    );

    let joined = out.join("");
    assert!(
        joined.contains("boom"),
        "error text must reach the client: {joined}"
    );
    assert!(
        joined.contains("data: [DONE]"),
        "stream must terminate with the sentinel: {joined}"
    );
}

#[test]
fn a_chat_stream_opens_and_closes_a_messages_message() {
    let mut state = AnthropicStreamState::new("glm-5.3");

    let first = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"role": "assistant", "content": "po"}}]}),
        &mut state,
    );
    // No event in this dialect opens a message, so the first chunk does.
    assert!(first[0].contains("message_start"), "{first:?}");
    assert!(first[1].contains("content_block_start"), "{first:?}");
    assert!(first[2].contains("text_delta"), "{first:?}");

    let second = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"content": "ng"}}]}),
        &mut state,
    );
    // The block is already open, so only the delta goes out.
    assert_eq!(second.len(), 1, "{second:?}");
    assert!(second[0].contains("\"text\":\"ng\""), "{second:?}");

    let finish = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        &mut state,
    );
    assert!(finish[0].contains("content_block_stop"), "{finish:?}");
    // The message is not closed yet: usage commonly follows finish_reason,
    // and closing here reported zero output tokens for every turn.
    assert!(
        !finish.join("").contains("message_stop"),
        "closed too early: {finish:?}"
    );

    let trailing = chat_sse_to_anthropic(
        &json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 2}}),
        &mut state,
    );
    assert!(trailing.is_empty(), "{trailing:?}");

    let tail = finish_chat_stream(&mut state).join("");
    assert!(tail.contains("\"stop_reason\":\"end_turn\""), "{tail}");
    assert!(tail.contains("\"output_tokens\":2"), "{tail}");
    assert!(tail.contains("message_stop"), "{tail}");

    // Closing twice is not a second message.
    assert!(finish_chat_stream(&mut state).is_empty());
}

#[test]
fn a_chat_stream_tool_call_becomes_one_tool_use_block() {
    let mut state = AnthropicStreamState::new("glm-5.3");

    let open = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "call_1",
            "function": {"name": "read", "arguments": ""}
        }]}}]}),
        &mut state,
    );
    assert!(
        !open.join("").contains("content_block"),
        "no block opens mid-call: {open:?}"
    );

    let piece = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "function": {"arguments": "{\"path\":\"a.txt\"}"}
        }]}}]}),
        &mut state,
    );
    assert!(piece.is_empty(), "{piece:?}");

    let content = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        &mut state,
    )
    .join("");
    let stream = format!("{content}{}", finish_chat_stream(&mut state).join(""));

    assert!(stream.contains("\"type\":\"tool_use\""), "{stream}");
    assert!(stream.contains("\"id\":\"call_1\""), "{stream}");
    assert!(stream.contains("\"name\":\"read\""), "{stream}");
    assert!(stream.contains("input_json_delta"), "{stream}");
    assert!(stream.contains("a.txt"), "{stream}");
    assert!(stream.contains("\"stop_reason\":\"tool_use\""), "{stream}");
}

#[test]
fn a_stream_that_never_finishes_still_hands_over_its_tool_calls() {
    // A gateway that ends on [DONE] alone, with no finish_reason. Buffering
    // the calls turned this from partial content into total silent loss, so
    // the stream end is where the message closes. (A stream cut before
    // [DONE] ends in an error event instead: `cut_chat_stream`.)
    let mut state = AnthropicStreamState::new("glm-5.3");

    let _ = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "call_1",
            "function": {"name": "Read", "arguments": "{\"path\":\"a\"}"}
        }]}}]}),
        &mut state,
    );

    let tail = finish_chat_stream(&mut state).join("");

    assert!(
        tail.contains("\"id\":\"call_1\""),
        "the call was lost: {tail}"
    );
    assert!(tail.contains("input_json_delta"), "{tail}");
    assert!(tail.contains("content_block_stop"), "{tail}");
    assert!(tail.contains("\"stop_reason\":\"tool_use\""), "{tail}");
    assert!(
        tail.contains("message_stop"),
        "the turn never closed: {tail}"
    );
}

#[test]
fn an_empty_tool_call_entry_makes_no_block_and_no_tool_use() {
    // An entry carrying neither id, name nor arguments is not a call.
    // Creating one produced a block with an empty name that the client then
    // tried to run, and forced stop_reason to tool_use on a turn the
    // upstream had ended with stop.
    let mut state = AnthropicStreamState::new("glm-5.3");

    let _ = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [{"index": 0}]}}]}),
        &mut state,
    );
    let _ = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]}),
        &mut state,
    );
    let tail = finish_chat_stream(&mut state).join("");

    assert!(!tail.contains("tool_use"), "{tail}");
    assert!(tail.contains("\"stop_reason\":\"end_turn\""), "{tail}");
}

#[test]
fn tool_calls_without_an_index_stay_separate() {
    // `index` is optional. Defaulting it to 0 merged distinct calls into
    // one and concatenated their arguments into unparseable JSON.
    let mut state = AnthropicStreamState::new("glm-5.3");

    let _ = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [
            {"id": "call_a", "function": {"name": "Read", "arguments": "{\"path\":\"a\"}"}},
            {"id": "call_b", "function": {"name": "Grep", "arguments": "{\"q\":\"z\"}"}}
        ]}}]}),
        &mut state,
    );
    // The blocks go out with the finish chunk; only the closing tail waits
    // for the stream to end.
    let content = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        &mut state,
    )
    .join("");
    let tail = format!("{content}{}", finish_chat_stream(&mut state).join(""));

    assert!(tail.contains("call_a") && tail.contains("call_b"), "{tail}");
    assert!(tail.contains("Read") && tail.contains("Grep"), "{tail}");
    assert_eq!(
        tail.matches("event: content_block_start").count(),
        2,
        "{tail}"
    );
    assert!(
        !tail.contains(r#"{\"path\":\"a\"}{\"q\":\"z\"}"#),
        "arguments were concatenated: {tail}"
    );
}

#[test]
fn tool_arguments_sent_as_an_object_are_not_dropped() {
    // vLLM, Ollama and proxies in front of them send the object itself.
    let mut state = AnthropicStreamState::new("glm-5.3");

    let _ = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "call_1",
            "function": {"name": "Read", "arguments": {"path": "a.txt"}}
        }]}}]}),
        &mut state,
    );
    // The blocks go out with the finish chunk; only the closing tail waits
    // for the stream to end.
    let content = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        &mut state,
    )
    .join("");
    let tail = format!("{content}{}", finish_chat_stream(&mut state).join(""));

    assert!(tail.contains("input_json_delta"), "{tail}");
    assert!(tail.contains("a.txt"), "the arguments were dropped: {tail}");
}

#[test]
fn parallel_tool_calls_each_get_a_whole_block() {
    // A gateway may announce every call in one chunk and only then stream
    // their arguments. Opening a block per announcement closed the first
    // call before its own arguments arrived, and a client that finalizes on
    // content_block_stop then ran that tool with an empty input.
    let mut state = AnthropicStreamState::new("glm-5.3");

    let opened = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "a", "function": {"name": "Read", "arguments": ""}},
            {"index": 1, "id": "b", "function": {"name": "Grep", "arguments": ""}}
        ]}}]}),
        &mut state,
    );
    let late = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "{\"path\":\"a.txt\"}"}}
        ]}}]}),
        &mut state,
    );
    let stream = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        &mut state,
    )
    .join("");

    assert!(!opened.join("").contains("content_block"), "{opened:?}");
    assert!(late.is_empty(), "{late:?}");

    for index in [0, 1] {
        assert_eq!(
            stream
                .matches(&format!(
                    "\"index\":{index},\"type\":\"content_block_start\""
                ))
                .count(),
            1,
            "block {index} must start once: {stream}"
        );
        assert_eq!(
            stream
                .matches(&format!(
                    "\"index\":{index},\"type\":\"content_block_stop\""
                ))
                .count(),
            1,
            "block {index} must stop once: {stream}"
        );
    }
    assert!(
        stream.contains("\"id\":\"a\"") && stream.contains("\"id\":\"b\""),
        "{stream}"
    );

    // The first call's arguments land inside the first call's own block,
    // which is the whole point: everything before block 1 opens.
    let block_zero = stream
        .split("\"index\":1,\"type\":\"content_block_start\"")
        .next()
        .expect("the first block");
    assert!(
        block_zero.contains("input_json_delta") && block_zero.contains("a.txt"),
        "the first call's arguments did not land in its own block: {stream}"
    );
}

#[test]
fn a_chat_stream_reasoning_delta_becomes_a_thinking_block() {
    let mut state = AnthropicStreamState::new("glm-5.3");

    let chunks = chat_sse_to_anthropic(
        &json!({"choices": [{"delta": {"reasoning_content": "hmm"}}]}),
        &mut state,
    );

    assert!(
        chunks.iter().any(|c| c.contains("\"type\":\"thinking\"")),
        "{chunks:?}"
    );
    assert!(
        chunks.iter().any(|c| c.contains("thinking_delta")),
        "{chunks:?}"
    );
}

#[test]
fn a_stream_cut_before_it_started_still_ends_in_an_error_event() {
    // R8: a 200 whose body carried nothing (or only empty chunks) left the
    // client an empty stream with no reason. It gets the error event, once.
    let mut state = AnthropicStreamState::new("glm-5.3");
    let tail = cut_chat_stream(&mut state).join("");
    assert!(tail.contains("event: error"), "{tail}");
    assert!(!tail.contains("message_stop"), "{tail}");
    assert!(cut_chat_stream(&mut state).is_empty());
}

#[test]
fn a_finished_stream_that_carried_nothing_is_still_a_whole_message() {
    // N1: a gateway that answers 200 with `[DONE]` alone finished an empty
    // reply. The Messages client gets the whole empty message, once, instead
    // of no event at all.
    let mut state = AnthropicStreamState::new("glm-5.3");
    let tail = finish_chat_stream(&mut state).join("");
    let start = tail.find("event: message_start").expect("message_start");
    let stop = tail.find("event: message_stop").expect("message_stop");
    assert!(start < stop, "{tail}");
    assert!(tail.contains("\"stop_reason\":\"end_turn\""), "{tail}");
    assert!(finish_chat_stream(&mut state).is_empty());
}

#[test]
fn a_chat_stream_cut_by_the_context_window_finishes_with_length() {
    let mut state = ChatStreamState::new("claude-sonnet-4-5");
    let mut chunks = anthropic_sse_to_chat(
        "message_start",
        &json!({"message": {"usage": {"input_tokens": 2}}}),
        &mut state,
    );
    chunks.extend(anthropic_sse_to_chat(
        "message_delta",
        &json!({"delta": {"stop_reason": "model_context_window_exceeded"},
                "usage": {"output_tokens": 3}}),
        &mut state,
    ));
    let finish = chunks
        .iter()
        .filter(|chunk| chunk.starts_with("data: {"))
        .map(|chunk| payload(chunk))
        .find_map(|chunk| {
            chunk["choices"][0]["finish_reason"]
                .as_str()
                .map(str::to_string)
        });
    assert_eq!(finish.as_deref(), Some("length"));
}
