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
fn codex_store_tolerates_optional_token_types_and_preserves_nested_fields() {
    let mut store = Store(
        json!({"future":true,"tokens":{"access_token":"synthetic-access","account_id":"synthetic-account","id_token":42,"refresh_token":null,"provider_metadata":{"future":7}}}),
    );
    let tokens = store.tokens().unwrap();
    assert!(tokens.id_token.is_empty());
    assert!(tokens.refresh_token.is_empty());
    store.set_tokens(&tokens, "2026-01-01T00:00:00Z");
    assert_eq!(store.0["tokens"]["provider_metadata"], json!({"future":7}));
    assert_eq!(store.0["future"], true);
    assert!(!format!("{tokens:?}").contains("synthetic-access"));
}

#[test]
fn pkce_uses_rfc_challenge_and_rejects_nonloopback_issuer() {
    assert_eq!(
        oauth::challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    assert!(oauth::Issuer::new("https://example.test").is_err());
    assert!(oauth::Issuer::new(oauth::DEFAULT_ISSUER).is_ok());
    assert!(oauth::Issuer::new("http://127.0.0.1:1234@192.0.2.1").is_err());
    let issuer = oauth::Issuer::new("http://127.0.0.1:1234").unwrap();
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

#[test]
fn oauth_claims_and_plan_label_use_only_bounded_metadata() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let token = |plan: &str| {
        format!("e30.{}.sig",URL_SAFE_NO_PAD.encode(json!({"email":"synthetic@example.test","exp":123.5,"https://api.openai.com/auth":{"chatgpt_account_id":"account","chatgpt_plan_type":plan}}).to_string()))
    };
    let jwt = token("business");
    assert_eq!(oauth::claims(&jwt)["email"], "synthetic@example.test");
    assert_eq!(oauth::plan_label(&jwt), "ChatGPT Business");
    assert_eq!(oauth::plan_label(&token("invalid\nplan")), "ChatGPT");
    assert!(oauth::claims("not-a-jwt").is_null());
    assert!(oauth::claims(&format!("{jwt}.extra")).is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn refresh_writes_to_selected_store_only() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let nib = tempfile::tempdir().unwrap();
    let codex = tempfile::tempdir().unwrap();
    let path = codex.path().join("auth.json");
    let expired = format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(br#"{"exp":123.75}"#));
    fs::write(&path,json!({"OPENAI_API_KEY":null,"tokens":{
        "id_token":expired,"access_token":expired,"account_id":"acc-mock","refresh_token":"cli-refresh"
    }}).to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = oauth::Issuer::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let concurrent_path = path.clone();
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
        let mut doc: Value =
            serde_json::from_str(&fs::read_to_string(&concurrent_path).unwrap()).unwrap();
        doc["other_writer"] = json!(7);
        doc["tokens"]["other_writer"] = json!("preserve nested");
        fs::write(&concurrent_path, doc.to_string()).unwrap();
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
    assert_eq!(doc["other_writer"], 7);
    assert_eq!(doc["tokens"]["other_writer"], "preserve nested");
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

#[test]
fn legacy_chat_identity_and_key_precedence_are_preserved() {
    let mut store = Store::default();
    store.set_key("chat_completions", "saved-chat");
    store.set_key("deepseek", "saved-deepseek");
    let env = Env::from([
        ("NIB_API_KEY".into(), "synthetic-legacy".into()),
        ("DEEPSEEK_API_KEY".into(), "synthetic-deepseek".into()),
    ]);
    let empty = Store::default();
    let lookup = Lookup {
        env: &env,
        nib: &store,
        codex: &empty,
    };
    assert_eq!(
        lookup.select("chat_completions", None).api_key(),
        Some("synthetic-legacy")
    );
    assert_eq!(
        lookup.select("deepseek", None).api_key(),
        Some("synthetic-deepseek")
    );
    let env = Env::from([("DEEPSEEK_API_KEY".into(), "synthetic-fallback".into())]);
    let lookup = Lookup {
        env: &env,
        nib: &store,
        codex: &empty,
    };
    assert_eq!(
        lookup.select("chat_completions", None).api_key(),
        Some("synthetic-fallback")
    );
    let env = Env::new();
    assert!(store.remove("chat_completions"));
    let lookup = Lookup {
        env: &env,
        nib: &store,
        codex: &empty,
    };
    assert_eq!(
        lookup.select("chat_completions", None).source,
        Source::Missing
    );
    assert_eq!(
        lookup.select("deepseek", None).api_key(),
        Some("saved-deepseek")
    );
}
