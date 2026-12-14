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
        phase: None,
        step_effort: None,
        legacy_reasoning: None,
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
            json!([{"role":"assistant","content":"visible","phase":"commentary"}])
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
fn responses_restored_reasoning_serializes_independent_messages() {
    let p = provider("openai", "gpt-6.2-sol", Protocol::Responses);
    let first = assistant(
        &p,
        vec![
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"first\n"},{"type":"refusal","refusal":"second"}],"phase":"commentary"}),
        ],
    );
    let mut second = assistant(
        &p,
        vec![json!({"type":"reasoning","encrypted_content":"secondA"})],
    );
    if let Message::Assistant {
        content,
        continuation,
        ..
    } = &mut second
    {
        *content = Some("final text".into());
        continuation.as_mut().unwrap().includes_output = false;
    }
    let body = p
        .body(&[
            first,
            second,
            Message::User {
                content: "next".into(),
                images: vec![],
                local: Default::default(),
            },
        ])
        .unwrap();
    assert_eq!(
        body["input"],
        json!([{"role":"assistant","content":"first\nsecond","phase":"commentary"},{"type":"reasoning","encrypted_content":"secondA"},{"role":"assistant","content":"final text"},{"role":"user","content":"next"}])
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
            images: vec![],
            tool_call_id: "a".into(),
            content: "3".into(),
        },
        Message::Tool {
            images: vec![],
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
        if mode {
            assert_eq!(
                body["tools"][0]["format"],
                json!({"type":"grammar","syntax":"lark","definition":"start: SOURCE\nSOURCE: /[\\s\\S]+/"})
            );
        }
    }
}

#[test]
fn responses_preserve_raw_custom_code_and_legacy_arguments_across_modes() {
    let mut p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let code = "// @run: {\"effort\":\"low\"}\nconst text = `line one\n${1}\\path`; text";
    let old_args = r#"{"code":"42","effort":"high"}"#;
    for mode in [false, true] {
        p.wire.custom_run = mode;
        for includes_output in [false, true] {
            let message = |id: &str, kind: &str, args: String, continuation| Message::Assistant {
                content: None,
                phase: None,
                step_effort: None,
                legacy_reasoning: None,
                reasoning_content: None,
                tool_calls: vec![ToolCall {
                    id: id.into(),
                    kind: kind.into(),
                    function: FunctionCall {
                        name: "run".into(),
                        arguments: args,
                    },
                }],
                continuation,
            };
            let history=[message("old","function",old_args.into(),None),Message::Tool{images:vec![],tool_call_id:"old".into(),content:"42".into()},message("new","custom",json!({"code":code}).to_string(),includes_output.then(|| p.continuation(vec![json!({"type":"custom_tool_call","id":"server-id","status":"completed","call_id":"new","name":"run","input":code})]))),Message::Tool{images:vec![],tool_call_id:"new".into(),content:"result".into()}];
            let body = p.body(&history).unwrap();
            assert_eq!(
                body["input"],
                json!([{"type":"function_call","call_id":"old","name":"run","arguments":old_args},{"type":"function_call_output","call_id":"old","output":"42"},{"type":"custom_tool_call","call_id":"new","name":"run","input":code},{"type":"custom_tool_call_output","call_id":"new","output":"result"}])
            );
            let tool = &body["tools"][0];
            if mode {
                assert!(tool.get("parameters").is_none());
            } else {
                assert!(tool.get("parameters").is_some());
                assert_eq!(tool["strict"], false);
            }
        }
    }
}

#[test]
fn provider_definitions_cover_every_builtin_once() {
    use nib::config::catalog::DEFINITIONS;
    assert_eq!(DEFINITIONS.len(), 6);
    for id in [
        "codex",
        "chat_completions",
        "openai",
        "anthropic",
        "deepseek",
        "xai",
    ] {
        let matching: Vec<_> = DEFINITIONS.iter().filter(|entry| entry.id == id).collect();
        assert_eq!(matching.len(), 1);
        assert!(!matching[0].base_url.is_empty());
        assert!(!matching[0].default_model.is_empty());
    }
}

#[test]
fn explicitly_keyless_custom_service_can_use_https_without_relaxing_tls() {
    let wire = WireConfig {
        provider: "custom-local-fixture".into(),
        protocol: Protocol::Responses,
        allow_keyless: true,
        ..WireConfig::default()
    };
    assert!(
        ChatCompletions::resolved("https://provider.invalid", "m".into(), None, wire.clone())
            .is_ok()
    );
    assert!(ChatCompletions::resolved("http://provider.invalid", "m".into(), None, wire).is_err());
    assert!(
        ChatCompletions::resolved(
            "https://provider.invalid",
            "m".into(),
            None,
            WireConfig::default()
        )
        .is_err()
    );
}

#[test]
fn logged_effort_matches_effective_protocol_and_invalid_has_no_effect() {
    for (id, model, protocol, off, on) in [
        ("codex", "gpt-6.1-sol", Protocol::Responses, "low", "medium"),
        (
            "codex",
            "gpt-6.1-terra",
            Protocol::Responses,
            "none",
            "medium",
        ),
        ("xai", "grok-4.6", Protocol::Responses, "default", "medium"),
        (
            "anthropic",
            "claude-sonnet-5-5",
            Protocol::AnthropicMessages,
            "low",
            "high",
        ),
        (
            "anthropic",
            "claude-haiku-5-5",
            Protocol::AnthropicMessages,
            "off",
            "high",
        ),
        (
            "chat_completions",
            "mock",
            Protocol::ChatCompletions,
            "off",
            "default",
        ),
    ] {
        let mut p = provider(id, model, protocol);
        assert_eq!(p.logged_effort(), "default");
        p.set_effort("high").unwrap();
        assert_eq!(p.logged_effort(), "high");
        assert!(p.set_effort("hgh").is_err());
        assert_eq!(p.logged_effort(), "high");
        p.set_effort("off").unwrap();
        assert_eq!(p.logged_effort(), off);
        p.set_effort("default").unwrap();
        assert_eq!(p.logged_effort(), "default");
        p.configure_reasoning(Some(true), None, false).unwrap();
        assert_eq!(p.logged_effort(), on);
    }
}

#[test]
fn responses_fast_only_for_enabled_supported_codex_models() {
    for (id, model, enabled, priority) in [
        ("codex", "gpt-6.2-sol", true, true),
        ("codex", "gpt-6.1-sol", false, false),
        ("codex", "unknown-model", true, false),
        ("openai", "gpt-6.1-sol", true, false),
        ("xai", "grok-4.7", true, false),
    ] {
        let mut p = provider(id, model, Protocol::Responses);
        p.wire.fast = enabled;
        let body = p.body(&[]).unwrap();
        assert_eq!(
            body.get("service_tier"),
            priority.then_some(&json!("priority"))
        );
    }
}

#[test]
fn responses_system_placement_and_thinking_defaults() {
    let messages = [
        Message::System {
            content: "first".into(),
        },
        Message::User {
            content: "quoted \"text\"".into(),
            images: vec![],
            local: Default::default(),
        },
        Message::System {
            content: "last\nsystem".into(),
        },
    ];
    for (id, model, developer) in [
        ("codex", "gpt-6.2-sol", true),
        ("codex", "gpt-6.2-astra", true),
        ("openai", "gpt-6.2-sol", true),
        ("openai", "openai/gpt-6.3-pro", true),
        ("codex", "gpt-7-sol", true),
        ("codex", "gpt-6.1-sol", false),
        ("codex", "gpt-6-sol", false),
        ("codex", "gpt-5.6-sol", false),
        ("xai", "grok-4.7", false),
        ("custom", "gpt-6.2-sol", false),
    ] {
        let mut p = provider(id, model, Protocol::Responses);
        p.wire.reasoning_summary = true;
        let body = p.body(&messages).unwrap();
        assert_eq!(
            body["instructions"],
            if developer {
                "You are a helpful assistant."
            } else {
                "last\nsystem"
            }
        );
        assert_eq!(
            body["input"],
            if developer {
                json!([{"role":"developer","content":"first"},{"role":"user","content":"quoted \"text\""},{"role":"developer","content":"last\nsystem"}])
            } else {
                json!([{"role":"user","content":"quoted \"text\""}])
            }
        );
        assert_eq!(body["reasoning"], json!({"summary":"auto"}));
        p.wire.reasoning_summary = false;
        assert!(p.body(&messages).unwrap().get("reasoning").is_none());
        p.configure_reasoning(Some(true), None, false).unwrap();
        assert_eq!(
            p.body(&messages).unwrap()["reasoning"],
            json!({"effort":"medium"})
        );
        if developer {
            let mut extra = messages.to_vec();
            extra.push(Message::System {
                content: String::new(),
            });
            assert_eq!(p.body(&extra).unwrap()["input"], body["input"]);
        }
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
fn responses_argument_timing_initial_final_and_non_run_slots() {
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::Responses);
    let mut push = |event: Value| {
        decoder.push(event.to_string().as_bytes(), &p, &clock, &mut |e| {
            assert!(!matches!(
                e,
                StreamEvent::Text(_) | StreamEvent::Reasoning(_)
            ))
        })
    };
    for index in 0..70 {
        push(json!({"type":"response.output_item.done","output_index":index,"item":{"type":"reasoning"}})).unwrap();
    }
    push(json!({"type":"response.output_item.added","output_index":70,"item":{"type":"function_call","name":"run","call_id":"streamed","arguments":"{"}})).unwrap();
    push(json!({"type":"response.function_call_arguments.delta","output_index":70,"delta":"}"}))
        .unwrap();
    for (index, id, name, args) in [
        (70, "streamed", "run", "{}"),
        (71, "final", "run", "{ }"),
        (72, "other", "search", "{}"),
    ] {
        push(json!({"type":"response.output_item.done","output_index":index,"item":{"type":"function_call","name":name,"call_id":id,"arguments":args}})).unwrap();
    }
    let reply = push(json!({"type":"response.completed","response":{"status":"completed"}}))
        .unwrap()
        .unwrap();
    assert!(matches!(&reply.message,Message::Assistant{tool_calls,..} if tool_calls.len()==3));
    clock
        .finish(Ok(reply), &mut |e| {
            let StreamEvent::AttemptFinished(report) = e else {
                panic!("missing report")
            };
            assert_eq!(report.codes.len(), 2);
            assert_eq!(report.codes[0].tool_call_id, "streamed");
            assert_eq!(
                report.codes[0]
                    .progress
                    .iter()
                    .map(|p| p[1])
                    .collect::<Vec<_>>(),
                [1, 2]
            );
            assert_eq!(report.codes[1].tool_call_id, "final");
            assert_eq!(report.codes[1].progress.len(), 1);
            assert_eq!(report.codes[1].first_ms, report.codes[1].last_ms);
            assert_eq!(report.codes[1].progress[0][1], 3);
        })
        .unwrap();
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
            images: vec![],
            tool_call_id: "a".into(),
            content: "1".into(),
        },
        Message::Tool {
            images: vec![],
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
    p.configure_reasoning(Some(true), None, false).unwrap();
    assert_eq!(
        p.body(&history).unwrap()["thinking"],
        json!({"type":"enabled","budget_tokens":16384})
    );
}

#[test]
fn anthropic_restored_history_and_adaptive_effort_matrix() {
    let mut p = provider(
        "anthropic",
        "claude-sonnet-4-6",
        Protocol::AnthropicMessages,
    );
    p.set_effort("off").unwrap();
    let user = |text: &str| Message::User {
        content: text.into(),
        images: vec![],
        local: Default::default(),
    };
    let history = [
        user("first"),
        assistant(
            &p,
            vec![json!({"type":"thinking","thinking":"ab","signature":"one"})],
        ),
        user("next"),
        assistant(
            &p,
            vec![json!({"type":"thinking","thinking":"cd","signature":"two"})],
        ),
        user("last"),
    ];
    let body = p.body(&history).unwrap();
    assert_eq!(
        body["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"first"}]},{"role":"assistant","content":[{"type":"thinking","thinking":"ab","signature":"one"}]},{"role":"user","content":[{"type":"text","text":"next"}]},{"role":"assistant","content":[{"type":"thinking","thinking":"cd","signature":"two"}]},{"role":"user","content":[{"type":"text","text":"last","cache_control":{"type":"ephemeral"}}]}])
    );
    assert_eq!(body["thinking"], json!({"type":"disabled"}));
    for (model, effort, kind, level) in [
        ("claude-sonnet-5-5", "off", "adaptive", Some("low")),
        ("claude-haiku-5-5", "off", "disabled", None),
        ("claude-fable-5-1", "minimal", "adaptive", Some("low")),
        ("claude-opus-5-5-20261106", "high", "adaptive", Some("low")),
        ("claude-opus-5-50", "minimal", "enabled", None),
        ("claude-sonnet-4-6", "xhigh", "adaptive", Some("high")),
    ] {
        let mut p = provider("anthropic", model, Protocol::AnthropicMessages);
        p.set_effort(effort).unwrap();
        let body = p.body(&[user("task")]).unwrap();
        assert_eq!(body["thinking"]["type"], kind);
        assert_eq!(body["output_config"]["effort"].as_str(), level);
    }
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
    assert_eq!(failure.error_name, "RateLimited");
    assert_eq!(protocols::retry_delay_ms(&failure.reason), Some(250));
}

#[test]
fn codex_error_classification_and_prior_event_diagnostic() {
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    for (event, name, code, message) in [
        (
            json!({"type":"error","code":"server_error","message":"service broke"}),
            "ProviderTransient",
            "server_error",
            "service broke",
        ),
        (
            json!({"type":"response.failed","response":{"error":{"code":"context_length_exceeded","message":"too much context"}}}),
            "ProviderFailed",
            "context_length_exceeded",
            "too much context",
        ),
        (
            json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"usage_not_included"}}}),
            "ProviderFailed",
            "usage_not_included",
            "usage_not_included",
        ),
        (
            json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
            "ProviderTransient",
            "max_output_tokens",
            "max_output_tokens",
        ),
        (
            json!({"type":"error","code":"rate_limit_exceeded","message":"try again in 30ms"}),
            "RateLimited",
            "rate_limit_exceeded",
            "try again in 30ms",
        ),
        (
            json!({"type":"response.completed","response":{"status":"failed","error":{"code":"invalid_prompt","message":"bad prompt"}}}),
            "ProviderFailed",
            "invalid_prompt",
            "bad prompt",
        ),
        (
            json!({"type":"error","code":400,"message":"bad request"}),
            "ProviderFailed",
            "400",
            "bad request",
        ),
        (
            json!({"type":"error","status_code":403,"message":"denied"}),
            "ProviderFailed",
            "unknown",
            "check credentials",
        ),
        (
            json!({"type":"error","code":"new_server_code","message":"unknown issue"}),
            "ProviderTransient",
            "new_server_code",
            "unknown issue",
        ),
        (
            json!({"type":"error","code":"previous_response_not_found","message":"missing previous"}),
            "ProviderFailed",
            "previous_response_not_found",
            "missing previous",
        ),
        (
            json!({"type":"error","code":"websocket_connection_limit_reached","message":"limit"}),
            "WebSocketConnectionLimit",
            "websocket_connection_limit_reached",
            "limit",
        ),
    ] {
        let mut decoder = Decoder::new(Protocol::Responses);
        let error = decoder
            .push(event.to_string().as_bytes(), &p, &clock, &mut |_| {})
            .err()
            .unwrap();
        assert_eq!(error.error_name, name);
        assert_eq!(error.is_transient(), name != "ProviderFailed");
        assert_eq!(
            error.reason,
            format!("Codex stream failed: {code}: {message}; the Step was not committed.")
        );
    }
    let mut decoder = Decoder::new(Protocol::Responses);
    decoder
        .push(
            br#"{"type":"response.created","output_index":2}"#,
            &p,
            &clock,
            &mut |_| {},
        )
        .unwrap();
    let error = decoder
        .push(
            br#"{"type":"response.custom_tool_call_input.delta","delta":42,"private":"hidden"}"#,
            &p,
            &clock,
            &mut |_| {},
        )
        .err()
        .unwrap();
    assert_eq!(error.error_name, "InvalidResponse");
    assert_eq!(
        error.reason,
        "Codex event decode failed: InvalidResponse; last event=response.created, output_index=2"
    );
    assert!(!error.reason.contains("hidden"));
    let error=decoder.push(br#"{"type":"response.output_item.done","output_index":300,"item":{"type":"reasoning","private":"hidden"}}"#,&p,&clock,&mut |_|{}).err().unwrap();
    assert_eq!(error.error_name, "InvalidResponse");
    assert!(error.reason.contains("response.output_item.done"));
    assert!(error.reason.contains("output_index=300"));
    assert!(!error.reason.contains("hidden"));
}

#[test]
fn anthropic_unfinished_tool_input_never_commits() {
    let p = provider(
        "anthropic",
        "claude-sonnet-5-5",
        Protocol::AnthropicMessages,
    );
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    for (stop, expected) in [
        ("tool_use", "IncompleteResponse"),
        ("max_tokens", "ProviderFailed"),
    ] {
        let mut decoder = Decoder::new(Protocol::AnthropicMessages);
        for event in [
            json!({"type":"message_start","message":{}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call","name":"run","input":{}}}),
            json!({"type":"message_delta","delta":{"stop_reason":stop}}),
        ] {
            assert!(
                decoder
                    .push(event.to_string().as_bytes(), &p, &clock, &mut |_| {})
                    .unwrap()
                    .is_none()
            );
        }
        let error = decoder
            .push(br#"{"type":"message_stop"}"#, &p, &clock, &mut |_| {})
            .err()
            .unwrap();
        assert_eq!(error.error_name, expected);
    }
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
fn codex_empty_response_id_keeps_portable_output_without_socket_handle() {
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::Responses);
    let done = json!({"type":"response.completed","response":{"id":"","output":[
        {"type":"message","role":"assistant","phase":"final_answer",
         "content":[{"type":"output_text","text":"described"}]}
    ]}});
    let reply = decoder
        .push(done.to_string().as_bytes(), &p, &clock, &mut |_| {})
        .unwrap()
        .unwrap();
    let Message::Assistant {
        continuation: Some(c),
        ..
    } = &reply.message
    else {
        panic!("missing continuation")
    };
    assert!(c.response_id.is_none());
    assert!(c.includes_output);
    assert_eq!(
        p.body(&[reply.message]).unwrap()["input"],
        json!([{"role":"assistant","phase":"final_answer","content":"described"}])
    );
}

#[test]
fn responses_unreplayable_output_preserves_portable_history() {
    let p = provider("codex", "gpt-6.2-sol", Protocol::Responses);
    let cancel = AtomicBool::new(false);
    let clock = timing::Clock::new(Limits::default(), &cancel, Instant::now());
    let mut decoder = Decoder::new(Protocol::Responses);
    let items = [
        json!({"type":"reasoning","encrypted_content":"opaque"}),
        json!({"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"hello"}]}),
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
        json!([items[0], {"role":"assistant","content":"hello","phase":"final_answer"}])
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
