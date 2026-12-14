use super::*;
use serde_json::json;

fn server(http: bool) -> Server {
    Server {
        id: "docs".into(),
        enabled: true,
        command: (!http).then(|| "fixture".into()),
        url: http.then(|| "https://example.invalid/mcp".into()),
        ..Default::default()
    }
}

fn result(id: i64, value: Value) -> String {
    json!({"jsonrpc":"2.0","id":id,"result":value}).to_string()
}

fn modern(id: i64) -> String {
    result(id, json!({"supportedVersions":[PROTOCOL_VERSION]}))
}

fn listing(id: i64) -> String {
    result(
        id,
        json!({"tools":[{"name":"find","inputSchema":{
            "type":"object","properties":{"q":{"type":"string","x-mcp-header":"Query"}}
        }}]}),
    )
}

fn http(status: u16, media: &str, body: String, session: Option<&str>) -> Response {
    Response::Http {
        status,
        content_type: media.into(),
        session_id: session.map(str::to_owned),
        body: body.into_bytes(),
    }
}

#[test]
fn modern_sse_pagination_and_invalidation() {
    let servers = [server(true)];
    let mut methods = Vec::new();
    let mut client = Client::new(&servers, |req| {
        let body: Value = serde_json::from_slice(req.body).unwrap();
        let method = body["method"].as_str().unwrap();
        methods.push(method.to_owned());
        let id = methods.len() as i64;
        assert_eq!(body["id"], id);
        assert_eq!(req.fresh, id == 1);
        assert_eq!(
            body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            PROTOCOL_VERSION
        );
        assert!(req.headers.contains(&("Mcp-Method".into(), method.into())));
        let reply = match id {
            1 => modern(id),
            2 => result(id, json!({"tools":[],"nextCursor":"more"})),
            3 => {
                assert_eq!(body["params"]["cursor"], "more");
                listing(id)
            }
            4 => {
                assert_eq!(body["params"]["arguments"], json!({"q":"two"}));
                assert!(
                    req.headers
                        .contains(&("Mcp-Param-Query".into(), "two".into()))
                );
                let change = json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"});
                let reply = result(id, json!({"isError":true,"content":[]}));
                let sse = format!(": ignored\r\n\r\ndata: {change}\r\n\r\ndata: {reply}\n\n");
                return Ok(http(200, "text/event-stream; charset=utf-8", sse, None));
            }
            5 => listing(id),
            _ => panic!("unexpected exchange"),
        };
        Ok(http(200, "application/json", reply, None))
    });
    assert_eq!(client.schema("docs.find").unwrap()["type"], "object");
    assert_eq!(client.schema("docs.find").unwrap()["type"], "object");
    assert_eq!(
        client.call("docs.find", &json!({"q":"two"})).unwrap()["isError"],
        true
    );
    assert_eq!(client.catalog().schema("docs.find"), Err(Error::NotListed));
    assert_eq!(client.schema("docs.find").unwrap()["type"], "object");
    assert_eq!(
        methods,
        [
            "server/discover",
            "tools/list",
            "tools/list",
            "tools/call",
            "tools/list"
        ]
    );
}

#[test]
fn legacy_http_carries_negotiated_session_and_version() {
    let servers = [server(true)];
    let mut step = 0;
    let mut client = Client::new(&servers, |req| {
        step += 1;
        let rpc: Value = serde_json::from_slice(req.body).unwrap();
        if step > 1 {
            assert!(rpc["params"].get("_meta").is_none());
            assert!(!req.headers.iter().any(|(name, _)| name == "Mcp-Method"));
        }
        if step > 2 {
            assert!(
                req.headers
                    .contains(&("Mcp-Session-Id".into(), "fixture".into()))
            );
            assert!(
                req.headers
                    .contains(&("MCP-Protocol-Version".into(), "2025-06-18".into()))
            );
        }
        Ok(match step {
            1 => http(404, "text/plain", "unsupported".into(), None),
            2 => {
                assert_eq!(rpc["method"], "initialize");
                assert_eq!(rpc["params"]["protocolVersion"], LEGACY_VERSION);
                http(
                    200,
                    "application/json",
                    result(2, json!({"protocolVersion":"2025-06-18"})),
                    Some("fixture"),
                )
            }
            3 => {
                assert_eq!(rpc["method"], "notifications/initialized");
                assert!(rpc.get("id").is_none());
                http(202, "", String::new(), None)
            }
            4 => http(200, "application/json", listing(4), None),
            _ => panic!("unexpected exchange"),
        })
    });
    client.refresh("docs").unwrap();
    assert_eq!(step, 4);
}

#[test]
fn stdio_probe_timeout_restarts_but_cancellation_never_falls_back() {
    let servers = [server(false)];
    let mut client = Client::new(&servers, |req| {
        assert!(req.body.ends_with(b"\n"));
        let rpc: Value = serde_json::from_slice(req.body).unwrap();
        let line = match rpc["method"].as_str().unwrap() {
            "server/discover" => {
                assert_eq!(req.timeout_ms, 2000);
                return Err(Error::Timeout);
            }
            "initialize" => {
                assert!(req.fresh);
                result(2, json!({"protocolVersion":LEGACY_VERSION}))
            }
            "notifications/initialized" => return Ok(Response::Lines(vec![])),
            "tools/list" => format!("{}\n{}", result(99, json!({})), listing(4)),
            _ => panic!("unexpected exchange"),
        };
        Ok(Response::Lines(format!("{line}\n").into_bytes()))
    });
    client.schema("docs.find").unwrap();
    let mut count = 0;
    let mut canceled = Client::new(&servers, |_| {
        count += 1;
        Err(Error::Canceled)
    });
    assert_eq!(canceled.refresh("docs"), Err(Error::Canceled));
    assert_eq!(count, 1);
}

#[test]
fn invalid_discovery_never_publishes_a_catalog() {
    let servers = [server(true)];
    for (body, error) in [
        (modern(99), Error::MissingReply),
        (result(1, json!({})), Error::InvalidDiscovery),
        (
            result(1, json!({"supportedVersions":["unknown"]})),
            Error::UnsupportedProtocolVersion,
        ),
        (
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32020}}).to_string(),
            Error::ModernProtocolError,
        ),
        ("not json".into(), Error::InvalidJsonRpc),
    ] {
        let mut client = Client::new(&servers, |_| {
            Ok(http(200, "application/json", body.clone(), None))
        });
        assert_eq!(client.refresh("docs"), Err(error));
        assert_eq!(client.catalog().schema("docs.find"), Err(error));
    }
}

#[test]
fn malformed_http_errors_do_not_trigger_legacy_negotiation() {
    let servers = [server(true)];
    for body in [
        json!({"jsonrpc":"2.0","id":1}),
        json!({"jsonrpc":"2.0","id":1,"error":null}),
        json!({"jsonrpc":"2.0","id":1,"error":{"code":"-32602","message":"bad"}}),
        json!({"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":false}}),
        json!({"jsonrpc":"2.0","error":{"code":-32602,"message":"missing id"}}),
        json!({"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32602,"message":"both"}}),
        json!({"jsonrpc":"2.0","id":1,"method":"unexpected","result":{}}),
    ] {
        let mut client = Client::new(&servers, |req| {
            assert!(req.fresh);
            Ok(http(400, "application/json", body.to_string(), None))
        });
        assert_eq!(client.refresh("docs"), Err(Error::InvalidJsonRpc), "{body}");
    }
}

#[test]
fn http_failure_status_cannot_publish_a_successful_result() {
    let servers = [server(true)];
    let mut client = Client::new(&servers, |_| {
        Ok(http(500, "application/json", modern(1), None))
    });
    assert_eq!(client.refresh("docs"), Err(Error::InvalidResponse));
}

#[test]
fn disabled_servers_never_exchange() {
    let mut servers = [server(false)];
    servers[0].enabled = false;
    let mut client = Client::new(&servers, |_| panic!("disabled"));
    assert_eq!(client.prompt("base"), "base");
    assert_eq!(
        client.call("docs.find", &json!({})),
        Err(Error::DisabledServer)
    );
}
