//! MCP catalog, protocol client and explicitly authorized Session HTTP runtime.
mod session;
pub use session::SessionMcp;
mod client;
mod framing;
pub mod http;
#[cfg(test)]
mod protocol_tests;
use super::Server;
pub use client::{Client, LEGACY_VERSION, PROTOCOL_VERSION, Request, Response};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fmt::{self, Write},
};

const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const MAX_PAGES: usize = 256;
const MAX_VISIBLE: usize = 40;
const MAX_VISIBLE_NAME: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidToolName,
    InvalidResponse,
    ServerError,
    UnsupportedServerInput,
    UnknownServer,
    DisabledServer,
    UnknownTool,
    InvalidToolList,
    RepeatedCursor,
    LimitExceeded,
    NotListed,
    Canceled,
    Timeout,
    ExchangeFailed,
    InvalidJsonRpc,
    MissingReply,
    UnsupportedServerRequest,
    InvalidDiscovery,
    DiscoveryFailed,
    ModernProtocolError,
    UnsupportedProtocolVersion,
    InvalidInitialization,
    InvalidContentType,
    InvalidSessionId,
    InvalidHeaderParameter,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

pub fn split(target: &str) -> Result<(&str, &str), Error> {
    target
        .split_once('.')
        .filter(|(s, t)| !s.is_empty() && !t.is_empty())
        .ok_or(Error::InvalidToolName)
}

pub fn checked(reply: &Value) -> Result<&Value, Error> {
    if !reply["error"].is_null() {
        return Err(Error::ServerError);
    }
    reply
        .get("result")
        .filter(|v| v.is_object())
        .ok_or(Error::InvalidResponse)
}

/// Tool-level isError is part of the result, not a protocol failure.
pub fn call_result(reply: &Value) -> Result<&Value, Error> {
    let result = checked(reply)?;
    if result["resultType"] == "input_required" {
        return Err(Error::UnsupportedServerInput);
    }
    if result.get("isError").is_some_and(|v| !v.is_boolean())
        || result.get("content").is_some_and(|v| !v.is_array())
    {
        return Err(Error::InvalidResponse);
    }
    Ok(result)
}

struct Tool {
    name: String,
    schema: Value,
}

#[derive(Default)]
struct Listing {
    tools: Vec<Tool>,
    index: String,
    bytes: usize,
}

struct Entry<'a> {
    server: &'a Server,
    listing: Result<Listing, Error>,
}

/// Uses declaration order. No discovery occurs on construction or prompt rendering.
pub struct Catalog<'a> {
    entries: Vec<Entry<'a>>,
}

impl<'a> Catalog<'a> {
    pub fn new(servers: &'a [Server]) -> Self {
        Self {
            entries: servers
                .iter()
                .map(|server| Entry {
                    server,
                    listing: Err(Error::NotListed),
                })
                .collect(),
        }
    }

    fn position(&self, id: &str) -> Result<usize, Error> {
        let i = self
            .entries
            .iter()
            .position(|e| e.server.id == id)
            .ok_or(Error::UnknownServer)?;
        if !self.entries[i].server.enabled {
            return Err(Error::DisabledServer);
        }
        Ok(i)
    }

    /// Discard a stale list (e.g. on notifications/tools/list_changed).
    pub fn invalidate(&mut self, id: &str) -> Result<(), Error> {
        let i = self.position(id)?;
        self.entries[i].listing = Err(Error::NotListed);
        Ok(())
    }

    /// Start with no cursor. Publish only complete lists; failure replaces even
    /// a previously successful listing. Bound aggregate retained wire bytes
    /// to one maximum message, and each refresh to 256 pages and 10,000 tools.
    pub fn refresh<B: AsRef<[u8]>>(
        &mut self,
        id: &str,
        page: impl FnMut(Option<&str>) -> Result<B, Error>,
    ) -> Result<(), Error> {
        self.invalidate(id)?;
        let budget = MAX_MESSAGE
            - self
                .entries
                .iter()
                .filter_map(|e| e.listing.as_ref().ok())
                .map(|l| l.bytes)
                .sum::<usize>();
        let i = self.position(id)?;
        let entry = &mut self.entries[i];
        entry.listing = Listing::load(entry.server, budget, page);
        entry.listing.as_ref().map(|_| ()).map_err(|e| *e)
    }

    /// Read only the current listing. Duplicate names resolve to the first tool.
    pub fn schema(&self, target: &str) -> Result<&Value, Error> {
        let (id, name) = split(target)?;
        let listing = self.entries[self.position(id)?]
            .listing
            .as_ref()
            .map_err(|e| *e)?;
        listing
            .tools
            .iter()
            .find(|t| t.name == name)
            .map(|t| &t.schema)
            .ok_or(Error::UnknownTool)
    }

    /// Like the client lookup: refresh once on a stale list or cached miss.
    pub fn schema_with<B: AsRef<[u8]>>(
        &mut self,
        target: &str,
        page: impl FnMut(Option<&str>) -> Result<B, Error>,
    ) -> Result<&Value, Error> {
        let (id, _) = split(target)?;
        if self.schema(target).is_err() {
            self.refresh(id, page)?;
        }
        self.schema(target)
    }

    pub fn prompt(&self, base: &str) -> String {
        let mut out = base.to_owned();
        let mut enabled = self.entries.iter().filter(|e| e.server.enabled).peekable();
        if enabled.peek().is_none() {
            return out;
        }
        out.push_str("\n<mcp_tools>\n");
        for entry in enabled {
            match &entry.listing {
                Ok(list) => out.push_str(&list.index),
                Err(error) => writeln!(out, "{}: failed: {error}", entry.server.id).unwrap(),
            }
        }
        out.push_str("</mcp_tools>\n");
        out
    }
}

impl Listing {
    fn load<B: AsRef<[u8]>>(
        server: &Server,
        budget: usize,
        mut page: impl FnMut(Option<&str>) -> Result<B, Error>,
    ) -> Result<Self, Error> {
        let mut list = Self::default();
        let mut count = 0;
        let mut visible = 0;
        let mut cursors = HashSet::new();
        let mut cursor = None;
        for _ in 0..MAX_PAGES {
            let reply = page(cursor.as_deref())?;
            let bytes = reply.as_ref();
            if bytes.len() > budget - list.bytes {
                return Err(Error::LimitExceeded);
            }
            list.bytes += bytes.len();
            let reply: Value = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
            let result = checked(&reply)?;
            let tools = result["tools"].as_array().ok_or(Error::InvalidToolList)?;
            count += tools.len();
            if count > super::ENTRY_LIMIT {
                return Err(Error::LimitExceeded);
            }
            for tool in tools {
                if tool["name"].as_str().is_none_or(str::is_empty)
                    || !tool["inputSchema"].is_object()
                {
                    return Err(Error::InvalidToolList);
                }
            }
            let order: WireOrder =
                serde_json::from_slice(bytes).map_err(|_| Error::InvalidToolList)?;
            for (tool, order) in tools.iter().zip(order.result.tools) {
                let schema = &tool["inputSchema"];
                if server.url.is_some() && !valid_headers(schema, true, &mut HashSet::new()) {
                    continue;
                }
                let name = tool["name"].as_str().unwrap();
                // Never advertise a truncated name that could select another tool.
                if visible < MAX_VISIBLE && name.len() <= MAX_VISIBLE_NAME {
                    visible += 1;
                    let desc = tool["description"].as_str().unwrap_or_default();
                    let sig = signature(schema, order.input_schema.properties);
                    writeln!(
                        list.index,
                        "{}.{}({sig}) — {}",
                        server.id,
                        compact(name, MAX_VISIBLE_NAME),
                        description(desc)
                    )
                    .unwrap();
                }
                list.tools.push(Tool {
                    name: name.to_owned(),
                    schema: schema.clone(),
                });
            }
            cursor = result["nextCursor"].as_str().map(str::to_owned);
            let Some(next) = &cursor else {
                if list.tools.len() > visible {
                    writeln!(list.index, "{}: {} tools omitted; use tools.mcp_schema(\"server.tool\") for full schemas.", server.id, list.tools.len()-visible).unwrap();
                }
                return Ok(list);
            };
            if !cursors.insert(next.clone()) {
                return Err(Error::RepeatedCursor);
            }
        }
        Err(Error::LimitExceeded)
    }
}

// HTTP declarations omit schemas with ambiguous or unreachable annotations.
// This validates metadata only; it never builds request headers.
fn valid_headers(v: &Value, reachable: bool, seen: &mut HashSet<String>) -> bool {
    if let Some(items) = v.as_array() {
        return items.iter().all(|item| valid_headers(item, false, seen));
    }
    let Some(obj) = v.as_object() else {
        return true;
    };
    if !v["x-mcp-header"].is_null() {
        let Some(name) = v["x-mcp-header"].as_str() else {
            return false;
        };
        if !reachable
            || name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
            || !matches!(v["type"].as_str(), Some("string" | "integer" | "boolean"))
            || !seen.insert(name.to_ascii_lowercase())
        {
            return false;
        }
    }
    obj.iter().all(|(key, value)| {
        if key == "properties"
            && let Some(props) = value.as_object()
        {
            return props.values().all(|p| valid_headers(p, reachable, seen));
        }
        valid_headers(value, false, seen)
    })
}

// serde_json::Value sorts object keys in this build. Read just the property
// names in wire order for signatures, without changing global JSON behavior.
#[derive(Deserialize)]
struct WireOrder {
    result: ListOrder,
}
#[derive(Deserialize)]
struct ListOrder {
    tools: Vec<ToolOrder>,
}
#[derive(Deserialize)]
struct ToolOrder {
    #[serde(rename = "inputSchema")]
    input_schema: SchemaOrder,
}
#[derive(Deserialize)]
struct SchemaOrder {
    #[serde(default)]
    properties: Properties,
}
#[derive(Default, Deserialize)]
#[serde(untagged)]
enum Properties {
    Keys(#[serde(deserialize_with = "keys")] Vec<String>),
    Other(IgnoredAny),
    #[default]
    Missing,
}

fn keys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    struct Keys;
    impl<'de> Visitor<'de> for Keys {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("properties object")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut keys = Vec::new();
            while let Some((key, _)) = map.next_entry::<String, IgnoredAny>()? {
                keys.push(key);
            }
            Ok(keys)
        }
    }
    d.deserialize_map(Keys)
}

fn compact(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max)].replace(|c: char| c.is_ascii_control(), " ")
}

fn description(text: &str) -> String {
    for (i, c) in text.bytes().enumerate() {
        if b".!?".contains(&c)
            && text
                .as_bytes()
                .get(i + 1)
                .is_none_or(|b| b.is_ascii_whitespace() || *b == 11)
        {
            return compact(&text[..=i], 120);
        }
    }
    compact(text, 120)
}

fn kind(schema: &Value) -> String {
    if let Some(values) = schema["enum"].as_array()
        && (1..=8).contains(&values.len())
        && schema["enum"].to_string().len() <= 120
    {
        return values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("|");
    }
    match schema["type"].as_str() {
        Some("object") => "{…}".into(),
        Some("array") => format!("{}[]", kind(&schema["items"])),
        Some(t @ ("string" | "boolean" | "number" | "null")) => t.into(),
        Some("integer") => "number".into(),
        _ => "unknown".into(),
    }
}

fn signature(schema: &Value, properties: Properties) -> String {
    let mut out = String::new();
    let Properties::Keys(keys) = properties else {
        return out;
    };
    for key in keys {
        if !out.is_empty() {
            out.push_str(", ");
        }
        let required = schema["required"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == &key));
        let optional = if required { "" } else { "?" };
        write!(
            out,
            "{}{optional}: {}",
            compact(&key, 40),
            kind(&schema["properties"][&key])
        )
        .unwrap();
        if out.len() >= 200 {
            out.push_str(", …");
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn docs() -> Server {
        Server {
            id: "docs".into(),
            command: Some("fixture".into()),
            enabled: true,
            ..Server::default()
        }
    }

    const FIRST: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","tools":[
        {"name":"search.all","description":"Look\nup docs! More detail.","inputSchema":{"type":"object","properties":{
          "q":{"type":"string"},"limit":{"type":"integer"},"state":{"enum":["open","closed"]},
          "filter":{"type":"object"},"tags":{"type":"array","items":{"type":"boolean"}}
        },"required":["q"]}}
    ],"nextCursor":"page2","ttlMs":0,"cacheScope":"private"}}"#;
    const LAST: &str = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[
        {"name":"second","inputSchema":{}},{"name":"search.all","inputSchema":{"title":"duplicate"}}
    ]}}"#;

    #[test]
    fn first_dot_and_disabled_context() {
        assert_eq!(split("docs.search.all"), Ok(("docs", "search.all")));
        for bad in ["", ".", ".search", "docs.", "docs"] {
            assert_eq!(split(bad), Err(Error::InvalidToolName));
        }
        let base = "prefix\r\n🧭\0";
        let servers = [Server {
            enabled: false,
            ..docs()
        }];
        let mut catalog = Catalog::new(&servers);
        assert_eq!(Catalog::new(&[]).prompt(base), base);
        assert_eq!(catalog.prompt(base), base);
        assert_eq!(catalog.schema("other.x"), Err(Error::UnknownServer));
        assert_eq!(
            catalog.schema_with::<&str>("docs.x", |_| panic!()),
            Err(Error::DisabledServer)
        );
        assert_eq!(catalog.prompt(base), base);
    }

    #[test]
    fn pages_keep_wire_order_and_first_duplicate_schema() {
        let servers = [docs()];
        let mut catalog = Catalog::new(&servers);
        catalog
            .refresh("docs", |cursor| {
                Ok(match cursor {
                    None => FIRST,
                    Some("page2") => LAST,
                    _ => panic!(),
                })
            })
            .unwrap();
        assert_eq!(
            catalog.schema("docs.search.all").unwrap()["required"],
            json!(["q"])
        );
        assert_eq!(catalog.schema("docs.second").unwrap(), &json!({}));
        assert_eq!(
            catalog.prompt("base"),
            concat!(
                "base\n<mcp_tools>\n",
                "docs.search.all(q: string, limit?: number, state?: \"open\"|\"closed\", filter?: {…}, tags?: boolean[]) — Look up docs!\n",
                "docs.second() — \n",
                "docs.search.all() — \n",
                "</mcp_tools>\n"
            )
        );
    }

    #[test]
    fn protocol_errors_are_not_tool_errors() {
        for bad in [
            json!(null),
            json!([]),
            json!({}),
            json!({"result":[]}),
            json!({"result":"ok"}),
        ] {
            assert_eq!(checked(&bad), Err(Error::InvalidResponse));
        }
        for error in [json!(false), json!({"code":-32000,"message":"fixture"})] {
            assert_eq!(
                call_result(&json!({"error":error,"result":{}})),
                Err(Error::ServerError)
            );
        }
        let pending = json!({"result":{"resultType":"input_required"}});
        assert!(checked(&pending).is_ok());
        assert_eq!(call_result(&pending), Err(Error::UnsupportedServerInput));
        for failure in [true, false] {
            let value = json!({"error":null,"result":{"isError":failure,"content":[{"type":"text","text":"X".repeat(25000)}],"structuredContent":{"echo":"fixture"}}});
            assert_eq!(call_result(&value), Ok(&value["result"]));
        }
    }

    #[test]
    fn cached_hit_miss_and_list_changed() {
        let servers = [docs()];
        let mut catalog = Catalog::new(&servers);
        catalog.schema_with("docs.second", |_| Ok(LAST)).unwrap();
        catalog
            .schema_with::<&str>("docs.second", |_| panic!())
            .unwrap();
        let added = r#"{"result":{"tools":[{"name":"added","inputSchema":{}}]}}"#;
        catalog.schema_with("docs.added", |_| Ok(added)).unwrap();
        assert_eq!(catalog.schema("docs.second"), Err(Error::UnknownTool));
        catalog.invalidate("docs").unwrap();
        assert_eq!(catalog.schema("docs.added"), Err(Error::NotListed));
        let mut calls = 0;
        assert_eq!(
            catalog.schema_with("docs.missing", |_| {
                calls += 1;
                Ok(LAST)
            }),
            Err(Error::UnknownTool)
        );
        assert_eq!(calls, 1);
        assert!(catalog.schema("docs.second").is_ok());
    }

    #[test]
    fn cycles_and_failed_refresh_never_publish_partial_or_stale_tools() {
        let servers = [docs()];
        let mut catalog = Catalog::new(&servers);
        catalog.refresh("docs", |_| Ok(LAST)).unwrap();
        let mut replies = [
            FIRST,
            r#"{"result":{"tools":[],"nextCursor":"third"}}"#,
            FIRST,
        ]
        .into_iter();
        assert_eq!(
            catalog.refresh("docs", |_| Ok(replies.next().unwrap())),
            Err(Error::RepeatedCursor)
        );
        assert_eq!(catalog.schema("docs.second"), Err(Error::RepeatedCursor));
        assert_eq!(
            catalog.prompt(""),
            "\n<mcp_tools>\ndocs: failed: RepeatedCursor\n</mcp_tools>\n"
        );
        for (bad, err) in [
            ("{", Error::InvalidResponse),
            (r#"{"error":{"code":1}}"#, Error::ServerError),
            (r#"{"result":{}}"#, Error::InvalidToolList),
            (r#"{"result":{"tools":{}}}"#, Error::InvalidToolList),
            (r#"{"result":{"tools":[null]}}"#, Error::InvalidToolList),
            (
                r#"{"result":{"tools":[{"name":"","inputSchema":{}}]}}"#,
                Error::InvalidToolList,
            ),
            (
                r#"{"result":{"tools":[{"name":"x","inputSchema":[]}]}}"#,
                Error::InvalidToolList,
            ),
        ] {
            assert_eq!(
                catalog.refresh("docs", |c| Ok(if c.is_none() { FIRST } else { bad })),
                Err(err)
            );
            assert_eq!(catalog.schema("docs.search.all"), Err(err));
        }
    }

    #[test]
    fn http_filters_bad_annotations_only() {
        let servers = [
            Server {
                id: "web".into(),
                url: Some("https://example.invalid".into()),
                enabled: true,
                ..Server::default()
            },
            docs(),
        ];
        let mut catalog = Catalog::new(&servers);
        let page = r#"{"result":{"nextCursor":false,"tools":[
            {"name":"echo","inputSchema":{"properties":{"text":{"type":"string","x-mcp-header":"Text"}}}},
            {"name":"dupe","inputSchema":{"properties":{"a":{"type":"string","x-mcp-header":"A"},"b":{"type":"integer","x-mcp-header":"a"}}}},
            {"name":"nested","inputSchema":{"items":{"type":"boolean","x-mcp-header":"Flag"}}}
        ]}}"#;
        for id in ["docs", "web"] {
            catalog.refresh(id, |_| Ok(page)).unwrap();
        }
        assert!(catalog.schema("web.echo").is_ok());
        for name in ["dupe", "nested"] {
            assert!(catalog.schema(&format!("docs.{name}")).is_ok());
            assert_eq!(
                catalog.schema(&format!("web.{name}")),
                Err(Error::UnknownTool)
            );
        }
        assert!(
            catalog
                .prompt("")
                .starts_with("\n<mcp_tools>\nweb.echo(text?: string) — \ndocs.echo")
        );
    }

    #[test]
    fn compact_index_caps_do_not_truncate_lookup() {
        let servers = [docs()];
        let mut catalog = Catalog::new(&servers);
        let prefix = "x".repeat(119);
        let tools = (0..43).map(|i| json!({"name":format!("{prefix}{i}"),"description":format!("{prefix}界"),"inputSchema":{"properties":{"a\t":{"type":"array","items":{}}}}})).collect::<Vec<_>>();
        let reply = json!({"result":{"tools":tools}}).to_string();
        catalog.refresh("docs", |_| Ok(&reply)).unwrap();
        let prompt = catalog.prompt("");
        assert_eq!(
            prompt
                .matches(&format!("(a ?: unknown[]) — {prefix}\n"))
                .count(),
            40
        );
        assert!(prompt.contains(
            "docs: 3 tools omitted; use tools.mcp_schema(\"server.tool\") for full schemas."
        ));
        assert!(!prompt.contains(&format!("{prefix}42")));
        assert!(catalog.schema(&format!("docs.{prefix}42")).is_ok());
        assert_eq!(
            kind(&json!({"type":"null","enum":[1,2,3,4,5,6,7,8,9]})),
            "null"
        );
    }

    #[test]
    fn long_names_are_lookup_only_not_truncated_aliases() {
        let servers = [docs()];
        let mut catalog = Catalog::new(&servers);
        let name = "x".repeat(MAX_VISIBLE_NAME + 1);
        let page = json!({"result":{"tools":[
            {"name":name,"inputSchema":{}}, {"name":"visible","inputSchema":{}}
        ]}})
        .to_string();
        catalog.refresh("docs", |_| Ok(&page)).unwrap();
        let prompt = catalog.prompt("");
        assert!(prompt.contains("docs.visible()"));
        assert!(!prompt.contains("docs.x"));
        assert!(catalog.schema(&format!("docs.{name}")).is_ok());
    }

    #[test]
    fn unique_cursors_and_input_sizes_are_bounded() {
        let servers = [docs()];
        let mut catalog = Catalog::new(&servers);
        let mut n = 0;
        assert_eq!(
            catalog.refresh("docs", |_| {
                n += 1;
                Ok(json!({"result":{"tools":[],"nextCursor":n.to_string()}}).to_string())
            }),
            Err(Error::LimitExceeded)
        );
        assert_eq!(n, MAX_PAGES);
        assert_eq!(
            Listing::load(&servers[0], FIRST.len(), |c| Ok(if c.is_none() {
                FIRST
            } else {
                LAST
            }))
            .err(),
            Some(Error::LimitExceeded)
        );
        let huge =
            json!({"result":{"tools":vec![Value::Null;super::super::ENTRY_LIMIT+1]}}).to_string();
        assert_eq!(
            catalog.refresh("docs", |_| Ok(&huge)),
            Err(Error::LimitExceeded)
        );
    }
}
