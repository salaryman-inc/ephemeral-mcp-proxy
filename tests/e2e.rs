use anyhow::{Context, Result};
use ephemeral_mcp_proxy::config::ServerConfig;
use ephemeral_mcp_proxy::manager::ServerManager;
use ephemeral_mcp_proxy::server::ProxyServer;
use ephemeral_mcp_proxy::transport::JsonRpcRequest;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

fn build_mock_response(
    method: &str,
    id: Option<&Value>,
    body: &Value,
    incoming_sid: Option<&str>,
    session_id: &str,
) -> (&'static str, &'static str, String) {
    match method {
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
        "notifications/initialized" => ("202 Accepted", "application/json", String::new()),
        _ if incoming_sid != Some(session_id) => (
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
    }
}

async fn handle_mock_connection(mut stream: TcpStream, session_id: &'static str) {
    let mut buf = vec![0u8; 16384];
    let n = match stream.read(&mut buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let mut parts = req_str.splitn(2, "\r\n\r\n");
    let headers_str = parts.next().unwrap_or("");
    let body_str = parts.next().unwrap_or("");

    let incoming_sid = headers_str.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("mcp-session-id")
            .then(|| v.trim().to_string())
    });

    let Ok(body) = serde_json::from_str::<Value>(body_str.trim()) else {
        return;
    };
    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = body.get("id");

    let (status, content_type, resp_body) =
        build_mock_response(method, id, &body, incoming_sid.as_deref(), session_id);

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
}

async fn spawn_mock_http_mcp(
    port: u16,
    session_id: &'static str,
) -> Result<(oneshot::Sender<()>, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let (tx, mut rx) = oneshot::channel::<()>();

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accept = listener.accept() => {
                    let Ok((stream, _)) = accept else { break };
                    tokio::spawn(handle_mock_connection(stream, session_id));
                }
            }
        }
    });

    Ok((tx, handle))
}

fn pick_free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn call_req(id: u64, tool_name: &str, args: &Value) -> JsonRpcRequest {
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

async fn call_and_extract_text(
    server: &ProxyServer,
    id: u64,
    tool_name: &str,
    args: &Value,
) -> Result<(bool, String)> {
    let resp = server.handle_request(call_req(id, tool_name, args)).await;
    let res = resp.result.context("missing JSON-RPC result")?;
    let is_error = res["isError"].as_bool().unwrap_or(false);
    let text = res["content"][0]["text"]
        .as_str()
        .context("missing content text")?
        .to_string();
    Ok((is_error, text))
}

fn create_test_proxy(url: String) -> Result<ProxyServer> {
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
    let manager = Arc::new(ServerManager::from_configs(servers)?);
    Ok(ProxyServer::new(manager))
}

#[tokio::test]
async fn lazy_http_offline_then_boot_then_restart_then_shutdown() -> Result<()> {
    let port = pick_free_port()?;
    let server = create_test_proxy(format!("http://127.0.0.1:{port}/mcp"))?;

    let (is_err, list_text) = call_and_extract_text(&server, 1, "list_servers", &json!({})).await?;
    assert!(!is_err);
    assert!(list_text.contains("\"status\": \"idle\""), "{list_text}");

    let get_unreal = json!({ "server": "unreal-engine" });
    let (is_err, offline_text) =
        call_and_extract_text(&server, 2, "get_server_tools", &get_unreal).await?;
    assert!(is_err);
    assert!(offline_text.contains("Boot up Unreal Engine Editor first, then retry."));

    let (stop_v1, handle_v1) = spawn_mock_http_mcp(port, "session-v1").await?;

    let (is_err, tools_text) =
        call_and_extract_text(&server, 3, "get_server_tools", &get_unreal).await?;
    assert!(!is_err);
    assert!(tools_text.contains("get_level_actors"));

    let call_static_mesh = json!({
        "server": "unreal-engine",
        "name": "get_level_actors",
        "arguments": { "filter": "StaticMesh" }
    });
    let (is_err, v1_text) =
        call_and_extract_text(&server, 4, "call_server_tool", &call_static_mesh).await?;
    assert!(!is_err);
    assert_eq!(v1_text, "actors(session=session-v1, filter=StaticMesh)");

    let _ = stop_v1.send(());
    let _ = handle_v1.await;
    let (stop_v2, handle_v2) = spawn_mock_http_mcp(port, "session-v2").await?;

    let call_light = json!({
        "server": "unreal-engine",
        "name": "get_level_actors",
        "arguments": { "filter": "Light" }
    });
    let (is_err, v2_text) =
        call_and_extract_text(&server, 5, "call_server_tool", &call_light).await?;
    assert!(!is_err);
    assert_eq!(v2_text, "actors(session=session-v2, filter=Light)");

    let _ = stop_v2.send(());
    let _ = handle_v2.await;

    let (is_err, dead_text) =
        call_and_extract_text(&server, 6, "call_server_tool", &call_light).await?;
    assert!(is_err);
    assert!(dead_text.contains("Boot up Unreal Engine Editor first, then retry."));

    Ok(())
}
