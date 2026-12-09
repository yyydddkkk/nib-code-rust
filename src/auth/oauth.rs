//! OAuth request/response contract. Only the known HTTPS identity issuer or
//! an explicitly configured numeric loopback mock is accepted.
use super::{Store, Tokens};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use url::Url;

pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const DEFAULT_ISSUER: &str = "https://auth.openai.com";
const SCOPE: &str = "openid profile email offline_access api.connectors.read api.connectors.invoke";

fn random() -> Result<String> {
    let mut raw = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut raw)
        .map_err(|_| anyhow::anyhow!("Random generation failed"))?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}
pub fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()).as_ref())
}
pub struct BrowserGrant {
    verifier: String,
    state: String,
    redirect: String,
}
impl BrowserGrant {
    pub fn new(port: u16) -> Result<Self> {
        Ok(Self {
            verifier: random()?,
            state: random()?,
            redirect: format!("http://127.0.0.1:{port}/auth/callback"),
        })
    }
    pub fn authorize_url(&self, issuer: &Issuer) -> String {
        let mut url = issuer.url("/oauth/authorize");
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", &self.redirect),
            ("scope", SCOPE),
            ("code_challenge", &challenge(&self.verifier)),
            ("code_challenge_method", "S256"),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("state", &self.state),
            ("originator", "nib"),
        ]);
        url.into()
    }
    pub fn callback(&self, target: &str) -> Result<String> {
        self.parse_callback(target)?.context("Sign-in denied")
    }
    // None represents an explicit denial with a valid state; malformed
    // callbacks are errors and must not terminate another pending login.
    fn parse_callback(&self, target: &str) -> Result<Option<String>> {
        ensure!(target.starts_with("/auth/callback?"), "Unrelated callback");
        let url = Url::parse(&format!("http://127.0.0.1{target}"))
            .map_err(|_| anyhow::anyhow!("Invalid callback"))?;
        let mut state = None;
        let mut code = None;
        let mut denied = false;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "state" => {
                    ensure!(state.is_none(), "Duplicate state");
                    state = Some(value.into_owned());
                }
                "code" => {
                    ensure!(code.is_none(), "Duplicate code");
                    code = Some(value.into_owned());
                }
                "error" => denied = true,
                _ => {}
            }
        }
        ensure!(
            state.as_deref() == Some(&self.state),
            "Invalid callback state"
        );
        if denied {
            return Ok(None);
        }
        code.filter(|code| !code.is_empty())
            .map(Some)
            .context("Missing callback code")
    }
    pub async fn exchange(&self, issuer: &Issuer, target: &str) -> Result<Tokens> {
        issuer
            .exchange(&self.callback(target)?, &self.redirect, &self.verifier)
            .await
    }
}

#[derive(Default, Deserialize)]
struct TokenReply {
    id_token: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
}
/// JWT payload is metadata only; not a local proof of identity.
pub fn claims(token: &str) -> Value {
    let mut parts = token.split('.');
    let decoded = parts
        .next()
        .and_then(|_| parts.next())
        .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok());
    if parts.next().is_none() || parts.next().is_some() {
        return Value::Null;
    }
    decoded
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}
pub fn plan_label(token: &str) -> String {
    let claims = claims(token);
    let Some(plan) = claims["https://api.openai.com/auth"]["chatgpt_plan_type"]
        .as_str()
        .filter(|plan| {
            !plan.is_empty()
                && plan.len() <= 32
                && plan
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
    else {
        return "ChatGPT".into();
    };
    let mut label = plan.to_owned();
    label[..1].make_ascii_uppercase();
    format!("ChatGPT {label}")
}
fn account(token: &str) -> Option<String> {
    claims(token)["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
fn valid_header(value: &str) -> bool {
    !value.is_empty() && !value.contains(['\r', '\n'])
}
impl TokenReply {
    fn complete(self, old: Option<&Tokens>) -> Result<Tokens> {
        let access_token = self
            .access_token
            .filter(|s| valid_header(s))
            .context("Invalid token response")?;
        let id_token = self
            .id_token
            .or_else(|| old.map(|t| t.id_token.clone()))
            .context("Invalid token response")?;
        let refresh_token = self
            .refresh_token
            .or_else(|| old.map(|t| t.refresh_token.clone()))
            .unwrap_or_default();
        let account_id = account(&id_token)
            .or_else(|| account(&access_token))
            .or_else(|| old.map(|t| t.account_id.clone()))
            .filter(|s| valid_header(s))
            .context("Missing account ID")?;
        Ok(Tokens {
            id_token,
            access_token,
            refresh_token,
            account_id,
        })
    }
}

pub struct Issuer(Url);
pub struct DeviceCode {
    pub verification_url: String,
    pub user_code: String,
    pub interval: Duration,
    device_auth_id: String,
}
#[derive(Deserialize)]
struct DeviceReply {
    device_auth_id: String,
    #[serde(alias = "usercode")]
    user_code: String,
    interval: Option<Value>,
}
#[derive(Deserialize)]
struct DeviceGrant {
    authorization_code: String,
    code_verifier: String,
}
impl Issuer {
    pub fn new(base: &str) -> Result<Self> {
        let url = Url::parse(base).map_err(|_| anyhow::anyhow!("Invalid OAuth issuer"))?;
        ensure!(
            ((url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]")))
                || (url.scheme() == "https"
                    && url.host_str() == Some("auth.openai.com")
                    && url.port_or_known_default() == Some(443)))
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "OAuth issuer must be the default HTTPS issuer or numeric loopback mock"
        );
        Ok(Self(url))
    }
    pub fn is_mock(&self) -> bool {
        self.0.scheme() == "http"
    }
    fn url(&self, path: &str) -> Url {
        self.0.join(path).expect("constant path")
    }
    async fn post(&self, path: &str, content_type: &str, body: String) -> Result<(u16, Vec<u8>)> {
        if self.0.scheme() == "https" {
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                let connector = hyper_rustls::HttpsConnectorBuilder::new()
                    .with_webpki_roots()
                    .https_only()
                    .enable_http1()
                    .build();
                let client = hyper_util::client::legacy::Client::builder(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .build(connector);
                let request = http::Request::post(self.url(path).as_str())
                    .header("content-type", content_type)
                    .header("accept", "application/json")
                    .body(Full::new(Bytes::from(body)))?;
                let response = client.request(request).await?;
                let status = response.status().as_u16();
                let data = http_body_util::Limited::new(response.into_body(), 1024 * 1024)
                    .collect()
                    .await
                    .map_err(|_| anyhow::anyhow!("Invalid OAuth response body"))?
                    .to_bytes()
                    .to_vec();
                Ok::<_, anyhow::Error>((status, data))
            })
            .await;
            return match result {
                Ok(Ok(reply)) => Ok(reply),
                _ => bail!("OAuth issuer request failed"),
            };
        }
        // Direct loopback connection: no ambient proxy, redirects or DNS.
        let ip = self.0.host_str().unwrap().trim_matches(['[', ']']);
        let addr: std::net::IpAddr = ip
            .parse()
            .map_err(|_| anyhow::anyhow!("Invalid mock issuer"))?;
        let port = self.0.port_or_known_default().unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let socket = tokio::net::TcpStream::connect((addr, port)).await?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(socket)).await?;
            let task = tokio::spawn(connection);
            let request = http::Request::post(path)
                .header("host", format!("{}:{port}", self.0.host_str().unwrap()))
                .header("content-type", content_type)
                .header("accept", "application/json")
                .body(Full::new(Bytes::from(body)))?;
            let response = sender.send_request(request).await?;
            let status = response.status().as_u16();
            let data = http_body_util::Limited::new(response.into_body(), 1024 * 1024)
                .collect()
                .await
                .map_err(|_| anyhow::anyhow!("Invalid mock response body"))?
                .to_bytes()
                .to_vec();
            task.abort();
            Ok::<_, anyhow::Error>((status, data))
        })
        .await;
        match result {
            Ok(Ok(reply)) => Ok(reply),
            _ => bail!("Mock issuer request failed"),
        }
    }
    async fn post_json(&self, path: &str, body: Value) -> Result<(u16, Vec<u8>)> {
        self.post(path, "application/json", body.to_string()).await
    }
    async fn exchange(&self, code: &str, redirect: &str, verifier: &str) -> Result<Tokens> {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect),
                ("client_id", CLIENT_ID),
                ("code_verifier", verifier),
            ])
            .finish();
        let (status, body) = self
            .post("/oauth/token", "application/x-www-form-urlencoded", form)
            .await?;
        ensure!((200..300).contains(&status), "Token exchange rejected");
        let reply: TokenReply =
            serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid token response"))?;
        reply.complete(None)
    }
    pub async fn refresh(&self, old: &Tokens) -> Result<Tokens> {
        let (status,body)=self.post_json("/oauth/token",json!({"grant_type":"refresh_token","client_id":CLIENT_ID,"refresh_token":old.refresh_token,"scope":"openid profile email"})).await?;
        ensure!((200..300).contains(&status), "Refresh rejected");
        let reply: TokenReply =
            serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid token response"))?;
        reply.complete(Some(old))
    }
    /// Resolve the current token from explicit, isolated homes and refresh it
    /// if a dated token is near expiry or the caller reports its rejection.
    /// An already-replaced token wins, and a refresh writes to its own store.
    pub async fn current_login(
        &self,
        nib_home: &Path,
        codex_home: &Path,
        rejected: Option<&str>,
        now: i64,
    ) -> Result<Tokens> {
        for (home, private) in [(nib_home, true), (codex_home, false)] {
            let path = home.join("auth.json");
            let Ok(store) = Store::load(&path) else {
                continue;
            };
            let Some(tokens) = store.tokens() else {
                continue;
            };
            if rejected.is_some_and(|r| r != tokens.access_token) {
                return Ok(tokens);
            }
            let claims = claims(&tokens.access_token);
            let exp = claims["exp"].as_i64().or_else(|| {
                claims["exp"]
                    .as_f64()
                    .filter(|value| {
                        value.is_finite() && *value >= i64::MIN as f64 && *value < i64::MAX as f64
                    })
                    .map(|value| value as i64)
            });
            let stale = exp.is_some_and(|exp| rejected.is_some() || exp.saturating_sub(now) < 60);
            if !stale || tokens.refresh_token.is_empty() {
                return Ok(tokens);
            }
            let fresh = self
                .refresh(&tokens)
                .await
                .context("Codex login expired and could not be refreshed; run nib login codex")?;
            let stamp = time::OffsetDateTime::from_unix_timestamp(now)?
                .format(&time::format_description::well_known::Rfc3339)?;
            // Merge into the latest file rather than discarding concurrent
            // unrelated changes or a replacement login.
            let mut store = Store::load(&path)?;
            if let Some(current) = store.tokens() {
                if current.access_token != tokens.access_token
                    || current.account_id != tokens.account_id
                    || current.refresh_token != tokens.refresh_token
                {
                    return Ok(current);
                }
            } else {
                bail!("Codex sign-in changed during refresh; run nib login codex");
            }
            store.set_tokens(&fresh, &stamp);
            store.save_with_mode(&path, private)?;
            return Ok(fresh);
        }
        bail!("Codex credentials unavailable; run nib login codex")
    }
    pub async fn request_device(&self) -> Result<DeviceCode> {
        let (status, body) = self
            .post_json(
                "/api/accounts/deviceauth/usercode",
                json!({"client_id":CLIENT_ID}),
            )
            .await?;
        ensure!((200..300).contains(&status), "Device code rejected");
        let reply: DeviceReply = serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("Invalid device code response"))?;
        let interval = reply
            .interval
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()))
            .unwrap_or(5)
            .clamp(1, 900);
        ensure!(
            !reply.user_code.is_empty() && !reply.device_auth_id.is_empty(),
            "Invalid device code response"
        );
        Ok(DeviceCode {
            verification_url: self.url("/codex/device").into(),
            user_code: reply.user_code,
            device_auth_id: reply.device_auth_id,
            interval: Duration::from_secs(interval),
        })
    }
    pub async fn poll_device(&self, device: &DeviceCode) -> Result<Option<Tokens>> {
        let (status, body) = self
            .post_json(
                "/api/accounts/deviceauth/token",
                json!({"device_auth_id":device.device_auth_id,"user_code":device.user_code}),
            )
            .await?;
        if matches!(status, 403 | 404) {
            return Ok(None);
        }
        ensure!((200..300).contains(&status), "Device code rejected");
        let grant: DeviceGrant =
            serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid device grant"))?;
        let redirect = self.url("/deviceauth/callback");
        Ok(Some(
            self.exchange(
                &grant.authorization_code,
                redirect.as_str(),
                &grant.code_verifier,
            )
            .await?,
        ))
    }
    /// Browser callback always binds loopback. The caller presents the URL.
    pub async fn browser_login(
        &self,
        port: u16,
        cancel: &AtomicBool,
        prompt: impl FnOnce(&str),
    ) -> Result<Tokens> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        let grant = BrowserGrant::new(listener.local_addr()?.port())?;
        prompt(&grant.authorize_url(self));
        let deadline = Instant::now() + Duration::from_secs(900);
        loop {
            ensure!(!cancel.load(Ordering::Acquire), "Sign-in canceled");
            ensure!(Instant::now() < deadline, "Sign-in timed out");
            let Ok(accepted) =
                tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
            else {
                continue;
            };
            let (mut socket, _) = accepted?;
            let request = tokio::time::timeout(Duration::from_secs(2), async {
                use tokio::io::AsyncReadExt;
                let mut reader = tokio::io::BufReader::new(&mut socket).take(8193);
                let mut first = String::new();
                reader.read_line(&mut first).await?;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).await? == 0
                        || header == "\r\n"
                        || header == "\n"
                    {
                        break;
                    }
                }
                Ok::<_, std::io::Error>(first)
            })
            .await;
            let Ok(Ok(first)) = request else {
                continue;
            };
            let target = first
                .strip_prefix("GET ")
                .and_then(|s| s.split_whitespace().next());
            let callback = target.and_then(|t| grant.parse_callback(t).ok());
            if let Some(callback) = callback {
                let reply = match callback {
                    Some(code) => {
                        cancel_wait(
                            self.exchange(&code, &grant.redirect, &grant.verifier),
                            cancel,
                        )
                        .await
                    }
                    None => Err(anyhow::anyhow!("Sign-in denied")),
                };
                let (status, body) = if reply.is_ok() {
                    ("200 OK", "Signed in. You can close this tab.")
                } else {
                    ("400 Bad Request", "Sign-in failed.")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    socket.write_all(response.as_bytes()),
                )
                .await;
                ensure!(!cancel.load(Ordering::Acquire), "Sign-in canceled");
                return reply;
            }
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                socket.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            )
            .await;
        }
    }
    pub async fn device_login(
        &self,
        cancel: &AtomicBool,
        prompt: impl FnOnce(&DeviceCode),
    ) -> Result<Tokens> {
        let deadline = Instant::now() + Duration::from_secs(900);
        let device = cancel_wait(self.request_device(), cancel).await?;
        prompt(&device);
        loop {
            ensure!(!cancel.load(Ordering::Acquire), "Sign-in canceled");
            ensure!(Instant::now() < deadline, "Sign-in timed out");
            if let Some(tokens) = cancel_wait(self.poll_device(&device), cancel).await? {
                ensure!(!cancel.load(Ordering::Acquire), "Sign-in canceled");
                return Ok(tokens);
            }
            let next = Instant::now() + device.interval;
            while Instant::now() < next {
                ensure!(!cancel.load(Ordering::Acquire), "Sign-in canceled");
                ensure!(Instant::now() < deadline, "Sign-in timed out");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn cancel_wait<T>(
    future: impl std::future::Future<Output = Result<T>>,
    cancel: &AtomicBool,
) -> Result<T> {
    tokio::pin!(future);
    loop {
        ensure!(!cancel.load(Ordering::Acquire), "Sign-in canceled");
        tokio::select! {
            result=&mut future=>return result,
            _=tokio::time::sleep(Duration::from_millis(100))=>{},
        }
    }
}
pub fn save_login(home: &Path, tokens: &Tokens, timestamp: &str) -> Result<()> {
    let path = home.join("auth.json");
    let mut store = Store::load(&path)?;
    store.set_tokens(tokens, timestamp);
    store.save(&path)
}
