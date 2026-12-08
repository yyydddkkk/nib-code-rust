use super::*;
use protocols::Decoder;

fn provider(id: &str, model: &str, protocol: Protocol) -> ChatCompletions {
    ChatCompletions::resolved(
        "http://127.0.0.1:1",
        model.into(),
        None,
        WireConfig {
            provider: id.into(),
            protocol,
            ..WireConfig::default()
        },
    )
    .unwrap()
}

fn assistant(p: &ChatCompletions, items: Vec<Value>) -> Message {
    Message::Assistant {
        content: Some("visible".into()),
        reasoning_content: Some("reasoning".into()),
        tool_calls: vec![],
        continuation: Some(p.continuation(items)),
    }
}

#[test]
fn reasoning_continuation_matches_provider_and_model() {
    let p = provider("openai", "gpt-6.2-sol", Protocol::Responses);
    let history = [assistant(
        &p,
        vec![
            json!({"type":"reasoning","encrypted_content":"opaque"}),
            json!({"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"visible"}]}),
        ],
    )];
    assert_eq!(
        p.body(&history).unwrap()["input"][0]["encrypted_content"],
        "opaque"
    );
    for other in [
        provider("openai", "gpt-6.2-astra", Protocol::Responses),
        provider("xai", "gpt-6.2-sol", Protocol::Responses),
    ] {
        let body = other.body(&history).unwrap();
        assert_eq!(
            body["input"],
            json!([{"role":"assistant","content":"visible"}])
        );
    }
    let chat = provider("chat_completions", "gpt-6.2-sol", Protocol::ChatCompletions);
    let body = chat.body(&history).unwrap();
    assert!(body["messages"][0].get("continuation").is_none());
    assert!(body["messages"][0].get("reasoning_content").is_none());
    let a = provider(
        "anthropic",
        "claude-sonnet-5-5",
        Protocol::AnthropicMessages,
    );
    let history = [assistant(
        &a,
        vec![
            json!({"type":"thinking","thinking":"reasoning","signature":"opaque"}),
            json!({"type":"text","text":"visible"}),
        ],
    )];
    assert_eq!(
        a.body(&history).unwrap()["messages"][0]["content"][0]["signature"],
        "opaque"
    );
    let other = provider("anthropic", "claude-haiku-5-5", Protocol::AnthropicMessages);
    assert_eq!(
        other.body(&history).unwrap()["messages"][0]["content"],
        json!([{"type":"text","text":"visible"}])
    );
}

#[test]
fn historical_call_types_survive_tool_mode_change() {
    let mut p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    p.wire.custom_run = true;
    let mut message = assistant(&p, vec![]);
    if let Message::Assistant { tool_calls, .. } = &mut message {
        for (id, kind) in [("a", "custom"), ("b", "function")] {
            tool_calls.push(ToolCall {
                id: id.into(),
                kind: kind.into(),
                function: FunctionCall {
                    name: "run".into(),
                    arguments: json!({"code":"1+2"}).to_string(),
                },
            });
        }
    }
    let history = [
        message,
        Message::Tool {
            tool_call_id: "a".into(),
            content: "3".into(),
        },
        Message::Tool {
            tool_call_id: "b".into(),
            content: "3".into(),
        },
    ];
    for mode in [true, false] {
        p.wire.custom_run = mode;
        let body = p.body(&history).unwrap();
        assert_eq!(
            body["tools"][0]["type"],
            if mode { "custom" } else { "function" }
        );
        assert_eq!(body["input"][1]["type"], "custom_tool_call");
        assert_eq!(body["input"][1]["input"], "1+2");
        assert_eq!(body["input"][2]["type"], "function_call");
        assert_eq!(body["input"][3]["type"], "custom_tool_call_output");
        assert_eq!(body["input"][4]["type"], "function_call_output");
    }
}

#[test]
fn responses_argument_timing_tracks_sparse_output_and_raw_custom_bytes() {
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::Responses);
    let mut events = Vec::new();
    let mut push = |value: Value| {
        decoder.push(value.to_string().as_bytes(), &p, &clock, &mut |e| {
            events.push(e)
        })
    };
    for index in 0..2 {
        push(json!({"type":"response.output_item.done","output_index":index,"item":{"type":"reasoning","encrypted_content":"opaque"}})).unwrap();
    }
    for delta in ["1", " + 2"] {
        push(
            json!({"type":"response.custom_tool_call_input.delta","output_index":2,"delta":delta}),
        )
        .unwrap();
    }
    push(json!({"type":"response.output_item.done","output_index":2,"item":{"type":"custom_tool_call","name":"run","call_id":"call","input":"1 + 2"}})).unwrap();
    let reply =
        push(json!({"type":"response.completed","response":{"id":"r","status":"completed"}}))
            .unwrap()
            .unwrap();
    clock.finish(Ok(reply), &mut |e| events.push(e)).unwrap();
    let Some(StreamEvent::AttemptFinished(report)) = events.last() else {
        panic!("missing report")
    };
    assert_eq!(report.content_bytes, 5);
    assert_eq!(report.codes.len(), 1);
    assert_eq!(report.codes[0].tool_call_id, "call");
    assert_eq!(
        report.codes[0]
            .progress
            .iter()
            .map(|p| p[1])
            .collect::<Vec<_>>(),
        [1, 5]
    );
}

#[test]
fn anthropic_effort_budgets_and_paired_results() {
    let mut p = provider(
        "anthropic",
        "claude-3-7-sonnet",
        Protocol::AnthropicMessages,
    );
    p.set_effort("medium").unwrap();
    p.wire.max_output = Some(2048);
    let history = [
        Message::Tool {
            tool_call_id: "a".into(),
            content: "1".into(),
        },
        Message::Tool {
            tool_call_id: "b".into(),
            content: "2".into(),
        },
    ];
    let body = p.body(&history).unwrap();
    assert_eq!(
        body["thinking"],
        json!({"type":"enabled","budget_tokens":8192})
    );
    assert_eq!(body["max_tokens"], 9216);
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        body["messages"][0]["content"][1]["cache_control"],
        json!({"type":"ephemeral"})
    );
    assert!(
        body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
    p.set_effort("off").unwrap();
    assert_eq!(
        p.body(&history).unwrap()["thinking"],
        json!({"type":"disabled"})
    );
}

#[test]
fn codex_retry_hints_and_fatal_stream_errors() {
    assert_eq!(protocols::retry_delay_ms("Try again in 1.25s"), Some(1250));
    assert_eq!(protocols::retry_delay_ms("try again in 11.1ms"), Some(12));
    assert_eq!(
        protocols::retry_delay_ms("try again in 999999999999999999999999999s"),
        None
    );
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::Responses);
    let error = decoder.push(br#"{"type":"error","error":{"code":"rate_limit_exceeded","message":"try again in 100ms"}}"#,&p,&clock,&mut |_|{}).err().unwrap();
    assert!(error.retry);
    assert_eq!(error.delay_ms, Some(100));
    for code in [
        json!("invalid_prompt"),
        json!("context_length_exceeded"),
        json!(401),
        json!("cyber_policy"),
    ] {
        let error = decoder
            .push(
                json!({"type":"error","error":{"code":code,"message":"rejected"}})
                    .to_string()
                    .as_bytes(),
                &p,
                &clock,
                &mut |_| {},
            )
            .err()
            .unwrap();
        assert!(!error.retry);
    }
}

#[test]
fn codex_error_detail_is_byte_bounded_and_keeps_retry_hint() {
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::Responses);
    let event = json!({"type":"error","error":{"code":"rate_limit_exceeded","message": format!("{} try again in 0.25s", "中".repeat(150))}});
    let failure = decoder
        .push(event.to_string().as_bytes(), &p, &clock, &mut |_| {})
        .err()
        .unwrap();
    assert!(failure.retry);
    assert_eq!(failure.delay_ms, Some(250));
    assert!(failure.reason.len() < 400);
    assert!(failure.reason.contains("rate_limit_exceeded"));
}

#[test]
fn malformed_protocol_fields_do_not_complete_or_echo_payload() {
    for (protocol, events) in [
        (
            Protocol::Responses,
            vec![
                json!({"type":"response.completed","response":{"status":42}}),
                json!({"type":"response.completed","response":{"id":[]}}),
                json!({"type":"response.completed","response":{"output":{}}}),
                json!({"type":"response.completed","response":{"usage":{"output_tokens":"bad"}}}),
                json!({"type":"response.output_item.done","output_index":-1,"item":{"type":"reasoning"}}),
                json!({"type":"response.output_item.done","output_index":257,"item":{"type":"reasoning"}}),
                json!({"type":"response.output_text.delta","output_index":null,"delta":"private-fixture"}),
                json!({"type":"response.output_text.delta","delta":42,"private":"private-fixture"}),
            ],
        ),
        (
            Protocol::AnthropicMessages,
            vec![
                json!({"type":"message_start","message":[]}),
                json!({"type":"message_start","message":{"usage":{"input_tokens":-1}}}),
                json!({"type":"message_start","index":"0","message":{}}),
            ],
        ),
    ] {
        let p = provider("mock", "model", protocol);
        let cancel = AtomicBool::new(false);
        let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
        for event in events {
            let mut decoder = Decoder::new(protocol);
            let failure = decoder
                .push(event.to_string().as_bytes(), &p, &clock, &mut |_| {
                    panic!("unexpected delta")
                })
                .err()
                .unwrap();
            assert!(failure.reason.contains("InvalidResponse"));
            assert!(!failure.reason.contains("private-fixture"));
        }
    }
}

#[test]
fn decoder_bounds_individual_and_cumulative_payloads() {
    use super::decode::{MAX_EVENT, MAX_STREAM};
    for protocol in [Protocol::Responses, Protocol::AnthropicMessages] {
        let p = provider("mock", "model", protocol);
        let cancel = AtomicBool::new(false);
        let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
        let mut decoder = Decoder::new(protocol);
        let oversized = vec![b' '; MAX_EVENT + 1];
        let failure = decoder
            .push(&oversized, &p, &clock, &mut |_| {})
            .err()
            .unwrap();
        assert!(!failure.retry);
        assert!(failure.reason.contains("event exceeds limit"));

        let mut decoder = Decoder::new(protocol);
        let mut event = br#"{"type":"ping"}"#.to_vec();
        event.resize(MAX_EVENT, b' ');
        for _ in 0..MAX_STREAM / MAX_EVENT {
            assert!(
                decoder
                    .push(&event, &p, &clock, &mut |_| {})
                    .unwrap()
                    .is_none()
            );
        }
        let failure = decoder
            .push(br#"{"type":"ping"}"#, &p, &clock, &mut |_| {})
            .err()
            .unwrap();
        assert!(!failure.retry);
        assert!(failure.reason.contains("stream exceeds limit"));
    }
}

#[test]
fn responses_unreplayable_output_preserves_portable_history() {
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::Responses);
    let items = [
        json!({"type":"reasoning","encrypted_content":"opaque"}),
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}),
        json!({"type":"future_output","data":"unsupported"}),
    ];
    for (i, item) in items.iter().enumerate() {
        let event = json!({"type":"response.output_item.done","output_index":i,"item":item});
        assert!(
            decoder
                .push(event.to_string().as_bytes(), &p, &clock, &mut |_| {})
                .unwrap()
                .is_none()
        );
    }
    let reply = decoder
        .push(
            br#"{"type":"response.done","response":{"id":"r","status":"completed"}}"#,
            &p,
            &clock,
            &mut |_| {},
        )
        .unwrap()
        .unwrap();
    let Message::Assistant {
        continuation: Some(c),
        ..
    } = &reply.message
    else {
        panic!("missing continuation")
    };
    assert!(!c.includes_output);
    assert_eq!(c.items, [items[0].clone()]);
    assert_eq!(
        p.body(&[reply.message]).unwrap()["input"],
        json!([items[0], {"role":"assistant","content":"hello"}])
    );
}

#[test]
fn anthropic_usage_signature_and_explicit_stop() {
    let p = provider(
        "anthropic",
        "claude-sonnet-5-5",
        Protocol::AnthropicMessages,
    );
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::AnthropicMessages);
    let mut push =
        |event: Value| decoder.push(event.to_string().as_bytes(), &p, &clock, &mut |_| {});
    for event in [
        json!({"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1,"cache_read_input_tokens":20,"cache_creation_input_tokens":30}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"th","signature":"","opaque":{"tag":["preserve",17]}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"ink"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sign"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"ed"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"hello"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}),
    ] {
        assert!(push(event).unwrap().is_none());
    }
    let reply = push(json!({"type":"message_stop"})).unwrap().unwrap();
    assert_eq!(reply.usage.prompt_tokens, 62);
    assert_eq!(reply.usage.completion_tokens, 8);
    assert_eq!(reply.usage.prompt_cache_hit_tokens, 20);
    assert_eq!(reply.usage.prompt_cache_write_tokens, 30);
    let Message::Assistant {
        content,
        reasoning_content,
        continuation: Some(c),
        ..
    } = reply.message
    else {
        panic!()
    };
    assert_eq!(content.as_deref(), Some("hello"));
    assert_eq!(reasoning_content.as_deref(), Some("think"));
    assert_eq!(
        c.items[0],
        json!({"type":"thinking","thinking":"think","signature":"signed","opaque":{"tag":["preserve",17]}})
    );
}
