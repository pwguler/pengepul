use pengepul::translate::{
    anthropic_to_chat_request, anthropic_to_openai, anthropic_to_responses,
    anthropic_to_responses_request, chat_to_anthropic_message, chat_to_responses_request,
    openai_to_anthropic, responses_to_anthropic, responses_to_anthropic_message,
};
use serde_json::json;

#[test]
fn anthropic_web_search_response_translates_to_chat_as_text() {
    // A server tool ran upstream: the Chat client gets the answer, never a call it
    // would try to dispatch.
    let out = anthropic_to_openai(
        &json!({
            "id": "msg_1",
            "content": [
                {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "rust"}},
                {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []},
                {"type": "text", "text": "Rust 1.96"}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        }),
        "claude-sonnet-4-6",
    );

    let message = &out["choices"][0]["message"];
    assert_eq!(message["content"], "Rust 1.96");
    assert!(message.get("tool_calls").is_none(), "{out}");
    assert_eq!(out["choices"][0]["finish_reason"], "stop");
}

#[test]
fn openai_chat_to_anthropic_translates_tools_and_system() {
    let out = openai_to_anthropic(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [
            {"role": "system", "content": "Be terse."},
            {"role": "user", "content": "weather?"},
            {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"SF\"}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_1", "content": "sunny"}
        ],
        "max_completion_tokens": 256,
        "reasoning_effort": "high"
    }));

    assert_eq!(out["model"], "claude-sonnet-4-6");
    assert_eq!(out["max_tokens"], 256);
    assert_eq!(
        out["system"],
        json!([{"type": "text", "text": "Be terse."}])
    );
    assert_eq!(out["thinking"]["budget_tokens"], 24576);
    assert_eq!(out["messages"][1]["content"][0]["type"], "tool_use");
    assert_eq!(out["messages"][2]["content"][0]["type"], "tool_result");
}

#[test]
fn openai_chat_to_anthropic_translates_web_search_tool() {
    let out = openai_to_anthropic(&json!({
        "model": "sonnet",
        "messages": [{"role": "user", "content": "latest docs?"}],
        "tools": [{
            "type": "web_search",
            "max_uses": 2,
            "filters": {"allowed_domains": ["docs.anthropic.com"]},
            "user_location": {"type": "approximate", "city": "Jakarta", "country": "ID"}
        }],
        "tool_choice": {"type": "web_search"}
    }));

    assert_eq!(
        out["tools"],
        json!([{
            "type": "web_search_20250305",
            "name": "web_search",
            "max_uses": 2,
            "allowed_domains": ["docs.anthropic.com"],
            "user_location": {"type": "approximate", "city": "Jakarta", "country": "ID"}
        }])
    );
    assert_eq!(
        out["tool_choice"],
        json!({"type": "tool", "name": "web_search"})
    );
}

#[test]
fn openai_chat_to_anthropic_preserves_explicit_web_search_version() {
    let out = openai_to_anthropic(&json!({
        "model": "sonnet",
        "messages": [{"role": "user", "content": "latest docs?"}],
        "tools": [{"type": "web_search_20250305", "name": "web_search"}]
    }));

    assert_eq!(
        out["tools"],
        json!([{"type": "web_search_20250305", "name": "web_search"}])
    );
}

#[test]
fn openai_image_content_translates_to_anthropic_sources() {
    let out = openai_to_anthropic(&json!({
        "model": "sonnet",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "inspect"},
                {"type": "image_url", "image_url": {"url": "https://example.com/image.png"}},
                {"type": "input_image", "image_url": "data:image/png;base64,aGVsbG8="}
            ]
        }]
    }));

    assert_eq!(
        out["messages"][0]["content"][1],
        json!({"type": "image", "source": {"type": "url", "url": "https://example.com/image.png"}})
    );
    assert_eq!(
        out["messages"][0]["content"][2],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}})
    );
}

#[test]
fn anthropic_images_translate_to_responses_input_images() {
    let out = anthropic_to_responses_request(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "inspect"},
                {"type": "image", "source": {"type": "url", "url": "https://example.com/image.png"}},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}}
            ]
        }]
    }));

    assert_eq!(
        out["input"],
        json!([{
            "role": "user",
            "content": [
                {"type": "input_text", "text": "inspect"},
                {"type": "input_image", "image_url": "https://example.com/image.png"},
                {"type": "input_image", "image_url": "data:image/png;base64,aGVsbG8="}
            ]
        }])
    );
}

#[test]
fn chat_and_anthropic_requests_translate_to_responses_shape() {
    let chat = chat_to_responses_request(&json!({
        "model": "gpt-5.4",
        "messages": [
            {"role": "developer", "content": "Be exact."},
            {"role": "user", "content": "hi"}
        ],
        "reasoning_effort": "medium"
    }));
    assert_eq!(chat["instructions"], "Be exact.");
    assert_eq!(chat["input"], json!([{"role": "user", "content": "hi"}]));
    assert_eq!(chat["reasoning"], json!({"effort": "medium"}));

    let anthropic = anthropic_to_responses_request(&json!({
        "model": "claude-sonnet-4-6",
        "system": [{"type": "text", "text": "Be exact."}],
        "max_tokens": 100,
        "thinking": {"type": "enabled", "budget_tokens": 9000},
        "messages": [{"role": "user", "content": "hi"}]
    }));
    assert_eq!(anthropic["instructions"], "Be exact.");
    assert_eq!(anthropic["max_output_tokens"], 100);
    assert_eq!(anthropic["reasoning"], json!({"effort": "high"}));
}

#[test]
fn responses_request_translates_tools_to_anthropic() {
    let web = responses_to_anthropic(&json!({
        "model": "sonnet",
        "input": "latest docs?",
        "tools": [{
            "type": "web_search",
            "filters": {"blocked_domains": ["example.com"]},
            "user_location": {"type": "approximate", "country": "US"}
        }],
        "tool_choice": "auto"
    }));
    assert_eq!(
        web["tools"],
        json!([{
            "type": "web_search_20250305",
            "name": "web_search",
            "blocked_domains": ["example.com"],
            "user_location": {"type": "approximate", "country": "US"}
        }])
    );
    assert_eq!(web["tool_choice"], json!({"type": "auto"}));

    let function = responses_to_anthropic(&json!({
        "model": "sonnet",
        "input": "weather?",
        "tools": [{
            "type": "function",
            "name": "get_weather",
            "description": "Get weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
        }]
    }));
    assert_eq!(
        function["tools"],
        json!([{
            "name": "get_weather",
            "description": "Get weather",
            "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
        }])
    );
}

#[test]
fn parallel_tool_calls_false_without_tools_is_not_sent_to_anthropic() {
    let out = responses_to_anthropic(&json!({
        "model": "sonnet",
        "input": "hi",
        "parallel_tool_calls": false
    }));

    assert!(out.get("tools").is_none());
    assert!(out.get("tool_choice").is_none());
}

#[test]
fn responses_function_call_round_translates_to_anthropic_messages() {
    let out = responses_to_anthropic(&json!({
        "model": "sonnet",
        "input": [
            {"role": "user", "content": "weather?"},
            {"type": "function_call", "call_id": "call_1", "name": "get_weather", "arguments": "{\"city\":\"SF\"}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "sunny"}
        ]
    }));

    assert_eq!(
        out["messages"],
        json!([
            {"role": "user", "content": "weather?"},
            {"role": "assistant", "content": [{
                "type": "tool_use",
                "id": "call_1",
                "name": "get_weather",
                "input": {"city": "SF"}
            }]},
            {"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": "call_1",
                "content": "sunny"
            }]}
        ])
    );
}

#[test]
fn chat_preserves_the_codex_prompt_cache_key() {
    let out = chat_to_responses_request(&json!({
        "model": "gpt-6.3-astra",
        "messages": [{"role": "user", "content": "ping"}],
        "prompt_cache_key": "pi-session",
        "prompt_cache_retention": "24h"
    }));
    assert_eq!(out["prompt_cache_key"], "pi-session");
    assert!(out.get("prompt_cache_retention").is_none());
}

#[test]
fn chat_request_preserves_responses_web_search_for_codex() {
    let out = chat_to_responses_request(&json!({
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": "latest docs?"}],
        "responses_tools": [{"type": "web_search", "search_context_size": "low"}],
        "responses_tool_choice": "auto"
    }));

    assert_eq!(
        out["tools"],
        json!([{"type": "web_search", "search_context_size": "low"}])
    );
    assert_eq!(out["tool_choice"], "auto");
}

#[test]
fn anthropic_web_search_tool_translates_to_responses() {
    let out = anthropic_to_responses_request(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "latest docs?"}],
        "tools": [{
            "type": "web_search_20250305",
            "name": "web_search",
            "allowed_domains": ["docs.anthropic.com"],
            "user_location": {"type": "approximate", "country": "US"}
        }]
    }));

    assert_eq!(
        out["tools"],
        json!([{
            "type": "web_search",
            "filters": {"allowed_domains": ["docs.anthropic.com"]},
            "user_location": {"type": "approximate", "country": "US"}
        }])
    );
}

#[test]
fn anthropic_tool_choice_translates_to_responses() {
    let out = anthropic_to_responses_request(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{
            "name": "get_weather",
            "description": "Get weather",
            "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
        }],
        "tool_choice": {"type": "tool", "name": "get_weather"}
    }));

    assert_eq!(
        out["tool_choice"],
        json!({"type": "function", "name": "get_weather"})
    );

    let required = anthropic_to_responses_request(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{"name": "get_weather"}],
        "tool_choice": {"type": "any"}
    }));
    assert_eq!(required["tool_choice"], "required");

    let none = anthropic_to_responses_request(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "weather?"}],
        "tools": [{"name": "get_weather"}],
        "tool_choice": {"type": "none"}
    }));
    assert_eq!(none["tool_choice"], "none");
}

#[test]
fn anthropic_web_search_response_translates_to_responses() {
    let out = anthropic_to_responses(
        &json!({
            "id": "msg_1",
            "content": [
                {
                    "type": "server_tool_use",
                    "id": "srv_1",
                    "name": "web_search",
                    "input": {"query": "latest Rust release"}
                },
                {
                    "type": "web_search_tool_result",
                    "tool_use_id": "srv_1",
                    "content": [{
                        "type": "web_search_result",
                        "url": "https://rust-lang.org",
                        "title": "Rust"
                    }]
                },
                {
                    "type": "text",
                    "text": "Rust was updated.",
                    "citations": [{
                        "type": "web_search_result_location",
                        "url": "https://rust-lang.org",
                        "title": "Rust"
                    }]
                }
            ],
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }),
        "claude-sonnet-4-6",
    );

    assert_eq!(
        out["output"][0],
        json!({
            "type": "web_search_call",
            "id": "srv_1",
            "status": "completed",
            "action": {"type": "search", "query": "latest Rust release"}
        })
    );
    assert_eq!(
        out["output"][1]["content"][0]["annotations"],
        json!([{
            "type": "url_citation",
            "url": "https://rust-lang.org",
            "title": "Rust"
        }])
    );
}

#[test]
fn anthropic_to_responses_preserves_mixed_output_order_and_output_text() {
    let out = anthropic_to_responses(
        &json!({
            "id": "msg_1",
            "content": [
                {"type": "text", "text": "Before."},
                {"type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": {"query": "latest Rust release"}},
                {"type": "text", "text": "After search."},
                {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "SF"}}
            ],
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }),
        "claude-sonnet-4-6",
    );

    assert_eq!(
        out["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["message", "web_search_call", "message", "function_call"]
    );
    assert_eq!(out["output_text"], "Before.After search.");
    assert_eq!(out["output"][3]["call_id"], "toolu_1");
}

#[test]
fn responses_web_search_response_translates_to_anthropic_message() {
    let out = responses_to_anthropic_message(
        &json!({
            "id": "resp_1",
            "output": [
                {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "latest Rust release"}},
                {"type": "message", "role": "assistant", "content": [{
                    "type": "output_text",
                    "text": "Rust was updated.",
                    "annotations": [{"type": "url_citation", "url": "https://rust-lang.org", "title": "Rust"}]
                }]}
            ],
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }),
        "gpt-5.4",
    );

    assert_eq!(
        out["content"][0],
        json!({
            "type": "server_tool_use",
            "id": "ws_1",
            "name": "web_search",
            "input": {"query": "latest Rust release"}
        })
    );
    assert_eq!(
        out["content"][1]["citations"],
        json!([{"type": "web_search_result_location", "url": "https://rust-lang.org", "title": "Rust"}])
    );
}

#[test]
fn responses_function_call_translates_to_anthropic_tool_use_stop_reason() {
    let out = responses_to_anthropic_message(
        &json!({
            "id": "resp_1",
            "output": [{
                "type": "function_call",
                "call_id": "call_1",
                "name": "get_weather",
                "arguments": "{\"city\":\"SF\"}"
            }],
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }),
        "gpt-5.4",
    );

    assert_eq!(
        out["content"],
        json!([{
            "type": "tool_use",
            "id": "call_1",
            "name": "get_weather",
            "input": {"city": "SF"}
        }])
    );
    assert_eq!(out["stop_reason"], "tool_use");
}

#[test]
fn responses_web_search_queries_translate_to_anthropic_message() {
    let out = responses_to_anthropic_message(
        &json!({
            "id": "resp_1",
            "output": [{
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
                "action": {
                    "type": "search",
                    "queries": ["latest Rust release", "Rust 1.95 docs"]
                }
            }],
            "usage": {"input_tokens": 1, "output_tokens": 2}
        }),
        "gpt-5.4",
    );

    assert_eq!(
        out["content"],
        json!([{
            "type": "server_tool_use",
            "id": "ws_1",
            "name": "web_search",
            "input": {"query": "latest Rust release\nRust 1.95 docs"}
        }])
    );
}

#[test]
fn responses_assistant_output_text_survives_translation_to_anthropic() {
    // A prior assistant turn in a Responses conversation carries `output_text`.
    let out = responses_to_anthropic(&json!({
        "model": "sonnet",
        "input": [
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"role": "assistant", "content": [{"type": "output_text", "text": "hello there"}]},
            {"role": "user", "content": [{"type": "input_text", "text": "again"}]}
        ]
    }));

    let assistant = &out["messages"][1];
    assert_eq!(assistant["role"], "assistant");
    assert_ne!(
        assistant["content"],
        json!(""),
        "assistant turn must not be erased"
    );
    assert_eq!(assistant["content"][0]["text"], "hello there");
}

#[test]
fn responses_roleless_items_are_dropped_not_turned_into_user_text() {
    // reasoning / web_search_call items have no role and no chat equivalent.
    let out = responses_to_anthropic(&json!({
        "model": "sonnet",
        "input": [
            {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "thinking"}]},
            {"type": "web_search_call", "id": "ws_1", "status": "completed"}
        ]
    }));

    let messages = out["messages"].as_array().expect("messages array");
    for m in messages {
        let text = m["content"].to_string();
        assert!(
            !text.contains("web_search_call") && !text.contains("\"reasoning\""),
            "raw item JSON must not be injected as a user turn: {text}"
        );
    }
}

#[test]
fn chat_image_content_converts_to_responses_input_parts() {
    let out = chat_to_responses_request(&json!({
        "model": "gpt-5.4",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}
            ]
        }]
    }));

    let parts = out["input"][0]["content"]
        .as_array()
        .expect("content array");
    assert_eq!(parts[0]["type"], "input_text", "chat text -> input_text");
    assert_eq!(parts[1]["type"], "input_image", "chat image -> input_image");
    assert_eq!(
        parts[1]["image_url"], "https://example.com/a.png",
        "responses wants a flat url string"
    );
}

#[test]
fn a_messages_request_becomes_a_chat_completions_request() {
    let body = json!({
        "model": "llama-3.3-70b",
        "max_tokens": 64,
        "stop_sequences": ["STOP"],
        "system": [{"type": "text", "text": "be brief"}],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "hi"}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "looking"},
                {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "a.txt"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "contents"}
            ]}
        ],
        "tools": [{
            "name": "read",
            "description": "read a file",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
        }],
        "tool_choice": {"type": "any"}
    });

    let out = anthropic_to_chat_request(&body);

    // The system block leads as a system message; this dialect has no
    // `system` field of its own.
    assert_eq!(out["messages"][0]["role"], "system");
    assert_eq!(out["messages"][0]["content"], "be brief");
    assert_eq!(out["messages"][1]["role"], "user");
    assert_eq!(out["messages"][1]["content"], "hi");
    // A tool_use block becomes a tool_calls entry with stringified arguments.
    assert_eq!(out["messages"][2]["role"], "assistant");
    assert_eq!(out["messages"][2]["content"], "looking");
    assert_eq!(out["messages"][2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        out["messages"][2]["tool_calls"][0]["function"]["name"],
        "read"
    );
    assert_eq!(
        out["messages"][2]["tool_calls"][0]["function"]["arguments"],
        "{\"path\":\"a.txt\"}"
    );
    // And a tool_result leaves the user turn to become its own message.
    assert_eq!(out["messages"][3]["role"], "tool");
    assert_eq!(out["messages"][3]["tool_call_id"], "call_1");
    assert_eq!(out["messages"][3]["content"], "contents");
    assert_eq!(out["messages"].as_array().expect("messages").len(), 4);

    assert_eq!(out["stop"][0], "STOP");
    assert_eq!(out["max_tokens"], 64);
    assert_eq!(out["tools"][0]["type"], "function");
    assert_eq!(out["tools"][0]["function"]["name"], "read");
    assert_eq!(
        out["tools"][0]["function"]["parameters"]["properties"]["path"]["type"],
        "string"
    );
    assert_eq!(out["tool_choice"], "required");
}

#[test]
fn a_messages_image_becomes_a_data_url_part() {
    let body = json!({
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this"},
            {"type": "image", "source": {
                "type": "base64", "media_type": "image/png", "data": "AAAA"
            }}
        ]}]
    });

    let out = anthropic_to_chat_request(&body);

    // Mixed content stays an array; text-only turns collapse to a string.
    assert_eq!(out["messages"][0]["content"][0]["text"], "what is this");
    assert_eq!(out["messages"][0]["content"][1]["type"], "image_url");
    assert_eq!(
        out["messages"][0]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AAAA"
    );
}

#[test]
fn a_vendor_server_tool_is_dropped_rather_than_offered() {
    // A configured endpoint cannot run anthropic's own server tools, and a
    // function the model calls into nothing is worse than no function.
    let body = json!({
        "messages": [],
        "tools": [
            {"type": "web_search_20250305", "name": "web_search"},
            {"name": "read", "input_schema": {"type": "object"}}
        ]
    });

    let out = anthropic_to_chat_request(&body);

    let tools = out["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["function"]["name"], "read");
}

#[test]
fn a_chat_completion_becomes_a_messages_reply() {
    let payload = json!({
        "id": "chatcmpl_1",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "reasoning_content": "thinking it over",
                "content": "here you go",
                "tool_calls": [{
                    "id": "call_9",
                    "type": "function",
                    "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 11, "completion_tokens": 7}
    });

    let out = chat_to_anthropic_message(&payload, "glm-5.3");

    assert_eq!(out["type"], "message");
    assert_eq!(out["model"], "glm-5.3");
    assert_eq!(out["content"][0]["type"], "thinking");
    assert_eq!(out["content"][0]["thinking"], "thinking it over");
    assert_eq!(out["content"][1]["type"], "text");
    assert_eq!(out["content"][1]["text"], "here you go");
    assert_eq!(out["content"][2]["type"], "tool_use");
    assert_eq!(out["content"][2]["id"], "call_9");
    // The arguments string is parsed back into the object this dialect wants.
    assert_eq!(out["content"][2]["input"]["path"], "a.txt");
    assert_eq!(out["stop_reason"], "tool_use");
    assert_eq!(out["usage"]["input_tokens"], 11);
    assert_eq!(out["usage"]["output_tokens"], 7);
}

#[test]
fn a_finish_reason_carries_over_under_its_messages_name() {
    for (finish, expected) in [
        ("stop", "end_turn"),
        ("length", "max_tokens"),
        ("content_filter", "refusal"),
    ] {
        let payload = json!({
            "choices": [{"message": {"content": "x"}, "finish_reason": finish}]
        });
        assert_eq!(
            chat_to_anthropic_message(&payload, "m")["stop_reason"],
            expected,
            "{finish}"
        );
    }
}

#[test]
fn an_empty_reply_carries_no_invented_blocks() {
    let payload = json!({"choices": [{"message": {"content": ""}, "finish_reason": "stop"}]});

    let out = chat_to_anthropic_message(&payload, "m");

    assert_eq!(out["content"].as_array().expect("content").len(), 0);
    assert_eq!(out["stop_reason"], "end_turn");
}

#[test]
fn a_tool_result_follows_its_call_with_nothing_in_between() {
    // A Messages turn may put text before the result it carries. Flushing
    // that text first wedged a user message between the assistant's
    // tool_calls and the tool reply, which strict gateways reject.
    let body = json!({
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "read", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "text", "text": "here is what it said"},
                {"type": "tool_result", "tool_use_id": "call_1", "content": "contents"}
            ]}
        ]
    });

    let out = anthropic_to_chat_request(&body);
    let messages = out["messages"].as_array().expect("messages");

    assert_eq!(messages[0]["role"], "assistant");
    assert!(messages[0].get("tool_calls").is_some());
    assert_eq!(messages[1]["role"], "tool", "{messages:?}");
    assert_eq!(messages[1]["tool_call_id"], "call_1");
    // The turn's own text still travels, after the answer it accompanied.
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"], "here is what it said");
}

#[test]
fn an_assistant_turn_of_pure_tool_calls_sends_null_content() {
    // Not `""`: several gateways reject an empty string alongside
    // tool_calls.
    let body = json!({
        "messages": [{"role": "assistant", "content": [
            {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "a"}}
        ]}]
    });

    let out = anthropic_to_chat_request(&body);

    assert!(
        out["messages"][0]["content"].is_null(),
        "{}",
        out["messages"][0]
    );
    assert_eq!(out["messages"][0]["tool_calls"][0]["id"], "call_1");
}

#[test]
fn a_reply_cut_by_the_context_window_reads_as_cut_not_finished() {
    for stop in ["max_tokens", "model_context_window_exceeded"] {
        let payload = json!({
            "content": [{"type": "text", "text": "1\n2\n"}],
            "stop_reason": stop,
            "usage": {"input_tokens": 1, "output_tokens": 2}
        });
        assert_eq!(
            anthropic_to_openai(&payload, "m")["choices"][0]["finish_reason"],
            "length",
            "{stop}"
        );
        assert_eq!(
            anthropic_to_responses(&payload, "m")["status"],
            "incomplete",
            "{stop}"
        );
    }
}
