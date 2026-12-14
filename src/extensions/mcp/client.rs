use super::{
    Catalog, Error, MAX_MESSAGE, Server, call_result, checked,
    framing::{Format, Reply, decode},
    split,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Value, json};
use std::io;

pub const PROTOCOL_VERSION: &str = "2026-07-28";
pub const LEGACY_VERSION: &str = "2025-11-25";

/// One complete outbound message. A lines request includes its terminating LF.
/// The exchange owns resource limits during I/O, cancellation and connection
/// lifetime. Start a fresh endpoint on `fresh` (including probe timeout retry).
pub struct Request<'a> {
    pub server: &'a str,
    pub fresh: bool,
    pub timeout_ms: u64,
    pub headers: Vec<(String, String)>,
    pub body: &'a [u8],
}

/// Complete bounded bytes for one exchange, including interleaved notifications.
/// Return empty lines for a one-way stdio write. HTTP metadata is supplied
/// separately; no HTTP connection, settings or environment are accessed here.
pub enum Response {
    Lines(Vec<u8>),
    Http {
        status: u16,
        content_type: String,
        session_id: Option<String>,
        body: Vec<u8>,
    },
}

pub struct Client<'a, E> {
    catalog: Catalog<'a>,
    states: Vec<State>,
    exchange: E,
}

impl<'a, E: FnMut(Request<'_>) -> Result<Response, Error>> Client<'a, E> {
    pub fn new(servers: &'a [Server], exchange: E) -> Self {
        Self {
            catalog: Catalog::new(servers),
            states: servers.iter().map(State::new).collect(),
            exchange,
        }
    }

    pub fn catalog(&self) -> &Catalog<'a> {
        &self.catalog
    }

    pub fn refresh(&mut self, id: &str) -> Result<(), Error> {
        let state = &mut self.states[self.catalog.position(id)?];
        self.catalog.refresh(id, |cursor| {
            if cursor.is_none() {
                state.ensure(&mut self.exchange)?;
                state.dirty = false;
            }
            let page = state.send(&mut self.exchange, Method::List(cursor))?;
            let page = page.ok_or(Error::MissingReply)?;
            if let Some(cursor) = checked(&page.value)?.get("nextCursor")
                && !cursor.is_string()
                && !cursor.is_null()
            {
                return Err(Error::InvalidToolList);
            }
            Ok(page.raw)
        })
    }

    /// Discover enabled servers independently. Retain listings, not connections.
    pub fn prompt(&mut self, base: &str) -> String {
        for i in 0..self.states.len() {
            let server = self.catalog.entries[i].server;
            if server.enabled {
                let _ = self.refresh(&server.id);
                self.states[i].reset();
            }
        }
        self.catalog.prompt(base)
    }

    /// For a notification delivered outside an exchange.
    pub fn invalidate(&mut self, id: &str) -> Result<(), Error> {
        self.catalog.invalidate(id)
    }

    pub fn schema(&mut self, target: &str) -> Result<&Value, Error> {
        let (id, _) = split(target)?;
        let state = &mut self.states[self.catalog.position(id)?];
        state.ensure(&mut self.exchange)?;
        if state.dirty || self.catalog.schema(target).is_err() {
            self.refresh(id)?;
        }
        self.catalog.schema(target)
    }

    pub(super) fn take_error_message(&mut self, id: &str) -> Option<String> {
        self.states[self.catalog.position(id).ok()?]
            .last_error
            .take()
    }

    pub fn call(&mut self, target: &str, arguments: &Value) -> Result<Value, Error> {
        self.schema(target)?;
        let (id, name) = split(target)?;
        let state = &mut self.states[self.catalog.position(id)?];
        let reply = state.send(
            &mut self.exchange,
            Method::Call {
                name,
                arguments,
                schema: self.catalog.schema(target)?,
            },
        );
        if state.dirty {
            self.catalog.invalidate(id)?;
        }
        let mut reply = reply?.ok_or(Error::MissingReply)?.value;
        call_result(&reply)?;
        Ok(reply["result"].take())
    }
}

/// Retain only owned protocol and listing data between Session operations.
/// The server and the exchange (including its cancellation flag) are borrowed
/// for one operation, so neither needs a static lifetime.
pub(super) struct Cache {
    states: Vec<State>,
    listing: Result<super::Listing, Error>,
}

impl Cache {
    pub(super) fn new(server: &Server) -> Self {
        Self {
            states: vec![State::new(server)],
            listing: Err(Error::NotListed),
        }
    }

    pub(super) fn with<E, T>(
        &mut self,
        server: &Server,
        exchange: E,
        run: impl FnOnce(&mut Client<'_, E>) -> T,
    ) -> T
    where
        E: FnMut(Request<'_>) -> Result<Response, Error>,
    {
        let mut client = Client {
            catalog: Catalog::new(std::slice::from_ref(server)),
            states: std::mem::take(&mut self.states),
            exchange,
        };
        std::mem::swap(&mut client.catalog.entries[0].listing, &mut self.listing);
        let result = run(&mut client);
        self.states = client.states;
        self.listing = client.catalog.entries.pop().unwrap().listing;
        result
    }
}

struct State {
    id: String,
    http: bool,
    next_id: i64,
    ready: bool,
    dirty: bool,
    version: &'static str,
    session: Option<String>,
    last_error: Option<String>,
    fresh: bool,
}

impl State {
    fn new(server: &Server) -> Self {
        Self {
            id: server.id.clone(),
            http: server.url.is_some(),
            next_id: 1,
            ready: false,
            dirty: false,
            version: PROTOCOL_VERSION,
            session: None,
            last_error: None,
            fresh: true,
        }
    }

    fn reset(&mut self) {
        self.ready = false;
        self.version = PROTOCOL_VERSION;
        self.session = None;
        self.fresh = true;
    }

    fn ensure(
        &mut self,
        exchange: &mut impl FnMut(Request<'_>) -> Result<Response, Error>,
    ) -> Result<(), Error> {
        if !self.ready {
            if let Err(e) = self.negotiate(exchange) {
                self.reset();
                return Err(e);
            }
            self.ready = true;
        }
        Ok(())
    }

    fn negotiate(
        &mut self,
        exchange: &mut impl FnMut(Request<'_>) -> Result<Response, Error>,
    ) -> Result<(), Error> {
        match self.send(exchange, Method::Discover) {
            Err(Error::Timeout) if !self.http => self.reset(),
            Err(e) => return Err(e),
            Ok(Some(reply)) => {
                let result = &reply.value["result"];
                if !result.is_object() {
                    return Err(Error::DiscoveryFailed);
                }
                let versions = result["supportedVersions"]
                    .as_array()
                    .ok_or(Error::InvalidDiscovery)?;
                return if versions.iter().any(|v| v == PROTOCOL_VERSION) {
                    Ok(())
                } else {
                    Err(Error::UnsupportedProtocolVersion)
                };
            }
            Ok(None) => {}
        }
        self.version = LEGACY_VERSION;
        let init = self
            .send(exchange, Method::Initialize)?
            .ok_or(Error::InvalidInitialization)?;
        let version = checked(&init.value)?["protocolVersion"]
            .as_str()
            .ok_or(Error::InvalidInitialization)?;
        self.version = [LEGACY_VERSION, "2025-06-18", "2025-03-26", "2024-11-05"]
            .into_iter()
            .find(|v| *v == version)
            .ok_or(Error::UnsupportedProtocolVersion)?;
        self.send(exchange, Method::Initialized)?;
        Ok(())
    }

    fn send(
        &mut self,
        exchange: &mut impl FnMut(Request<'_>) -> Result<Response, Error>,
        method: Method<'_>,
    ) -> Result<Option<Reply>, Error> {
        self.last_error = None;
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(Error::LimitExceeded)?;
        let http = self.http;
        let modern = self.version == PROTOCOL_VERSION;
        let probe = matches!(method, Method::Discover);
        let notification = matches!(method, Method::Initialized);
        let mut body = method.serialize(id, modern)?;
        let mut headers = Vec::new();
        if http {
            headers.push(("Content-Type".into(), "application/json".into()));
            headers.push((
                "Accept".into(),
                "application/json, text/event-stream".into(),
            ));
            headers.push(("MCP-Protocol-Version".into(), self.version.into()));
            if modern {
                headers.push(("Mcp-Method".into(), method.name().into()));
                if let Method::Call {
                    name,
                    arguments,
                    schema,
                } = method
                {
                    headers.push(("Mcp-Name".into(), encode(name)));
                    parameters(&mut headers, schema, arguments)?;
                }
            } else if let Some(session) = &self.session {
                headers.push(("Mcp-Session-Id".into(), session.clone()));
            }
        } else {
            body.push(b'\n');
        }
        let response = exchange(Request {
            server: &self.id,
            fresh: std::mem::take(&mut self.fresh),
            timeout_ms: if probe && !http { 2000 } else { 60000 },
            headers,
            body: &body,
        });
        let result = response.and_then(|r| self.receive(r, id, probe, notification));
        if result.is_err() {
            self.reset();
        }
        result
    }

    fn receive(
        &mut self,
        response: Response,
        id: i64,
        probe: bool,
        notification: bool,
    ) -> Result<Option<Reply>, Error> {
        let http = self.http;
        let mut failed_status = false;
        let (body, format, fallback) = match response {
            Response::Lines(body) if !http => {
                if notification && body.is_empty() {
                    return Ok(None);
                }
                (body, Format::Lines, true)
            }
            Response::Http {
                status,
                content_type,
                session_id,
                body,
            } if http => {
                if body.len() > MAX_MESSAGE {
                    return Err(Error::LimitExceeded);
                }
                if self.version != PROTOCOL_VERSION
                    && let Some(s) = session_id
                {
                    if s.is_empty() || s.len() > 1024 || !s.bytes().all(|b| b.is_ascii_graphic()) {
                        return Err(Error::InvalidSessionId);
                    }
                    self.session = Some(s);
                }
                if notification && status == 202 {
                    return Ok(None);
                }
                if notification {
                    return Err(Error::InvalidResponse);
                }
                failed_status = !(200..300).contains(&status);
                let fallback = probe && (400..500).contains(&status);
                let media = content_type.split(';').next().unwrap_or_default().trim();
                let format = if media.eq_ignore_ascii_case("application/json") {
                    Format::Json
                } else if media.eq_ignore_ascii_case("text/event-stream") {
                    Format::Sse
                } else if fallback {
                    return Ok(None);
                } else {
                    return Err(Error::InvalidContentType);
                };
                (body, format, fallback)
            }
            _ => return Err(Error::InvalidResponse),
        };
        let reply = decode(&body, format, id, &mut self.dirty)?;
        if failed_status && reply.value.get("result").is_some() {
            return Err(Error::InvalidResponse);
        }
        if probe {
            match reply.value["error"]["code"].as_i64() {
                Some(-32022) => return Err(Error::UnsupportedProtocolVersion),
                Some(-32020 | -32021) => return Err(Error::ModernProtocolError),
                _ => {}
            }
        }
        if let Some(error) = reply.value.get("error") {
            let message = error["message"].as_str().ok_or(Error::InvalidJsonRpc)?;
            if probe && fallback {
                return Ok(None);
            }
            self.last_error = Some(message.to_owned());
        }
        Ok(Some(reply))
    }
}

enum Method<'a> {
    Discover,
    Initialize,
    Initialized,
    List(Option<&'a str>),
    Call {
        name: &'a str,
        arguments: &'a Value,
        schema: &'a Value,
    },
}

impl Method<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Discover => "server/discover",
            Self::Initialize => "initialize",
            Self::Initialized => "notifications/initialized",
            Self::List(_) => "tools/list",
            Self::Call { .. } => "tools/call",
        }
    }

    fn serialize(&self, id: i64, modern: bool) -> Result<Vec<u8>, Error> {
        #[derive(Serialize)]
        struct Rpc<'a> {
            jsonrpc: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            id: Option<i64>,
            method: &'static str,
            params: Params<'a>,
        }
        #[derive(Serialize)]
        struct Params<'a> {
            #[serde(flatten)]
            fields: Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            arguments: Option<&'a Value>,
        }
        let info = json!({"name":"nib","version":env!("CARGO_PKG_VERSION")});
        let mut fields = json!({});
        let mut args = None;
        match self {
            Self::Initialize => {
                fields =
                    json!({"protocolVersion":LEGACY_VERSION,"capabilities":{},"clientInfo":info})
            }
            Self::List(Some(cursor)) => fields["cursor"] = json!(cursor),
            Self::Call {
                name, arguments, ..
            } => {
                fields["name"] = json!(name);
                args = Some(*arguments);
            }
            _ => {}
        }
        if modern {
            fields["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion":PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities":{},
                "io.modelcontextprotocol/clientInfo":info,
            });
        }
        let request = Rpc {
            jsonrpc: "2.0",
            id: (!matches!(self, Self::Initialized)).then_some(id),
            method: self.name(),
            params: Params {
                fields,
                arguments: args,
            },
        };
        let mut body = Bounded(Vec::new());
        serde_json::to_writer(&mut body, &request).map_err(|_| Error::LimitExceeded)?;
        Ok(body.0)
    }
}

struct Bounded(Vec<u8>);
impl io::Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_MESSAGE - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode(text: &str) -> String {
    if text.trim_matches(' ') != text
        || !text.bytes().all(|b| (32..=126).contains(&b))
        || (text.starts_with("=?base64?") && text.ends_with("?="))
    {
        format!("=?base64?{}?=", STANDARD.encode(text))
    } else {
        text.to_owned()
    }
}

fn parameters(
    headers: &mut Vec<(String, String)>,
    schema: &Value,
    args: &Value,
) -> Result<(), Error> {
    if args.is_null() {
        return Ok(());
    }
    if let Some(key) = schema["x-mcp-header"].as_str() {
        let value = match schema["type"].as_str() {
            Some("string") => encode(args.as_str().ok_or(Error::InvalidHeaderParameter)?),
            Some("boolean") if args.is_boolean() => args.to_string(),
            Some("integer") if args.as_i64().is_some_and(|v| v.unsigned_abs() < (1 << 53)) => {
                args.to_string()
            }
            _ => return Err(Error::InvalidHeaderParameter),
        };
        headers.push((format!("Mcp-Param-{key}"), value));
    }
    if let Some(properties) = schema["properties"].as_object() {
        for (key, prop) in properties {
            parameters(headers, prop, &args[key])?;
        }
    }
    Ok(())
}
