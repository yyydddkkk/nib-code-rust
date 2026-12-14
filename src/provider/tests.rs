use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
};

fn server(
    handle: impl FnOnce(&mut TcpStream, Value) + Send + 'static,
) -> (ChatCompletions, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let provider = ChatCompletions::new(&url, "mock".into(), Some("synthetic-key".into())).unwrap();
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let body = request(&mut socket);
        handle(&mut socket, body);
    });
    (provider, worker)
}

fn request(socket: &mut TcpStream) -> Value {
    let mut r = BufReader::new(socket);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert_ne!(r.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut data = vec![0; length.unwrap()];
    r.read_exact(&mut data).unwrap();
    serde_json::from_slice(&data).unwrap()
}

fn headers(socket: &mut TcpStream, content_type: &str) {
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
}

fn closed(socket: &mut TcpStream) {
    let mut byte = [0];
    match socket.read(&mut byte) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("socket was not closed: {other:?}"),
    }
}

fn fast_limits() -> Limits {
    Limits {
        idle: Duration::from_millis(150),
        content: Duration::from_secs(1),
        request: Duration::from_secs(2),
    }
}

#[test]
fn chat_wire_omits_null_fields_and_tools_for_summary() {
    let mut provider = ChatCompletions::new("http://127.0.0.1:1", "m".into(), None).unwrap();
    let call = ToolCall {
        id: "c1".into(),
        kind: "function".into(),
        function: FunctionCall {
            name: "run".into(),
            arguments: "{}".into(),
        },
    };
    let mut messages = vec![
        Message::User {
            content: "hi".into(),
            images: vec![],
            local: Default::default(),
        },
        Message::Assistant {
            content: Some(String::new()),
            tool_calls: vec![call],
            phase: None,
            step_effort: None,
            legacy_reasoning: None,
            reasoning_content: None,
            continuation: None,
        },
        Message::Tool {
            images: vec![],
            tool_call_id: "c1".into(),
            content: "ok".into(),
        },
    ];
    let expected = json!([
        {"role":"user","content":"hi"},
        {"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"run","arguments":"{}"}}]},
        {"role":"tool","content":"ok","tool_call_id":"c1"}
    ]);
    assert_eq!(
        provider.chat_body(&messages, None, None, None),
        json!({
            "model":"m", "messages":expected, "stream":true,
            "stream_options":{"include_usage":true}
        })
    );
    let body = provider.body(&messages).unwrap();
    assert_eq!(body["messages"], expected);
    assert!(body.get("thinking").is_none());
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("max_tokens").is_none());
    let summary = provider
        .body_for(&messages, RequestMode::Summary { max_tokens: 512 })
        .unwrap();
    assert_eq!(
        summary,
        json!({
            "model":"m", "messages":expected, "stream":true,
            "stream_options":{"include_usage":true}, "max_tokens":512,
            "thinking":{"type":"disabled"}
        })
    );
    let tag = provider.continuation(vec![]);
    messages.push(Message::Assistant {
        content: None,
        tool_calls: vec![],
        phase: None,
        step_effort: None,
        legacy_reasoning: None,
        reasoning_content: Some("r".into()),
        continuation: Some(tag),
    });
    provider.set_effort("max").unwrap();
    assert_eq!(
        provider.chat_body(&messages[3..], None, None, Some(true)),
        json!({"model":"m","messages":[{"role":"assistant","reasoning_content":"r"}],
            "thinking":{"type":"enabled"},"reasoning_effort":"max",
            "stream":true,"stream_options":{"include_usage":true}})
    );
    let on = provider.body(&messages).unwrap();
    assert_eq!(
        on["messages"][3],
        json!({"role":"assistant","reasoning_content":"r"})
    );
    assert_eq!(on["thinking"], json!({"type":"enabled"}));
    assert_eq!(on["reasoning_effort"], "max");
    provider
        .configure_reasoning(Some(false), Some("max"), true)
        .unwrap();
    let off = provider.body(&messages).unwrap();
    assert_eq!(off["thinking"], json!({"type":"disabled"}));
    assert!(off.get("reasoning_effort").is_none());
    for origin in ["other-model", ""] {
        let mut tag = provider.continuation(vec![]);
        tag.model = origin.into();
        let Message::Assistant { continuation, .. } = &mut messages[3] else {
            panic!("missing assistant")
        };
        *continuation = Some(tag);
        assert_eq!(
            provider.body(&messages).unwrap()["messages"][3],
            json!({"role":"assistant","reasoning_content":"r"})
        );
    }
    let mut foreign = provider.continuation(vec![]);
    foreign.provider = "other".into();
    let Message::Assistant { continuation, .. } = &mut messages[3] else {
        panic!("missing assistant")
    };
    *continuation = Some(foreign);
    assert_eq!(
        provider.body(&messages).unwrap()["messages"][3],
        json!({"role":"assistant"})
    );
    // The stored Message format is untouched by the wire-only omission.
    assert_eq!(
        serde_json::to_value(&messages[3]).unwrap().get("content"),
        Some(&Value::Null)
    );
}

#[test]
fn chat_call_without_argument_bytes_has_no_timing_sample() {
    let (mut provider, worker) = server(|socket, _| {
        headers(socket, "text/event-stream");
        socket.write_all(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"function\":{\"name\":\"run\",\"arguments\":\"\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n").unwrap();
    });
    let mut events = Vec::new();
    let reply = provider
        .complete(
            &[],
            &mut |event| events.push(event),
            &AtomicBool::new(false),
        )
        .unwrap();
    let Message::Assistant { tool_calls, .. } = reply.message else {
        panic!("missing assistant")
    };
    assert_eq!(tool_calls[0].function.arguments, "");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::ToolArguments { .. }))
    );
    let Some(StreamEvent::AttemptFinished(report)) = events.last() else {
        panic!("missing report")
    };
    assert!(report.codes.is_empty());
    assert_eq!(report.content_bytes, 0);
    worker.join().unwrap();
}

#[test]
fn request_effort_and_sse_round_trip() {
    let (mut provider, worker) = server(|socket, body| {
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "high");
        headers(socket, "text/event-stream; charset=utf-8");
        socket.write_all(b": keepalive\r\ndata: {\"choices\":[\r\ndata: {\"delta\":{\"reasoning_content\":\"r\",\"tool_calls\":[{\"id\":\"call_\",\"function\":{\"name\":\"ru\",\"arguments\":\"{\"}}]}}]}\r\n\r\n").unwrap();
        socket.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\",\"tool_calls\":[{\"id\":\"1\",\"function\":{\"name\":\"n\",\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n").unwrap();
        socket.write_all(b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"prompt_cache_hit_tokens\":9,\"prompt_tokens_details\":{\"cached_tokens\":3,\"cache_write_tokens\":1}}}\n\ndata: [DONE]\n\n").unwrap();
        closed(socket);
    });
    provider.set_effort("high").unwrap();
    assert!(provider.set_effort("unknown").is_err());
    let mut events = Vec::new();
    let reply = provider
        .complete(&[], &mut |e| events.push(e), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(reply.finish_reason, "tool_calls");
    assert_eq!(reply.usage.prompt_tokens, 5);
    assert_eq!(reply.usage.completion_tokens, 2);
    assert_eq!(reply.usage.prompt_cache_hit_tokens, 3);
    assert_eq!(reply.usage.prompt_cache_write_tokens, 1);
    let Message::Assistant {
        content,
        reasoning_content,
        tool_calls,
        ..
    } = reply.message
    else {
        panic!()
    };
    assert_eq!(content.as_deref(), Some("hello"));
    assert_eq!(reasoning_content.as_deref(), Some("r"));
    assert_eq!(tool_calls[0].id, "call_1");
    assert_eq!(tool_calls[0].function.name, "run");
    assert_eq!(tool_calls[0].function.arguments, "{}");
    assert!(matches!(events.first(), Some(StreamEvent::AttemptStarted)));
    let Some(StreamEvent::AttemptFinished(report)) = events.last() else {
        panic!("missing report")
    };
    assert_eq!(report.content_bytes, 8);
    assert_eq!(report.codes.len(), 1);
    assert_eq!(report.codes[0].tool_call_id, "call_1");
    assert_eq!(
        report.codes[0]
            .progress
            .iter()
            .map(|p| p[1])
            .collect::<Vec<_>>(),
        [1, 2]
    );
    let deltas: Vec<_> = events
        .iter()
        .filter(|e| {
            !matches!(
                e,
                StreamEvent::AttemptStarted
                    | StreamEvent::AttemptFinished(_)
                    | StreamEvent::Data(_)
            )
        })
        .cloned()
        .collect();
    assert!(
        matches!(&deltas[..], [StreamEvent::Reasoning(r), StreamEvent::ToolArguments { index: 0, bytes: 1 }, StreamEvent::Text(t), StreamEvent::ToolArguments { index: 0, bytes: 1 }] if r == "r" && t == "hello")
    );
    worker.join().unwrap();
}

#[test]
fn content_type_requires_json_or_sse_and_json_usage_is_preserved() {
    let (provider, worker) = server(|socket, _| {
        headers(socket, "application/json");
        socket.write_all(br#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_cache_hit_tokens":7}}"#).unwrap();
    });
    let reply = provider
        .attempt(
            &provider.body(&[]).unwrap(),
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(reply.usage.prompt_cache_hit_tokens, 7);
    worker.join().unwrap();
    let (provider, worker) = server(|socket, _| {
        headers(socket, "text/plain");
        socket.write_all(b"data: [DONE]\n\n").unwrap();
    });
    assert!(
        matches!(provider.attempt(&provider.body(&[]).unwrap(), &mut |_| {}, &AtomicBool::new(false)), Err(e) if e.reason.contains("content type"))
    );
    worker.join().unwrap();
}

#[test]
fn missing_done_does_not_replay_visible_text() {
    let (mut provider, worker) = server(|socket, _| {
        headers(socket, "text/event-stream");
        socket.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"stop\"}]}\n\n").unwrap();
    });
    let mut events = Vec::new();
    let error = provider
        .complete(&[], &mut |e| events.push(e), &AtomicBool::new(false))
        .err()
        .unwrap();
    assert!(error.to_string().contains("missing [DONE]"));
    assert!(matches!(events.first(), Some(StreamEvent::AttemptStarted)));
    assert!(
        matches!(events.last(), Some(StreamEvent::AttemptFinished(report)) if report.error.is_some())
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Text(t) if t == "partial"))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, StreamEvent::Retry { .. }))
    );
    worker.join().unwrap();
}

#[test]
fn cancellation_interrupts_an_idle_socket_and_closes_it() {
    let (mut provider, worker) = server(|socket, _| {
        headers(socket, "text/event-stream");
        socket
            .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n")
            .unwrap();
        closed(socket);
    });
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    let error = provider
        .complete(
            &[],
            &mut |e| {
                if let StreamEvent::Text(_) = e {
                    cancel.store(true, Ordering::Release);
                }
            },
            &cancel,
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("canceled"));
    assert!(start.elapsed() < Duration::from_secs(2));
    worker.join().unwrap();
    // Cancellation outside callbacks while the provider is blocked in body I/O.
    let (mut provider, worker) = server(|socket, _| {
        headers(socket, "text/event-stream");
        socket.write_all(b": waiting\n\n").unwrap();
        closed(socket);
    });
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(100));
            cancel.store(true, Ordering::Release);
        });
        let error = provider.complete(&[], &mut |_| {}, &cancel).err().unwrap();
        assert!(error.to_string().contains("canceled"));
    });
    worker.join().unwrap();
}

#[test]
fn idle_timeout_closes_socket_and_partial_lines_reset_idle() {
    let (mut provider, worker) = server(|socket, _| {
        headers(socket, "text/event-stream");
        closed(socket);
    });
    provider.set_limits(fast_limits()).unwrap();
    let mut report = None;
    let started = Instant::now();
    let result = provider.attempt(
        &provider.body(&[]).unwrap(),
        &mut |event| {
            if let StreamEvent::AttemptFinished(value) = event {
                report = Some(value);
            }
        },
        &AtomicBool::new(false),
    );
    assert!(matches!(result, Err(e) if e.reason.contains("Stream idle timeout")));
    assert!(started.elapsed() < Duration::from_secs(2));
    let report = report.unwrap();
    assert_eq!(report.error_name, Some("StreamIdleTimeout"));
    assert_eq!(report.bytes, 0);
    assert_eq!(report.first_data_ms, None);
    assert_eq!(report.max_gap_ms, None);
    worker.join().unwrap();

    let (mut provider, worker) = server(|socket, _| {
        headers(socket, "text/event-stream");
        for fragment in [
            b": abc".as_slice(),
            b"def",
            b"ghi",
            b"\n\n",
            b"data: [DONE]\n\n",
        ] {
            socket.write_all(fragment).unwrap();
            thread::sleep(Duration::from_millis(60));
        }
    });
    provider.set_limits(fast_limits()).unwrap();
    provider
        .attempt(
            &provider.body(&[]).unwrap(),
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
    worker.join().unwrap();
}

#[test]
fn heartbeat_only_content_timeout_and_argument_progress_request_timeout() {
    for (argument_progress, expected) in [
        (false, "Stream content idle timeout"),
        (true, "Model request timeout"),
    ] {
        let (mut provider, worker) = server(move |socket, _| {
            headers(socket, "text/event-stream");
            let payload: &[u8] = if argument_progress {
                b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"a\"}}]}}]}\n\n"
            } else {
                b": heartbeat\n\n"
            };
            for _ in 0..20 {
                if socket.write_all(payload).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
        });
        provider
            .set_limits(Limits {
                idle: Duration::from_millis(200),
                content: Duration::from_millis(150),
                request: Duration::from_millis(350),
            })
            .unwrap();
        let result = provider.attempt(
            &provider.body(&[]).unwrap(),
            &mut |_| {},
            &AtomicBool::new(false),
        );
        assert!(matches!(result, Err(e) if e.reason.contains(expected)));
        worker.join().unwrap();
    }
}

#[test]
fn retry_notice_cancellation_and_sanitized_http_errors() {
    let (mut provider, worker) = server(|socket, _| {
        socket.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 13\r\nConnection: close\r\n\r\nsynthetic-key").unwrap();
    });
    let cancel = AtomicBool::new(false);
    let mut events = Vec::new();
    let error = provider
        .complete(
            &[],
            &mut |event| {
                if matches!(event, StreamEvent::Retry { .. }) {
                    cancel.store(true, Ordering::Release);
                }
                events.push(event);
            },
            &cancel,
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("canceled"));
    assert!(
        matches!(&events[..], [StreamEvent::AttemptStarted, StreamEvent::AttemptFinished(_), StreamEvent::Retry { attempt: 1, delay_ms: 1000, reason }] if reason == "provider HTTP 503: [redacted]")
    );
    worker.join().unwrap();

    let (mut provider, worker) = server(|socket, _| {
        socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 13\r\nConnection: close\r\n\r\nsynthetic-key").unwrap();
    });
    let error = provider
        .complete(
            &[],
            &mut |e| {
                assert!(matches!(
                    e,
                    StreamEvent::AttemptStarted | StreamEvent::AttemptFinished(_)
                ))
            },
            &AtomicBool::new(false),
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("NIB_API_KEY"));
    assert!(!error.to_string().contains("synthetic-key"));
    worker.join().unwrap();
}

#[test]
fn cancellation_at_attempt_finish_suppresses_retry_notice() {
    let (mut provider, worker) = server(|socket, _| {
        socket.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 9\r\nConnection: close\r\n\r\ntry later").unwrap();
    });
    let cancel = AtomicBool::new(false);
    let mut events = Vec::new();
    let error = provider
        .complete(
            &[],
            &mut |event| {
                if matches!(event, StreamEvent::AttemptFinished(_)) {
                    cancel.store(true, Ordering::Release);
                }
                events.push(event);
            },
            &cancel,
        )
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "provider HTTP 503: try later");
    assert!(
        matches!(&events[..], [StreamEvent::AttemptStarted, StreamEvent::AttemptFinished(report)] if report.error_name == Some("HttpTransient"))
    );
    worker.join().unwrap();
}

#[test]
fn shared_retry_preserves_all_pinned_terminal_classes_and_attempt_limit() {
    let mut provider = ChatCompletions::new("http://127.0.0.1:1", "mock".into(), None).unwrap();
    for error_name in [
        "HttpTransient",
        "HttpStatus",
        "InvalidCredentials",
        "ProviderFailed",
        "OutOfMemory",
        "TooManyToolCalls",
        "Canceled",
    ] {
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let mut calls = 0;
        let error = provider
            .complete_with(
                json!({}),
                RequestMode::Interactive,
                &mut |e| events.push(e),
                &cancel,
                |_, _, emit, cancel, started| {
                    calls += 1;
                    emit(StreamEvent::AttemptStarted);
                    let mut failure = Failure::retry("synthetic terminal detail").named(error_name);
                    // The real backoff schedule is covered by the wire tests.
                    failure.delay_ms = Some(0);
                    timing::Clock::new(Limits::default(), cancel, started)
                        .finish(Err(failure), emit)
                },
            )
            .err()
            .unwrap();
        let expected = if error_name == "HttpTransient" {
            MAX_ATTEMPTS
        } else {
            1
        };
        assert_eq!(calls, expected);
        assert_eq!(error.to_string(), "synthetic terminal detail");
        assert_eq!(events.len(), expected * 3 - 1);
        for (i, pair) in events.chunks(3).enumerate() {
            assert!(
                matches!(&pair[..2], [StreamEvent::AttemptStarted, StreamEvent::AttemptFinished(report)] if report.error_name == Some(error_name) && report.error.as_deref() == Some("synthetic terminal detail"))
            );
            if i + 1 < expected {
                assert!(
                    matches!(&pair[2], StreamEvent::Retry { attempt, reason, .. } if *attempt == i + 1 && reason == "synthetic terminal detail")
                );
            }
        }
    }
}

fn upload_length(reader: &mut impl BufRead) -> usize {
    let mut length = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            return length.unwrap();
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse().unwrap());
        }
    }
}

fn drain_upload(reader: &mut impl Read) -> usize {
    let mut buf = [0; 8192];
    let mut total = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return total,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return total,
            Err(e) => panic!("upload did not stop: {e}"),
        }
    }
}

#[test]
fn rejects_large_upload_before_body_and_does_not_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let length = upload_length(&mut reader);
        reader.get_mut().write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 22\r\nConnection: close\r\n\r\ncustom gateway refusal").unwrap();
        reader
            .get_ref()
            .shutdown(std::net::Shutdown::Write)
            .unwrap();
        // reqwest does not implement Expect: 100-continue gating. In-flight
        // body bytes are permitted, but the rejection must stop the upload.
        assert!(drain_upload(&mut reader) < length);
    });
    let mut provider = ChatCompletions::new(&url, "mock".into(), None).unwrap();
    let error = provider
        .complete(
            &[Message::User {
                content: "x".repeat(16 * 1024 * 1024),
                images: vec![],
                local: Default::default(),
            }],
            &mut |e| {
                assert!(matches!(
                    e,
                    StreamEvent::AttemptStarted | StreamEvent::AttemptFinished(_)
                ))
            },
            &AtomicBool::new(false),
        )
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "HTTP 413: custom gateway refusal");
    worker.join().unwrap();
}

#[test]
fn rejection_after_partial_upload_stops_producer_with_client_alive() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let length = upload_length(&mut reader);
        let mut partial = [0; 16 * 1024];
        reader.read_exact(&mut partial).unwrap();
        assert_eq!(partial[0], b'{');
        // Reject only after receiving positive body bytes. Leave the read
        // side open to detect whether the client keeps uploading anyway.
        let detail = b"gateway refused synthetic-key\x1b";
        write!(
            reader.get_mut(),
            "HTTP/1.1 413 Payload Too Large\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            detail.len()
        )
        .unwrap();
        reader.get_mut().write_all(&detail[..8]).unwrap();
        thread::sleep(Duration::from_millis(30));
        reader.get_mut().write_all(&detail[8..]).unwrap();
        let received = partial.len() + drain_upload(&mut reader);
        assert!(
            received >= partial.len() && received < length,
            "late rejection did not stop upload: {received}/{length}"
        );
        received
    });
    let mut provider =
        ChatCompletions::new(&url, "mock".into(), Some("synthetic-key".into())).unwrap();
    let mut events = Vec::new();
    let error = provider
        .complete(
            &[Message::User {
                content: "x".repeat(16 * 1024 * 1024),
                images: vec![],
                local: Default::default(),
            }],
            &mut |e| events.push(e),
            &AtomicBool::new(false),
        )
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "HTTP 413: gateway refused [redacted]");
    assert!(
        matches!(&events[..], [StreamEvent::AttemptStarted, StreamEvent::AttemptFinished(report)] if report.error.as_deref() == Some("HTTP 413: gateway refused [redacted]"))
    );
    // Drive background connection tasks after the error without destroying
    // the runtime or the client (runtime shutdown alone could mask the bug).
    provider
        .transport
        .run(async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        })
        .unwrap();
    assert!(worker.join().unwrap() >= 16 * 1024);
}

#[test]
fn consecutive_sse_requests_reuse_the_same_tcp_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let payload = b"data: [DONE]\n\n";
        for _ in 0..2 {
            assert_eq!(request(&mut socket)["model"], "mock");
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            )
            .unwrap();
            socket.write_all(payload).unwrap();
        }
    });
    let provider = ChatCompletions::new(&url, "mock".into(), None).unwrap();
    for _ in 0..2 {
        provider
            .attempt(
                &provider.body(&[]).unwrap(),
                &mut |_| {},
                &AtomicBool::new(false),
            )
            .unwrap();
    }
    worker.join().unwrap();
}

#[test]
fn cancellation_before_headers_closes_socket_and_client_can_request_again() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        request(&mut socket);
        tx.send(()).unwrap();
        closed(&mut socket);
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        request(&mut socket);
        headers(&mut socket, "text/event-stream");
        socket.write_all(b"data: [DONE]\n\n").unwrap();
    });
    let provider = ChatCompletions::new(&url, "mock".into(), None).unwrap();
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let cancel_ref = &cancel;
        scope.spawn(move || {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::sleep(Duration::from_millis(50));
            cancel_ref.store(true, Ordering::Release);
        });
        let start = Instant::now();
        let result = provider.attempt(&provider.body(&[]).unwrap(), &mut |_| {}, &cancel);
        assert!(matches!(result, Err(e) if e.reason.contains("canceled")));
        assert!(start.elapsed() < Duration::from_secs(2));
    });
    cancel.store(false, Ordering::Release);
    provider
        .attempt(&provider.body(&[]).unwrap(), &mut |_| {}, &cancel)
        .unwrap();
    worker.join().unwrap();
}

#[test]
fn retries_unseen_failure_then_completes_with_fresh_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            request(&mut socket);
            headers(&mut socket, "text/event-stream");
            if attempt == 0 {
                socket
                    .write_all(b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":999}}\n\n")
                    .unwrap();
            } else {
                socket.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":7}}\n\ndata: [DONE]\n\n").unwrap();
            }
        }
    });
    let mut provider = ChatCompletions::new(&url, "mock".into(), None).unwrap();
    let mut events = Vec::new();
    let reply = provider
        .complete(&[], &mut |e| events.push(e), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(reply.usage.prompt_tokens, 7);
    let reports: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let StreamEvent::AttemptFinished(report) = e {
                Some(report)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].error.is_some());
    assert_eq!(reports[0].content_bytes, 0);
    assert!(reports[0].bytes > 0);
    assert!(reports[1].error.is_none());
    assert_eq!(reports[1].content_bytes, 2);
    assert!(reports[1].start_ms >= reports[0].end_ms + 1000);
    let retry = events
        .iter()
        .position(|e| {
            matches!(
                e,
                StreamEvent::Retry {
                    attempt: 1,
                    delay_ms: 1000,
                    ..
                }
            )
        })
        .unwrap();
    assert!(matches!(events[retry - 1], StreamEvent::AttemptFinished(_)));
    assert!(matches!(events[retry + 1], StreamEvent::AttemptStarted));
    assert!(
        events[..retry]
            .iter()
            .any(|e| matches!(e, StreamEvent::Data(n) if *n > 0))
    );
    assert!(
        events[retry + 1..]
            .iter()
            .any(|e| matches!(e, StreamEvent::Text(t) if t == "ok"))
    );
    worker.join().unwrap();
}

#[test]
fn completed_stream_joins_watchdog_without_waiting_for_deadline() {
    // Keep the existing case-map symbol; async I/O no longer has a watchdog thread.
    let (mut provider, worker) = server(|socket, _| {
        headers(socket, "text/event-stream");
        socket.write_all(b"data: [DONE]\n\n").unwrap();
        closed(socket);
    });
    let start = Instant::now();
    let mut events = Vec::new();
    provider
        .complete(&[], &mut |e| events.push(e), &AtomicBool::new(false))
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(
        matches!(events.last(), Some(StreamEvent::AttemptFinished(report)) if report.error.is_none())
    );
    worker.join().unwrap();
}

#[test]
fn request_deadline_interrupts_pending_headers() {
    let (mut provider, worker) = server(|socket, _| closed(socket));
    provider
        .set_limits(Limits {
            idle: Duration::from_secs(2),
            content: Duration::from_secs(2),
            request: Duration::from_millis(150),
        })
        .unwrap();
    let result = provider.attempt(
        &provider.body(&[]).unwrap(),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert!(matches!(result, Err(e) if e.reason.contains("Model request timeout")));
    worker.join().unwrap();
}

#[test]
fn redirects_are_terminal_and_not_followed() {
    let (provider, worker) = server(|socket, _| {
        socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let result = provider.attempt(
        &provider.body(&[]).unwrap(),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert!(matches!(result, Err(e) if !e.retry && e.reason == "provider HTTP 307"));
    worker.join().unwrap();
}

#[test]
fn oversized_rejection_detail_is_not_exposed() {
    let (provider, worker) = server(|socket, _| {
        let detail = vec![b'x'; 64 * 1024 + 1];
        write!(
            socket,
            "HTTP/1.1 413 Payload Too Large\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            detail.len()
        )
        .unwrap();
        // Client may stop reading as soon as the limit is exceeded.
        let _ = socket.write_all(&detail);
    });
    let result = provider.attempt(
        &provider.body(&[]).unwrap(),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    assert!(matches!(result, Err(e) if !e.retry && e.reason == "HTTP 413"));
    worker.join().unwrap();
}

#[test]
fn pre_canceled_request_never_connects() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut provider = ChatCompletions::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        "mock".into(),
        None,
    )
    .unwrap();
    let error = provider
        .complete(
            &[],
            &mut |_| panic!("pre-canceled request emitted an event"),
            &AtomicBool::new(true),
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("canceled"));
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
}

#[test]
fn http_rejection_detail_is_bounded_and_preserves_status_class() {
    for (status, payload, expected) in [
        (
            400,
            "invalid request".to_owned(),
            "provider HTTP 400: invalid request",
        ),
        (429, "try later".to_owned(), "provider HTTP 429: try later"),
        (
            503,
            "service unavailable".to_owned(),
            "provider HTTP 503: service unavailable",
        ),
        (
            400,
            "synthetic-\x1bkey".to_owned(),
            "provider HTTP 400: [redacted]",
        ),
        (400, "x".repeat(64 * 1024 + 1), "provider HTTP 400"),
    ] {
        let (provider, worker) = server(move |socket, _| {
            write!(
                socket,
                "HTTP/1.1 {status} Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .unwrap();
            socket.write_all(payload.as_bytes()).unwrap();
            closed(socket);
        });
        let failure = provider
            .attempt(
                &provider.body(&[]).unwrap(),
                &mut |_| {},
                &AtomicBool::new(false),
            )
            .err()
            .unwrap();
        assert_eq!(failure.reason, expected);
        assert_eq!(failure.retry, status == 429 || status >= 500);
        assert_eq!(
            failure.error_name,
            if failure.retry {
                "HttpTransient"
            } else {
                "HttpStatus"
            }
        );
        worker.join().unwrap();
    }
}

#[test]
fn stalled_http_rejection_keeps_status_without_exposing_partial_detail() {
    let (mut provider, worker) = server(|socket, _| {
        socket.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 100\r\nConnection: close\r\n\r\nsynthetic-key").unwrap();
        closed(socket);
    });
    provider.limits = fast_limits();
    let mut events = Vec::new();
    let error = provider
        .attempt(
            &provider.body(&[]).unwrap(),
            &mut |e| events.push(e),
            &AtomicBool::new(false),
        )
        .err()
        .unwrap();
    assert!(error.retry);
    assert_eq!(error.error_name, "StreamIdleTimeout");
    assert_eq!(
        error.reason,
        "Stream idle timeout after 0.15s without receiving bytes.\nprovider HTTP 503"
    );
    assert!(
        matches!(&events[..], [StreamEvent::AttemptStarted, StreamEvent::AttemptFinished(report)] if report.error_name == Some(error.error_name) && report.error.as_deref() == Some(error.reason.as_str()) && report.bytes == 0)
    );
    worker.join().unwrap();
}

#[test]
fn chat_terminal_errors_preserve_classification_and_do_not_retry() {
    for (body, name, reason) in [
        (
            "data: {\"error\":{\"message\":\"synthetic-key\"}}\n\n",
            "ProviderFailed",
            "provider stream reported an error",
        ),
        (
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":65,\"function\":{}}]}}]}\n\n",
            "TooManyToolCalls",
            "too many provider tool calls",
        ),
    ] {
        let (mut provider, worker) = server(move |socket, _| {
            headers(socket, "text/event-stream");
            socket.write_all(body.as_bytes()).unwrap();
            closed(socket);
        });
        let mut events = Vec::new();
        let error = provider
            .complete(
                &[],
                &mut |e| {
                    assert!(!matches!(e, StreamEvent::Retry { .. }));
                    events.push(e);
                },
                &AtomicBool::new(false),
            )
            .err()
            .unwrap();
        assert_eq!(error.to_string(), reason);
        assert!(matches!(events.first(), Some(StreamEvent::AttemptStarted)));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, StreamEvent::AttemptStarted))
                .count(),
            1
        );
        assert!(
            matches!(events.last(), Some(StreamEvent::AttemptFinished(report)) if report.error_name == Some(name) && report.error.as_deref() == Some(reason))
        );
        worker.join().unwrap();
    }
}

#[test]
fn chat_missing_choices_is_invalid_even_with_done() {
    for body in [
        "{}",
        "{\"choices\":null}",
        "{\"usage\":{\"prompt_tokens\":5}}",
    ] {
        let (provider, worker) = server(move |socket, _| {
            headers(socket, "text/event-stream");
            write!(socket, "data: {body}\n\ndata: [DONE]\n\n").unwrap();
            closed(socket);
        });
        let mut events = Vec::new();
        let error = provider
            .attempt(
                &provider.body(&[]).unwrap(),
                &mut |e| events.push(e),
                &AtomicBool::new(false),
            )
            .err()
            .unwrap();
        assert!(error.retry);
        assert_eq!(error.error_name, "InvalidResponse");
        assert!(
            matches!(events.last(), Some(StreamEvent::AttemptFinished(report)) if report.error_name == Some("InvalidResponse"))
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, StreamEvent::Text(_) | StreamEvent::Reasoning(_)))
        );
        worker.join().unwrap();
    }
}

#[test]
fn argument_only_stream_retries_with_fresh_timing_and_ordered_attempts() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        for attempt in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            request(&mut socket);
            headers(&mut socket, "text/event-stream");
            if attempt < 2 {
                socket.write_all(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"old\",\"function\":{\"name\":\"run\",\"arguments\":\"failed\"}}]}}],\"usage\":{\"prompt_tokens\":999}}\n\n").unwrap();
            } else {
                socket.write_all(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"new\",\"function\":{\"name\":\"run\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"{\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":7}}\n\ndata: [DONE]\n\n").unwrap();
            }
        }
    });
    let mut provider = ChatCompletions::new(&url, "mock".into(), None).unwrap();
    let mut events = Vec::new();
    let reply = provider
        .complete(&[], &mut |e| events.push(e), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(reply.usage.prompt_tokens, 7);
    let mut sequence = Vec::new();
    let mut data = 0;
    for event in &events {
        match event {
            StreamEvent::AttemptStarted => {
                sequence.push("started");
                data = 0;
            }
            StreamEvent::Data(n) => data += n,
            StreamEvent::AttemptFinished(report) => {
                assert!(data > 0);
                sequence.push("finished");
                if report.error.is_none() {
                    assert_eq!(report.codes.len(), 1);
                    assert_eq!(report.codes[0].tool_call_id, "new");
                    assert_eq!(
                        report.codes[0]
                            .progress
                            .iter()
                            .map(|p| p[1])
                            .collect::<Vec<_>>(),
                        [1, 2]
                    );
                    assert_eq!(report.content_bytes, 2);
                }
            }
            StreamEvent::Retry {
                attempt, delay_ms, ..
            } => {
                assert_eq!(*delay_ms, 1000 << (*attempt - 1));
                sequence.push("retry");
            }
            StreamEvent::ToolArguments { .. } => {}
            other => panic!("unexpected visible event: {other:?}"),
        }
    }
    assert_eq!(
        sequence,
        [
            "started", "finished", "retry", "started", "finished", "retry", "started", "finished"
        ]
    );
    let Message::Assistant { tool_calls, .. } = reply.message else {
        panic!("expected assistant")
    };
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].id, "new");
    assert_eq!(tool_calls[0].function.arguments, "{}");
    worker.join().unwrap();
}
