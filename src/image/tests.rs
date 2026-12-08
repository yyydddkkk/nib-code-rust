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
