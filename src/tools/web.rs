//! Single-origin HTTP/1 GET. Session workers use a fixed, explicitly granted
//! endpoint; no provider authentication, cookie store or proxy is inherited.
use super::html;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use http::{Request, header};
use http_body_util::{BodyExt, Empty};
use hyper::{body::Body, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{Instant, sleep},
};
use url::{Origin, Position, Url};

const MAX_BODY: usize = 5 * 1024 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_URL: usize = 8192;
const ACCEPT: &str = "text/markdown, text/plain;q=0.9, text/html;q=0.8, */*;q=0.5";

#[derive(Deserialize)]
pub struct Options {
    pub url: String,
    #[serde(default)]
    pub raw: bool,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
}

fn default_timeout() -> u64 {
    30_000
}

#[derive(Debug, Serialize)]
pub struct Page {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub text: String,
    pub truncated: bool,
}

/// A single authority granted by the process owner, independent of model
/// input, provider configuration and recorded Session data.
#[derive(Clone)]
pub struct FetchOrigin {
    origin: Origin,
    endpoint: http::Uri,
}

impl FetchOrigin {
    pub fn parse(value: &str) -> Result<Self> {
        let invalid = || {
            anyhow::anyhow!(
                "NIB_FETCH_ORIGIN requires a bare HTTPS origin (HTTP only for loopback IPs)"
            )
        };
        let url = Url::parse(value).map_err(|_| invalid())?;
        let origin = url.origin();
        let local = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        // Reject paths (including normalized-away ones), userinfo, fragments
        // and query strings instead of broadening a narrower-looking grant.
        ensure!(
            value.len() <= MAX_URL
                && (url.scheme() == "https" || (url.scheme() == "http" && local))
                && value.strip_suffix('/').unwrap_or(value) == origin.ascii_serialization(),
            invalid()
        );
        Ok(Self {
            endpoint: url.as_str().parse().map_err(|_| invalid())?,
            origin,
        })
    }

    pub fn name(&self) -> String {
        self.origin.ascii_serialization()
    }

    /// Called only from a scheduler worker. Each hop connects to the fixed
    /// authorized endpoint, never to an address supplied by the Run.
    pub fn get(&self, options: Options, cancel: &AtomicBool) -> Result<Page> {
        use hyper_rustls::HttpsConnectorBuilder;
        use tower_service::Service;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut connector = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        runtime.block_on(fetch(
            &self.origin,
            || {
                let connection = connector.call(self.endpoint.clone());
                async move { connection.await.map(TokioIo::new).map_err(io::Error::other) }
            },
            options,
            cancel,
        ))
    }
}

/// The trusted caller supplies an independently authorized origin and a fresh
/// stream to that fixed origin per hop (including verified TLS for HTTPS).
/// The connector must be async and cancellation-safe. Requires a Tokio timer.
pub async fn fetch<S, F>(
    origin: &Origin,
    mut connect: impl FnMut() -> F,
    options: Options,
    cancel: &AtomicBool,
) -> Result<Page>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = io::Result<S>>,
{
    let start = Instant::now();
    let timeout = Duration::from_millis(options.timeout_ms);
    let check = || {
        ensure!(!cancel.load(Ordering::Acquire), "canceled");
        ensure!(
            start.elapsed() < timeout,
            "timed out after {} ms",
            options.timeout_ms
        );
        Ok::<_, anyhow::Error>(())
    };
    check()?;
    ensure!(
        options.url.starts_with("http://") || options.url.starts_with("https://"),
        "UnsupportedUrlScheme"
    );
    ensure!(options.url.len() <= MAX_URL, "URL too long");
    let mut url = Url::parse(&options.url)?;
    for redirects in 0..=MAX_REDIRECTS {
        check()?;
        url.set_fragment(None);
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.origin() == *origin
                && url.username().is_empty()
                && url.password().is_none(),
            "unauthorized fetch origin"
        );
        ensure!(url.as_str().len() <= MAX_URL, "URL too long");
        let request = Request::get(&url[Position::BeforePath..])
            .header(
                header::HOST,
                &url[Position::BeforeHost..Position::AfterPort],
            )
            .header(header::ACCEPT, ACCEPT)
            .header(header::USER_AGENT, "Mozilla/5.0 (compatible; nib)")
            .header(header::ACCEPT_ENCODING, "identity")
            .body(Empty::<Bytes>::new())?;
        let hop = tokio::select! {
            biased;
            err = async {
                loop {
                    check()?;
                    sleep(Duration::from_millis(50).min(timeout.saturating_sub(start.elapsed()))).await;
                }
            } => return err,
            result = async { exchange(connect().await?, request).await } => result?,
        };
        match hop {
            Hop::Redirect(location) => {
                ensure!(redirects < MAX_REDIRECTS, "too many redirects");
                url = url.join(&location)?;
            }
            Hop::Body {
                status,
                content_type,
                body,
            } => {
                check()?;
                let html::Markdown { text, truncated } =
                    render(body, &content_type, &url, options.raw)?;
                check()?;
                return Ok(Page {
                    url: url.into(),
                    status,
                    content_type,
                    text,
                    truncated,
                });
            }
        }
    }
    unreachable!()
}

enum Hop {
    Redirect(String),
    Body {
        status: u16,
        content_type: String,
        body: Vec<u8>,
    },
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    request: Request<Empty<Bytes>>,
) -> Result<Hop> {
    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(stream))
        .await?;
    let read = async {
        let response = sender.send_request(request).await?;
        let status = response.status().as_u16();
        let headers = response.headers();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = headers
                .get(header::LOCATION)
                .context("missing redirect location")?
                .to_str()?;
            ensure!(location.len() <= MAX_URL, "redirect too long");
            return Ok(Hop::Redirect(location.to_owned()));
        }
        for encoding in headers.get_all(header::CONTENT_ENCODING) {
            ensure!(
                encoding.as_bytes().eq_ignore_ascii_case(b"identity"),
                "unsupported content encoding"
            );
        }
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str())
            .transpose()?
            .unwrap_or_default()
            .to_owned();
        let mut incoming = response.into_body();
        // Reject a known oversized body even if the peer stalls after headers.
        // Chunked and close-delimited bodies still need the per-frame check.
        let minimum = incoming.size_hint().lower();
        ensure!(minimum <= MAX_BODY as u64, "response exceeds 5 MB");
        let mut body = Vec::with_capacity(minimum as usize);
        while let Some(frame) = incoming.frame().await {
            if let Ok(data) = frame?.into_data() {
                ensure!(data.len() <= MAX_BODY - body.len(), "response exceeds 5 MB");
                body.extend_from_slice(&data);
            }
        }
        Ok(Hop::Body {
            status,
            content_type,
            body,
        })
    };
    // Drive the connection inline: dropping this future also drops the stream.
    tokio::pin!(read);
    tokio::select! {
        result = &mut read => result,
        closed = connection => { closed?; read.await }
    }
}

fn render(body: Vec<u8>, content_type: &str, url: &Url, raw: bool) -> Result<html::Markdown> {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let binary =
        || anyhow::anyhow!("binary content ({content_type}); download it with bash if needed");
    let html = matches!(media.as_str(), "text/html" | "application/xhtml+xml")
        || (media.is_empty()
            && body
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .and_then(|start| body[start..].get(..b"<!doctype html".len()))
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"<!doctype html")));
    if html && !raw {
        return html::to_markdown(&body, url).map_err(|err| match err {
            html::RenderError::BinaryContent => binary(),
            html::RenderError::ResponseTooLarge => anyhow::anyhow!("response exceeds 5 MB"),
        });
    }
    ensure!(!body[..body.len().min(4096)].contains(&0), binary());
    let mut text = String::from_utf8(body).map_err(|_| binary())?;
    let truncated = text.len() > MAX_TEXT;
    if truncated {
        if matches!(
            media.as_str(),
            "application/json" | "application/x-json" | "text/json" | "text/x-json"
        ) || media.ends_with("+json")
        {
            bail!("JSON response text truncated at 1 MiB; request a smaller page or paginate");
        }
        text.truncate(text.floor_char_boundary(MAX_TEXT));
    }
    Ok(html::Markdown { text, truncated })
}

#[cfg(test)]
mod tests;
