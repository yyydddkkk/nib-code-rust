//! Header-only image attachments. No pixel decoding or capture.
#[cfg(test)]
mod tests;
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub const MAX_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_PER_RUN: usize = 4;
pub const ESTIMATED_TOKENS: u64 = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    Webp,
}
impl Format {
    pub fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Info {
    pub format: Format,
    pub width: u32,
    pub height: u32,
}

pub fn probe(data: &[u8]) -> Option<Info> {
    let be = |i| u32::from(u16::from_be_bytes(data[i..i + 2].try_into().unwrap()));
    let le = |i| u32::from(u16::from_le_bytes(data[i..i + 2].try_into().unwrap()));
    let (format, width, height) =
        if data.len() >= 24 && data.starts_with(b"\x89PNG\r\n\x1a\n") && &data[12..16] == b"IHDR" {
            (
                Format::Png,
                u32::from_be_bytes(data[16..20].try_into().ok()?),
                u32::from_be_bytes(data[20..24].try_into().ok()?),
            )
        } else if data.len() >= 10 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
            (Format::Gif, le(6), le(8))
        } else if data.starts_with(b"\xff\xd8") {
            let mut i = 2;
            loop {
                if i + 4 > data.len() || data[i] != 0xff {
                    return None;
                }
                let marker = data[i + 1];
                match marker {
                    0xff => {
                        i += 1;
                        continue;
                    }
                    1 | 0xd0..=0xd8 => {
                        i += 2;
                        continue;
                    }
                    0xd9 | 0xda => return None,
                    _ => {}
                }
                let len = be(i + 2) as usize;
                if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                    if len < 8 || i + 9 > data.len() {
                        return None;
                    }
                    break (Format::Jpeg, be(i + 7), be(i + 5));
                }
                if len < 2 {
                    return None;
                }
                i += 2 + len;
            }
        } else if data.len() >= 30 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
            match &data[12..16] {
                b"VP8 " if &data[23..26] == b"\x9d\x01\x2a" => {
                    (Format::Webp, le(26) & 0x3fff, le(28) & 0x3fff)
                }
                b"VP8L" if data[20] == 0x2f => {
                    let bits = u32::from_le_bytes(data[21..25].try_into().ok()?);
                    (
                        Format::Webp,
                        (bits & 0x3fff) + 1,
                        ((bits >> 14) & 0x3fff) + 1,
                    )
                }
                b"VP8X" => {
                    let dim =
                        |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], 0]) + 1;
                    (Format::Webp, dim(24), dim(27))
                }
                _ => return None,
            }
        } else {
            return None;
        };
    (width != 0 && height != 0).then_some(Info {
        format,
        width,
        height,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub path: PathBuf,
    pub name: String,
    pub media_type: String,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    ensure!(path.metadata()?.is_file(), "not a regular image file");
    let file = fs::File::open(path)?;
    ensure!(file.metadata()?.is_file(), "not a regular image file");
    let mut data = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= MAX_BYTES, "image is larger than 5 MB");
    Ok(data)
}

pub fn store(dir: &Path, name: &str, data: &[u8]) -> Result<Image> {
    ensure!(data.len() <= MAX_BYTES, "image is larger than 5 MB");
    let info = probe(data)
        .ok_or_else(|| anyhow::anyhow!("unsupported image: expected png, jpeg, gif or webp"))?;
    let digest = Sha256::digest(data);
    let hash: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("{hash}.{}", info.format.extension()));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    // Atomic replacement, without following an existing destination symlink.
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
        || read_bounded(&path).as_deref().ok() != Some(data)
    {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(data)?;
        tmp.persist(&path)?;
    }
    Ok(Image {
        path,
        name: name.into(),
        media_type: info.format.media_type().into(),
        bytes: data.len() as u64,
        width: info.width,
        height: info.height,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Part {
    Text(String),
    Data { media_type: String, base64: String },
}
impl Image {
    pub fn omitted_text(&self) -> String {
        format!(
            "[image {} {}×{} omitted]",
            self.name, self.width, self.height
        )
    }
    pub fn validate(&self, data: &[u8]) -> bool {
        data.len() <= MAX_BYTES
            && data.len() as u64 == self.bytes
            && probe(data).is_some_and(|i| {
                i.width == self.width
                    && i.height == self.height
                    && i.format.media_type() == self.media_type
            })
    }
    pub fn part(&self, vision: bool) -> Part {
        if !vision {
            return Part::Text(self.omitted_text());
        }
        match read_bounded(&self.path) {
            Ok(data) if self.validate(&data) => Part::Data {
                media_type: self.media_type.clone(),
                base64: STANDARD.encode(data),
            },
            _ => Part::Text(format!("[image {} unavailable: file is gone]", self.name)),
        }
    }
}
/// Pure wire-part adapters; callers own placement of parts in protocol messages.
#[derive(Clone, Copy)]
pub enum Wire {
    Chat,
    Responses,
    Anthropic,
}
impl Part {
    pub fn wire(&self, wire: Wire) -> Value {
        match self {
            Self::Text(text) => {
                json!({"type":if matches!(wire, Wire::Responses) {"input_text"} else {"text"}, "text":text})
            }
            Self::Data { media_type, base64 } => {
                let url = format!("data:{media_type};base64,{base64}");
                match wire {
                    Wire::Chat => json!({"type":"image_url","image_url":{"url":url}}),
                    Wire::Responses => json!({"type":"input_image","image_url":url}),
                    Wire::Anthropic => {
                        json!({"type":"image","source":{"type":"base64","media_type":media_type,"data":base64}})
                    }
                }
            }
        }
    }
}

pub fn pasted_path(pasted: &str) -> Option<String> {
    let text = pasted.trim_matches([' ', '\t', '\r', '\n']);
    if text.is_empty() || text.contains(['\n', '\r']) {
        return None;
    }
    let text = if text.len() >= 2
        && (text.starts_with('"') && text.ends_with('"')
            || text.starts_with('\'') && text.ends_with('\''))
    {
        &text[1..text.len() - 1]
    } else {
        text
    };
    let url = text.starts_with("file://");
    let mut bytes = text
        .strip_prefix("file://")
        .unwrap_or(text)
        .bytes()
        .peekable();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        if b == b'\\' && !url {
            out.push(bytes.next().unwrap_or(b));
        } else if b == b'%' && url {
            let mut probe = bytes.clone();
            if let (Some(a), Some(b)) = (probe.next(), probe.next())
                && let (Some(a), Some(b)) = ((a as char).to_digit(16), (b as char).to_digit(16))
            {
                out.push((a * 16 + b) as u8);
                bytes = probe;
                continue;
            }
            out.push(b);
        } else {
            out.push(b);
        }
    }
    let path = String::from_utf8(out).ok()?;
    if path.contains('\0') {
        return None;
    }
    let ext = Path::new(&path).extension()?.to_str()?.to_ascii_lowercase();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp").then_some(path)
}
