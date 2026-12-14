//! One authorized MCP POST per connection. No resolver, proxy or ambient client.
use super::{
    Error, MAX_MESSAGE, Request, Response,
    framing::{Format, decode},
};
use bytes::Bytes;
use http::{HeaderMap, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::{body::Body, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{io, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

/// The caller must supply a fresh, cancellation-safe direct connection to the
/// given URI. VerifiedTls must authenticate its host and provide HTTP/1 TLS;
/// the exchange cannot verify an opaque stream itself.
pub enum Connector<F> {
    Plain(F),
    VerifiedTls(F),
}

/// Binds one caller-authorized URL to one Client server id.
pub struct Endpoint {
    server: String,
    pub(super) uri: Uri,
}

impl Endpoint {
    pub fn new(server: &str, url: &str) -> Result<Self, Error> {
        let uri: Uri = url.parse().map_err(|_| Error::InvalidResponse)?;
        if server.is_empty()
            || url::Url::parse(url).is_err()
            || url.contains(['#', '\\'])
            || !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.host().is_none_or(str::is_empty)
            || uri.authority().is_none_or(|a| a.as_str().contains('@'))
        {
            return Err(Error::InvalidResponse);
        }
        Ok(Self {
            server: server.into(),
            uri,
        })
    }

    /// Requires a Tokio timer. For the synchronous Client, drive this future
    /// with a caller-owned runtime on a worker outside an async context.
    /// Completing cancel or dropping the future drops all in-flight I/O.
    pub async fn exchange<F, Fut, S>(
        &self,
        request: Request<'_>,
        connector: Connector<F>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Response, Error>
    where
        F: FnOnce(Uri) -> Fut,
        Fut: Future<Output = io::Result<S>>,
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let connect = match (self.uri.scheme_str(), connector) {
            (Some("http"), Connector::Plain(f)) | (Some("https"), Connector::VerifiedTls(f)) => f,
            _ => return Err(Error::ExchangeFailed),
        };
        if request.server != self.server {
            return Err(Error::ExchangeFailed);
        }
        tokio::select! {
            biased;
            _ = cancel => Err(Error::Canceled),
            _ = tokio::time::sleep(Duration::from_millis(request.timeout_ms)) => Err(Error::Timeout),
            result = async {
                let (post, id) = self.post(request)?;
                let stream = connect(self.uri.clone()).await.map_err(|_| Error::ExchangeFailed)?;
                let (mut sender, connection) = http1::Builder::new()
                    .max_buf_size(8192)
                    .handshake(TokioIo::new(stream)).await.map_err(|_| Error::ExchangeFailed)?;
                // Drive inline; no detached task survives cancellation.
                let read = async {
                    let reply = sender.send_request(post).await.map_err(|_| Error::ExchangeFailed)?;
                    receive(reply, id).await
                };
                tokio::pin!(read);
                tokio::select! {
                    result = &mut read => result,
                    closed = connection => {
                        closed.map_err(|_| Error::ExchangeFailed)?;
                        read.await
                    }
                }
            } => result,
        }
    }

    fn post(
        &self,
        request: Request<'_>,
    ) -> Result<(http::Request<Full<Bytes>>, Option<i64>), Error> {
        if request.body.len() > MAX_MESSAGE {
            return Err(Error::LimitExceeded);
        }
        #[derive(serde::Deserialize)]
        struct Rpc {
            id: Option<i64>,
        }
        let rpc: Rpc = serde_json::from_slice(request.body).map_err(|_| Error::InvalidJsonRpc)?;
        let mut post = http::Request::post(self.uri.path_and_query().unwrap().as_str())
            .header(header::HOST, self.uri.authority().unwrap().as_str());
        // Schema-derived parameter headers must not exhaust the header map.
        let mut remaining = 8192usize;
        for (name, value) in request.headers {
            remaining = remaining
                .checked_sub(name.len() + value.len() + 4)
                .ok_or(Error::LimitExceeded)?;
            let key = name.to_ascii_lowercase();
            if !(matches!(
                key.as_str(),
                "accept"
                    | "content-type"
                    | "mcp-protocol-version"
                    | "mcp-method"
                    | "mcp-name"
                    | "mcp-session-id"
            ) || key.starts_with("mcp-param-"))
            {
                return Err(Error::InvalidHeaderParameter);
            }
            post = post.header(name, value);
        }
        let post = post
            .body(Full::new(Bytes::copy_from_slice(request.body)))
            .map_err(|_| Error::InvalidHeaderParameter)?;
        Ok((post, rpc.id))
    }
}

fn single(headers: &HeaderMap, name: &'static str) -> Result<Option<String>, Error> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(Error::InvalidResponse);
    }
    first
        .map(|v| {
            v.to_str()
                .map(str::to_owned)
                .map_err(|_| Error::InvalidResponse)
        })
        .transpose()
}

async fn receive(
    reply: http::Response<hyper::body::Incoming>,
    id: Option<i64>,
) -> Result<Response, Error> {
    if reply.status().is_redirection() {
        return Err(Error::InvalidResponse);
    }
    let status = reply.status().as_u16();
    let headers = reply.headers();
    let content_type = single(headers, "content-type")?.unwrap_or_default();
    let session_id = single(headers, "mcp-session-id")?;
    if single(headers, "content-encoding")?.is_some_and(|s| !s.eq_ignore_ascii_case("identity")) {
        return Err(Error::InvalidResponse);
    }
    let mut incoming = reply.into_body();
    let mut body = Vec::new();
    if !(status == 202 && id.is_none()) {
        if incoming.size_hint().lower() > MAX_MESSAGE as u64 {
            return Err(Error::LimitExceeded);
        }
        let media = content_type.split(';').next().unwrap_or_default().trim();
        let sse_id = id.filter(|_| media.eq_ignore_ascii_case("text/event-stream"));
        let mut events = Events::default();
        while let Some(frame) = incoming.frame().await {
            let Ok(data) = frame.map_err(|_| Error::ExchangeFailed)?.into_data() else {
                continue;
            };
            let available = MAX_MESSAGE - body.len();
            body.extend_from_slice(&data[..available.min(data.len())]);
            if let Some(id) = sse_id
                && events.complete(&mut body, id)?
            {
                break;
            }
            if data.len() > available {
                return Err(Error::LimitExceeded);
            }
        }
    }
    Ok(Response::Http {
        status,
        content_type,
        session_id,
        body,
    })
}

// Scan each byte once across arbitrary frame splits. Decode only terminated
// events, retaining the original prefix for Client's notification handling
// and Catalog's wire-order parser.
#[derive(Default)]
struct Events {
    scanned: usize,
    line: usize,
    event: usize,
}

impl Events {
    fn complete(&mut self, body: &mut Vec<u8>, id: i64) -> Result<bool, Error> {
        while let Some(n) = memchr::memchr(b'\n', &body[self.scanned..]) {
            let end = self.scanned + n;
            self.scanned = end + 1;
            let blank = matches!(&body[self.line..end], b"" | b"\r");
            self.line = self.scanned;
            if blank {
                match decode(&body[self.event..self.scanned], Format::Sse, id, &mut false) {
                    Ok(_) => {
                        body.truncate(self.scanned);
                        return Ok(true);
                    }
                    Err(Error::MissingReply) => self.event = self.scanned,
                    Err(e) => return Err(e),
                }
            }
        }
        self.scanned = body.len();
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::{
        Server,
        mcp::{Client, LEGACY_VERSION, PROTOCOL_VERSION},
    };
    use serde_json::{Value, json};
    use std::future::{pending, ready};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        runtime::Builder,
    };

    fn json_reply(body: &str, extra: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    // No terminating chunk: a client waiting for EOF will time out.
    fn stream(parts: &[&str]) -> String {
        let mut wire = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: Text/Event-Stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        for part in parts {
            wire.push_str(&format!("{:x}\r\n{part}\r\n", part.len()));
        }
        wire
    }

    async fn serve(listener: &TcpListener, reply: &str) -> (String, Value) {
        let mut socket = BufReader::new(listener.accept().await.unwrap().0);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(socket.read_line(&mut head).await.unwrap(), 0);
        }
        assert!(head.starts_with("POST /mcp?fixture=1 HTTP/1.1\r\n"));
        let head = head.to_ascii_lowercase();
        assert!(head.contains(&format!("host: {}\r\n", listener.local_addr().unwrap())));
        assert!(head.contains("accept: application/json, text/event-stream\r\n"));
        assert!(!head.contains("authorization:"));
        let len = head
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; len];
        socket.read_exact(&mut body).await.unwrap();
        socket.write_all(reply.as_bytes()).await.unwrap();
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        (head, serde_json::from_slice(&body).unwrap())
    }

    fn fixture(replies: Vec<String>, call: bool) -> (Result<String, Error>, Vec<(String, Value)>) {
        let rt = Builder::new_current_thread().enable_all().build().unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp?fixture=1");
        let endpoint = Endpoint::new("docs", &url).unwrap();
        let servers = [Server {
            id: "docs".into(),
            enabled: true,
            url: Some(url),
            ..Default::default()
        }];
        let mut seen = Vec::new();
        let mut client = Client::new(&servers, |mut request| {
            request.timeout_ms = if replies[seen.len()].is_empty() {
                100
            } else {
                2000
            };
            rt.block_on(async {
                let connector = Connector::Plain(|uri: Uri| {
                    assert_eq!(uri.authority().unwrap().as_str(), addr.to_string());
                    TcpStream::connect(addr)
                });
                let (result, post) = tokio::time::timeout(Duration::from_secs(4), async {
                    tokio::join!(
                        endpoint.exchange(request, connector, pending()),
                        serve(&listener, &replies[seen.len()])
                    )
                })
                .await
                .unwrap();
                seen.push(post);
                result
            })
        });
        let result = client.refresh("docs").and_then(|_| {
            let prompt = client.catalog().prompt("");
            if call {
                assert_eq!(
                    client.call("docs.find", &json!({"z":"abc"}))?,
                    json!({"ok":true})
                );
                assert!(matches!(
                    client.catalog().schema("docs.find"),
                    Err(Error::NotListed)
                ));
            }
            Ok(prompt)
        });
        (result, seen)
    }

    #[test]
    fn modern_streams_until_match_preserving_order_and_notifications() {
        let discovery =
            json!({"jsonrpc":"2.0","id":1,"result":{"supportedVersions":[PROTOCOL_VERSION]}});
        let (result, posts) = fixture(
            vec![
                json_reply(&discovery.to_string(), ""),
                stream(&[
                    ": ping\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{}}\r\n\r",
                    "\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\r\ndata: ",
                    r#""result":{"tools":[{"name":"find","inputSchema":{"properties":{"z":{"type":"string","x-mcp-header":"Search"},"a":{"type":"boolean"}}}}]}}"#,
                    "\r\n\r",
                    "\ndata: bad\n\n",
                ]),
                stream(&[
                    "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
                    "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"ok\":true}}\n\n",
                ]),
            ],
            true,
        );
        assert!(
            result
                .unwrap()
                .contains("docs.find(z?: string, a?: boolean)")
        );
        for ((head, body), method) in
            posts
                .iter()
                .zip(["server/discover", "tools/list", "tools/call"])
        {
            assert_eq!(body["method"], method);
            assert!(head.contains(&format!("mcp-method: {method}\r\n")));
            assert!(head.contains(&format!("mcp-protocol-version: {PROTOCOL_VERSION}\r\n")));
        }
        assert!(posts[2].0.contains("mcp-param-search: abc\r\n"));
    }

    #[test]
    fn legacy_fallback_session_and_one_way_accepted() {
        let init = json!({"jsonrpc":"2.0","id":2,"result":{"protocolVersion":LEGACY_VERSION}});
        let (result, posts) = fixture(
            vec![
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
                json_reply(&init.to_string(), "Mcp-Session-Id: fixture\r\n"),
                "HTTP/1.1 202 Accepted\r\nTransfer-Encoding: chunked\r\n\r\n".into(),
                json_reply(r#"{"jsonrpc":"2.0","id":4,"result":{"tools":[]}}"#, ""),
            ],
            false,
        );
        result.unwrap();
        assert_eq!(posts[1].1["method"], "initialize");
        assert_eq!(posts[2].1["method"], "notifications/initialized");
        assert!(posts[2].1.get("id").is_none());
        assert_eq!(posts[3].1["method"], "tools/list");
        for (head, _) in &posts[2..] {
            assert!(head.contains("mcp-session-id: fixture\r\n"));
            assert!(!head.contains("mcp-method:"));
        }
    }

    #[test]
    fn malformed_oversized_redirect_and_stalled_replies() {
        for (wire, error) in [
            (stream(&["data: not-json\n\n"]), Error::InvalidJsonRpc),
            (json_reply("{", ""), Error::InvalidJsonRpc),
            (
                "HTTP/1.1 307 Redirect\r\nLocation: /other\r\n\r\n".into(),
                Error::InvalidResponse,
            ),
            (
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    MAX_MESSAGE + 1
                ),
                Error::LimitExceeded,
            ),
            (String::new(), Error::Timeout),
        ] {
            assert_eq!(fixture(vec![wire], false).0, Err(error));
        }
    }

    #[tokio::test]
    async fn session_preserves_cache_and_cancels_live_io() {
        use crate::extensions::mcp::SessionMcp;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp?fixture=1", listener.local_addr().unwrap());
        let session = SessionMcp::new(
            &[Server {
                id: "docs".into(),
                url: Some(url.clone()),
                enabled: true,
                ..Default::default()
            }],
            &url,
        )
        .unwrap()
        .unwrap();
        let signal = Arc::new(AtomicBool::new(false));
        let cancel = signal.clone();
        let worker = tokio::task::spawn_blocking(move || {
            assert!(session.prompt("base").contains("docs.find()"));
            let schema = || {
                session
                    .invoke("mcp_schema", json!("docs.find"), &cancel)
                    .unwrap()
            };
            assert_eq!(schema()["title"], "first");
            let call =
                || session.invoke("mcp", json!({"tool":"docs.find","arguments":{}}), &cancel);
            assert_eq!(call().unwrap()["content"], "answer");
            assert_eq!(schema()["title"], "second");
            assert_eq!(schema()["title"], "second");
            let err = call().unwrap_err();
            assert_eq!(err.downcast_ref::<Error>(), Some(&Error::Canceled));
        });
        let peer = async {
            let discover = json!({"supportedVersions":[PROTOCOL_VERSION]});
            let list = |title| json!({"tools":[{"name":"find","inputSchema":{"title":title}}]});
            let replies = [
                ("server/discover", discover.clone()),
                ("tools/list", list("first")),
                ("server/discover", discover),
                (
                    "tools/call",
                    json!({"content":[{"type":"text","text":"answer"}]}),
                ),
                ("tools/list", list("second")),
            ];
            for (i, (method, result)) in replies.into_iter().enumerate() {
                let reply = json!({"jsonrpc":"2.0","id":i+1,"result":result});
                let wire = if method == "tools/call" {
                    stream(&[
                        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
                        &format!("data: {reply}\n\n"),
                    ])
                } else {
                    json_reply(&reply.to_string(), "")
                };
                let (_, body) = serve(&listener, &wire).await;
                assert_eq!(body["method"], method);
            }
            let mut socket = listener.accept().await.unwrap().0;
            socket.read_u8().await.unwrap();
            signal.store(true, Ordering::Relaxed);
            socket.read_to_end(&mut Vec::new()).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .unwrap();
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn cancel_drops_a_live_exchange() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = Endpoint::new("docs", &format!("http://{addr}/")).unwrap();
        let request = Request {
            server: "docs",
            fresh: true,
            timeout_ms: 2000,
            headers: Vec::new(),
            body: br#"{"id":1}"#,
        };
        let (signal, canceled) = tokio::sync::oneshot::channel();
        let exchange = endpoint.exchange(
            request,
            Connector::Plain(|_| TcpStream::connect(addr)),
            async {
                canceled.await.unwrap();
            },
        );
        let peer = async {
            let mut socket = listener.accept().await.unwrap().0;
            socket.read_u8().await.unwrap();
            signal.send(()).unwrap();
            socket.read_to_end(&mut Vec::new()).await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(exchange, peer)
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(Error::Canceled)));
    }

    #[tokio::test]
    async fn endpoint_policy_and_cancel_before_connect() {
        assert!(Endpoint::new("docs", "http://user@localhost/").is_err());
        let endpoint = Endpoint::new("docs", "https://localhost/mcp").unwrap();
        let request = || Request {
            server: "docs",
            fresh: true,
            timeout_ms: 1000,
            headers: Vec::new(),
            body: br#"{"id":1}"#,
        };
        let never = |_: Uri| -> std::future::Ready<io::Result<TcpStream>> {
            panic!("unexpected connection")
        };
        assert!(matches!(
            endpoint
                .exchange(request(), Connector::Plain(never), pending())
                .await,
            Err(Error::ExchangeFailed)
        ));
        assert!(matches!(
            endpoint
                .exchange(request(), Connector::VerifiedTls(never), ready(()))
                .await,
            Err(Error::Canceled)
        ));
        let mut other = request();
        other.server = "other";
        assert!(matches!(
            endpoint
                .exchange(other, Connector::VerifiedTls(never), pending())
                .await,
            Err(Error::ExchangeFailed)
        ));
    }
}
