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
            if !v["id"].is_null() {
                return Err(Error::UnsupportedServerRequest);
            }
            if method == "notifications/tools/list_changed" {
                *dirty = true;
            }
        } else if v["id"].as_i64() == Some(id) || (v["id"].is_null() && v["error"].is_object()) {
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
