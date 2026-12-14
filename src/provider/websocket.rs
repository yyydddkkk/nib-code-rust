//! A Session-exclusive WebSocket using the same verified HTTP connector,
//! TLS, proxy and cancellation machinery as SSE. State is disposable.
use super::{
    AttemptResult, ChatCompletions, Failure, Message, Protocol, Reply, StreamEvent,
    protocols::Decoder,
    timing::{Clock, HeaderClock},
    wire::normalize,
};
use futures_util::{FutureExt, SinkExt, StreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self, Message as Frame,
        protocol::{
            Role, WebSocketConfig,
            frame::{FrameHeader, coding::OpCode},
        },
    },
};

const MAX_MESSAGE: usize = 2 * 1024 * 1024;
const MAX_STREAM: usize = 16 * 1024 * 1024;

struct Observed {
    io: TokioIo<Upgraded>,
    clock: Option<HeaderClock>,
    progress: FrameProgress,
}

// Tungstenite can read ahead into an unfinished idle frame and return Pending
// without another socket read. Track only frame boundaries, using its parser.
#[derive(Default)]
struct FrameProgress {
    header: [u8; 14],
    used: usize,
    remaining: u64,
    fragmented: bool,
    invalid: bool,
}

impl FrameProgress {
    fn observe(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() && !self.invalid {
            if self.remaining != 0 {
                let take = self.remaining.min(bytes.len() as u64) as usize;
                self.remaining -= take as u64;
                bytes = &bytes[take..];
                continue;
            }
            if self.used == self.header.len() {
                self.invalid = true;
                break;
            }
            self.header[self.used] = bytes[0];
            self.used += 1;
            bytes = &bytes[1..];
            match FrameHeader::parse(&mut io::Cursor::new(&self.header[..self.used])) {
                Ok(Some((header, len))) => {
                    self.used = 0;
                    self.remaining = len;
                    if matches!(header.opcode, OpCode::Data(_)) {
                        self.fragmented = !header.is_final;
                    }
                }
                Ok(None) => {}
                Err(_) => self.invalid = true,
            }
        }
    }

    fn at_boundary(&self) -> bool {
        !self.invalid && self.used == 0 && self.remaining == 0 && !self.fragmented
    }
}

#[cfg(test)]
#[test]
fn frame_progress_detects_buffered_partial_frames_and_fragmented_messages() {
    let mut progress = FrameProgress::default();
    progress.observe(b"\x81\x02ok\x89");
    assert!(!progress.at_boundary());
    progress.observe(b"\x01");
    assert!(!progress.at_boundary());
    progress.observe(b"p");
    assert!(progress.at_boundary());
    progress.observe(b"\x01\x01a\x89\x00");
    assert!(!progress.at_boundary());
    progress.observe(b"\x80\x01b");
    assert!(progress.at_boundary());
    progress.observe(b"\x81\x7e\x00\x80");
    assert!(!progress.at_boundary());
    progress.observe(&[b'x'; 128]);
    assert!(progress.at_boundary());
}

impl AsyncRead for Observed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.io).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.progress.observe(&buf.filled()[before..]);
            if let Some(clock) = &self.clock {
                clock.received();
            }
        }
        result
    }
}
impl AsyncWrite for Observed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

// Keep multipart user messages and tool outputs comparable without retaining the data URLs
// on an idle socket. Fingerprint the entire ordered item, including text
// and placeholders; the actual input remains available for a full retry.
#[derive(Clone, Debug, PartialEq)]
enum PrefixItem {
    Plain(Value),
    Multipart([u8; 32]),
}

impl PrefixItem {
    fn fingerprint(item: &Value) -> [u8; 32] {
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, item).expect("JSON value to SHA-256");
        hash.finalize().into()
    }

    fn new(item: &Value) -> Self {
        let multipart_tool = item["output"].is_array()
            && matches!(
                item["type"].as_str(),
                Some("custom_tool_call_output" | "function_call_output")
            );
        if multipart_tool || (item["role"] == "user" && item["content"].is_array()) {
            Self::Multipart(Self::fingerprint(item))
        } else {
            Self::Plain(item.clone())
        }
    }
}

struct Previous {
    id: String,
    properties: Value,
    prefix: Vec<PrefixItem>,
}

impl Previous {
    fn matches(&self, properties: &Value, input: &[PrefixItem]) -> bool {
        self.properties == *properties && input.starts_with(&self.prefix)
    }
}

#[cfg(test)]
#[test]
fn previous_response_requires_equivalent_properties_and_ordered_prefix() {
    let prefix: Vec<_> = [
        json!({"role":"user","content":"hello"}),
        json!({"type":"reasoning","encrypted_content":"opaque"}),
        json!({"role":"assistant","content":"done"}),
    ]
    .iter()
    .map(PrefixItem::new)
    .collect();
    let prev = Previous {
        id: "r".into(),
        properties: json!({"model":"m","reasoning":{"effort":"high","summary":"auto"}}),
        prefix: prefix.clone(),
    };
    let reordered: Value =
        serde_json::from_str(r#"{"reasoning":{"summary":"auto","effort":"high"},"model":"m"}"#)
            .unwrap();
    let mut input = prefix.clone();
    input.push(PrefixItem::Plain(json!({"role":"user","content":"next"})));
    assert!(prev.matches(&reordered, &input));
    assert_eq!(
        &input[prev.prefix.len()..],
        &[PrefixItem::Plain(json!({"role":"user","content":"next"}))]
    );
    input.swap(0, 1);
    assert!(!prev.matches(&reordered, &input));
    assert!(!prev.matches(&json!({"model":"other"}), &prefix));
    assert!(!prev.matches(&reordered, &prefix[..2]));
}

#[cfg(test)]
#[test]
fn multipart_prefix_requires_same_text_pixels_and_order() {
    let mut item = json!({"role":"user","content":[
        {"type":"input_text","text":"look"},
        {"type":"input_image","image_url":"data:image/png;base64,AAAA"},
        {"type":"input_image","image_url":"data:image/png;base64,BBBB"}
    ]});
    let saved = PrefixItem::new(&item);
    assert!(matches!(saved, PrefixItem::Multipart(_)));
    assert_eq!(saved, PrefixItem::new(&item));
    item["content"][0]["text"] = json!("changed");
    assert_ne!(saved, PrefixItem::new(&item));
    item["content"][0]["text"] = json!("look");
    item["content"].as_array_mut().unwrap().swap(1, 2);
    assert_ne!(saved, PrefixItem::new(&item));
    item["content"].as_array_mut().unwrap().swap(1, 2);
    item["content"][1] = json!({"type":"input_text","text":"[image unavailable]"});
    assert_ne!(saved, PrefixItem::new(&item));
}

#[cfg(test)]
#[test]
fn multipart_tool_prefix_requires_exact_call_and_ordered_parts() {
    for kind in ["custom_tool_call_output", "function_call_output"] {
        let item = json!({"type":kind,"call_id":"call_1","output":[
            {"type":"input_text","text":"viewed"},
            {"type":"input_image","image_url":"data:image/png;base64,AAAA"},
            {"type":"input_image","image_url":"data:image/png;base64,BBBB"}
        ]});
        let saved = PrefixItem::new(&item);
        assert!(matches!(saved, PrefixItem::Multipart(_)));
        let prev = Previous {
            id: "r".into(),
            properties: json!({"model":"m"}),
            prefix: vec![saved],
        };
        let matches = |output: &Value| {
            let next = json!({"role":"user","content":"next"});
            prev.matches(
                &prev.properties,
                &[PrefixItem::new(output), PrefixItem::new(&next)],
            )
        };
        assert!(matches(&item));
        for (pointer, replacement) in [
            ("/call_id", json!("call_2")),
            (
                "/type",
                json!(if kind == "custom_tool_call_output" {
                    "function_call_output"
                } else {
                    "custom_tool_call_output"
                }),
            ),
            ("/output/0/text", json!("changed")),
            ("/output/1/image_url", json!("data:image/png;base64,CCCC")),
            (
                "/output/1",
                json!({"type":"input_text","text":"[image unavailable]"}),
            ),
        ] {
            let mut changed = item.clone();
            *changed.pointer_mut(pointer).unwrap() = replacement;
            assert!(!matches(&changed), "{kind} {pointer}");
        }
        let mut reordered = item.clone();
        reordered["output"].as_array_mut().unwrap().swap(1, 2);
        assert!(!matches(&reordered));

        let plain = json!({"type":kind,"call_id":"call_1","output":"viewed"});
        assert!(!matches(&plain));
        assert_eq!(PrefixItem::new(&plain), PrefixItem::Plain(plain));
    }
}

pub(super) struct SessionSocket {
    stream: WebSocketStream<Observed>,
    previous: Option<Previous>,
    turn_state: Option<String>,
    used: bool,
    reset_reason: &'static str,
}

fn ws_failure(error: tungstenite::Error, stale: bool) -> Failure {
    match error {
        tungstenite::Error::Protocol(
            tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        ) => closed_failure("EndOfStream", stale),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            closed_failure("WebSocketClosed", stale)
        }
        tungstenite::Error::Io(ref e)
            if matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            closed_failure(
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    "EndOfStream"
                } else {
                    "WebSocketClosed"
                },
                stale,
            )
        }
        tungstenite::Error::Capacity(_) => {
            Failure::fallback("WebSocketMessageTooLarge").named("WebSocketMessageTooLarge")
        }
        tungstenite::Error::Protocol(_) | tungstenite::Error::Utf8(_) => {
            Failure::fallback("WebSocketProtocol: invalid frame").named("WebSocketProtocol")
        }
        _ => Failure::retry("WebSocket connection failed"),
    }
}

fn closed_failure(name: &'static str, stale: bool) -> Failure {
    if stale {
        Failure::immediate(format!("{name}: reconnecting")).named(name)
    } else {
        Failure::retry(name).named(name)
    }
}

impl SessionSocket {
    pub(super) fn clear_turn_state(&mut self) {
        self.turn_state = None;
    }

    pub(super) fn clear_previous_response(&mut self) {
        self.previous = None;
        self.reset_reason = "compaction";
    }

    pub(super) async fn new(
        io: Upgraded,
        turn_state: Option<String>,
        reset_reason: &'static str,
    ) -> Self {
        let io = Observed {
            io: TokioIo::new(io),
            clock: None,
            progress: FrameProgress::default(),
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let stream = WebSocketStream::from_raw_socket(io, Role::Client, Some(config)).await;
        Self {
            stream,
            previous: None,
            turn_state,
            used: false,
            reset_reason,
        }
    }

    pub(super) async fn reusable(&mut self, clock: &Clock<'_>) -> AttemptResult<bool> {
        self.stream.get_mut().clock = Some(clock.header_clock());
        loop {
            match self.stream.next().now_or_never() {
                None => return Ok(self.stream.get_ref().progress.at_boundary()),
                Some(Some(Ok(Frame::Ping(_)))) => {
                    if clock.wait(self.stream.flush()).await?.is_err() {
                        return Ok(false);
                    }
                }
                Some(Some(Ok(Frame::Pong(_)))) => {}
                _ => return Ok(false),
            }
        }
    }

    pub(super) async fn complete(
        mut self,
        mut body: Value,
        p: &ChatCompletions,
        clock: &Clock<'_>,
        emit: &mut dyn FnMut(StreamEvent),
    ) -> AttemptResult<(Self, Reply)> {
        self.stream.get_mut().clock = Some(clock.header_clock());
        clock.header_clock().activate();
        let Some(Value::Array(mut input)) = body.as_object_mut().and_then(|o| o.remove("input"))
        else {
            return Err(Failure::terminal("invalid WebSocket request"));
        };
        let properties = body;
        let mut prefix: Vec<_> = input.iter().map(PrefixItem::new).collect();
        let mut incremental = self
            .previous
            .as_ref()
            .filter(|previous| previous.matches(&properties, &prefix));
        for attempt in 0..2 {
            let mut payload = properties.clone();
            payload["type"] = json!("response.create");
            if let Some(prev) = incremental {
                payload["previous_response_id"] = json!(prev.id);
                payload["input"] = json!(&input[prev.prefix.len()..]);
            } else {
                payload["input"] = Value::Array(std::mem::take(&mut input));
            }
            let (full_reason, mismatch) = if incremental.is_some() {
                (None, None)
            } else if attempt != 0 {
                (Some("previous_response_not_found"), None)
            } else if let Some(prev) = &self.previous {
                if prev.properties != properties {
                    (
                        Some(
                            if prev.properties.get("reasoning") != properties.get("reasoning") {
                                "effort_changed"
                            } else {
                                "properties_changed"
                            },
                        ),
                        None,
                    )
                } else {
                    (
                        Some("input_prefix_mismatch"),
                        Some(
                            prev.prefix
                                .iter()
                                .zip(&prefix)
                                .position(|(old, new)| old != new)
                                .unwrap_or(prefix.len().min(prev.prefix.len())),
                        ),
                    )
                }
            } else {
                (Some(self.reset_reason), None)
            };
            clock.ws_input(
                incremental.is_some(),
                full_reason,
                mismatch,
                &payload["input"],
            );
            if let Some(turn) = &self.turn_state {
                payload["client_metadata"] = json!({"x-codex-turn-state":turn});
            }
            let frame = Frame::Text(payload.to_string().into());
            drop(payload);
            clock
                .wait(self.stream.send(frame))
                .await?
                .map_err(|e| ws_failure(e, self.used))?;
            let mut decoder = Decoder::new(Protocol::Responses);
            let mut received = false;
            let mut visible = false;
            let mut total = 0;
            loop {
                let frame = clock.wait(self.stream.next()).await?;
                let stale = self.used && !received;
                let frame = frame
                    .ok_or_else(|| {
                        if stale {
                            Failure::immediate("WebSocketClosed: reconnecting")
                                .named("WebSocketClosed")
                        } else {
                            Failure::retry("WebSocketClosed").named("WebSocketClosed")
                        }
                    })?
                    .map_err(|e| ws_failure(e, stale))?;
                let data = match frame {
                    Frame::Text(data) => data,
                    Frame::Ping(_) => {
                        clock.network_progress()?;
                        clock
                            .wait(self.stream.flush())
                            .await?
                            .map_err(|e| ws_failure(e, stale))?;
                        continue;
                    }
                    Frame::Pong(_) => {
                        clock.network_progress()?;
                        continue;
                    }
                    Frame::Close(_) => {
                        return Err(if stale {
                            Failure::immediate("WebSocketClosed: reconnecting")
                                .named("WebSocketClosed")
                        } else {
                            Failure::retry("WebSocketClosed").named("WebSocketClosed")
                        });
                    }
                    _ => {
                        return Err(
                            Failure::fallback("WebSocketProtocol: expected text message")
                                .named("WebSocketProtocol"),
                        );
                    }
                };
                received = true;
                total += data.len();
                if total > MAX_STREAM {
                    return Err(Failure::fallback("WebSocketMessageTooLarge")
                        .named("WebSocketMessageTooLarge"));
                }
                clock.bytes(data.len())?;
                if !data.is_empty() {
                    emit(StreamEvent::Data(data.len()));
                }
                // The decoder owns sensitive-data-safe malformed-event diagnostics.
                let v: Value = serde_json::from_str(data.as_str()).unwrap_or(Value::Null);
                if v["type"] == "response.metadata"
                    && self.turn_state.is_none()
                    && let Some(headers) = v["headers"].as_object()
                    && let Some((_, value)) = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-state"))
                {
                    let mut value = value;
                    while let Some(first) = value.as_array().and_then(|a| a.first()) {
                        value = first;
                    }
                    self.turn_state = value
                        .as_str()
                        .filter(|s| !s.contains(['\r', '\n']))
                        .map(str::to_owned);
                }
                // Server disposed of its previous-response cache; retry with
                // full input on this connection only before any visible output.
                if !visible
                    && incremental.is_some()
                    && [
                        &v["code"],
                        &v["error"]["code"],
                        &v["response"]["error"]["code"],
                    ]
                    .iter()
                    .any(|c| **c == "previous_response_not_found")
                {
                    incremental = None;
                    clock.set_fallback(super::TransportFallback::new(
                        "previous_response_not_found",
                        None,
                    ));
                    clock.clear_arguments();
                    break;
                }
                if let Some(reply) = decoder.push(data.as_bytes(), p, clock, &mut |e| {
                    visible |= matches!(e, StreamEvent::Text(_) | StreamEvent::Reasoning(_));
                    emit(e);
                })? {
                    self.previous = None;
                    self.reset_reason = "missing_response_id";
                    if matches!(&reply.message,Message::Assistant{continuation:Some(c),..} if c.response_id.is_some() && !c.includes_output)
                    {
                        self.reset_reason = "unsupported_output";
                    }
                    if let Message::Assistant {
                        continuation: Some(c),
                        ..
                    } = &reply.message
                        && c.includes_output
                        && let Some(id) = &c.response_id
                        && let Ok(output) = c
                            .items
                            .iter()
                            .map(normalize)
                            .collect::<anyhow::Result<Vec<_>>>()
                    {
                        prefix.extend(output.into_iter().map(PrefixItem::Plain));
                        self.previous = Some(Previous {
                            id: id.clone(),
                            properties,
                            prefix,
                        });
                    }
                    self.used = true;
                    self.stream.get_mut().clock = None;
                    return Ok((self, reply));
                }
            }
        }
        Err(Failure::terminal("previous_response_not_found"))
    }
}
