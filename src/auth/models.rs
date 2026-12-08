//! Model discovery contract for the add-endpoint flow.
//! The caller owns the HTTP transport and chooses when to issue the request.
use crate::config::Protocol;
use anyhow::{Context, Result, ensure};
use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub context_window: Option<u64>,
}
pub fn target(base_url: &str, protocol: Protocol) -> String {
    let base = base_url.trim_end_matches('/');
    match protocol {
        Protocol::AnthropicMessages => format!("{base}/v1/models?limit=1000"),
        _ => format!("{base}/models"),
    }
}
pub fn request(base_url: &str, protocol: Protocol, key: Option<&str>) -> Result<http::Request<()>> {
    let uri = url::Url::parse(base_url).map_err(|_| anyhow::anyhow!("Invalid provider URL"))?;
    ensure!(
        matches!(uri.scheme(), "http" | "https")
            && uri.host().is_some()
            && uri.username().is_empty()
            && uri.password().is_none()
            && uri.query().is_none()
            && uri.fragment().is_none(),
        "Invalid provider URL"
    );
    let mut builder =
        http::Request::get(target(base_url, protocol)).header("accept", "application/json");
    if let Some(key) = key.filter(|s| !s.is_empty()) {
        let (name, text) = if protocol == Protocol::AnthropicMessages {
            ("x-api-key", key.to_owned())
        } else {
            ("authorization", format!("Bearer {key}"))
        };
        let mut value = http::HeaderValue::from_str(&text)
            .map_err(|_| anyhow::anyhow!("Invalid API key header"))?;
        value.set_sensitive(true);
        builder = builder.header(name, value);
        if protocol == Protocol::AnthropicMessages {
            builder = builder.header("anthropic-version", "2023-06-01");
        }
    }
    Ok(builder.body(())?)
}
pub fn parse(body: &[u8]) -> Result<Vec<Listed>> {
    ensure!(body.len() <= 1024 * 1024, "Model list exceeds 1 MiB");
    let root: Value =
        serde_json::from_slice(body).map_err(|_| anyhow::anyhow!("Invalid model list"))?;
    let data = root
        .get("data")
        .and_then(Value::as_array)
        .context("Invalid model list")?;
    Ok(data
        .iter()
        .filter_map(|item| {
            let id = item
                .get("id")?
                .as_str()
                .filter(|s| !s.is_empty())?
                .to_owned();
            let context_window = [
                "context_window",
                "context_length",
                "max_context_length",
                "max_input_tokens",
            ]
            .into_iter()
            .find_map(|name| {
                let n = item.get(name)?;
                n.as_u64().filter(|n| *n > 0).or_else(|| {
                    n.as_f64()
                        .filter(|n| *n >= 1.0 && *n < (u64::MAX as f64))
                        .map(|n| n as u64)
                })
            });
            Some(Listed { id, context_window })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listing_paths_headers_and_model_windows() {
        assert_eq!(
            target("https://h/v1/", Protocol::ChatCompletions),
            "https://h/v1/models"
        );
        assert_eq!(target("https://h", Protocol::Responses), "https://h/models");
        assert_eq!(
            target("https://h/", Protocol::AnthropicMessages),
            "https://h/v1/models?limit=1000"
        );
        let req = request(
            "http://127.0.0.1:1",
            Protocol::AnthropicMessages,
            Some("fake-listing-key"),
        )
        .unwrap();
        assert_eq!(req.headers()["x-api-key"], "fake-listing-key");
        assert_eq!(req.headers()["anthropic-version"], "2023-06-01");
        assert!(!format!("{req:?}").contains("fake-listing-key"));
        let req = request("http://127.0.0.1:1", Protocol::ChatCompletions, None).unwrap();
        assert!(!req.headers().contains_key("authorization"));
        let rows=parse(br#"{"data":[{"id":"a"},{"id":"b","context_length":32768},{"nope":1},{"id":""},{"id":"c","max_input_tokens":200000},3]}"#).unwrap();
        assert_eq!(
            rows,
            vec![
                Listed {
                    id: "a".into(),
                    context_window: None
                },
                Listed {
                    id: "b".into(),
                    context_window: Some(32768)
                },
                Listed {
                    id: "c".into(),
                    context_window: Some(200000)
                }
            ]
        );
        for invalid in [b"[]".as_slice(), br#"{"data":1}"#, b"<html>"] {
            assert!(parse(invalid).is_err());
        }
        assert!(parse(br#"{"data":[]}"#).unwrap().is_empty());
    }
}
