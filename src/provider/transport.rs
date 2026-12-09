//! Reusable HTTP/1 client. Only the current-thread runtime drives network I/O.
//! HTTP and HTTPS proxies support forwarding and HTTPS CONNECT. Other matched
//! proxy schemes are rejected; loopback and NO_PROXY remain direct.
use super::{
    AttemptResult, ChatCompletions, Failure, Protocol, Reply, StreamEvent, WireConfig, decode,
    timing::{Clock, HeaderClock},
};
use bytes::Bytes;
use hickory_resolver::{TokioResolver, config::LookupIpStrategy};
use http::{Extensions, Request, Response, Uri, header};
use http_body_util::{BodyExt, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Body as _, Frame, Incoming};
use hyper_rustls::{ConfigBuilderExt, HttpsConnector, MaybeHttpsStream};
use hyper_util::{
    client::{
        legacy::{
            Client,
            connect::{
                CaptureConnection, Connected, Connection as ConnectedIo, HttpConnector,
                capture_connection, dns::Name, proxy::Tunnel,
            },
        },
        proxy::matcher::{Intercept, Matcher},
    },
    rt::{TokioExecutor, TokioIo},
};
use std::{
    cell::{Cell, RefCell},
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    runtime::Runtime,
    sync::{OnceCell, watch},
};
use tower_service::Service;

type Body = UnsyncBoxBody<Bytes, io::Error>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;
type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type ResolveFuture = BoxFuture<Result<std::vec::IntoIter<SocketAddr>, BoxError>>;

#[derive(Clone)]
struct Dns(Arc<dyn Fn(Name) -> ResolveFuture + Send + Sync>);

impl Dns {
    fn system() -> Self {
        let resolver = Arc::new(OnceCell::new());
        Self(Arc::new(move |name| {
            let resolver = resolver.clone();
            Box::pin(async move {
                let resolver: &TokioResolver = resolver
                    .get_or_try_init(|| async {
                        let mut builder = TokioResolver::builder_tokio()?;
                        builder.options_mut().ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
                        Ok::<_, hickory_resolver::ResolveError>(builder.build())
                    })
                    .await?;
                let lookup = resolver.lookup_ip(name.as_str()).await?;
                Ok(lookup
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, 0))
                    .collect::<Vec<_>>()
                    .into_iter())
            })
        }))
    }
}

impl Service<Name> for Dns {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = BoxError;
    type Future = ResolveFuture;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        (self.0)(name)
    }
}

#[derive(Clone)]
struct SocketId(Arc<()>);

// Capture metadata is populated by the pooled client before it sends the
// request, for both new and checked-out HTTP/1 connections. Only that socket
// can report progress for this attempt.
#[derive(Clone, Default)]
struct HeaderObserver(Arc<Mutex<Option<ActiveHeaders>>>);

struct ActiveHeaders {
    capture: CaptureConnection,
    attempt: SocketId,
    clock: HeaderClock,
    phase: HeaderPhase,
    upload: watch::Sender<Upload>,
    outgoing: RequestWrites,
}

// The request uses HTTP/1 with a known Content-Length. Count successful
// plaintext writes, excluding the request head, then observe the first
// successful flush after the final body byte. This is the local I/O flush,
// not proof that the peer has received or consumed the request.
struct RequestWrites {
    remaining: usize,
    delimiter: u32,
    head_done: bool,
    flushed: bool,
    failed: bool,
}

impl RequestWrites {
    fn new(len: usize) -> Self {
        Self {
            remaining: len,
            delimiter: 0,
            head_done: false,
            flushed: false,
            failed: false,
        }
    }

    fn written(&mut self, mut bytes: &[u8]) {
        if !self.head_done {
            while let Some((&byte, rest)) = bytes.split_first() {
                self.delimiter = (self.delimiter << 8) | u32::from(byte);
                bytes = rest;
                if self.delimiter == u32::from_be_bytes(*b"\r\n\r\n") {
                    self.head_done = true;
                    break;
                }
            }
        }
        if self.head_done {
            self.remaining = self.remaining.saturating_sub(bytes.len());
        }
    }

    fn complete(&self) -> bool {
        self.head_done && self.remaining == 0
    }
}

// Detect the end of the final head even if Hyper reads ahead into the body
// before its response future is polled. Hyper owns HTTP parsing/validation;
// this tracks only line boundaries and the informational status prefix.
// The default HTTP/1 parser accepts CRLF or LF, and single status delimiters.
#[derive(Default)]
struct HeaderPhase {
    prefix: [u8; 12],
    len: usize,
    status_seen: bool,
    informational: bool,
    rejected: bool,
    done: bool,
}

impl HeaderPhase {
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                if self.len == 0 {
                    if self.status_seen {
                        if !self.informational {
                            self.done = true;
                            return;
                        }
                        self.status_seen = false;
                    }
                } else if !self.status_seen {
                    self.informational = self.prefix[9] == b'1' && &self.prefix[9..12] != b"101";
                    self.rejected = matches!(self.prefix[9], b'3' | b'4' | b'5');
                    self.status_seen = true;
                }
                self.len = 0;
            } else if byte != b'\r' && self.len < self.prefix.len() {
                self.prefix[self.len] = byte;
                self.len += 1;
            }
        }
    }
}

impl HeaderObserver {
    fn begin(
        &self,
        capture: CaptureConnection,
        clock: HeaderClock,
        upload: watch::Sender<Upload>,
        len: usize,
    ) -> HeaderGuard {
        *self.0.lock().unwrap() = Some(ActiveHeaders {
            capture,
            attempt: SocketId(Arc::new(())),
            clock,
            phase: HeaderPhase::default(),
            upload,
            outgoing: RequestWrites::new(len),
        });
        HeaderGuard(self.clone())
    }

    fn clear(&self) {
        self.0.lock().unwrap().take();
    }

    fn attempt(&self) -> Option<SocketId> {
        self.0.lock().unwrap().as_ref().map(|a| a.attempt.clone())
    }

    // Only the selected HTTP connection can advance request upload state.
    fn with_selected(&self, id: &SocketId, f: impl FnOnce(&mut ActiveHeaders)) {
        let mut active = self.0.lock().unwrap();
        let Some(active) = active.as_mut() else {
            return;
        };
        let mut extras = Extensions::new();
        if let Some(metadata) = active.capture.connection_metadata().as_ref() {
            metadata.get_extras(&mut extras);
        }
        if extras
            .get::<SocketId>()
            .is_some_and(|socket| Arc::ptr_eq(&socket.0, &id.0))
        {
            f(active);
        }
    }

    fn written(&self, id: &SocketId, bytes: &[u8]) {
        self.with_selected(id, |active| active.outgoing.written(bytes));
    }

    fn flushed(&self, id: &SocketId) {
        self.with_selected(id, |active| {
            if active.outgoing.complete() {
                active.outgoing.flushed = true;
                active.clock.activate();
            }
        });
    }

    // A peer can close its read side after sending an early rejection. A
    // failed upload write must not destroy Hyper's pending response read.
    fn defer_write_failure(&self, id: &SocketId) -> bool {
        let mut deferred = false;
        self.with_selected(id, |active| {
            if active.outgoing.head_done && !active.phase.done {
                active.outgoing.failed = true;
                active.clock.activate();
                active.upload.send_replace(Upload::Pause);
                deferred = true;
            }
        });
        deferred
    }

    // Hyper may flush buffered upload bytes after publishing response headers
    // but before the request future runs. A write error terminates its
    // dispatcher and drops the response body. Stop writes at the rejection
    // status line instead. Reads remain live; the guard lasts through the
    // bounded detail read and failure teardown drops the pending writes.
    fn pause_writes(&self, id: &SocketId) -> bool {
        let active = self.0.lock().unwrap();
        let Some(active) = active
            .as_ref()
            .filter(|a| a.phase.rejected || a.outgoing.failed)
        else {
            return false;
        };
        let mut extras = Extensions::new();
        if let Some(metadata) = active.capture.connection_metadata().as_ref() {
            metadata.get_extras(&mut extras);
        }
        extras
            .get::<SocketId>()
            .is_some_and(|socket| Arc::ptr_eq(&socket.0, &id.0))
    }

    fn received(&self, id: &SocketId, attempt: Option<&SocketId>, bytes: &[u8], plaintext: bool) {
        let mut active = self.0.lock().unwrap();
        let Some(active) = active.as_mut().filter(|a| !a.phase.done) else {
            return;
        };
        let mut extras = Extensions::new();
        let selected = active.capture.connection_metadata();
        let matches = if let Some(metadata) = selected.as_ref() {
            metadata.get_extras(&mut extras);
            extras
                .get::<SocketId>()
                .is_some_and(|socket| Arc::ptr_eq(&socket.0, &id.0))
        } else {
            // While connecting, only reads from this attempt's connector
            // count (CONNECT response and TLS handshake). A losing pool
            // race from an earlier attempt cannot renew this deadline.
            attempt.is_some_and(|attempt| Arc::ptr_eq(&active.attempt.0, &attempt.0))
        };
        if matches {
            if plaintext {
                // A response can arrive before upload/flush completion.
                // Start monitoring at the first decrypted response byte
                // rather than waiting for an upload that may never finish.
                active.clock.activate();
                active.phase.feed(bytes);
                if active.phase.rejected {
                    active.upload.send_replace(Upload::Pause);
                }
            } else {
                active.clock.received();
            }
        }
    }
}

struct HeaderGuard(HeaderObserver);

impl HeaderGuard {
    fn upload_failed(&self) -> bool {
        self.0
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|active| active.outgoing.failed)
    }

    fn upload_flushed(&self) -> bool {
        self.0
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|active| active.outgoing.flushed)
    }
}

impl Drop for HeaderGuard {
    fn drop(&mut self) {
        self.0.clear();
    }
}

// At TCP level, incoming bytes renew idle during connection/header setup.
// Above TLS, decrypted HTTP bytes only track the final header boundary.
// Both layers share the socket identity; no payload is retained or logged.
struct ObservedIo<T> {
    inner: TokioIo<T>,
    id: SocketId,
    observer: HeaderObserver,
    attempt: Option<SocketId>,
    plaintext: bool,
    forwarded: bool,
}

impl<T> ObservedIo<T> {
    fn preserve_response<U>(
        &self,
        cx: &Context<'_>,
        result: Poll<io::Result<U>>,
    ) -> Poll<io::Result<U>> {
        if self.plaintext
            && let Poll::Ready(Err(error)) = &result
            && matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
            )
            && self.observer.defer_write_failure(&self.id)
        {
            // The dispatcher polls reads before writes. Wake it to consume
            // the response even if the write side can never become writable.
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            result
        }
    }
}

impl<T: ConnectedIo> ConnectedIo for ObservedIo<T> {
    fn connected(&self) -> Connected {
        if self.plaintext {
            self.inner.inner().connected()
        } else {
            self.inner
                .inner()
                .connected()
                .proxy(self.forwarded)
                .extra(self.id.clone())
        }
    }
}

impl<T: hyper::rt::Read + Unpin> AsyncRead for ObservedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() > start {
            self.observer.received(
                &self.id,
                self.attempt.as_ref(),
                &buf.filled()[start..],
                self.plaintext,
            );
        }
        result
    }
}

impl<T: hyper::rt::Write + Unpin> AsyncWrite for ObservedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.plaintext && self.observer.pause_writes(&self.id) {
            return Poll::Pending;
        }
        let result = Pin::new(&mut self.inner).poll_write(cx, bytes);
        let result = self.preserve_response(cx, result);
        if self.plaintext
            && let Poll::Ready(Ok(n)) = result
        {
            self.observer.written(&self.id, &bytes[..n]);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.plaintext && self.observer.pause_writes(&self.id) {
            return Poll::Pending;
        }
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        let result = self.preserve_response(cx, result);
        if self.plaintext && matches!(result, Poll::Ready(Ok(()))) {
            self.observer.flushed(&self.id);
        }
        result
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.plaintext && self.observer.pause_writes(&self.id) {
            return Poll::Pending;
        }
        let result = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        let result = self.preserve_response(cx, result);
        if self.plaintext
            && let Poll::Ready(Ok(mut n)) = result
        {
            for buf in bufs {
                let count = n.min(buf.len());
                self.observer.written(&self.id, &buf[..count]);
                n -= count;
                if n == 0 {
                    break;
                }
            }
        }
        result
    }
}

type RawIo = TokioIo<ObservedIo<TokioIo<tokio::net::TcpStream>>>;
type ProxyIo = MaybeHttpsStream<RawIo>;
type SecureIo = MaybeHttpsStream<ProxyIo>;

#[derive(Clone)]
struct TcpConnector<C = HttpConnector<Dns>> {
    inner: C,
    observer: HeaderObserver,
}

impl<C> Service<Uri> for TcpConnector<C>
where
    C: Service<Uri, Response = TokioIo<tokio::net::TcpStream>>,
    C::Error: Into<BoxError>,
    C::Future: Send + 'static,
{
    type Response = RawIo;
    type Error = BoxError;
    type Future = BoxFuture<Result<RawIo, BoxError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let future = self.inner.call(uri);
        let observer = self.observer.clone();
        let attempt = observer.attempt();
        Box::pin(async move {
            Ok(TokioIo::new(ObservedIo {
                inner: TokioIo::new(future.await.map_err(Into::into)?),
                id: SocketId(Arc::new(())),
                observer,
                attempt,
                plaintext: false,
                forwarded: false,
            }))
        })
    }
}

#[derive(Clone)]
struct ProxyConnector {
    tcp: TcpConnector,
    tls: HttpsConnector<TcpConnector>,
    matcher: Option<Arc<Matcher>>,
}

impl Service<Uri> for ProxyConnector {
    type Response = ProxyIo;
    type Error = BoxError;
    type Future = BoxFuture<Result<ProxyIo, BoxError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.tcp.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let proxy = self
            .matcher
            .as_ref()
            .and_then(|matcher| matcher.intercept(&uri));
        let Some(proxy) = proxy else {
            let future = self.tcp.call(uri);
            return Box::pin(async move { Ok(MaybeHttpsStream::Http(future.await?)) });
        };
        if !matches!(proxy.uri().scheme_str(), Some("http" | "https")) {
            return Box::pin(async {
                Err(io::Error::other("unsupported provider proxy scheme").into())
            });
        }
        if uri.scheme_str() == Some("https") {
            let mut tunnel = Tunnel::new(proxy.uri().clone(), self.tls.clone());
            if let Some(auth) = proxy.basic_auth() {
                tunnel = tunnel.with_auth(auth.clone());
            }
            let future = tunnel.call(uri);
            Box::pin(async move { Ok(future.await?) })
        } else {
            let future = self.tls.call(proxy.uri().clone());
            Box::pin(async move {
                let mut socket = future.await?;
                let raw = match &mut socket {
                    MaybeHttpsStream::Http(raw) => raw,
                    MaybeHttpsStream::Https(tls) => tls.inner_mut().get_mut().0.inner_mut(),
                };
                raw.inner_mut().forwarded = true;
                Ok(socket)
            })
        }
    }
}

#[derive(Clone)]
struct ObservedConnector {
    inner: HttpsConnector<ProxyConnector>,
    observer: HeaderObserver,
}

impl Service<Uri> for ObservedConnector {
    type Response = TokioIo<ObservedIo<SecureIo>>;
    type Error = BoxError;
    type Future = BoxFuture<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let future = self.inner.call(uri);
        let observer = self.observer.clone();
        Box::pin(async move {
            let stream = future.await?;
            let mut extras = Extensions::new();
            stream.connected().get_extras(&mut extras);
            let id = extras
                .remove::<SocketId>()
                .expect("TCP connector socket identity");
            Ok(TokioIo::new(ObservedIo {
                inner: TokioIo::new(stream),
                id,
                observer,
                attempt: None,
                plaintext: true,
                forwarded: false,
            }))
        })
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;

pub(super) struct Transport {
    loopback: bool,
    connection: RefCell<Option<Connection>>,
    websocket: RefCell<Option<super::websocket::SessionSocket>>,
}

// Keep the client (including its resolver and connection pool) bound to the
// runtime that drives it. Neither may survive a failed attempt.
struct Connection {
    client: Client<ObservedConnector, Body>,
    observer: HeaderObserver,
    matcher: Option<Arc<Matcher>>,
    runtime: Runtime,
    retire: Cell<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Upload {
    Send,
    Pause,
    Abort,
}

// Dropping a send future/response is not sufficient to abort a background
// HTTP/1 upload after early response headers. Stop its producer explicitly.
struct UploadGuard(watch::Sender<Upload>);
impl Drop for UploadGuard {
    fn drop(&mut self) {
        self.0.send_replace(Upload::Abort);
    }
}

fn upload(bytes: Bytes) -> (Body, UploadGuard) {
    let (tx, rx) = watch::channel(Upload::Send);
    let stream = futures_util::stream::unfold((bytes, rx), |(mut bytes, mut rx)| async move {
        if bytes.is_empty() {
            return None;
        }
        // Bound each write and give the connection task an opportunity
        // to read a response even while the socket is writable.
        tokio::task::yield_now().await;
        let sending = match rx.wait_for(|state| *state != Upload::Pause).await {
            Ok(state) => *state == Upload::Send,
            Err(_) => false,
        };
        let chunk = if sending {
            Ok(bytes.split_to(bytes.len().min(8192)))
        } else {
            bytes = Bytes::new();
            Err(std::io::Error::other("upload aborted"))
        };
        Some((chunk, (bytes, rx)))
    });
    let frames = futures_util::StreamExt::map(stream, |chunk| chunk.map(Frame::data));
    (StreamBody::new(frames).boxed_unsync(), UploadGuard(tx))
}

impl Connection {
    #[cfg(test)]
    fn new(dns: Dns) -> anyhow::Result<Self> {
        Self::with_proxy(dns, None)
    }

    fn with_proxy(dns: Dns, matcher: Option<Arc<Matcher>>) -> anyhow::Result<Self> {
        Self::with_tls(
            dns,
            matcher,
            rustls::ClientConfig::builder()
                .with_webpki_roots()
                .with_no_client_auth(),
        )
    }

    fn with_tls(
        dns: Dns,
        matcher: Option<Arc<Matcher>>,
        tls: rustls::ClientConfig,
    ) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let observer = HeaderObserver::default();
        let mut tcp = HttpConnector::new_with_resolver(dns);
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        let tcp = TcpConnector {
            inner: tcp,
            observer: observer.clone(),
        };
        let tls = Arc::new(tls);
        // Separate TLS handshakes authenticate the proxy and the origin.
        let inner = HttpsConnector::from((
            ProxyConnector {
                tls: HttpsConnector::from((tcp.clone(), tls.clone())),
                tcp,
                matcher: matcher.clone(),
            },
            tls,
        ));
        let client = Client::builder(TokioExecutor::new())
            .retry_canceled_requests(false)
            .build(ObservedConnector {
                inner,
                observer: observer.clone(),
            });
        Ok(Self {
            client,
            observer,
            matcher,
            runtime,
            retire: Cell::new(false),
        })
    }

    fn shutdown(self) {
        drop(self.client);
        // Current-thread runtime shutdown synchronously drops spawned async
        // tasks and shuts down I/O drivers. Hickory DNS and HTTP/TLS I/O use
        // async tasks, not blocking getaddrinfo. Do not wait indefinitely for
        // blocking work (which this transport must not spawn).
        self.runtime.shutdown_background();
    }
}

impl Transport {
    fn connection(loopback: bool) -> anyhow::Result<Connection> {
        Connection::with_proxy(
            Dns::system(),
            (!loopback).then(|| Arc::new(Matcher::from_system())),
        )
    }

    pub(super) fn new(loopback: bool) -> anyhow::Result<Self> {
        Ok(Self {
            loopback,
            connection: RefCell::new(Some(Self::connection(loopback)?)),
            websocket: RefCell::new(None),
        })
    }

    pub(super) fn run<T>(
        &self,
        future: impl Future<Output = AttemptResult<T>>,
    ) -> AttemptResult<T> {
        // Rebuild lazily, so cancellation/failure does not pay for another
        // client or mask the original error with an initialization failure.
        if self.connection.borrow().is_none() {
            *self.connection.borrow_mut() = Some(
                Self::connection(self.loopback)
                    .map_err(|_| Failure::terminal("cannot initialize provider HTTP client"))?,
            );
        }
        let result = {
            let borrowed = self.connection.borrow();
            let connection = borrowed.as_ref().unwrap();
            connection.runtime.block_on(async {
                let result = future.await;
                if result.is_ok() && !connection.retire.get() {
                    // Let Hyper return a completed HTTP/1 connection to its
                    // pool or process a dropped response before parking the
                    // runtime. This is only a reuse opportunity on success.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                result
            })
        };
        let retire = self.connection.borrow().as_ref().unwrap().retire.get();
        if result.is_err() || retire {
            self.shutdown();
        }
        result
    }

    fn shutdown(&self) {
        // The upgraded socket also belongs to this runtime. Release it
        // before shutting down the I/O driver, including on normal drop.
        self.reset_session_socket();
        if let Some(connection) = self.connection.borrow_mut().take() {
            connection.shutdown();
        }
    }

    #[cfg(test)]
    pub(super) async fn request(
        &self,
        endpoint: &str,
        key: Option<&str>,
        bytes: Vec<u8>,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<Reply> {
        self.request_wire(endpoint, key, bytes.into(), clock, emit, None)
            .await
    }

    /// A new Session must not reuse the old websocket handshake or its
    /// incremental response state, even when the model is unchanged.
    pub(super) fn reset_session_socket(&self) {
        self.websocket.borrow_mut().take();
    }

    pub(super) fn clear_turn_state(&self) {
        if let Some(socket) = self.websocket.borrow_mut().as_mut() {
            socket.clear_turn_state();
        }
    }

    pub(super) fn clear_previous_response(&self) {
        if let Some(socket) = self.websocket.borrow_mut().as_mut() {
            socket.clear_previous_response();
        }
    }

    pub(super) async fn request_provider(
        &self,
        provider: &ChatCompletions,
        bytes: Vec<u8>,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<Reply> {
        let bytes: Bytes = bytes.into();
        if provider.codex_login.is_none() {
            return self.request_protocol(provider, bytes, clock, emit).await;
        }
        provider.current_codex_login(None, clock).await?;
        let result = self
            .request_protocol(provider, bytes.clone(), clock, emit)
            .await;
        if !matches!(&result,Err(error) if error.reason==super::AUTH_FAILURE) {
            return result;
        }
        clock.check()?;
        clock.restart_header_monitor();
        let (rejected, _) = provider.request_credentials();
        provider
            .current_codex_login(rejected.as_deref(), clock)
            .await?;
        self.reset_session_socket();
        let result = self.request_protocol(provider, bytes, clock, emit).await;
        if matches!(&result,Err(error) if error.reason==super::AUTH_FAILURE) {
            return Err(
                Failure::terminal("Codex credentials rejected; run nib login codex")
                    .named("InvalidCredentials"),
            );
        }
        result
    }

    async fn request_protocol(
        &self,
        provider: &ChatCompletions,
        bytes: Bytes,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<Reply> {
        if provider.websocket_requested() {
            let body = serde_json::from_slice(&bytes)
                .map_err(|_| Failure::terminal("invalid provider request"))?;
            let mut visible = false;
            let result: AttemptResult<Reply> = async {
                let socket = self.websocket.borrow_mut().take();
                let had_socket = socket.is_some();
                // A stale idle connection is replaced before sending, within
                // the same model attempt rather than spending a retry.
                let socket = if let Some(mut socket) = socket
                    && socket.reusable(clock).await?
                {
                    socket
                } else {
                    let reason = if had_socket {
                        "connection_closed"
                    } else {
                        provider.ws_reset_reason.get()
                    };
                    clock.set_full_reason(reason);
                    let (io, state) = self.open_websocket(provider, clock).await?;
                    super::websocket::SessionSocket::new(io, state, reason).await
                };
                let (socket, reply) = socket
                    .complete(body, provider, clock, &mut |event| {
                        visible |=
                            matches!(event, StreamEvent::Text(_) | StreamEvent::Reasoning(_));
                        emit(event);
                    })
                    .await?;
                *self.websocket.borrow_mut() = Some(socket);
                Ok(reply)
            }
            .await;
            match result {
                Err(mut failure) if failure.fallback => {
                    clock.check()?;
                    let fallback = super::TransportFallback::new(
                        failure.error_name,
                        Some(failure.reason.clone()),
                    );
                    clock.set_fallback(fallback.clone());
                    *provider.websocket_degraded.borrow_mut() = Some(fallback);
                    if visible {
                        failure.fallback = false;
                        return Err(failure.named("WebSocketFallback"));
                    }
                    clock.fallback_to_sse();
                }
                _ => return result,
            }
        }
        let (key, _) = provider.request_credentials();
        self.request_wire(
            &provider.endpoint,
            key.as_deref(),
            bytes,
            clock,
            emit,
            Some(provider),
        )
        .await
    }

    async fn open_websocket(
        &self,
        p: &ChatCompletions,
        clock: &Clock<'_>,
    ) -> AttemptResult<(hyper::upgrade::Upgraded, Option<String>)> {
        use tokio_tungstenite::tungstenite::handshake::{client::generate_key, derive_accept_key};
        let uri: Uri = p
            .endpoint
            .parse()
            .map_err(|_| Failure::terminal("invalid provider URL"))?;
        let (client, observer, proxy) = {
            let connection = self.connection.borrow();
            let connection = connection.as_ref().unwrap();
            (
                connection.client.clone(),
                connection.observer.clone(),
                selected_proxy(connection.matcher.as_deref(), &uri)?,
            )
        };
        let forwarded = uri.scheme_str() == Some("http") && proxy.is_some();
        let (token, account) = p.request_credentials();
        let key = generate_key();
        let mut req = Request::get(uri)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", &key)
            .header("chatgpt-account-id", account.as_deref().unwrap_or(""))
            .header("openai-beta", "responses_websockets=2026-02-06")
            .header("originator", "nib")
            .header("session-id", &p.wire.cache_key)
            .header("x-client-request-id", &p.wire.cache_key)
            .header(
                "x-codex-routing-hint",
                if p.fast_requested() {
                    format!("model={};tier=priority", p.model)
                } else {
                    format!("model={}", p.model)
                },
            );
        if let Some(key) = &token {
            let mut auth = header::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| Failure::terminal("invalid provider request"))?;
            auth.set_sensitive(true);
            req = req.header(header::AUTHORIZATION, auth);
        }
        if forwarded && let Some(auth) = proxy.as_ref().and_then(Intercept::basic_auth) {
            req = req.header(header::PROXY_AUTHORIZATION, auth.clone());
        }
        let (body, upload) = upload(Bytes::new());
        let mut req = req
            .body(body)
            .map_err(|_| Failure::terminal("invalid provider request"))?;
        let capture = capture_connection(&mut req);
        let guard = observer.begin(capture, clock.header_clock(), upload.0.clone(), 0);
        let mut response = clock
            .wait(client.request(req))
            .await?
            .map_err(|_| Failure::retry("WebSocket connection failed"))?;
        let status = response.status().as_u16();
        if status != 101 {
            return Err(match status {
                401 => Failure::terminal(super::AUTH_FAILURE).named("HttpStatus"),
                403 => Failure::terminal(format!("codex HTTP {status}; check {}", p.wire.key_hint)),
                429 | 500..=599 => Failure::retry(format!("codex HTTP {status}")),
                _ => Failure::fallback(format!("WebSocketHandshake: HTTP {status}"))
                    .named("WebSocketHandshake"),
            });
        }
        let headers = response.headers();
        let contains = |name: &str, token: &str| {
            headers
                .get_all(name)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .any(|v| v.split(',').any(|s| s.trim().eq_ignore_ascii_case(token)))
        };
        if !contains("connection", "upgrade")
            || !contains("upgrade", "websocket")
            || headers
                .get("sec-websocket-accept")
                .and_then(|v| v.to_str().ok())
                != Some(derive_accept_key(key.as_bytes()).as_str())
            || headers.contains_key("sec-websocket-extensions")
            || headers.contains_key("sec-websocket-protocol")
        {
            return Err(
                Failure::fallback("WebSocketHandshake: invalid upgrade response")
                    .named("WebSocketHandshake"),
            );
        }
        let state = headers
            .get("x-codex-turn-state")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        drop(guard);
        let io = clock
            .wait(hyper::upgrade::on(&mut response))
            .await?
            .map_err(|_| {
                Failure::fallback("WebSocketHandshake: upgrade failed").named("WebSocketHandshake")
            })?;
        Ok((io, state))
    }

    async fn request_wire(
        &self,
        endpoint: &str,
        key: Option<&str>,
        bytes: Bytes,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
        provider: Option<&ChatCompletions>,
    ) -> AttemptResult<Reply> {
        let default = WireConfig::default();
        let wire = provider.map_or(&default, |p| &p.wire);
        let uri: Uri = endpoint
            .parse()
            .map_err(|_| Failure::terminal("invalid provider URL"))?;
        let (client, observer, proxy) = {
            let connection = self.connection.borrow();
            let connection = connection
                .as_ref()
                .expect("request must run inside Transport::run");
            let proxy = selected_proxy(connection.matcher.as_deref(), &uri)?;
            (
                connection.client.clone(),
                connection.observer.clone(),
                proxy,
            )
        };
        let forwarded = uri.scheme_str() == Some("http") && proxy.is_some();
        let len = bytes.len();
        let (body, upload) = upload(bytes);
        let mut req = Request::post(uri)
            .header(header::ACCEPT, "text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, len);
        if let Some(key) = key {
            let anthropic = wire.protocol == Protocol::AnthropicMessages;
            let value = if anthropic {
                key.to_owned()
            } else {
                format!("Bearer {key}")
            };
            let mut authorization = header::HeaderValue::from_str(&value)
                .map_err(|_| Failure::terminal("invalid provider request"))?;
            authorization.set_sensitive(true);
            req = req.header(
                if anthropic {
                    "x-api-key"
                } else {
                    "authorization"
                },
                authorization,
            );
        }
        if wire.protocol == Protocol::AnthropicMessages {
            req = req.header("anthropic-version", "2023-06-01");
        }
        if wire.provider == "codex" {
            let account = provider.and_then(|p| p.request_credentials().1);
            req = req
                .header("chatgpt-account-id", account.as_deref().unwrap_or(""))
                .header("openai-beta", "responses=experimental")
                .header("originator", "nib")
                .header("session-id", &wire.cache_key)
                .header("x-client-request-id", &wire.cache_key);
            if provider.is_some_and(|p| p.fast_requested()) {
                req = req.header(
                    "x-codex-routing-hint",
                    format!("model={};tier=priority", provider.unwrap().model),
                );
            }
        }
        if forwarded && let Some(auth) = proxy.as_ref().and_then(Intercept::basic_auth) {
            req = req.header(header::PROXY_AUTHORIZATION, auth.clone());
        }
        let mut req = req
            .body(body)
            .map_err(|_| Failure::terminal("invalid provider request"))?;
        let capture = capture_connection(&mut req);
        let headers = observer.begin(capture, clock.header_clock(), upload.0.clone(), len);
        let result = clock.wait(client.request(req)).await;
        let mut response = result?.map_err(|_| Failure::retry("provider request failed"))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            // Keep the observer guard active through the bounded detail
            // read. Bytes already accepted by the OS may still be in flight.
            upload.0.send_replace(Upload::Pause);
            return Err(match status {
                401 => Failure::terminal(super::AUTH_FAILURE).named("HttpStatus"),
                // An HTTP forwarding proxy can echo its credentials in its
                // own error body. Never expose untrusted proxy detail.
                _ => {
                    let mut failure = Failure {
                        reason: if status == 413 {
                            "HTTP 413".into()
                        } else {
                            format!("provider HTTP {status}")
                        },
                        error_name: if status == 429 || status >= 500 {
                            "HttpTransient"
                        } else {
                            "HttpStatus"
                        },
                        retry: status == 429 || status >= 500,
                        fallback: false,
                        immediate: false,
                        delay_ms: None,
                    };
                    if !forwarded
                        && let Some(detail) = rejection_detail(&mut response, key, clock).await
                    {
                        failure.reason.push_str(": ");
                        failure.reason.push_str(&detail);
                    }
                    failure
                }
            });
        }
        if headers.upload_failed() {
            return Err(Failure::retry("provider request failed"));
        }
        let media_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let result = match media_type.as_str() {
            "text/event-stream" => decode::stream(&mut response, clock, emit, provider).await,
            "application/json" if wire.protocol == Protocol::ChatCompletions => {
                decode::nonstream(&mut response, clock, emit).await
            }
            _ => Err(Failure::retry("invalid provider response content type")),
        };
        // Model completion need not coincide with HTTP message completion.
        // Never park a dispatcher with an unfinished upload or response:
        // dropping Incoming/the upload producer alone does not synchronously
        // stop the HTTP connection task. Keep the completed reply, but retire
        // this runtime rather than waiting for an uncooperative peer.
        if result.is_ok() && (!headers.upload_flushed() || !response_finished(&mut response).await)
        {
            self.connection.borrow().as_ref().unwrap().retire.set(true);
        }
        result
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// A chunked response may deliver the completion event before Hyper consumes
// its terminating chunk/trailers. Give framing only a bounded opportunity to
// finish, without counting any additional model bytes or draining a body.
async fn response_finished(response: &mut Response<Incoming>) -> bool {
    let body = response.body_mut();
    if body.is_end_stream() {
        return true;
    }
    if body.size_hint().exact().is_some_and(|len| len > 0) {
        return false;
    }
    match tokio::time::timeout(Duration::from_millis(5), body.frame()).await {
        Ok(None) => true,
        Ok(Some(Ok(frame))) => frame.is_trailers() && body.is_end_stream(),
        _ => false,
    }
}

fn selected_proxy(matcher: Option<&Matcher>, uri: &Uri) -> AttemptResult<Option<Intercept>> {
    let proxy = matcher.and_then(|matcher| matcher.intercept(uri));
    if proxy
        .as_ref()
        .is_some_and(|proxy| !matches!(proxy.uri().scheme_str(), Some("http" | "https")))
    {
        Err(Failure::terminal(
            "configured provider proxy scheme is unsupported by the HTTP transport",
        ))
    } else {
        Ok(proxy)
    }
}

async fn rejection_detail(
    response: &mut Response<Incoming>,
    key: Option<&str>,
    clock: &Clock<'_>,
) -> Option<String> {
    const LIMIT: usize = 64 * 1024;
    let mut bytes = Vec::new();
    // Only retain a complete, bounded explanation, as before. Never include
    // transport error text (which may include the URL).
    loop {
        match clock.wait(decode::chunk(response)).await {
            Ok(Ok(Some(chunk))) if chunk.len() <= LIMIT - bytes.len() => {
                // Error detail isn't model output or attempt data metrics.
                if !chunk.is_empty() && clock.network_progress().is_err() {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            _ => return None,
        }
    }
    let detail: String = String::from_utf8(bytes)
        .ok()?
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let detail = match key.filter(|k| !k.is_empty()) {
        Some(key) => detail.replace(key, "[redacted]"),
        None => detail,
    };
    (!detail.trim().is_empty()).then(|| detail.trim().to_owned())
}
