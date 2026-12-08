use super::*;
use std::fs;

#[test]
fn store_preserves_fields_permissions_and_redacts_diagnostics() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("auth.json");
    fs::write(
        &path,
        r#"{"future":7,"keys":{"openai":"saved-secret"},"tokens":{"access_token":"invalid"}}"#,
    )
    .unwrap();
    let mut store = Store::load(&path).unwrap();
    assert!(store.tokens().is_none());
    let env = Env::from([("OPENAI_API_KEY".into(), "env-secret".into())]);
    let empty = Store::default();
    let lookup = Lookup {
        env: &env,
        nib: &store,
        codex: &empty,
    };
    let key = lookup.select("openai", None);
    assert!(key.stored);
    assert_eq!(key.api_key(), Some("env-secret"));
    assert_eq!(key.source, Source::Environment("OPENAI_API_KEY".into()));
    assert!(!format!("{key:?}").contains("env-secret"));
    store.set_key("anthropic", "fake-key");
    assert!(store.remove("openai"));
    store.save(&path).unwrap();
    let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(doc["future"], 7);
    assert_eq!(doc["keys"], json!({"anthropic":"fake-key"}));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
}

#[test]
fn pkce_uses_rfc_challenge_and_rejects_nonloopback_issuer() {
    assert_eq!(
        oauth::challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    assert!(oauth::MockIssuer::new("https://example.test").is_err());
    assert!(oauth::MockIssuer::new("http://127.0.0.1:1234@192.0.2.1").is_err());
    let issuer = oauth::MockIssuer::new("http://127.0.0.1:1234").unwrap();
    let one = oauth::BrowserGrant::new(1455).unwrap();
    let two = oauth::BrowserGrant::new(1455).unwrap();
    let query = url::Url::parse(&one.authorize_url(&issuer)).unwrap();
    let params: std::collections::HashMap<_, _> = query.query_pairs().into_owned().collect();
    assert_ne!(one.authorize_url(&issuer), two.authorize_url(&issuer));
    let state = &params["state"];
    assert_eq!(
        one.callback(&format!("/auth/callback?code=ab%2Fcd&state={state}"))
            .unwrap(),
        "ab/cd"
    );
    assert!(one.callback("/auth/callback?code=ab&state=wrong").is_err());
    assert!(
        one.callback(&format!("/auth/callback?code=ab&state={state}&state=wrong"))
            .is_err()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn refresh_writes_to_selected_store_only() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let nib = tempfile::tempdir().unwrap();
    let codex = tempfile::tempdir().unwrap();
    let path = codex.path().join("auth.json");
    let expired = format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(br#"{"exp":123}"#));
    fs::write(&path,json!({"OPENAI_API_KEY":null,"tokens":{
        "id_token":expired,"access_token":expired,"account_id":"acc-mock","refresh_token":"cli-refresh"
    }}).to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer =
        oauth::MockIssuer::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let mock = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = tokio::io::BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("POST /oauth/token "));
        let mut length = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["grant_type"], "refresh_token");
        assert_eq!(body["refresh_token"], "cli-refresh");
        let reply = r#"{"access_token":"fresh-test-token","refresh_token":"refreshed-refresh"}"#;
        reader
            .get_mut()
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let fresh = issuer
        .current_login(nib.path(), codex.path(), None, 200)
        .await
        .unwrap();
    mock.await.unwrap();
    assert_eq!(fresh.access_token, "fresh-test-token");
    assert_eq!(fresh.refresh_token, "refreshed-refresh");
    assert_eq!(fresh.account_id, "acc-mock");
    assert!(!nib.path().join("auth.json").exists());
    let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(doc.get("OPENAI_API_KEY").is_some());
    assert_eq!(doc["last_refresh"], "1970-01-01T00:03:20Z");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
    // A different rejected value is superseded by the token on disk; no request.
    let current = issuer
        .current_login(nib.path(), codex.path(), Some("older-rejected"), 200)
        .await
        .unwrap();
    assert_eq!(current.access_token, fresh.access_token);
}
