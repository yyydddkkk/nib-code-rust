use super::*;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\x02\x80\0\0\x01\xe0\x08\x06\0\0\0";

#[test]
fn probe_headers() {
    assert_eq!(
        probe(PNG),
        Some(Info {
            format: Format::Png,
            width: 640,
            height: 480
        })
    );
    assert_eq!(
        probe(b"GIF89a\x03\0\x02\0\0\0"),
        Some(Info {
            format: Format::Gif,
            width: 3,
            height: 2
        })
    );
    assert_eq!(
        probe(b"\xff\xd8\xff\xe0\0\x04ab\xff\xff\xff\xc2\0\x0b\x08\x01\x02\0\x03\x01\x01\x11\0"),
        Some(Info {
            format: Format::Jpeg,
            width: 3,
            height: 258
        })
    );
    let mut webp = [0u8; 30];
    webp[..4].copy_from_slice(b"RIFF");
    webp[8..16].copy_from_slice(b"WEBPVP8 ");
    webp[23..26].copy_from_slice(b"\x9d\x01\x2a");
    webp[26..28].copy_from_slice(&640u16.to_le_bytes());
    webp[28..30].copy_from_slice(&480u16.to_le_bytes());
    assert_eq!(
        probe(&webp),
        Some(Info {
            format: Format::Webp,
            width: 640,
            height: 480
        })
    );
    webp[12..16].copy_from_slice(b"VP8L");
    webp[20] = 0x2f;
    webp[21..25].copy_from_slice(&(99u32 | (49 << 14)).to_le_bytes());
    assert_eq!(
        probe(&webp),
        Some(Info {
            format: Format::Webp,
            width: 100,
            height: 50
        })
    );
    webp[12..16].copy_from_slice(b"VP8X");
    webp[24..30].copy_from_slice(&[15, 1, 0, 9, 0, 0]);
    assert_eq!(
        probe(&webp),
        Some(Info {
            format: Format::Webp,
            width: 272,
            height: 10
        })
    );
    for data in [
        b"".as_slice(),
        &PNG[..8],
        b"GIF89a\x03",
        b"RIFF\0\0\0\0WEBPVP8 ",
        b"\xff\xd8\xff\xda\0\x02",
        b"\xff\xd8\xff\xc0\0\x0b\x08",
        b"text",
    ] {
        assert!(probe(data).is_none());
    }
    let mut zero = PNG.to_vec();
    zero[16..20].fill(0);
    assert!(probe(&zero).is_none());
}

#[cfg(unix)]
#[test]
fn store_and_wire() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("session.images");
    let image = store(&dir, "shot.png", PNG).unwrap();
    assert_eq!(image.path, store(&dir, "again.png", PNG).unwrap().path);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    assert_eq!(fs::read(&image.path).unwrap(), PNG);
    let hash: String = Sha256::digest(PNG)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        image.path.file_name().unwrap().to_str().unwrap(),
        format!("{hash}.png")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&image.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let encoded = STANDARD.encode(PNG);
    let reference = serde_json::to_string(&image).unwrap();
    assert!(!reference.contains(&encoded));
    let mut restored: Image = serde_json::from_str(&reference).unwrap();
    assert!(matches!(restored.part(true), Part::Text(_)));
    restored.bind(&dir);
    let part = restored.part(true);
    let url = format!("data:image/png;base64,{encoded}");
    assert_eq!(
        part.wire(Wire::Chat),
        json!({"type":"image_url","image_url":{"url":url}})
    );
    assert_eq!(
        part.wire(Wire::Responses),
        json!({"type":"input_image","image_url":url})
    );
    assert_eq!(
        part.wire(Wire::Anthropic),
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":encoded}})
    );
    assert_eq!(
        restored.part(false),
        Part::Text("[image shot.png 640×480 omitted]".into())
    );
    let mut tampered = restored.clone();
    tampered.width = 1;
    assert!(matches!(tampered.part(true), Part::Text(_)));
    fs::remove_file(&image.path).unwrap();
    assert_eq!(
        restored.part(true),
        Part::Text("[image shot.png unavailable: file is gone]".into())
    );
    assert!(store(&dir, "bad", b"text").is_err());
    assert!(store(&dir, "big", &vec![0; MAX_BYTES + 1]).is_err());
}

#[cfg(not(unix))]
#[test]
fn storage_fails_closed_on_unsupported_platform() {
    let temp = tempfile::tempdir().unwrap();
    assert!(store(&temp.path().join("session.images"), "shot.png", PNG).is_err());
}

#[test]
fn paste_paths() {
    for (input, expected) in [
        ("/tmp/shot.png", Some("/tmp/shot.png")),
        ("  '/tmp/my shot.JPG'\n", Some("/tmp/my shot.JPG")),
        ("\"/tmp/a.webp\"", Some("/tmp/a.webp")),
        (
            "/tmp/my\\ shot\\ \\(1\\).jpeg",
            Some("/tmp/my shot (1).jpeg"),
        ),
        ("file:///tmp/my%20shot.gif", Some("/tmp/my shot.gif")),
        ("/tmp/notes.txt", None),
        ("look at /tmp/a.png please", None),
        ("/tmp/a.png\n/tmp/b.png", None),
        ("", None),
    ] {
        assert_eq!(pasted_path(input).as_deref(), expected);
    }
}

#[cfg(unix)]
#[test]
fn byte_quota_is_logical_persistent_and_deduplicated() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("session.images");
    let first = store(&dir, "first.png", PNG).unwrap();
    let filler = dir.join("legacy.png");
    fs::write(&filler, PNG).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&filler)
        .unwrap()
        .set_len(MAX_SESSION_BYTES - 2 * PNG.len() as u64)
        .unwrap();
    let mut second = PNG.to_vec();
    second[19] += 1;
    let stored = store(&dir, "second.png", &second).unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    assert_eq!(store(&dir, "duplicate", PNG).unwrap().path, first.path);
    let mut third = second;
    third[19] += 1;
    assert!(
        store(&dir, "third", &third)
            .unwrap_err()
            .to_string()
            .contains("byte quota")
    );
    assert!(!dir.join(filename(&third, Format::Png)).exists());
    assert_eq!(fs::read(&first.path).unwrap(), PNG);
    assert!(matches!(stored.part(true), Part::Data { .. }));
    // Even a legacy over-quota directory is readable and never pruned.
    fs::OpenOptions::new()
        .write(true)
        .open(&filler)
        .unwrap()
        .set_len(MAX_SESSION_BYTES)
        .unwrap();
    assert!(store(&dir, "third", &third).is_err());
    assert_eq!(store(&dir, "duplicate", PNG).unwrap().path, first.path);
    assert_eq!(fs::metadata(&filler).unwrap().len(), MAX_SESSION_BYTES);
    assert!(store(&temp.path().join("other.images"), "third", &third).is_ok());
}

#[cfg(unix)]
#[test]
fn entry_quota_and_concurrent_writers() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("session.images");
    fs::create_dir(&dir).unwrap();
    for i in 0..MAX_SESSION_FILES - 1 {
        fs::write(dir.join(format!("legacy-{i}.png")), PNG).unwrap();
    }
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let threads: Vec<_> = (1..=2)
            .map(|i| {
                let barrier = &barrier;
                let dir = &dir;
                s.spawn(move || {
                    let mut data = PNG.to_vec();
                    data[19] += i;
                    barrier.wait();
                    store(dir, "new", &data)
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        let error = results.iter().find_map(|r| r.as_ref().err()).unwrap();
        assert!(error.to_string().contains("file quota"), "{error:#}");
    });
    assert_eq!(fs::read_dir(&dir).unwrap().count(), MAX_SESSION_FILES);
}

#[cfg(unix)]
#[test]
fn unsafe_entries_fail_closed_and_cleanup_is_explicit() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let dir = temp.path().join(format!("{id}.images"));
    let log = temp.path().join(format!("{id}.jsonl"));
    fs::write(&log, b"synthetic log").unwrap();
    let first = store(&dir, "first", PNG).unwrap();
    let outside = temp.path().join("outside.png");
    fs::write(&outside, PNG).unwrap();
    let unsafe_entry = dir.join("legacy.png");
    let mut second = PNG.to_vec();
    second[19] += 1;
    for make in [symlink::<&Path, &Path>, fs::hard_link::<&Path, &Path>] {
        make(outside.as_path(), unsafe_entry.as_path()).unwrap();
        assert!(store(&dir, "second", &second).is_err());
        assert!(clear_session(temp.path(), id).is_err());
        assert_eq!(fs::read(&first.path).unwrap(), PNG);
        assert_eq!(fs::read(&outside).unwrap(), PNG);
        fs::remove_file(&unsafe_entry).unwrap();
    }
    fs::create_dir(&unsafe_entry).unwrap();
    assert!(store(&dir, "second", &second).is_err());
    assert!(clear_session(temp.path(), id).is_err());
    fs::remove_dir(&unsafe_entry).unwrap();
    fs::write(&unsafe_entry, PNG).unwrap();
    assert!(clear_session(temp.path(), id).is_err());
    fs::remove_file(&unsafe_entry).unwrap();
    let locked = File::open(&log).unwrap();
    locked.lock().unwrap();
    assert!(clear_session(temp.path(), id).is_err());
    // A cloned descriptor retains the same open file description. Release
    // the lock explicitly instead of relying on the final descriptor close.
    let retained = locked.try_clone().unwrap();
    drop(ScopedLock(&locked));
    drop(locked);
    let independent = File::open(&log).unwrap();
    independent.try_lock().unwrap();
    independent.unlock().unwrap();
    drop(independent);
    drop(retained);
    assert!(clear_session(temp.path(), "../outside").is_err());
    let other_log = temp.path().join("other.jsonl");
    fs::rename(&log, &other_log).unwrap();
    symlink(&other_log, &log).unwrap();
    assert!(clear_session(temp.path(), id).is_err());
    fs::remove_file(&log).unwrap();
    fs::hard_link(&other_log, &log).unwrap();
    assert!(clear_session(temp.path(), id).is_err());
    fs::remove_file(&log).unwrap();
    fs::rename(&other_log, &log).unwrap();
    let moved = temp.path().join("moved.images");
    fs::rename(&dir, &moved).unwrap();
    symlink(&moved, &dir).unwrap();
    assert!(clear_session(temp.path(), id).is_err());
    fs::remove_file(&dir).unwrap();
    fs::rename(&moved, &dir).unwrap();
    assert_eq!(fs::read(&first.path).unwrap(), PNG);
    assert_eq!(clear_session(temp.path(), id).unwrap(), 1);
    assert_eq!(clear_session(temp.path(), id).unwrap(), 0);
    assert!(matches!(first.part(true), Part::Text(_)));
    assert_eq!(fs::read(&log).unwrap(), b"synthetic log");
    assert_eq!(fs::read(&outside).unwrap(), PNG);
    assert!(store(&dir, "second", &second).is_ok());
}
