use super::{
    Client, Error, Request, Response, Server,
    client::Cache,
    http::{Connector, Endpoint},
    split,
};
use anyhow::{Context, Result, bail, ensure};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    io,
    net::IpAddr,
    sync::{
        Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tower_service::Service;

// One budget per operation, including negotiation, all pages and cache contention.
const PROMPT_BUDGET: Duration = Duration::from_secs(3);
const INVOKE_BUDGET: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(10);
type Exchange<'a> = dyn FnMut(Request<'_>) -> Result<Response, Error> + 'a;

/// A single explicitly granted endpoint. Neither the snapshot alone nor a
/// tool argument can grant network access or select a different destination.
pub struct SessionMcp {
    server: Server,
    endpoint: Endpoint,
    connector: HttpsConnector<HttpConnector>,
    cache: Mutex<Cache>,
}

impl SessionMcp {
    pub fn new(servers: &[Server], allowed_url: &str) -> Result<Option<Self>> {
        if allowed_url.is_empty() {
            return Ok(None);
        }
        let mut matches = servers
            .iter()
            .filter(|s| s.enabled && s.url.as_deref() == Some(allowed_url));
        let Some(server) = matches.next() else {
            return Ok(None);
        };
        ensure!(matches.next().is_none(), "Ambiguous MCP HTTP grant");
        // Plugin ids are namespaced as package__server. Never infer permission
        // to use a plugin or to expand environment bindings from a URL grant.
        ensure!(
            super::super::bare_name(&server.id)
                && !server.id.contains("__")
                && server.header_env.is_none()
                && servers.iter().filter(|s| s.id == server.id).count() == 1,
            "Expected a standalone MCP HTTP server without environment bindings"
        );
        server.validate()?;
        let endpoint = Endpoint::new(&server.id, allowed_url)?;
        let uri = &endpoint.uri;
        if uri.scheme_str() == Some("http") {
            // Check the literal authority, before URL normalization can turn
            // shortened, integer or hex spellings into loopback addresses.
            let host = uri.host().unwrap();
            let ip = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            ensure!(
                ip.parse::<IpAddr>().is_ok_and(|addr| addr.is_loopback()),
                "MCP HTTP requires HTTPS or a literal loopback IP"
            );
        }
        Ok(Some(Self {
            server: server.clone(),
            endpoint,
            connector: HttpsConnectorBuilder::new()
                .with_webpki_roots()
                .https_or_http()
                .enable_http1()
                .build(),
            cache: Mutex::new(Cache::new(server)),
        }))
    }

    pub fn prompt(&self, base: &str) -> String {
        self.with_client(&AtomicBool::new(false), PROMPT_BUDGET, |client| {
            client.prompt(base)
        })
        .unwrap_or_else(|_| base.to_owned())
    }

    pub fn invoke(&self, name: &str, args: Value, cancel: &AtomicBool) -> Result<Value> {
        self.invoke_with_images(name, args, cancel, |_| "[image omitted]")
    }

    /// Only the owning Run may attach pixels. Drop the client lock before
    /// decoding or writing any received image data to Session storage.
    pub(crate) fn invoke_with_images(
        &self,
        name: &str,
        args: Value,
        cancel: &AtomicBool,
        attach: impl FnMut(&Value) -> &'static str,
    ) -> Result<Value> {
        let (target, arguments) = match name {
            "mcp_schema" => (args.as_str(), None),
            "mcp" => {
                ensure!(args["arguments"].is_object(), "arguments must be an object");
                (args["tool"].as_str(), Some(&args["arguments"]))
            }
            _ => bail!("Unknown MCP operation"),
        };
        let target = target.context("expected a server.tool name")?;
        let (server, _) = split(target)?;
        let (result, message) = self.with_client(cancel, INVOKE_BUDGET, |client| {
            let result = match arguments {
                None => client.schema(target).cloned(),
                Some(args) => client.call(target, args),
            };
            (result, client.take_error_message(server))
        })?;
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Canceled.into());
        }
        match result {
            Ok(value) if arguments.is_some() => Ok(mapped(value, attach)),
            Ok(value) => Ok(value),
            Err(Error::Canceled) => Err(Error::Canceled.into()),
            Err(error) => {
                let detail = match (error, message) {
                    (Error::ServerError, Some(message)) => message,
                    _ => error.to_string(),
                };
                Ok(json!({"ok":false,"content":"","error":detail}))
            }
        }
    }

    fn with_client<T: Send>(
        &self,
        cancel: &AtomicBool,
        budget: Duration,
        run: impl FnOnce(&mut Client<'_, &mut Exchange<'_>>) -> T + Send,
    ) -> Result<T> {
        let deadline = Instant::now() + budget;
        let work = || {
            let mut cache = loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Error::Canceled.into());
                }
                if Instant::now() >= deadline {
                    return Err(Error::Timeout.into());
                }
                match self.cache.try_lock() {
                    Ok(cache) => break cache,
                    Err(TryLockError::WouldBlock) => std::thread::sleep(POLL),
                    Err(TryLockError::Poisoned(_)) => bail!("MCP client unavailable"),
                }
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let mut https = self.connector.clone();
            let mut exchange = |mut request: Request<'_>| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                request.timeout_ms = request.timeout_ms.min(remaining.as_millis() as u64);
                if request.timeout_ms == 0 {
                    return Err(Error::Timeout);
                }
                let connect = |uri| {
                    let connection = https.call(uri);
                    async move { connection.await.map(TokioIo::new).map_err(io::Error::other) }
                };
                let connector = if self.endpoint.uri.scheme_str() == Some("https") {
                    Connector::VerifiedTls(connect)
                } else {
                    Connector::Plain(connect)
                };
                runtime.block_on(self.endpoint.exchange(request, connector, async {
                    while !cancel.load(Ordering::Relaxed) {
                        tokio::time::sleep(POLL).await;
                    }
                }))
            };
            let result = cache.with(&self.server, &mut exchange as &mut Exchange<'_>, run);
            // A canceled DNS lookup must not make the caller wait for the OS resolver.
            runtime.shutdown_background();
            Ok(result)
        };
        // Session setup may run inside Tokio; never nest block_on.
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| {
                scope
                    .spawn(work)
                    .join()
                    .map_err(|_| anyhow::anyhow!("MCP worker failed"))?
            })
        } else {
            work()
        }
    }
}

fn mapped(result: Value, mut attach: impl FnMut(&Value) -> &'static str) -> Value {
    let mut content = String::new();
    for (i, item) in result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if i != 0 {
            content.push('\n');
        }
        match item["type"].as_str() {
            Some("text") => content.push_str(item["text"].as_str().unwrap_or_default()),
            Some("image") => content.push_str(attach(item)),
            Some("audio") => content.push_str("[audio omitted]"),
            Some("resource_link") => content.push_str(&format!(
                "[resource link: {}]",
                item["uri"].as_str().unwrap_or_default()
            )),
            Some("resource") => content.push_str(&format!(
                "[resource: {}]",
                item["resource"]["uri"].as_str().unwrap_or_default()
            )),
            _ => content.push_str("[unsupported content omitted]"),
        }
    }
    let ok = result["isError"] != true;
    let error = if ok {
        None
    } else if content.is_empty() {
        Some("MCP tool failed")
    } else {
        Some(content.as_str())
    };
    json!({"ok":ok,"content":content,"structured":result["structuredContent"],"error":error})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(url: &str) -> Server {
        Server {
            id: "docs".into(),
            url: Some(url.into()),
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn grants_are_literal_and_never_enable_other_transports() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<SessionMcp>();
        let url = "http://127.0.0.1:1234/mcp";
        for valid in [url, "http://[::1]/mcp", "https://example.invalid/mcp"] {
            assert!(SessionMcp::new(&[server(valid)], valid).unwrap().is_some());
        }
        for invalid in [
            "http://localhost/mcp",
            "http://127.1/mcp",
            "http://2130706433/mcp",
            "http://192.0.2.1/mcp",
            "http://[::2]/mcp",
            "https://user@example.invalid/",
            "http://@127.0.0.1/mcp",
            "https://example.invalid/mcp#fragment",
        ] {
            assert!(
                SessionMcp::new(&[server(invalid)], invalid).is_err(),
                "{invalid}"
            );
        }
        for grant in ["", "http://127.0.0.1:1234/mcp/"] {
            assert!(SessionMcp::new(&[server(url)], grant).unwrap().is_none());
        }
        let disabled = Server {
            enabled: false,
            ..server(url)
        };
        assert!(SessionMcp::new(&[disabled], url).unwrap().is_none());
        for bad in [
            Server {
                id: "plugin__docs".into(),
                ..server(url)
            },
            Server {
                header_env: Some("TOKEN".into()),
                ..server(url)
            },
            Server {
                env: vec!["TOKEN".into()],
                ..server(url)
            },
            Server {
                env_bindings: [("TOKEN".into(), "fixture".into())].into(),
                ..server(url)
            },
            Server {
                command: Some("fixture".into()),
                ..server(url)
            },
            Server {
                args: vec!["fixture".into()],
                ..server(url)
            },
        ] {
            assert!(SessionMcp::new(&[bad], url).is_err());
        }
        assert!(SessionMcp::new(&[server(url), server(url)], url).is_err());
    }

    #[test]
    fn tool_errors_remain_values_and_attachments_are_not_fetched() {
        let result = mapped(
            json!({"isError":true, "content":[
                {"type":"text","text":"bad"}, {"type":"image","data":"ignored"},
                {"type":"resource_link","uri":"https://example.invalid"}
            ]}),
            |_| "[image omitted]",
        );
        assert_eq!(result["ok"], false);
        assert_eq!(
            result["content"],
            "bad\n[image omitted]\n[resource link: https://example.invalid]"
        );
        assert_eq!(result["content"], result["error"]);
        assert!(result["structured"].is_null());
    }
}
