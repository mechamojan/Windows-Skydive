//! These tests call the HTTP router in memory. No Windows input is sent.

use super::*;
use axum::body::{Body, to_bytes};
use tokio::io::duplex;
use tower::ServiceExt;

// A blank override uses the default HCU socket under the temp folder.
// A custom path takes precedence after trimming surrounding whitespace.
#[test]
fn daemon_path_matches_hcu() {
    let temp = PathBuf::from(r"C:\Temp Space");
    assert_eq!(
        daemon_socket(Some("   "), temp.clone()),
        PathBuf::from(r"C:\Temp Space\hcu--1\desktop-default.sock")
    );
    assert_eq!(
        daemon_socket(Some(r" D:\custom.sock "), temp),
        PathBuf::from(r"D:\custom.sock")
    );
}

fn request(payload: Value) -> Request {
    Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("Host", "100.64.0.1:8766")
        .header("Authorization", "Bearer test")
        .header("Content-Type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap()
}

fn test_app() -> (Router, mpsc::Receiver<Call>) {
    let (tx, rx) = mpsc::channel(1);
    (
        router(Bridge {
            host: "100.64.0.1:8766".into(),
            magic_dns_hosts: vec![],
            auth: "Bearer test".into(),
            tx,
        }),
        rx,
    )
}

#[tokio::test]
async fn local_network_requires_the_exact_loopback_host() {
    let ip = network::address("local").unwrap();
    assert_eq!(ip, std::net::Ipv4Addr::LOCALHOST);
    let (tx, _rx) = mpsc::channel(1);
    let app = router(Bridge {
        host: format!("{ip}:8766"),
        magic_dns_hosts: vec![],
        auth: "Bearer test".into(),
        tx,
    });
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}});
    let mut req = request(init.clone());
    assert_eq!(
        app.clone().oneshot(request(init)).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    req.headers_mut()
        .insert("host", "127.0.0.1:8766".parse().unwrap());
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn wildcard_checks_the_connection_destination() {
    let (app, _rx) = test_app();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}});
    for (host, expected) in [
        ("192.168.1.5:8766", StatusCode::OK),
        ("100.64.0.1:8766", StatusCode::FORBIDDEN),
        ("0.0.0.0:8766", StatusCode::FORBIDDEN),
    ] {
        let mut req = request(init.clone());
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(Destination(
                "192.168.1.5:8766".into(),
            )));
        req.headers_mut().insert("host", host.parse().unwrap());
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
    }
}

#[tokio::test]
async fn magic_dns_hosts_require_the_discovered_name_port_and_credentials() {
    let (tx, mut rx) = mpsc::channel(1);
    let app = router(Bridge {
        host: "100.64.0.1:8766".into(),
        magic_dns_hosts: vec![
            "renamed-pc:8766".into(),
            "renamed-pc.example.ts.net:8766".into(),
            "renamed-pc.example.ts.net".into(),
        ],
        auth: "Bearer test".into(),
        tx,
    });
    for (host, expected) in [
        ("100.64.0.1:8766", StatusCode::OK),
        ("renamed-pc:8766", StatusCode::OK),
        ("RENAMED-PC:8766", StatusCode::OK),
        ("renamed-pc.example.ts.net:8766", StatusCode::OK),
        ("renamed-pc.example.ts.net", StatusCode::OK),
        ("arbitrary.example.ts.net", StatusCode::FORBIDDEN),
        ("arbitrary.example.ts.net:8766", StatusCode::FORBIDDEN),
        ("renamed-pc.example.org:8766", StatusCode::FORBIDDEN),
        ("renamed-pc:8767", StatusCode::FORBIDDEN),
        ("renamed-pc", StatusCode::FORBIDDEN),
    ] {
        let mut req = request(json!({"jsonrpc":"2.0","id":1,"method":"initialize"}));
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(Destination(
                "100.64.0.1:8766".into(),
            )));
        req.headers_mut().insert("host", host.parse().unwrap());
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
    }
    for (header, value, expected) in [
        ("authorization", "Bearer wrong", StatusCode::UNAUTHORIZED),
        ("origin", "https://example.org", StatusCode::FORBIDDEN),
    ] {
        let mut req = request(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
        req.headers_mut()
            .insert("host", "renamed-pc:8766".parse().unwrap());
        req.headers_mut().insert(header, value.parse().unwrap());
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
    }
    assert!(rx.try_recv().is_err());
}

async fn body(resp: Response) -> Value {
    assert_eq!(resp.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(resp.into_body(), 10000).await.unwrap()).unwrap()
}

// A wrong token returns 401. A wrong host or an Origin header returns 403.
// None of these requests should reach the desktop queue.
#[tokio::test]
async fn rejects_invalid_credentials_hosts_and_origins_before_dispatch() {
    let (app, mut rx) = test_app();

    for (name, val, expected) in [
        ("authorization", "Bearer wrong", 401),
        ("host", "localhost", 403),
        ("origin", "https://example.org", 403),
    ] {
        let mut req = request(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
        req.headers_mut().insert(name, val.parse().unwrap());
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
    }
    assert!(rx.try_recv().is_err());
}

// The bridge confirms the MCP version, acknowledges initialization and rejects
// a PowerShell call without forwarding any of these messages to HCU.
#[tokio::test]
async fn mcp_handshake_and_restricted_tools() {
    let (app, mut rx) = test_app();
    let init = json!({"jsonrpc":"2.0","id":"i","method":"initialize","params":{"protocolVersion":"2025-06-18"}});
    let r = body(app.clone().oneshot(request(init)).await.unwrap()).await;
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");

    let event = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    assert_eq!(
        app.clone().oneshot(request(event)).await.unwrap().status(),
        202
    );

    let q = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"powershell"}});
    assert_eq!(
        body(app.oneshot(request(q)).await.unwrap()).await["error"]["code"],
        -32602
    );
    assert!(rx.try_recv().is_err());
}

// HCU supplies AX only. The bridge publishes native GUI and hides shell access.
#[tokio::test]
async fn preserves_ax_refs_and_advertises_native_gui() {
    let (app, mut requests) = test_app();

    // Two ends of an in-memory pipe stand in for the real HCU connection.
    // The mock reads and replies on one end while exchange uses the other.
    let (bridge, peer) = duplex(4096);
    let (input, mut output) = tokio::io::split(bridge);
    let mut input = BufReader::new(input);

    let mock = tokio::spawn(async move {
        let (r, mut w) = tokio::io::split(peer);
        let mut lines = BufReader::new(r).lines();
        for method in [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list",
            "tools/call",
        ] {
            let msg: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(msg["method"], method);
            let result = match method {
                "initialize" => json!({"protocolVersion":"2025-06-18"}),
                "notifications/initialized" => continue,
                "tools/list" => json!({"tools":[{"name":"GUI"},{"name":"AX"},{"name":"shell"}]}),
                _ if msg["params"]["name"] == "AX" => {
                    assert_eq!(msg["params"]["arguments"]["root"], "r22");
                    json!({"content":[{"type":"text","text":"r22 Search"}]})
                }
                _ => panic!("Unexpected HCU call"),
            };
            send(
                &mut w,
                &json!({"jsonrpc":"2.0","id":msg["id"],"result":result}),
            )
            .await
            .unwrap();
        }
    });

    handshake(&mut input, &mut output).await.unwrap();

    for (index, (method, params)) in [
        ("tools/list", json!({})),
        (
            "tools/call",
            json!({"name":"AX","arguments":{"mode":"observe","root":"r22"}}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let q = json!({"jsonrpc":"2.0","id":index,"method":method,"params":params});
        let task = tokio::spawn(app.clone().oneshot(request(q)));
        let (msg, reply) = requests.recv().await.unwrap();
        reply
            .send(exchange(&mut input, &mut output, &msg).await.unwrap())
            .unwrap();
        let response = body(task.await.unwrap().unwrap()).await;
        assert_eq!(response["id"], index);
        let result = &response["result"];
        match index {
            0 => {
                for tool in &result["tools"].as_array().unwrap()[3..5] {
                    let props = &tool["inputSchema"]["properties"];
                    assert_eq!(props["observe"]["default"], "none");
                    assert_eq!(
                        props["observe"]["enum"],
                        json!(["none", "focus", "screenshot"])
                    );
                    assert!(props.get("return_screenshot").is_none());
                }
                assert!(
                    result["tools"][6]["description"]
                        .as_str()
                        .unwrap()
                        .contains("Requires the Windows Skydive browser extension")
                );
                let names: Vec<_> = result["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t["name"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    names,
                    [
                        "AX",
                        "system_info",
                        "screenshot",
                        "mouse",
                        "keyboard",
                        "sequence",
                        "dom"
                    ]
                );
            }
            1 => assert_eq!(result["content"][0]["text"], "r22 Search"),
            _ => unreachable!(),
        }
    }
    mock.await.unwrap();
}

// Request 9 receives a reply for request 7. Reject it so the caller never
// gets the result of a different action.
#[tokio::test]
async fn rejects_mismatched_response_ids() {
    let mut reader = BufReader::new(&b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n"[..]);
    assert!(
        exchange(&mut reader, &mut tokio::io::sink(), &json!({"id":9}))
            .await
            .is_err()
    );
}

// Keep text options when filtering screenshot modes from a nested AX schema.
#[test]
fn ax_discovery_keeps_text_only() {
    let mut schema =
        json!({"oneOf":[{"properties":{"observe":{"enum":["tree","full","screenshot","diff"]}}}]});
    text_only_ax(&mut schema);
    assert_eq!(
        schema["oneOf"][0]["properties"]["observe"]["enum"],
        json!(["tree", "diff"])
    );
}
