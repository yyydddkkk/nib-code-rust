use super::*;
use crate::provider::Limits;
use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn clock(cancel: &AtomicBool) -> Clock<'_> {
    Clock::new(
        Limits {
            idle: TEST_TIMEOUT,
            content: TEST_TIMEOUT,
            request: TEST_TIMEOUT,
        },
        cancel,
        Instant::now(),
    )
}

#[test]
fn failed_run_drops_detached_async_work_but_success_keeps_runtime() {
    let transport = Transport::new(true).unwrap();
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = DropFlag(dropped.clone());
    transport
        .run(async {
            let (started, ready) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let _guard = guard;
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            ready.await.unwrap();
            Ok(())
        })
        .unwrap();
    assert!(!dropped.load(Ordering::Acquire));
    assert!(transport.connection.borrow().is_some());

    // The detached task never completes on its own, no matter how long the
    // runtime is driven. Its destructor must run before the error returns.
    let error = transport
        .run(async { Err::<(), _>(Failure::retry("test failure")) })
        .unwrap_err();
    assert_eq!(error.reason, "test failure");
    assert!(dropped.load(Ordering::Acquire));
    assert!(transport.connection.borrow().is_none());
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = DropFlag(dropped.clone());
    transport
        .run(async {
            let (started, ready) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let _guard = guard;
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            ready.await.unwrap();
            Ok(())
        })
        .unwrap();
    assert!(transport.connection.borrow().is_some());
    assert!(!dropped.load(Ordering::Acquire));
    drop(transport);
    assert!(dropped.load(Ordering::Acquire));
}

#[test]
fn request_deadline_drops_pending_work_before_return_without_setting_cancel() {
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    let dropped = Arc::new(AtomicBool::new(false));
    let worker_dropped = Arc::new(AtomicBool::new(false));
    let guard = DropFlag(dropped.clone());
    let worker_guard = DropFlag(worker_dropped.clone());
    let start = Instant::now();
    let clock = Clock::new(
        Limits {
            idle: TEST_TIMEOUT,
            content: TEST_TIMEOUT,
            request: Duration::from_millis(100),
        },
        &cancel,
        start,
    );
    let result = transport.run(clock.wait(async move {
        let _guard = guard;
        let (started, ready) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _guard = worker_guard;
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
        std::future::pending::<()>().await
    }));
    assert!(matches!(result, Err(e) if e.reason.contains("Model request timeout")));
    assert!(dropped.load(Ordering::Acquire));
    assert!(worker_dropped.load(Ordering::Acquire));
    assert!(!cancel.load(Ordering::Acquire));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(transport.connection.borrow().is_none());
}

// A minimal test-only resolver: issue a DNS A query over real loopback UDP
// and await a reply. This tests the injectable resolver/connector path and
// verifies both the lookup and resolver-owned task are dropped.
const QUERY: &[u8] =
    b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07pending\x07invalid\x00\x00\x01\x00\x01";

struct PendingResolver {
    server: SocketAddr,
    dropped: Arc<AtomicBool>,
    worker_dropped: Arc<AtomicBool>,
}

impl PendingResolver {
    fn resolve(&self, name: Name) -> ResolveFuture {
        assert_eq!(name.as_str(), "pending.invalid");
        let server = self.server;
        let guard = DropFlag(self.dropped.clone());
        let worker_guard = DropFlag(self.worker_dropped.clone());
        Box::pin(async move {
            let _guard = guard;
            // Model a resolver-owned background driver that does not stop
            // just because the lookup future is dropped.
            let (started, ready) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let _guard = worker_guard;
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            ready.await.unwrap();
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
            socket.connect(server).await?;
            socket.send(QUERY).await?;
            let mut reply = [0; 512];
            socket.recv(&mut reply).await?;
            Err(std::io::Error::other("unexpected DNS reply").into())
        })
    }
}

#[test]
fn canceled_pending_dns_drops_resolver_before_return() {
    let dns = UdpSocket::bind("127.0.0.1:0").unwrap();
    dns.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
    let dropped = Arc::new(AtomicBool::new(false));
    let worker_dropped = Arc::new(AtomicBool::new(false));
    let resolver = Arc::new(PendingResolver {
        server: dns.local_addr().unwrap(),
        dropped: dropped.clone(),
        worker_dropped: worker_dropped.clone(),
    });
    let transport = Transport {
        websocket: RefCell::new(None),
        loopback: true,
        connection: RefCell::new(Some(
            Connection::new(Dns(Arc::new(move |name| resolver.resolve(name)))).unwrap(),
        )),
    };
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut query = [0; 512];
            let (len, _) = dns.recv_from(&mut query).unwrap();
            assert_eq!(&query[..len], QUERY);
            assert!(!dropped.load(Ordering::Acquire));
            assert!(!worker_dropped.load(Ordering::Acquire));
            // Deliberately never reply. Cancel only after the resolver has
            // actually issued the query, not after an arbitrary delay.
            cancel.store(true, Ordering::Release);
        });
        let result = transport.run(transport.request(
            "http://pending.invalid/",
            None,
            b"{}".to_vec(),
            &clock(&cancel),
            &mut |_| {},
        ));
        assert!(matches!(result, Err(e) if e.reason.contains("canceled")));
        assert!(dropped.load(Ordering::Acquire));
        assert!(worker_dropped.load(Ordering::Acquire));
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn canceled_pending_tls_connector_closes_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("https://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        assert!(start.elapsed() < TEST_TIMEOUT, "no TCP connection");
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
            // TCP has connected. Read the TLS ClientHello record, but never
            // reply, leaving the actual TLS connector pending.
            let mut header = [0; 5];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 22); // TLS handshake record
            let mut record = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
            socket.read_exact(&mut record).unwrap();
            assert_eq!(record[0], 1); // ClientHello
            cancel.store(true, Ordering::Release);
            // No response is ever sent. The client must close the connection
            // without another run or transport drop.
            let mut byte = [0];
            match socket.read(&mut byte) {
                Ok(0) => {}
                Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
                other => panic!("TLS socket not closed: {other:?}"),
            }
        });
        let result = transport.run(transport.request(
            &endpoint,
            None,
            b"{}".to_vec(),
            &clock(&cancel),
            &mut |_| {},
        ));
        assert!(matches!(result, Err(e) if e.reason.contains("canceled")));
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn canceled_hickory_dns_releases_loopback_udp_socket() {
    use hickory_resolver::{
        config::{NameServerConfig, ResolverConfig},
        name_server::TokioConnectionProvider,
        proto::xfer::Protocol,
    };
    let dns = UdpSocket::bind("127.0.0.1:0").unwrap();
    dns.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
    let mut config = ResolverConfig::new();
    config.add_name_server(NameServerConfig::new(
        dns.local_addr().unwrap(),
        Protocol::Udp,
    ));
    let dropped = Arc::new(AtomicBool::new(false));
    let guard_flag = dropped.clone();
    let resolver = Dns(Arc::new(move |name| {
        let config = config.clone();
        let guard = DropFlag(guard_flag.clone());
        Box::pin(async move {
            let _guard = guard;
            let mut builder =
                TokioResolver::builder_with_config(config, TokioConnectionProvider::default());
            builder.options_mut().ip_strategy = LookupIpStrategy::Ipv4Only;
            builder.options_mut().timeout = TEST_TIMEOUT;
            let resolver = builder.build();
            let lookup = resolver.lookup_ip(name.as_str()).await?;
            Ok(lookup
                .into_iter()
                .map(|ip| SocketAddr::new(ip, 0))
                .collect::<Vec<_>>()
                .into_iter())
        })
    }));
    let transport = Transport {
        websocket: RefCell::new(None),
        loopback: true,
        connection: RefCell::new(Some(Connection::new(resolver).unwrap())),
    };
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let mut query = [0; 512];
            let (len, from) = dns.recv_from(&mut query).unwrap();
            let msg = hickory_resolver::proto::op::Message::from_vec(&query[..len]).unwrap();
            assert_eq!(msg.queries()[0].name().to_ascii(), "pending.nib-test.");
            assert!(!dropped.load(Ordering::Acquire));
            cancel.store(true, Ordering::Release);
            from
        });
        let result = transport.run(transport.request(
            "http://pending.nib-test./",
            None,
            b"{}".to_vec(),
            &clock(&cancel),
            &mut |_| {},
        ));
        assert!(matches!(result, Err(e) if e.reason.contains("canceled")));
        assert!(dropped.load(Ordering::Acquire));
        assert!(transport.connection.borrow().is_none());
        // The actual Hickory UDP socket must be gone before another run.
        let source = peer.join().unwrap();
        UdpSocket::bind(source).expect("Hickory UDP source port still bound");
    });
}

fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
                socket.set_write_timeout(Some(TEST_TIMEOUT)).unwrap();
                socket.set_nodelay(true).unwrap();
                return socket;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(start.elapsed() < TEST_TIMEOUT, "no TCP connection");
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
}

fn read_request(socket: &mut TcpStream) {
    let mut reader = BufReader::new(socket);
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = [0; 2];
    reader.read_exact(&mut body).unwrap();
    assert_eq!(&body, b"{}");
}

fn assert_closed(socket: &mut TcpStream) {
    let mut buf = [0];
    match socket.read(&mut buf) {
        Ok(0) => (),
        Err(e) if e.kind() == ErrorKind::ConnectionReset => (),
        other => panic!("socket not closed: {other:?}"),
    }
}

fn header_limits() -> Limits {
    Limits {
        idle: Duration::from_millis(300),
        content: TEST_TIMEOUT,
        request: TEST_TIMEOUT,
    }
}

fn attempt(
    transport: &Transport,
    endpoint: &str,
    limits: Limits,
) -> (AttemptResult<Reply>, crate::provider::AttemptReport, usize) {
    let cancel = AtomicBool::new(false);
    let clock = Clock::new(limits, &cancel, Instant::now());
    let mut bytes = 0;
    let result =
        transport.run(
            transport.request(endpoint, None, b"{}".to_vec(), &clock, &mut |event| {
                if let StreamEvent::Data(count) = event {
                    bytes += count;
                }
            }),
        );
    let mut report = None;
    let result = clock.finish(result, &mut |event| {
        if let StreamEvent::AttemptFinished(value) = event {
            report = Some(value);
        }
    });
    (result, report.unwrap(), bytes)
}

const SSE: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n";

fn write_sse(socket: &mut TcpStream, len: usize) {
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {len}\r\n\r\n"
    )
    .unwrap();
    socket.write_all(SSE).unwrap();
}

#[test]
fn fully_framed_chunked_streams_can_reuse_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            for _ in 0..2 {
                read_request(&mut socket);
                let mut response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", SSE.len()).into_bytes();
                response.extend_from_slice(SSE);
                response.extend_from_slice(b"\r\n0\r\n\r\n");
                socket.write_all(&response).unwrap();
            }
            assert_closed(&mut socket);
        });
        for _ in 0..2 {
            assert!(attempt(&transport, &endpoint, header_limits()).0.is_ok());
            assert!(transport.connection.borrow().is_some());
        }
        drop(transport);
    });
}

#[test]
fn completed_stream_with_unfinished_http_body_releases_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            read_request(&mut socket);
            // Logical completion precedes HTTP completion. Never send the
            // remaining byte, and keep the peer open until the client closes.
            write_sse(&mut socket, SSE.len() + 1);
            assert_closed(&mut socket);
            let mut socket = accept(&listener);
            read_request(&mut socket);
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", SSE.len()).unwrap();
            socket.write_all(SSE).unwrap();
            socket.write_all(b"\r\n").unwrap();
            // No terminating chunk either.
            assert_closed(&mut socket);
            let mut socket = accept(&listener);
            read_request(&mut socket);
            write_sse(&mut socket, SSE.len());
        });
        for _ in 0..2 {
            let (result, report, _) = attempt(&transport, &endpoint, header_limits());
            assert!(result.is_ok());
            assert_eq!(report.content_bytes, 5);
            assert_eq!(report.bytes, SSE.len() as u64);
            assert!(transport.connection.borrow().is_none());
        }
        assert!(attempt(&transport, &endpoint, header_limits()).0.is_ok());
    });
}

#[test]
fn backpressured_upload_releases_connection_on_completion_or_cancellation() {
    const LEN: usize = 16 * 1024 * 1024;
    for canceled in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let transport = Transport::new(true).unwrap();
        let cancel = AtomicBool::new(false);
        let (done, returned) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let cancel_ref = &cancel;
            scope.spawn(move || {
                let mut socket = accept(&listener);
                let head = proxy_head(&mut socket);
                assert!(head.contains(&format!("content-length: {LEN}\r\n")));
                // Do not drain the request while the response is processed.
                if canceled {
                    cancel_ref.store(true, Ordering::Release);
                } else {
                    write_sse(&mut socket, SSE.len());
                }
                returned.recv_timeout(TEST_TIMEOUT).unwrap();
                let mut received = 0;
                let mut buffer = [0; 8192];
                loop {
                    match socket.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => received += n,
                        Err(e) if e.kind() == ErrorKind::ConnectionReset => break,
                        other => panic!("upload socket not closed: {other:?}"),
                    }
                }
                assert!(received < LEN, "fixture did not exercise unfinished upload");
            });
            let result = transport.run(transport.request(
                &endpoint,
                None,
                vec![b'x'; LEN],
                &clock(&cancel),
                &mut |_| {},
            ));
            done.send(()).unwrap();
            if canceled {
                assert!(matches!(result, Err(e) if e.reason == "provider request canceled"));
            } else {
                assert!(result.is_ok());
            }
            assert!(transport.connection.borrow().is_none());
        });
    }
}

#[test]
fn repeated_reuse_cancel_and_recovery_release_all_sockets() {
    reuse_cancel_cycles(4, || {});
}

// Run alone: cargo test --locked macos_transport_resource_soak -- --ignored --test-threads=1
#[cfg(target_os = "macos")]
#[test]
#[ignore = "isolated long-running descriptor and socket lifecycle check"]
fn macos_transport_resource_soak() {
    fn descriptors() -> usize {
        std::fs::read_dir("/dev/fd").unwrap().count()
    }
    let baseline = descriptors();
    // The fixture owns one listener; canceled attempts own neither a
    // connection nor a runtime. The peer may still be closing one socket.
    reuse_cancel_cycles(512, || assert!(descriptors() <= baseline + 2));
    assert_eq!(descriptors(), baseline);
}

fn reuse_cancel_cycles(cycles: usize, after_cancel: impl Fn()) {
    const REQUESTS: usize = 8;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..cycles {
                let mut socket = accept(&listener);
                for _ in 0..REQUESTS {
                    read_request(&mut socket);
                    write_sse(&mut socket, SSE.len());
                }
                read_request(&mut socket);
                cancel.store(true, Ordering::Release);
                assert_closed(&mut socket);
            }
            let mut socket = accept(&listener);
            read_request(&mut socket);
            write_sse(&mut socket, SSE.len());
            assert_closed(&mut socket);
        });
        for _ in 0..cycles {
            for _ in 0..REQUESTS {
                assert!(
                    attempt(
                        &transport,
                        &endpoint,
                        Limits {
                            idle: TEST_TIMEOUT,
                            content: TEST_TIMEOUT,
                            request: TEST_TIMEOUT
                        }
                    )
                    .0
                    .is_ok()
                );
            }
            let result = transport.run(transport.request(
                &endpoint,
                None,
                b"{}".to_vec(),
                &clock(&cancel),
                &mut |_| {},
            ));
            assert!(matches!(result, Err(e) if e.reason == "provider request canceled"));
            assert!(transport.connection.borrow().is_none());
            cancel.store(false, Ordering::Release);
            after_cancel();
        }
        assert!(attempt(&transport, &endpoint, header_limits()).0.is_ok());
        assert!(transport.connection.borrow().is_some());
        drop(transport);
    });
}

#[test]
fn websocket_session_reset_and_drop_close_upgraded_socket_without_another_run() {
    use crate::provider::Provider;
    use tokio_tungstenite::tungstenite::{Message, accept as accept_websocket};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let mut provider = ChatCompletions::resolved(
        &endpoint,
        "mock".into(),
        None,
        WireConfig {
            provider: "codex".into(),
            protocol: Protocol::Responses,
            cache_key: "first".into(),
            ..WireConfig::default()
        },
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let (closed, observed) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            for _ in 0..2 {
                let mut socket = accept_websocket(accept(&listener)).unwrap();
                for _ in 0..2 {
                    let message = socket.read().unwrap();
                    let request: serde_json::Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                    assert_eq!(request["type"], "response.create");
                    socket.send(Message::Text(r#"{"type":"response.completed","response":{"id":"mock-response","status":"completed"}}"#.into())).unwrap();
                }
                assert_closed(socket.get_mut());
                closed.send(()).unwrap();
            }
        });
        for session in 0..2 {
            for _ in 0..2 {
                let result = provider.transport.run(provider.transport.request_provider(
                    &provider,
                    br#"{"input":[]}"#.to_vec(),
                    &clock(&cancel),
                    &mut |_| {},
                ));
                assert!(result.is_ok(), "{:?}", result.err());
                assert!(provider.transport.websocket.borrow().is_some());
            }
            if session == 0 {
                provider.set_cache_key("second");
                assert!(provider.transport.websocket.borrow().is_none());
                assert!(provider.transport.connection.borrow().is_some());
                observed.recv_timeout(TEST_TIMEOUT).unwrap();
            }
        }
        drop(provider);
        observed.recv_timeout(TEST_TIMEOUT).unwrap();
    });
}

#[test]
fn fragmented_headers_renew_idle_on_new_and_reused_connection_without_counting_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            for _ in 0..2 {
                read_request(&mut socket);
                // Informational headers, split status line, split final
                // delimiter, and body in the same write as the final LF.
                for part in [
                    &b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1."[..],
                    &b"1 200 OK\r\n"[..],
                    &b"Content-Type: text/event-stream\r\n"[..],
                    &b"X-Padding: abc"[..],
                    &b"def\r\n"[..],
                ] {
                    socket.write_all(part).unwrap();
                    thread::sleep(Duration::from_millis(100));
                }
                write!(socket, "Content-Length: {}\r\n\r", SSE.len()).unwrap();
                thread::sleep(Duration::from_millis(100));
                let mut final_bytes = vec![b'\n'];
                final_bytes.extend_from_slice(SSE);
                socket.write_all(&final_bytes).unwrap();
            }
        });
        for _ in 0..2 {
            let (result, report, data) = attempt(&transport, &endpoint, header_limits());
            assert!(result.is_ok(), "{:?}", result.err().map(|e| e.reason));
            assert_eq!(report.bytes, SSE.len() as u64);
            assert_eq!(report.content_bytes, 5);
            assert_eq!(data, SSE.len());
            assert!(report.first_data_ms.unwrap() >= 500);
        }
    });
}

#[test]
fn stall_after_partial_header_times_out_from_last_read() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            read_request(&mut socket);
            thread::sleep(Duration::from_millis(150));
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-T").unwrap();
            assert_closed(&mut socket);
        });
        let (result, report, data) = attempt(&transport, &endpoint, header_limits());
        assert!(matches!(result, Err(e) if e.reason.contains("Stream idle")));
        assert!(report.end_ms - report.start_ms >= 400);
        assert_eq!(report.bytes, 0);
        assert_eq!(data, 0);
        assert_eq!(report.first_data_ms, None);
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn header_progress_does_not_extend_content_or_request_deadlines() {
    for content_first in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let transport = Transport::new(true).unwrap();
        let mut limits = header_limits();
        if content_first {
            limits.content = Duration::from_millis(450);
        } else {
            limits.request = Duration::from_millis(450);
        }
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut socket = accept(&listener);
                read_request(&mut socket);
                socket.write_all(b"HTTP/1.1 200 OK\r\nX-Padding: ").unwrap();
                for _ in 0..6 {
                    thread::sleep(Duration::from_millis(100));
                    if socket.write_all(b"x").is_err() {
                        return;
                    }
                }
                assert_closed(&mut socket);
            });
            let (result, report, data) = attempt(&transport, &endpoint, limits);
            let expected = if content_first {
                "content idle"
            } else {
                "Model request"
            };
            assert!(matches!(result, Err(e) if e.reason.contains(expected)));
            assert_eq!(report.bytes, 0);
            assert_eq!(data, 0);
            assert_eq!(report.first_content_ms, None);
            assert!(transport.connection.borrow().is_none());
        });
    }
}

#[test]
fn body_chunk_framing_does_not_renew_idle_or_count_as_received_data() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            read_request(&mut socket);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n1;ext=").unwrap();
            for _ in 0..5 {
                thread::sleep(Duration::from_millis(100));
                if socket.write_all(b"x").is_err() {
                    return;
                }
            }
            assert_closed(&mut socket);
        });
        let (result, report, data) = attempt(&transport, &endpoint, header_limits());
        assert!(matches!(result, Err(e) if e.reason.contains("Stream idle")));
        assert_eq!(report.bytes, 0);
        assert_eq!(data, 0);
        assert_eq!(report.first_data_ms, None);
    });
}

#[test]
fn unsupported_proxy_is_rejected_instead_of_bypassed() {
    let matcher = Matcher::builder()
        .https("socks5://user:secret@127.0.0.1:8888")
        .no("excluded.invalid")
        .build();
    let target = "https://provider.invalid/".parse().unwrap();
    let result = selected_proxy(Some(&matcher), &target);
    assert!(
        matches!(result, Err(e) if !e.retry && e.reason == "configured provider proxy scheme is unsupported by the HTTP transport")
    );
    let excluded = "https://excluded.invalid/".parse().unwrap();
    assert!(selected_proxy(Some(&matcher), &excluded).unwrap().is_none());
}

fn proxy_transport(matcher: Matcher) -> Transport {
    Transport {
        websocket: RefCell::new(None),
        loopback: false,
        connection: RefCell::new(Some(
            Connection::with_proxy(Dns::system(), Some(Arc::new(matcher))).unwrap(),
        )),
    }
}

fn proxy_head(socket: &mut impl Read) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
        assert!(head.len() < 8192);
    }
    String::from_utf8(head).unwrap()
}

#[test]
fn http_forwarding_uses_absolute_uri_and_proxy_auth_on_reused_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://user:secret@{}", listener.local_addr().unwrap());
    let transport = proxy_transport(Matcher::builder().all(proxy).build());
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            for _ in 0..2 {
                let head = proxy_head(&mut socket);
                assert!(head.starts_with("POST http://provider.invalid/chat/completions HTTP/1.1\r\n"));
                assert!(head.to_ascii_lowercase().contains("host: provider.invalid\r\n"));
                assert!(head.contains("proxy-authorization: Basic dXNlcjpzZWNyZXQ=\r\n"));
                let mut body = [0; 2];
                socket.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n", SSE.len()).unwrap();
                socket.write_all(SSE).unwrap();
            }
        });
        for _ in 0..2 {
            let (result, report, data) = attempt(
                &transport,
                "http://provider.invalid/chat/completions",
                header_limits(),
            );
            assert!(result.is_ok());
            assert_eq!(report.bytes, SSE.len() as u64);
            assert_eq!(data, SSE.len());
        }
    });
}

#[test]
fn https_connect_sends_only_proxy_auth_then_tls_clienthello_and_cancels() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://user:secret@{}", listener.local_addr().unwrap());
    let transport = proxy_transport(Matcher::builder().all(proxy).build());
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            let head = proxy_head(&mut socket);
            assert!(head.starts_with("CONNECT provider.invalid:443 HTTP/1.1\r\n"));
            assert!(head.contains("Proxy-Authorization: Basic dXNlcjpzZWNyZXQ=\r\n"));
            assert!(!head.contains("synthetic-model-key"));
            // A fragmented CONNECT head spans more than the raw idle limit.
            for part in [
                &b"HTTP/1.1 "[..],
                &b"200 Connection "[..],
                &b"established\r\n"[..],
                &b"\r\n"[..],
            ] {
                socket.write_all(part).unwrap();
                thread::sleep(Duration::from_millis(120));
            }
            let mut record = [0; 5];
            socket.read_exact(&mut record).unwrap();
            assert_eq!(record[0], 22);
            let mut hello = vec![0; u16::from_be_bytes([record[3], record[4]]) as usize];
            socket.read_exact(&mut hello).unwrap();
            assert_eq!(hello[0], 1);
            // Send only a fragmented, incomplete TLS record. Raw TCP reads
            // must extend idle before the TLS handshake completes.
            socket.write_all(b"\x16\x03\x03\x00\x20").unwrap();
            for _ in 0..4 {
                thread::sleep(Duration::from_millis(120));
                socket.write_all(b"x").unwrap();
            }
            cancel.store(true, Ordering::Release);
            assert_closed(&mut socket);
        });
        let clock = Clock::new(header_limits(), &cancel, Instant::now());
        let result = transport.run(transport.request(
            "https://provider.invalid/",
            Some("synthetic-model-key"),
            b"{}".to_vec(),
            &clock,
            &mut |_| {},
        ));
        assert!(matches!(result, Err(e) if e.reason.contains("canceled")));
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn pending_proxy_connect_response_is_closed_on_cancellation_or_deadline() {
    for canceled in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let transport = proxy_transport(Matcher::builder().all(proxy).build());
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut socket = accept(&listener);
                let head = proxy_head(&mut socket);
                assert!(head.starts_with("CONNECT provider.invalid:443 HTTP/1.1\r\n"));
                // Stop before any proxy response or TLS handshake.
                if canceled {
                    cancel.store(true, Ordering::Release);
                }
                assert_closed(&mut socket);
            });
            let clock = Clock::new(
                Limits {
                    idle: TEST_TIMEOUT,
                    content: TEST_TIMEOUT,
                    request: if canceled {
                        TEST_TIMEOUT
                    } else {
                        Duration::from_secs(1)
                    },
                },
                &cancel,
                Instant::now(),
            );
            let result = transport.run(transport.request(
                "https://provider.invalid/",
                None,
                b"{}".to_vec(),
                &clock,
                &mut |_| {},
            ));
            let error = result.err().expect("proxy unexpectedly completed");
            if canceled {
                assert_eq!(error.reason, "provider request canceled");
            } else {
                assert!(error.reason.contains("Model request timeout"));
            }
            assert!(transport.connection.borrow().is_none());
        });
    }
}

#[test]
fn no_proxy_rule_takes_direct_path() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = proxy_transport(
        Matcher::builder()
            .all("http://user:secret@127.0.0.1:1")
            .no("127.0.0.1")
            .build(),
    );
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            let head = proxy_head(&mut socket);
            assert!(head.starts_with("POST / HTTP/1.1\r\n"));
            assert!(!head.to_ascii_lowercase().contains("proxy-authorization"));
            let mut body = [0; 2];
            socket.read_exact(&mut body).unwrap();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                SSE.len()
            )
            .unwrap();
            socket.write_all(SSE).unwrap();
        });
        assert!(attempt(&transport, &endpoint, header_limits()).0.is_ok());
    });
}

#[test]
fn pending_owned_tcp_connector_future_is_dropped_on_cancel() {
    // Controlled pending connective future, NOT a kernel TCP handshake.
    // This exercises the production TCP wrapper's future ownership without
    // relying on OS-specific listen backlog or network routing behavior.
    struct PendingConnect(Arc<AtomicBool>, Arc<AtomicBool>);
    impl Service<Uri> for PendingConnect {
        type Response = TokioIo<tokio::net::TcpStream>;
        type Error = io::Error;
        type Future = BoxFuture<Result<Self::Response, Self::Error>>;
        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, _: Uri) -> Self::Future {
            let dropped = DropFlag(self.0.clone());
            let started = self.1.clone();
            Box::pin(async move {
                let _guard = dropped;
                started.store(true, Ordering::Release);
                std::future::pending().await
            })
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    let mut connector = TcpConnector {
        inner: PendingConnect(dropped.clone(), started.clone()),
        observer: HeaderObserver::default(),
    };
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            while !started.load(Ordering::Acquire) {
                assert!(start.elapsed() < TEST_TIMEOUT);
                thread::sleep(Duration::from_millis(1));
            }
            assert!(!dropped.load(Ordering::Acquire));
            cancel.store(true, Ordering::Release);
        });
        let result = transport.run(async {
            let result = clock(&cancel)
                .wait(connector.call("http://127.0.0.1:1/".parse().unwrap()))
                .await?;
            result
                .map(drop)
                .map_err(|_| Failure::retry("test connector failed"))
        });
        assert!(matches!(result, Err(e) if e.reason.contains("canceled")));
        assert!(dropped.load(Ordering::Acquire));
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn verified_tls_over_connect_reuses_socket_and_stops_raw_progress_after_headers() {
    // Ephemeral test trust anchor; production uses WebPKI roots unchanged.
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["provider.invalid".into()]).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_config = Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://user:secret@{}", listener.local_addr().unwrap());
    let matcher = Matcher::builder().all(proxy).build();
    let transport = Transport {
        websocket: RefCell::new(None),
        loopback: false,
        connection: RefCell::new(Some(
            Connection::with_tls(Dns::system(), Some(Arc::new(matcher)), client_config).unwrap(),
        )),
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            let head = proxy_head(&mut socket);
            assert!(head.starts_with("CONNECT provider.invalid:443 HTTP/1.1\r\n"));
            assert!(head.contains("Proxy-Authorization: Basic dXNlcjpzZWNyZXQ=\r\n"));
            socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
            let conn = rustls::ServerConnection::new(server_config).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, socket);
            for index in 0..2 {
                let mut reader = BufReader::new(&mut tls);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                assert!(head.starts_with("POST / HTTP/1.1\r\n"));
                assert!(!head.to_ascii_lowercase().contains("proxy-authorization"));
                let mut body = [0; 2];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
                for part in [
                    &b"HTTP/1.1 200 "[..],
                    &b"OK\r\nContent-Type: text/event-stream\r\n"[..],
                    &b"X-Header: "[..],
                    &b"abc\r\n"[..],
                ] {
                    tls.write_all(part).unwrap();
                    tls.flush().unwrap();
                    thread::sleep(Duration::from_millis(100));
                }
                if index == 0 {
                    write!(tls, "Content-Length: {}\r\n\r\n", SSE.len()).unwrap();
                    tls.write_all(SSE).unwrap();
                    tls.flush().unwrap();
                } else {
                    tls.write_all(b"Transfer-Encoding: chunked\r\n\r\n1;ext=")
                        .unwrap();
                    tls.flush().unwrap();
                    for _ in 0..6 {
                        thread::sleep(Duration::from_millis(100));
                        if tls.write_all(b"x").and_then(|_| tls.flush()).is_err() {
                            return;
                        }
                    }
                    assert_closed(&mut tls.sock);
                }
            }
        });
        let (result, report, data) =
            attempt(&transport, "https://provider.invalid/", header_limits());
        assert!(result.is_ok(), "{:?}", result.err().map(|e| e.reason));
        assert_eq!(report.bytes, SSE.len() as u64);
        assert_eq!(data, SSE.len());
        let (result, report, data) =
            attempt(&transport, "https://provider.invalid/", header_limits());
        assert!(matches!(result, Err(e) if e.reason.contains("Stream idle")));
        assert_eq!(report.bytes, 0);
        assert_eq!(data, 0);
        assert_eq!(report.first_data_ms, None);
    });
}

fn test_certificate(roots: &mut rustls::RootCertStore, name: &str) -> Arc<rustls::ServerConfig> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![name.into()]).unwrap();
    roots.add(cert.der().clone()).unwrap();
    Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap(),
    )
}

#[test]
fn https_proxy_authenticates_both_hops_and_reuses_connection() {
    let mut roots = rustls::RootCertStore::empty();
    let proxy_config = test_certificate(&mut roots, "127.0.0.1");
    let origin_config = test_certificate(&mut roots, "provider.invalid");
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // An HTTPS proxy needs to support both absolute-form requests and
    // CONNECT followed by an independent, certificate-verified origin TLS.
    for endpoint in ["http://provider.invalid/", "https://provider.invalid/"] {
        let tunneled = endpoint.starts_with("https:");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let matcher = Matcher::builder()
            .all(format!(
                "https://user:secret@{}",
                listener.local_addr().unwrap()
            ))
            .build();
        let transport = Transport {
            websocket: RefCell::new(None),
            loopback: false,
            connection: RefCell::new(Some(
                Connection::with_tls(
                    Dns::system(),
                    Some(Arc::new(matcher)),
                    client_config.clone(),
                )
                .unwrap(),
            )),
        };
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut proxy = rustls::StreamOwned::new(rustls::ServerConnection::new(proxy_config.clone()).unwrap(), accept(&listener));
                // Use the same assertions for the plaintext HTTP request on
                // either of the two TLS-protected streams.
                fn respond(stream: &mut (impl Read + Write), tunneled: bool) {
                    for _ in 0..2 {
                        let head = proxy_head(stream);
                        if tunneled {
                            assert!(head.starts_with("POST / HTTP/1.1\r\n"));
                            assert!(!head.to_ascii_lowercase().contains("proxy-authorization"));
                        } else {
                            assert!(head.starts_with("POST http://provider.invalid/ HTTP/1.1\r\n"));
                            assert!(head.contains("proxy-authorization: Basic dXNlcjpzZWNyZXQ=\r\n"));
                        }
                        let mut body = [0; 2];
                        stream.read_exact(&mut body).unwrap();
                        assert_eq!(&body, b"{}");
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n", SSE.len()).unwrap();
                        stream.write_all(SSE).unwrap();
                        stream.flush().unwrap();
                    }
                }
                if tunneled {
                    let head = proxy_head(&mut proxy);
                    assert!(head.starts_with("CONNECT provider.invalid:443 HTTP/1.1\r\n"));
                    assert!(head.contains("Proxy-Authorization: Basic dXNlcjpzZWNyZXQ=\r\n"));
                    proxy.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
                    proxy.flush().unwrap();
                    let mut origin = rustls::StreamOwned::new(rustls::ServerConnection::new(origin_config.clone()).unwrap(), proxy);
                    respond(&mut origin, true);
                } else {
                    respond(&mut proxy, false);
                }
            });
            for _ in 0..2 {
                let (result, report, data) = attempt(&transport, endpoint, header_limits());
                assert!(result.is_ok(), "{:?}", result.err().map(|e| e.reason));
                assert_eq!(report.bytes, SSE.len() as u64);
                assert_eq!(data, SSE.len());
            }
        });
    }
}

#[test]
fn https_proxy_rejects_wrong_certificates_on_either_hop() {
    let mut roots = rustls::RootCertStore::empty();
    let proxy_config = test_certificate(&mut roots, "127.0.0.1");
    let wrong_config = test_certificate(&mut roots, "wrong.invalid");
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    for wrong_proxy in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let matcher = Matcher::builder()
            .all(format!(
                "https://user:secret@{}",
                listener.local_addr().unwrap()
            ))
            .build();
        let transport = Transport {
            websocket: RefCell::new(None),
            loopback: false,
            connection: RefCell::new(Some(
                Connection::with_tls(
                    Dns::system(),
                    Some(Arc::new(matcher)),
                    client_config.clone(),
                )
                .unwrap(),
            )),
        };
        thread::scope(|scope| {
            scope.spawn(|| {
                let config = if wrong_proxy {
                    wrong_config.clone()
                } else {
                    proxy_config.clone()
                };
                let mut proxy = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(config).unwrap(),
                    accept(&listener),
                );
                if wrong_proxy {
                    // Proxy credentials cannot be sent before its certificate is verified.
                    assert_eq!(
                        proxy.read(&mut [0]).unwrap_err().kind(),
                        ErrorKind::InvalidData
                    );
                } else {
                    let head = proxy_head(&mut proxy);
                    assert!(head.starts_with("CONNECT provider.invalid:443 HTTP/1.1\r\n"));
                    assert!(!head.contains("synthetic-model-key"));
                    proxy.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
                    proxy.flush().unwrap();
                    let mut origin = rustls::StreamOwned::new(
                        rustls::ServerConnection::new(wrong_config.clone()).unwrap(),
                        proxy,
                    );
                    // Even with a verified proxy, the origin cannot receive model credentials when its certificate is wrong.
                    assert_eq!(
                        origin.read(&mut [0]).unwrap_err().kind(),
                        ErrorKind::InvalidData
                    );
                }
            });
            let cancel = AtomicBool::new(false);
            let clock = clock(&cancel);
            let result = transport.run(transport.request(
                "https://provider.invalid/",
                Some("synthetic-model-key"),
                b"{}".to_vec(),
                &clock,
                &mut |_| {},
            ));
            assert!(matches!(result, Err(e) if e.reason == "provider request failed"));
            assert!(transport.connection.borrow().is_none());
        });
    }
}

#[test]
fn cancellation_closes_https_proxy_waiting_for_connect_response() {
    let mut roots = rustls::RootCertStore::empty();
    let server = test_certificate(&mut roots, "127.0.0.1");
    let client = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let matcher = Matcher::builder()
        .all(format!("https://{}", listener.local_addr().unwrap()))
        .build();
    let transport = Transport {
        websocket: RefCell::new(None),
        loopback: false,
        connection: RefCell::new(Some(
            Connection::with_tls(Dns::system(), Some(Arc::new(matcher)), client).unwrap(),
        )),
    };
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut proxy = rustls::StreamOwned::new(
                rustls::ServerConnection::new(server).unwrap(),
                accept(&listener),
            );
            assert!(
                proxy_head(&mut proxy).starts_with("CONNECT provider.invalid:443 HTTP/1.1\r\n")
            );
            cancel.store(true, Ordering::Release);
            assert_closed(&mut proxy.sock);
        });
        let clock = clock(&cancel);
        let result = transport.run(transport.request(
            "https://provider.invalid/",
            None,
            b"{}".to_vec(),
            &clock,
            &mut |_| {},
        ));
        assert!(matches!(result, Err(e) if e.error_name == "Canceled"));
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn verified_websocket_upgrade_over_https_proxy() {
    use crate::provider::Provider;
    use tokio_tungstenite::tungstenite::{self, Message as WsMessage};
    let mut roots = rustls::RootCertStore::empty();
    let proxy_config = test_certificate(&mut roots, "127.0.0.1");
    let origin_config = test_certificate(&mut roots, "provider.invalid");
    let client = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let matcher = Matcher::builder()
        .all(format!(
            "https://user:secret@{}",
            listener.local_addr().unwrap()
        ))
        .build();
    let mut provider = ChatCompletions::resolved(
        "https://provider.invalid",
        "gpt-6.2-sol".into(),
        Some("synthetic-model-key".into()),
        WireConfig {
            provider: "codex".into(),
            protocol: Protocol::Responses,
            account_id: Some("synthetic-account".into()),
            codex_websocket: true,
            ..WireConfig::default()
        },
    )
    .unwrap();
    provider.transport = Transport {
        websocket: RefCell::new(None),
        loopback: false,
        connection: RefCell::new(Some(
            Connection::with_tls(Dns::system(), Some(Arc::new(matcher)), client).unwrap(),
        )),
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut proxy=rustls::StreamOwned::new(rustls::ServerConnection::new(proxy_config).unwrap(),accept(&listener));
            let head=proxy_head(&mut proxy);
            assert!(head.starts_with("CONNECT provider.invalid:443 HTTP/1.1\r\n"));
            assert!(!head.contains("synthetic-model-key"));
            proxy.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
            proxy.flush().unwrap();
            let origin=rustls::StreamOwned::new(rustls::ServerConnection::new(origin_config).unwrap(),proxy);
            let mut socket=tungstenite::accept_hdr(origin,|request: &tungstenite::handshake::server::Request,response: tungstenite::handshake::server::Response| {
                assert_eq!(request.uri().path(),"/codex/responses");
                assert_eq!(request.headers()["authorization"],"Bearer synthetic-model-key");
                assert_eq!(request.headers()["chatgpt-account-id"],"synthetic-account");
                assert!(!request.headers().contains_key("proxy-authorization"));
                Ok(response)
            }).unwrap();
            let WsMessage::Text(payload)=socket.read().unwrap() else { panic!("missing request") };
            assert_eq!(serde_json::from_str::<serde_json::Value>(&payload).unwrap()["type"],"response.create");
            for event in [r#"{"type":"response.output_text.delta","delta":"hello"}"#,r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}}"#,r#"{"type":"response.completed","response":{"status":"completed"}}"#] {
                socket.send(WsMessage::Text(event.into())).unwrap();
            }
        });
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let reply = provider
            .complete(&[], &mut |event| events.push(event), &cancel)
            .unwrap();
        assert!(
            matches!(reply.message,crate::provider::Message::Assistant{content:Some(text),..} if text=="hello")
        );
        assert!(
            matches!(events.last(),Some(StreamEvent::AttemptFinished(report)) if report.transport=="websocket" && report.error_name.is_none())
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Retry { .. }))
        );
    });
}

#[test]
fn early_rejection_detail_survives_undrained_upload_and_peer_close() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            let head = proxy_head(&mut socket);
            assert!(head.contains("content-length: 8388608\r\n"));
            // Never drain the upload. Send the rejection head and body
            // separately, then half-close and drop the socket.
            let detail = b"upload declined by local gateway";
            write!(
                socket,
                "HTTP/1.1 413 Payload Too Large\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                detail.len()
            )
            .unwrap();
            thread::sleep(Duration::from_millis(40));
            socket.write_all(detail).unwrap();
            socket.shutdown(std::net::Shutdown::Write).unwrap();
        });
        let mut events = Vec::new();
        let clock = clock(&cancel);
        let result = transport.run(transport.request(
            &endpoint,
            None,
            vec![b'x'; 8 * 1024 * 1024],
            &clock,
            &mut |event| events.push(event),
        ));
        assert!(
            matches!(result, Err(e) if !e.retry && e.reason == "HTTP 413: upload declined by local gateway")
        );
        assert!(events.is_empty());
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn request_write_tracker_counts_body_not_head_and_handles_split_delimiter() {
    let mut writes = RequestWrites::new(4);
    writes.written(b"POST / HTTP/1.1\r\nContent-Length: 4\r\n\r");
    assert!(!writes.complete());
    writes.written(b"\nxy");
    assert!(!writes.complete());
    writes.written(b"za");
    assert!(writes.complete());

    let mut empty = RequestWrites::new(0);
    empty.written(b"POST / HTTP/1.1\r\n\r\n");
    assert!(empty.complete());
}

#[test]
fn delayed_resolution_defers_idle_and_content_checks_but_not_total_deadline() {
    for (content, request, expected) in [
        (TEST_TIMEOUT, TEST_TIMEOUT, None),
        (
            Duration::from_millis(100),
            TEST_TIMEOUT,
            Some("content idle"),
        ),
        (
            Duration::from_millis(100),
            Duration::from_millis(200),
            Some("Model request"),
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let resolver = Dns(Arc::new(move |_| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(350)).await;
                Ok(vec![addr].into_iter())
            })
        }));
        let transport = Transport {
            websocket: RefCell::new(None),
            loopback: true,
            connection: RefCell::new(Some(Connection::new(resolver).unwrap())),
        };
        let limits = Limits {
            idle: Duration::from_millis(150),
            content,
            request,
        };
        let endpoint = format!("http://controlled.invalid:{}/", addr.port());
        thread::scope(|scope| {
            if request == TEST_TIMEOUT {
                scope.spawn(|| {
                    let mut socket = accept(&listener);
                    // If content expired during setup, activation may close
                    // immediately after flushing the request.
                    if expected.is_some() {
                        let mut buf = [0; 1024];
                        while matches!(socket.read(&mut buf), Ok(n) if n > 0) {}
                    } else {
                        read_request(&mut socket);
                        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n", SSE.len()).unwrap();
                        socket.write_all(SSE).unwrap();
                    }
                });
            }
            let (result, report, _) = attempt(&transport, &endpoint, limits);
            match expected {
                None => {
                    assert!(result.is_ok());
                    assert!(report.first_data_ms.unwrap() >= 350);
                }
                Some(expected) => {
                    assert!(matches!(result, Err(e) if e.reason.contains(expected)));
                    assert_eq!(report.bytes, 0);
                    if request == TEST_TIMEOUT {
                        assert!(report.end_ms >= 350);
                    } else {
                        assert!(report.end_ms < 350);
                    }
                }
            }
        });
    }
}

#[test]
fn early_partial_response_activates_idle_during_incomplete_upload() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            let _ = proxy_head(&mut socket);
            // Do not consume the large upload. Send an incomplete response
            // and stall. A request-only watchdog must not delay idle expiry.
            socket
                .write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-L")
                .unwrap();
            thread::sleep(Duration::from_millis(400));
        });
        let clock = Clock::new(
            Limits {
                idle: Duration::from_millis(150),
                content: TEST_TIMEOUT,
                request: TEST_TIMEOUT,
            },
            &cancel,
            Instant::now(),
        );
        let result = transport.run(transport.request(
            &endpoint,
            None,
            vec![b'x'; 8 * 1024 * 1024],
            &clock,
            &mut |_| {},
        ));
        assert!(matches!(result, Err(e) if e.reason.contains("Stream idle")));
        assert!(transport.connection.borrow().is_none());
    });
}

#[test]
fn slow_upload_gets_full_header_idle_budget_after_flush() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    const LEN: usize = 16 * 1024 * 1024;
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut socket = accept(&listener);
            let head = proxy_head(&mut socket);
            assert!(head.contains(&format!("content-length: {LEN}\r\n")));
            // Stop consuming body bytes long enough for a pre-upload idle
            // timer to expire. The large body exceeds the socket buffers.
            thread::sleep(Duration::from_millis(350));
            let mut remaining = LEN;
            let mut buf = [0; 8192];
            while remaining != 0 {
                let n = remaining.min(buf.len());
                socket.read_exact(&mut buf[..n]).unwrap();
                remaining -= n;
            }
            thread::sleep(Duration::from_millis(80));
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                SSE.len()
            )
            .unwrap();
            socket.write_all(SSE).unwrap();
        });
        let clock = Clock::new(
            Limits {
                idle: Duration::from_millis(200),
                content: TEST_TIMEOUT,
                request: TEST_TIMEOUT,
            },
            &cancel,
            Instant::now(),
        );
        let result =
            transport.run(transport.request(&endpoint, None, vec![b'x'; LEN], &clock, &mut |_| {}));
        assert!(result.is_ok(), "{:?}", result.err().map(|e| e.reason));
    });
}

// Run explicitly on native Linux in an isolated test environment. A kernel
// backlog policy that does not leave the third connection pending fails the
// fixture, rather than counting a different I/O phase as handshake evidence.
#[test]
#[ignore = "requires native Linux loopback SYN_SENT observation in /proc"]
fn native_pending_tcp_connect_cancellation_releases_socket() {
    assert!(
        std::path::Path::new("/proc/self/net/tcp").is_file(),
        "native Linux fixture required"
    );
    let fixture_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    let listener = {
        let _entered = fixture_runtime.enter();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        socket.listen(1).unwrap().into_std().unwrap()
    };
    drop(fixture_runtime);
    let address = listener.local_addr().unwrap();
    // Exactly two owned loopback connections fill the Linux accept queue;
    // no external address, packet injection, routing or firewall changes.
    let fillers = [
        TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap(),
        TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap(),
    ];
    let remote = format!("0100007F:{:04X}", address.port());
    let owns = |inode: &str| {
        let target = format!("socket:[{inode}]");
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .any(|path| path.as_os_str() == target.as_str())
    };
    let pending = || {
        let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
        table.lines().skip(1).find_map(|line| {
            let columns: Vec<_> = line.split_whitespace().collect();
            // Linux TCP state 02 is SYN_SENT. Inspect only connections to
            // this ephemeral fixture listener; ownership is checked separately.
            (columns.len() > 9 && columns[2] == remote && columns[3] == "02")
                .then(|| columns[9].to_owned())
        })
    };
    assert!(pending().is_none());
    let transport = Transport::new(true).unwrap();
    let cancel = AtomicBool::new(false);
    let endpoint = format!("http://{address}/");
    thread::scope(|scope| {
        let observer = scope.spawn(|| {
            let start = Instant::now();
            let inode = loop {
                if let Some(inode) = pending() {
                    break inode;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(2),
                    "fixture never observed SYN_SENT"
                );
                thread::sleep(Duration::from_millis(10));
            };
            assert!(
                owns(&inode),
                "observed socket is not owned by transport process"
            );
            let observed = Instant::now();
            while observed.elapsed() < Duration::from_millis(200) {
                assert_eq!(
                    pending().as_deref(),
                    Some(inode.as_str()),
                    "kernel handshake did not remain pending"
                );
                thread::sleep(Duration::from_millis(10));
            }
            cancel.store(true, Ordering::Release);
            (inode, Instant::now())
        });
        let result = transport.run(transport.request(
            &endpoint,
            None,
            b"{}".to_vec(),
            &clock(&cancel),
            &mut |_| {},
        ));
        let (inode, canceled) = observer.join().unwrap();
        assert!(matches!(result, Err(e) if e.reason.contains("canceled")));
        assert!(canceled.elapsed() < Duration::from_secs(1));
        assert!(transport.connection.borrow().is_none());
        assert!(!owns(&inode), "transport still owns the pending TCP socket");
        assert!(pending().is_none());
    });
    drop(fillers);
    drop(listener);
}
