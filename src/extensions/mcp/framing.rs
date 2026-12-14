use super::{Error, MAX_MESSAGE};
use serde_json::Value;

pub(super) enum Format {
    Lines,
    Json,
    Sse,
}

pub(super) struct Reply {
    pub raw: Vec<u8>,
    pub value: Value,
}

// Preserve the matching frame verbatim: Catalog needs wire property order.
pub(super) fn decode(
    bytes: &[u8],
    format: Format,
    id: i64,
    dirty: &mut bool,
) -> Result<Reply, Error> {
    if bytes.len() > MAX_MESSAGE {
        return Err(Error::LimitExceeded);
    }
    let mut reply = None;
    let mut message = |frame: &[u8]| -> Result<(), Error> {
        let v: Value = serde_json::from_slice(frame).map_err(|_| Error::InvalidJsonRpc)?;
        if v["jsonrpc"] != "2.0" {
            return Err(Error::InvalidJsonRpc);
        }
        if let Some(method) = v.get("method") {
            let method = method.as_str().ok_or(Error::InvalidJsonRpc)?;
            if v.get("result").is_some() || v.get("error").is_some() {
                return Err(Error::InvalidJsonRpc);
            }
            if v.get("id").is_some() {
                return Err(Error::UnsupportedServerRequest);
            }
            if method == "notifications/tools/list_changed" {
                *dirty = true;
            }
            return Ok(());
        }
        let response_id = v.get("id").ok_or(Error::InvalidJsonRpc)?;
        match (v.get("result"), v.get("error")) {
            (Some(_), None) if !response_id.is_null() => {}
            (None, Some(error)) if error["code"].as_i64().is_some() => {}
            _ => return Err(Error::InvalidJsonRpc),
        }
        if response_id.as_i64() == Some(id) || response_id.is_null() {
            if reply.is_some() {
                return Err(Error::InvalidJsonRpc);
            }
            reply = Some(Reply {
                raw: frame.to_vec(),
                value: v,
            });
        }
        Ok(())
    };
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidJsonRpc)?;
    match format {
        Format::Json => message(bytes)?,
        Format::Lines => {
            for line in text.lines() {
                message(line.as_bytes())?;
            }
        }
        Format::Sse => {
            let mut data = String::new();
            for line in text.lines() {
                if line.is_empty() {
                    if !data.is_empty() {
                        data.pop();
                        message(data.as_bytes())?;
                        data.clear();
                    }
                } else if let Some(field) = line.strip_prefix("data:") {
                    data.push_str(field.strip_prefix(' ').unwrap_or(field));
                    data.push('\n');
                }
            }
        }
    }
    reply.ok_or(Error::MissingReply)
}
