use ephemeral_mcp_proxy::config::ServerConfig;
use ephemeral_mcp_proxy::manager::ServerManager;
use ephemeral_mcp_proxy::server::ProxyServer;
use ephemeral_mcp_proxy::transport::JsonRpcRequest;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Spawns a tiny Streamable HTTP MCP mock server that validates `Mcp-Session-Id`
/// and responds in SSE format for `tools/call` and JSON for `initialize`/`tools/list`.
async fn spawn_mock_http_mcp(
    port: u16,
    session_id: &'static str,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let (tx, mut rx) = oneshot::channel::<()>();

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accept = listener.accept() => {
                    let Ok((mut stream, _)) = accept else { break };
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 16384];
                        let n = match stream.read(&mut buf).await {
                            Ok(n) if n > 0 => n,
                            _ => return,
                        };
                        let req_str = String::from_utf8_lossy(&buf[..n]);
                        let mut parts = req_str.splitn(2, "\r\n\r\n");
                        let headers_str = parts.next().unwrap_or("");
                        let body_str = parts.next().unwrap_or("");

                        let mut incoming_sid: Option<String> = None;
                        for line in headers_str.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("mcp-session-id") {
                                    incoming_sid = Some(v.trim().to_string());
                                }
                            }
                        }

                        let body: Value = match serde_json::from_str(body_str.trim()) {
                            Ok(v) => v,
                            Err(_) => return,
                        };
                        let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        let id = body.get("id").cloned();

                        let (status, content_type, resp_body) = match method {
                            "initialize" => (
                                "200 OK",
                                "application/json",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-03-26",
                                        "capabilities": { "tools": {} },
                                        "serverInfo": { "name": "mock-unreal", "version": "1.0.0" }
                                    }
                                })
                                .to_string(),
                            ),
                            "notifications/initialized" => {
                                ("202 Accepted", "application/json", String::new())
                            }
                            _ if incoming_sid.as_deref() != Some(session_id) => (
                                "404 Not Found",
                                "application/json",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32000, "message": "Session not found" }
                                })
                                .to_string(),
                            ),
                            "tools/list" => (
                                "200 OK",
                                "application/json",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "tools": [
                                            {
                                                "name": "get_level_actors",
                                                "description": "List actors in current UE level",
                                                "inputSchema": {
                                                    "type": "object",
                                                    "properties": {
                                                        "filter": { "type": "string" }
                                                    }
                                                }
                                            }
                                        ]
                                    }
                                })
                                .to_string(),
                            ),
                            "tools/call" => {
                                let filter = body["params"]["arguments"]["filter"]
                                    .as_str()
                                    .unwrap_or("all");
                                let payload = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [{
                                            "type": "text",
                                            "text": format!("actors(session={session_id}, filter={filter})")
                                        }]
                                    }
                                });
                                (
                                    "200 OK",
                                    "text/event-stream",
                                    format!("event: message\ndata: {payload}\n\n"),
                                )
                            }
                            _ => (
                                "200 OK",
                                "application/json",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": "Method not found" }
                                })
                                .to_string(),
                            ),
                        };

                        let http_resp = format!(
                            "HTTP/1.1 {status}\r\n\
                             Content-Type: {content_type}\r\n\
                             Mcp-Session-Id: {session_id}\r\n\
                             Content-Length: {}\r\n\
                             Connection: close\r\n\r\n\
                             {resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(http_resp.as_bytes()).await;
                    });
                }
            }
        }
    });

    (tx, handle)
}

fn pick_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn call_req(id: u64, tool_name: &str, args: Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(Value::from(id)),
        method: "tools/call".to_string(),
        params: Some(json!({
            "name": tool_name,
            "arguments": args
        })),
    }
}

#[tokio::test]
async fn lazy_http_offline_then_boot_then_restart_then_shutdown() {
    let port = pick_free_port();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let mut servers = BTreeMap::new();
    servers.insert(
        "unreal-engine".to_string(),
        ServerConfig {
            description: "Unreal Engine Editor MCP".to_string(),
            offline_hint: Some("Boot up Unreal Engine Editor first, then retry.".to_string()),
            transport_type: None,
            command: None,
            args: vec![],
            env: HashMap::new(),
            cwd: None,
            url: Some(url),
            headers: HashMap::new(),
            enabled: true,
            connect_timeout_secs: Some(2),
            tool_timeout_secs: Some(5),
        },
    );

    let manager = Arc::new(ServerManager::from_configs(servers).unwrap());
    let server = ProxyServer::new(Arc::clone(&manager));

    // 1. Proxy starts cleanly with server in "idle" state (no eager connect)
    let list_resp = server.handle_request(call_req(1, "list_servers", json!({}))).await;
    let list_text = list_resp.result.unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(list_text.contains("\"status\": \"idle\""), "{list_text}");

    // 2. Calling get_server_tools while Unreal is offline returns custom offlineHint
    let offline_resp = server
        .handle_request(call_req(
            2,
            "get_server_tools",
            json!({ "server": "unreal-engine" }),
        ))
        .await;
    let offline_res = offline_resp.result.unwrap();
    assert_eq!(offline_res["isError"], true);
    let err_text = offline_res["content"][0]["text"].as_str().unwrap();
    assert!(
        err_text.contains("Boot up Unreal Engine Editor first, then retry."),
        "Expected offlineHint in error: {err_text}"
    );

    // 3. Boot mock Unreal mid-session -> get_server_tools immediately connects!
    let (stop_v1, handle_v1) = spawn_mock_http_mcp(port, "session-v1").await;

    let tools_resp = server
        .handle_request(call_req(
            3,
            "get_server_tools",
            json!({ "server": "unreal-engine" }),
        ))
        .await;
    let tools_res = tools_resp.result.unwrap();
    assert_eq!(tools_res["isError"], false);
    assert!(tools_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("get_level_actors"));

    // 4. Call tool on live session-v1 (SSE response)
    let call_v1 = server
        .handle_request(call_req(
            4,
            "call_server_tool",
            json!({
                "server": "unreal-engine",
                "name": "get_level_actors",
                "arguments": { "filter": "StaticMesh" }
            }),
        ))
        .await;
    let v1_text = call_v1.result.unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(v1_text, "actors(session=session-v1, filter=StaticMesh)");

    // 5. Restart mock Unreal with a NEW session ID -> old session-v1 gets 404, proxy transparently recovers!
    let _ = stop_v1.send(());
    let _ = handle_v1.await;
    let (stop_v2, handle_v2) = spawn_mock_http_mcp(port, "session-v2").await;

    let call_v2 = server
        .handle_request(call_req(
            5,
            "call_server_tool",
            json!({
                "server": "unreal-engine",
                "name": "get_level_actors",
                "arguments": { "filter": "Light" }
            }),
        ))
        .await;
    let v2_text = call_v2.result.unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(v2_text, "actors(session=session-v2, filter=Light)");

    // 6. Shut down mock Unreal -> next call fails cleanly with offlineHint
    let _ = stop_v2.send(());
    let _ = handle_v2.await;

    let dead_resp = server
        .handle_request(call_req(
            6,
            "call_server_tool",
            json!({
                "server": "unreal-engine",
                "name": "get_level_actors",
                "arguments": {}
            }),
        ))
        .await;
    let dead_res = dead_resp.result.unwrap();
    assert_eq!(dead_res["isError"], true);
    assert!(dead_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Boot up Unreal Engine Editor first, then retry."));
}
