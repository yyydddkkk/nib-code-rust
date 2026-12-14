use super::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

#[test]
fn fetch_grant_is_one_explicit_origin() {
    for origin in [
        "https://example.org",
        "http://127.0.0.1:8181",
        "http://[::1]:1234",
    ] {
        assert_eq!(FetchOrigin::parse(origin).unwrap().name(), origin);
    }
    for invalid in [
        "",
        "http://example.org",
        "https://example.org/path",
        "https://example.org/a/..",
        "https://user@example.org",
        "https://example.org/?k=x",
        "https://example.org/#x",
        "file:///tmp",
    ] {
        assert!(FetchOrigin::parse(invalid).is_err());
    }
}

async fn request(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        assert!(buf.len() < 16384);
        buf.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(buf).unwrap()
}

fn response(headers: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

async fn run(raw: bool, replies: Vec<Vec<u8>>) -> Result<Page> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let base = Url::parse(&format!("http://{addr}/start?q=1"))?;
    let mut calls = 0;
    let limit = replies.len();
    let server = async {
        for (i, reply) in replies.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().await.unwrap();
            let req = request(&mut stream).await;
            if i == 0 {
                assert!(req.starts_with("GET /start?q=1 HTTP/1.1\r\n"));
            }
            assert!(req.contains(&format!("host: {addr}\r\n")));
            assert!(req.contains(
                "accept: text/markdown, text/plain;q=0.9, text/html;q=0.8, */*;q=0.5\r\n"
            ));
            assert!(req.contains("user-agent: Mozilla/5.0 (compatible; nib)\r\n"));
            assert!(!req.contains("authorization:") && !req.contains("cookie:"));
            stream.write_all(&reply).await.unwrap();
        }
    };
    let opts = Options {
        url: base.to_string(),
        raw,
        timeout_ms: 5000,
    };
    let origin = base.origin();
    let flag = AtomicBool::new(false);
    let client = fetch(
        &origin,
        || {
            calls += 1;
            assert!(calls <= limit);
            TcpStream::connect(addr)
        },
        opts,
        &flag,
    );
    let (result, ()) = tokio::time::timeout(Duration::from_secs(7), async {
        tokio::join!(client, server)
    })
    .await
    .unwrap();
    if let Ok(page) = &result {
        assert!(page.url.starts_with(&format!("http://{addr}/")));
    }
    result
}

fn redirect(status: u16, location: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
        .into_bytes()
}

#[tokio::test]
async fn redirects_accept_and_markdown_use_final_url() {
    let mut replies: Vec<_> = [301, 302, 303, 307, 308]
        .map(|code| redirect(code, "/docs/page"))
        .into();
    replies.push(response(
        "Content-Type: text/html; charset=utf-8\r\n",
        b"<nav>menu</nav><main><h1>A &amp; B</h1><a href=next>go</a></main>",
    ));
    let page = run(false, replies).await.unwrap();
    assert_eq!(page.status, 200);
    assert_eq!(page.content_type, "text/html; charset=utf-8");
    let base = page.url.strip_suffix("/docs/page").unwrap();
    assert_eq!(page.text, format!("# A & B\n\n[go]({base}/docs/next)"));
    assert!(!page.truncated);
}

#[tokio::test]
async fn raw_sniff_and_error_status() {
    let body = b" <!DOCTYPE html><h1>Doc</h1>";
    for headers in [
        "",
        "Content-Type: Application/XHTML+XML\r\n",
        "Content-Type: text/html\r\n",
    ] {
        assert_eq!(
            run(false, vec![response(headers, body)])
                .await
                .unwrap()
                .text,
            "# Doc"
        );
        assert_eq!(
            run(true, vec![response(headers, body)])
                .await
                .unwrap()
                .text
                .as_bytes(),
            body
        );
    }
    let page = run(
        false,
        vec![
            b"HTTP/1.1 404 Missing\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\r\nbad"
                .to_vec(),
        ],
    )
    .await
    .unwrap();
    assert_eq!((page.status, page.text.as_str()), (404, "bad"));
}

#[tokio::test]
async fn origin_checked_before_every_connection() {
    let origin = Url::parse("http://127.0.0.1:1234").unwrap().origin();
    for url in [
        "file:///denied",
        "http://127.0.0.1:1235",
        "https://127.0.0.1:1234",
        "http://user@127.0.0.1:1234",
    ] {
        let opts = serde_json::from_value::<Options>(serde_json::json!({"url":url})).unwrap();
        assert_eq!(opts.timeout_ms, 30000);
        assert!(!opts.raw);
        assert!(
            fetch::<TcpStream, _>(
                &origin,
                || async { panic!("unauthorized connection") },
                opts,
                &AtomicBool::new(false)
            )
            .await
            .is_err()
        );
    }
    for location in ["//127.0.0.1:1/path", "https://127.0.0.1/", "file:///denied"] {
        assert_eq!(
            run(false, vec![redirect(302, "next"), redirect(307, location)])
                .await
                .unwrap_err()
                .to_string(),
            "unauthorized fetch origin"
        );
    }
    assert_eq!(
        run(false, vec![redirect(301, "/loop"); 6])
            .await
            .unwrap_err()
            .to_string(),
        "too many redirects"
    );
}

#[tokio::test]
async fn utf8_cap_json_and_binary() {
    let mut body = vec![b'x'; MAX_TEXT - 1];
    body.extend_from_slice("中文".as_bytes());
    let page = run(
        false,
        vec![response("Content-Type: application/jsonl\r\n", &body)],
    )
    .await
    .unwrap();
    assert!(page.truncated);
    assert_eq!(page.text, "x".repeat(MAX_TEXT - 1));
    for media in [
        "application/json; charset=utf-8",
        "APPLICATION/PROBLEM+JSON",
        "text/x-json",
    ] {
        assert_eq!(
            run(
                true,
                vec![response(&format!("Content-Type: {media}\r\n"), &body)]
            )
            .await
            .unwrap_err()
            .to_string(),
            "JSON response text truncated at 1 MiB; request a smaller page or paginate"
        );
    }
    for body in [b"a\0", b"a\xff"] {
        assert!(
            run(true, vec![response("Content-Type: image/png\r\n", body)])
                .await
                .unwrap_err()
                .to_string()
                .starts_with("binary content (image/png)")
        );
    }
}

#[tokio::test]
async fn exact_text_cap_and_clean_ascii_truncation() {
    for size in [MAX_TEXT, MAX_BODY] {
        let page = run(
            false,
            vec![response(
                "Content-Type: text/markdown\r\n",
                &vec![b'x'; size],
            )],
        )
        .await
        .unwrap();
        assert_eq!(page.text, "x".repeat(MAX_TEXT));
        assert_eq!(page.truncated, size > MAX_TEXT);
    }
}

#[tokio::test]
async fn rejects_oversized_length_before_reading_body() {
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY + 1
    );
    assert_eq!(
        run(false, vec![headers.into_bytes()])
            .await
            .unwrap_err()
            .to_string(),
        "response exceeds 5 MB"
    );
}

#[tokio::test]
async fn chunked_body_limit() {
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
        MAX_BODY + 1
    )
    .into_bytes();
    reply.extend(std::iter::repeat_n(b'a', MAX_BODY + 1));
    reply.extend_from_slice(b"\r\n0\r\n\r\n");
    assert_eq!(
        run(false, vec![reply]).await.unwrap_err().to_string(),
        "response exceeds 5 MB"
    );
}

#[tokio::test]
async fn stalled_read_timeout_and_cancellation_close_socket() {
    for cancel in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{addr}/")).unwrap();
        let origin = url.origin();
        let flag = AtomicBool::new(false);
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nx")
                .await
                .unwrap();
            if cancel {
                flag.store(true, Ordering::Release);
            }
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        };
        let opts = Options {
            url: url.into(),
            raw: false,
            timeout_ms: 300,
        };
        let client = fetch(&origin, || TcpStream::connect(addr), opts, &flag);
        let (result, ()) = tokio::time::timeout(Duration::from_millis(2500), async {
            tokio::join!(client, server)
        })
        .await
        .unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            if cancel {
                "canceled"
            } else {
                "timed out after 300 ms"
            }
        );
    }
}
