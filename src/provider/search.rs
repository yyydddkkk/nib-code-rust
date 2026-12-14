//! A Session grant captures only the parent's resolved destination and current
//! request credentials. Search never resolves a provider or refreshes a login.
use super::{ChatCompletions, Protocol};
use anyhow::{Result, bail, ensure};
use bytes::Bytes;
use http::{Request, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Body;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use nib::tools::search::web::{self, MAX_RESPONSE_BYTES, PrepareError, SearchCapability};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

struct Search {
    provider: String,
    base: Option<String>,
    key: Option<String>,
    account: Option<String>,
}

pub(super) fn capability(p: &ChatCompletions) -> Arc<dyn SearchCapability> {
    let suffix = match p.wire.protocol {
        Protocol::ChatCompletions => "/chat/completions",
        Protocol::Responses if p.wire.provider == "codex" => "/codex/responses",
        Protocol::Responses => "/responses",
        Protocol::AnthropicMessages => "/v1/messages",
    };
    let (key, account) = p.request_credentials();
    Arc::new(Search {
        provider: p.wire.provider.clone(),
        base: p.endpoint.strip_suffix(suffix).map(str::to_owned),
        key: key.filter(|s| !s.is_empty()),
        account: account.filter(|s| !s.is_empty()),
    })
}

fn failure(message: &str) -> Value {
    json!({"ok":false, "error":message})
}

impl SearchCapability for Search {
    fn search(&self, args: Value, cancel: &AtomicBool) -> Result<Value> {
        ensure!(!cancel.load(Ordering::Acquire), "canceled");
        let request = match web::prepare(Some(&self.provider), &args) {
            Ok(request) => request,
            Err(PrepareError::Arguments(e)) => bail!(e),
            Err(PrepareError::Unavailable(value)) => return Ok(value),
        };
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return Ok(failure("search request failed"));
        };
        let result = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = async {
                    while !cancel.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                } => Err(anyhow::anyhow!("canceled")),
                _ = tokio::time::sleep(Duration::from_secs(60)) => Ok(failure("timed out after 60000 ms")),
                // Never expose transport errors (which can contain URLs or headers).
                result = self.post(request) => Ok(result.unwrap_or_else(|_| failure("search request failed"))),
            }
        });
        // Don't wait for a blocking DNS lookup after cancellation.
        runtime.shutdown_background();
        ensure!(!cancel.load(Ordering::Acquire), "canceled");
        result
    }
}

impl Search {
    fn request(&self, search: &web::Request) -> Result<Request<Full<Bytes>>> {
        let base = self
            .base
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("invalid search endpoint"))?;
        let events = matches!(self.provider.as_str(), "openai" | "codex");
        let mut req = Request::post(format!("{base}{}", search.path))
            .header(
                header::ACCEPT,
                if events {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .header(header::CONTENT_TYPE, "application/json");
        if self.provider == "anthropic" {
            req = req.header("anthropic-version", "2023-06-01");
        }
        if let Some(key) = &self.key {
            let (name, mut value) = if self.provider == "anthropic" {
                ("x-api-key", header::HeaderValue::from_str(key)?)
            } else {
                (
                    "authorization",
                    header::HeaderValue::from_str(&format!("Bearer {key}"))?,
                )
            };
            value.set_sensitive(true);
            req = req.header(name, value);
        }
        if self.provider == "codex" {
            let mut account = header::HeaderValue::from_str(self.account.as_deref().unwrap_or(""))?;
            account.set_sensitive(true);
            req = req
                .header("chatgpt-account-id", account)
                .header("openai-beta", "responses=experimental")
                .header("originator", "nib");
        }
        Ok(req.body(Full::new(Bytes::from(serde_json::to_vec(&search.body)?)))?)
    }

    fn diagnostic(&self, text: &str) -> String {
        // Keep enough lookahead to redact a secret crossing the clipping boundary.
        let secrets = [&self.key, &self.account].into_iter().flatten();
        let limit = 320 + secrets.clone().map(String::len).max().unwrap_or(0);
        let mut text = text[..text.floor_char_boundary(limit)].to_owned();
        for secret in secrets {
            text = text.replace(secret, "[redacted]");
        }
        text.truncate(text.floor_char_boundary(320));
        text.retain(|c| !c.is_control());
        text
    }

    async fn post(&self, search: web::Request) -> Result<Value> {
        // Direct one-shot HTTP/1. No ambient proxies, redirects or model retries.
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new()).build(connector);
        let response = client.request(self.request(&search)?).await?;
        let status = response.status().as_u16();
        let mut body = response.into_body();
        if body.size_hint().lower() > MAX_RESPONSE_BYTES as u64 {
            return Ok(failure("ResponseTooLarge"));
        }
        let mut stream = search.responses_stream(status);
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame?.into_data() else {
                continue;
            };
            if let Some(stream) = &mut stream {
                if !stream.feed(&data) {
                    break;
                }
            } else {
                if data.len() > MAX_RESPONSE_BYTES - bytes.len() {
                    return Ok(failure("ResponseTooLarge"));
                }
                bytes.extend_from_slice(&data);
            }
        }
        let mut value = if let Some(stream) = stream {
            stream.finish()
        } else if !(200..300).contains(&status) {
            // Remove reflected credentials before normalize clips the HTTP detail.
            let detail = self.diagnostic(&String::from_utf8_lossy(&bytes));
            search.normalize(status, detail.as_bytes())
        } else {
            search.normalize(status, &bytes)
        };
        if let Some(Value::String(error)) = value.get_mut("error") {
            *error = self.diagnostic(error);
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn cancel_interrupts_stalled_search_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let search = Search {
            provider: "openai".into(),
            base: Some(format!("http://{}", listener.local_addr().unwrap())),
            key: None,
            account: None,
        };
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let worker = scope.spawn(|| search.search(json!({"query":"zig"}), &cancel));
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut buf = [0; 4096];
            assert_ne!(socket.read(&mut buf).unwrap(), 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 999\r\n\r\ndata: ")
                .unwrap();
            cancel.store(true, Ordering::Release);
            // The worker must close the connection without waiting for EOF.
            while socket.read(&mut buf).unwrap() != 0 {}
            assert_eq!(worker.join().unwrap().unwrap_err().to_string(), "canceled");
        });
    }
}
