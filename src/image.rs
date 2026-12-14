//! Header-only image attachments. No pixel decoding or capture.
#[cfg(test)]
mod tests;
use anyhow::Result;
#[cfg(unix)]
use anyhow::ensure;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(unix)]
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{
    fs,
    fs::File,
    io::{Read, Write},
};

pub const MAX_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_PER_RUN: usize = 4;
/// Logical bytes and directory entries, not reference count or allocated blocks.
pub const MAX_SESSION_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_SESSION_FILES: usize = 1024;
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
    // Never deserialize a filesystem authority from a log.
    #[serde(skip)]
    directory: Option<PathBuf>,
}

#[cfg(unix)]
fn read_file(file: File) -> Result<Vec<u8>> {
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "not a regular image file");
    ensure!(
        metadata.len() <= MAX_BYTES as u64,
        "image is larger than 5 MB"
    );
    let mut data = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= MAX_BYTES, "image is larger than 5 MB");
    Ok(data)
}

// Only the CLI calls this for an explicitly selected source path.
#[cfg(unix)]
pub fn import(dir: &Path, source: &Path) -> Result<Image> {
    use nix::libc;
    use std::os::unix::fs::OpenOptionsExt;
    // Accept a local file URI from an explicit selection, never a remote
    // authority. Ordinary paths retain literal spaces, '%' and backslashes.
    let decoded;
    let source = if let Some(text) = source.to_str().filter(|s| s.starts_with("file://")) {
        let url = url::Url::parse(text)?;
        ensure!(
            url.host().is_none() && url.query().is_none() && url.fragment().is_none(),
            "expected a local file URL"
        );
        decoded = url
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("invalid local file URL"))?;
        &decoded
    } else {
        source
    };
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(source)?;
    let data = read_file(file)?;
    let name = source
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("missing image name"))?;
    store(dir, &name.to_string_lossy(), &data)
}

#[cfg(not(unix))]
pub fn import(_dir: &Path, _source: &Path) -> Result<Image> {
    anyhow::bail!("image attachments are not supported on this platform yet")
}

#[cfg(unix)]
fn filename(data: &[u8], format: Format) -> String {
    let digest = Sha256::digest(data);
    let hash: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("{hash}.{}", format.extension())
}

// Open the session-owned directory and its child using directory descriptors.
// Neither a symlink swapped into the image directory nor one at the image
// filename can redirect a resumed reference outside this directory.
#[cfg(unix)]
fn open_directory(dir: &Path, create: bool) -> Result<File> {
    use nix::{
        errno::Errno,
        fcntl::{OFlag, open, openat},
        sys::stat::{Mode, mkdirat},
    };
    let parent = dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing image directory parent"))?;
    let name = dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("missing image directory name"))?;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let parent = open(parent, flags, Mode::empty())?;
    if create {
        match mkdirat(&parent, name, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(openat(&parent, name, flags, Mode::empty())?.into())
}

#[cfg(unix)]
fn valid_hash(hash: &str) -> bool {
    hash.len() == 32
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(unix)]
fn valid_filename(name: &str) -> bool {
    name.split_once('.').is_some_and(|(hash, ext)| {
        valid_hash(hash) && matches!(ext, "png" | "jpg" | "gif" | "webp")
    })
}

// A fresh directory stream relative to the locked descriptor. Do not follow
// entries, recurse, or trust d_type, names or metadata from the Session log.
#[cfg(unix)]
fn entries(directory: &File) -> Result<Vec<(std::ffi::CString, u64)>> {
    use nix::{
        dir::Dir,
        fcntl::{AtFlags, OFlag},
        sys::stat::{Mode, SFlag, fstatat},
    };
    let mut stream = Dir::openat(
        directory,
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let mut entries = Vec::new();
    for entry in stream.iter() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        ensure!(
            entries.len() < MAX_SESSION_FILES,
            "Session image storage file quota exceeded (1024 files)"
        );
        let stat = fstatat(directory, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        ensure!(
            SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG
                && stat.st_nlink == 1
                && stat.st_size >= 0,
            "invalid entry in Session image storage"
        );
        entries.push((name.to_owned(), stat.st_size as u64));
    }
    Ok(entries)
}

#[cfg(unix)]
fn check_quota(directory: &File, bytes: u64) -> Result<()> {
    let entries = entries(directory)?;
    ensure!(
        entries.len() < MAX_SESSION_FILES,
        "Session image storage file quota exceeded (1024 files)"
    );
    let used = entries
        .iter()
        .fold(0u64, |used, (_, size)| used.saturating_add(*size));
    ensure!(
        used.saturating_add(bytes) <= MAX_SESSION_BYTES,
        "Session image storage byte quota exceeded (100 MiB)"
    );
    Ok(())
}

#[cfg(unix)]
fn read_entry(dir: &File, name: &std::ffi::OsStr) -> Result<Vec<u8>> {
    use nix::{
        fcntl::{OFlag, openat},
        sys::stat::Mode,
    };
    use std::os::unix::fs::MetadataExt;
    let file: File = openat(
        dir,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?
    .into();
    ensure!(file.metadata()?.nlink() == 1, "invalid linked image file");
    read_file(file)
}

// Explicitly release scoped locks, even if another descriptor temporarily
// retains the open file description (for example during process creation).
#[cfg(unix)]
struct ScopedLock<'a>(&'a File);

#[cfg(unix)]
impl Drop for ScopedLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(unix)]
pub fn store(dir: &Path, name: &str, data: &[u8]) -> Result<Image> {
    use nix::errno::Errno;
    ensure!(data.len() <= MAX_BYTES, "image is larger than 5 MB");
    let info = probe(data)
        .ok_or_else(|| anyhow::anyhow!("unsupported image: expected png, jpeg, gif or webp"))?;
    let filename = filename(data, info.format);
    let directory = open_directory(dir, true)?;
    // Serialize accounting and creation across cooperating processes. The
    // directory itself is the lock, so no marker consumes quota or can be replaced.
    directory.lock()?;
    let _directory_lock = ScopedLock(&directory);
    let entry = std::ffi::OsStr::new(&filename);
    match read_entry(&directory, entry) {
        Ok(existing) => ensure!(existing == data, "stored image is invalid"),
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::ENOENT) => {
            check_quota(&directory, data.len() as u64)?;
            write_entry(&directory, entry, data)?;
        }
        Err(error) => return Err(error),
    }
    Ok(Image {
        path: dir.join(filename),
        name: name.into(),
        media_type: info.format.media_type().into(),
        bytes: data.len() as u64,
        width: info.width,
        height: info.height,
        directory: Some(dir.into()),
    })
}

#[cfg(unix)]
fn write_entry(directory: &File, entry: &std::ffi::OsStr, data: &[u8]) -> Result<()> {
    use nix::{
        errno::Errno,
        fcntl::{OFlag, openat},
        sys::stat::Mode,
        unistd::{UnlinkatFlags, unlinkat},
    };
    match openat(
        directory,
        entry,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::S_IRUSR | Mode::S_IWUSR,
    ) {
        Ok(fd) => {
            let mut file = File::from(fd);
            if let Err(error) = file.write_all(data).and_then(|_| file.sync_data()) {
                let _ = unlinkat(directory, entry, UnlinkatFlags::NoRemoveDir);
                return Err(error.into());
            }
        }
        Err(Errno::EEXIST) => ensure!(
            read_entry(directory, entry)? == data,
            "stored image is invalid"
        ),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn store(_dir: &Path, _name: &str, _data: &[u8]) -> Result<Image> {
    anyhow::bail!("image attachments are not supported on this platform yet")
}

/// Explicit CLI maintenance only. Keep the log and directory, so historical
/// references degrade to unavailable placeholders instead of losing history.
#[cfg(unix)]
pub fn clear_session(sessions: &Path, id: &str) -> Result<usize> {
    use anyhow::Context;
    use nix::{
        errno::Errno,
        fcntl::{OFlag, open, openat},
        sys::stat::Mode,
        unistd::{UnlinkatFlags, unlinkat},
    };
    use std::os::unix::fs::MetadataExt;
    ensure!(valid_hash(id), "invalid Session ID");
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let parent = open(sessions, flags, Mode::empty())?;
    let log: File = openat(
        &parent,
        format!("{id}.jsonl").as_str(),
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?
    .into();
    let metadata = log.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "invalid Session log"
    );
    log.try_lock()
        .with_context(|| format!("Session {id} is locked"))?;
    let _log_lock = ScopedLock(&log);
    let directory: File = match openat(
        &parent,
        format!("{id}.images").as_str(),
        flags,
        Mode::empty(),
    ) {
        Ok(fd) => fd.into(),
        Err(Errno::ENOENT) => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    directory.lock()?;
    let _directory_lock = ScopedLock(&directory);
    let entries = entries(&directory)?;
    // Preflight before deleting anything. Unknown files and unsafe entries
    // require manual inspection, not recursive or best-effort removal.
    for (name, _) in &entries {
        let name = name.to_str().unwrap_or("");
        ensure!(
            valid_filename(name),
            "unknown file in Session image storage"
        );
        let data = read_entry(&directory, std::ffi::OsStr::new(name))?;
        let info = probe(&data).ok_or_else(|| anyhow::anyhow!("invalid stored image"))?;
        ensure!(filename(&data, info.format) == name, "invalid stored image");
    }
    for (name, _) in &entries {
        unlinkat(&directory, name.as_c_str(), UnlinkatFlags::NoRemoveDir)?;
    }
    Ok(entries.len())
}

#[cfg(not(unix))]
pub fn clear_session(_sessions: &Path, _id: &str) -> Result<usize> {
    anyhow::bail!("image cleanup is not supported on this platform yet")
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
    /// Bind a deserialized reference to its owning log's directory, not to
    /// any directory recorded by the reference itself.
    pub fn bind(&mut self, directory: &Path) {
        self.directory = Some(directory.into());
    }

    #[cfg(unix)]
    fn load(&self) -> Result<Vec<u8>> {
        let dir = self
            .directory
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("unbound image reference"))?;
        let name = self
            .path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("invalid image reference"))?;
        let name_text = name.to_str().unwrap_or("");
        ensure!(
            valid_filename(name_text) && self.path == dir.join(name),
            "image reference outside Session directory"
        );
        let data = read_entry(&open_directory(dir, false)?, name)?;
        let info = probe(&data).ok_or_else(|| anyhow::anyhow!("invalid stored image"))?;
        ensure!(
            self.validate(&data) && filename(&data, info.format) == name_text,
            "invalid stored image"
        );
        Ok(data)
    }

    #[cfg(not(unix))]
    fn load(&self) -> Result<Vec<u8>> {
        anyhow::bail!("image references unavailable on this platform")
    }

    pub fn part(&self, vision: bool) -> Part {
        if !vision {
            return Part::Text(self.omitted_text());
        }
        match self.load() {
            Ok(data) => Part::Data {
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
