use crate::manager::ServerManager;
use crate::transport::{JsonRpcError, JsonRpcRequest, JsonRpcResponse};
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

pub struct ProxyServer {
    manager: Arc<ServerManager>,
}

impl ProxyServer {
    pub fn new(manager: Arc<ServerManager>) -> Self {
        Self { manager }
    }

    pub async fn handle_request(&self, request: JsonRpcRequest) -> JsonRpcResponse {
        let id = request.id.clone().unwrap_or(Value::Null);

        match request.method.as_str() {
            "initialize" => self.handle_initialize(id, request.params).await,
            "ping" => ok_response(id, json!({})),
            "tools/list" => self.handle_tools_list(id).await,
            "tools/call" => self.handle_tools_call(id, request.params).await,
            "resources/list" => ok_response(id, json!({ "resources": [] })),
            "resources/templates/list" => ok_response(id, json!({ "resourceTemplates": [] })),
            "prompts/list" => ok_response(id, json!({ "prompts": [] })),
            other => error_response(id, -32601, format!("Method not found: {other}")),
        }
    }

    async fn handle_initialize(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let requested = params
            .as_ref()
            .and_then(|p| p.get("protocolVersion"))
            .and_then(|v| v.as_str());

        let version = match requested {
            Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
            _ => DEFAULT_PROTOCOL_VERSION,
        };

        ok_response(
            id,
            json!({
                "protocolVersion": version,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "ephemeral-mcp-proxy",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
    }

    async fn handle_tools_list(&self, id: Value) -> JsonRpcResponse {
        let servers = self.manager.list_servers().await;
        let server_names: Vec<String> = servers.iter().map(|s| s.name.clone()).collect();

        let catalog = if servers.is_empty() {
            "  (no servers configured)".to_string()
        } else {
            servers
                .iter()
                .map(|s| format!("- {} [{}]: {}", s.name, s.status, s.description))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let get_tools_desc = format!(
            "Lazily connect to a local MCP server on demand and return its available tools and input schemas. \
             If the host application (e.g. Unreal Engine, Blender, Godot) was not running earlier and has since been opened, \
             calling this will connect immediately without restarting the session.\n\n\
             Configured servers:\n{catalog}"
        );

        let call_tool_desc = format!(
            "Execute a tool on a configured local MCP server, lazily connecting or reconnecting on demand. \
             Call get_server_tools first to inspect tool names and schemas. If the host application is not running, \
             this returns an error with instructions on what to launch.\n\n\
             Configured servers:\n{catalog}"
        );

        let server_schema = if server_names.is_empty() {
            json!({
                "type": "string",
                "description": "Name of the configured MCP server"
            })
        } else {
            json!({
                "type": "string",
                "description": "Name of the configured MCP server",
                "enum": server_names
            })
        };

        ok_response(
            id,
            json!({
                "tools": [
                    {
                        "name": "list_servers",
                        "description": "List all configured local MCP servers, their current status (idle, connected, offline), descriptions, and offline launch hints.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false
                        }
                    },
                    {
                        "name": "get_server_tools",
                        "description": get_tools_desc,
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "server": server_schema,
                                "refresh": {
                                    "type": "boolean",
                                    "description": "Force a fresh reconnect and re-fetch tool definitions (default: false)"
                                }
                            },
                            "required": ["server"],
                            "additionalProperties": false
                        }
                    },
                    {
                        "name": "call_server_tool",
                        "description": call_tool_desc,
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "server": server_schema,
                                "name": {
                                    "type": "string",
                                    "description": "Name of the tool to invoke on the target server"
                                },
                                "arguments": {
                                    "type": "object",
                                    "description": "Arguments object to pass to the upstream tool",
                                    "additionalProperties": true
                                }
                            },
                            "required": ["server", "name"],
                            "additionalProperties": false
                        }
                    }
                ]
            }),
        )
    }

    async fn handle_tools_call(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let params = params.unwrap_or_else(|| json!({}));
        let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
            return error_response(id, -32602, "Missing required parameter: name".to_string());
        };
        let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

        match tool_name {
            "list_servers" => {
                let summaries = self.manager.list_servers().await;
                let text = serde_json::to_string_pretty(&summaries)
                    .unwrap_or_else(|_| "[]".to_string());
                tool_text_response(id, text, false)
            }
            "get_server_tools" => {
                let Some(server) = arguments.get("server").and_then(|v| v.as_str()) else {
                    return error_response(
                        id,
                        -32602,
                        "Missing required parameter: server".to_string(),
                    );
                };
                let refresh = arguments
                    .get("refresh")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                match self.manager.get_server_tools(server, refresh).await {
                    Ok(tools) => {
                        let text = serde_json::to_string_pretty(&tools)
                            .unwrap_or_else(|_| "[]".to_string());
                        tool_text_response(id, text, false)
                    }
                    Err(err_msg) => tool_text_response(id, err_msg, true),
                }
            }
            "call_server_tool" => {
                let Some(server) = arguments.get("server").and_then(|v| v.as_str()) else {
                    return error_response(
                        id,
                        -32602,
                        "Missing required parameter: server".to_string(),
                    );
                };
                let Some(name) = arguments.get("name").and_then(|v| v.as_str()) else {
                    return error_response(
                        id,
                        -32602,
                        "Missing required parameter: name".to_string(),
                    );
                };
                let tool_args = arguments
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                match self.manager.call_server_tool(server, name, tool_args).await {
                    Ok(result) => ok_response(id, result),
                    Err(err_msg) => tool_text_response(id, err_msg, true),
                }
            }
            other => error_response(id, -32601, format!("Unknown tool: {other}")),
        }
    }

    pub async fn run_stdio(&self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut reader = BufReader::new(stdin);
        let mut line = String::new();

        loop {
            line.clear();
            let bytes = reader.read_line(&mut line).await?;
            if bytes == 0 {
                break;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let parsed: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let resp = error_response(Value::Null, -32700, format!("Parse error: {e}"));
                    write_json_line(&mut stdout, &resp).await?;
                    continue;
                }
            };

            if let Some(batch) = parsed.as_array() {
                if batch.is_empty() {
                    let resp = error_response(
                        Value::Null,
                        -32600,
                        "Invalid Request: empty batch".to_string(),
                    );
                    write_json_line(&mut stdout, &resp).await?;
                    continue;
                }

                let mut responses = Vec::new();
                for item in batch {
                    match serde_json::from_value::<JsonRpcRequest>(item.clone()) {
                        Ok(req) => {
                            if req.id.is_some() {
                                responses.push(self.handle_request(req).await);
                            }
                        }
                        Err(e) => {
                            responses.push(error_response(
                                Value::Null,
                                -32600,
                                format!("Invalid Request: {e}"),
                            ));
                        }
                    }
                }

                if !responses.is_empty() {
                    write_json_line(&mut stdout, &responses).await?;
                }
                continue;
            }

            match serde_json::from_value::<JsonRpcRequest>(parsed) {
                Ok(req) => {
                    // Notifications carry no `id` and expect no response.
                    if req.id.is_none() {
                        continue;
                    }
                    let resp = self.handle_request(req).await;
                    write_json_line(&mut stdout, &resp).await?;
                }
                Err(e) => {
                    let resp =
                        error_response(Value::Null, -32600, format!("Invalid Request: {e}"));
                    write_json_line(&mut stdout, &resp).await?;
                }
            }
        }

        Ok(())
    }
}

async fn write_json_line<T: serde::Serialize>(
    stdout: &mut tokio::io::Stdout,
    value: &T,
) -> Result<()> {
    let serialized = serde_json::to_string(value)?;
    stdout.write_all(serialized.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await?;
    Ok(())
}

fn ok_response(id: Value, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id,
        result: Some(result),
        error: None,
    }
}

fn error_response(id: Value, code: i64, message: String) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message,
            data: None,
        }),
    }
}

fn tool_text_response(id: Value, text: String, is_error: bool) -> JsonRpcResponse {
    ok_response(
        id,
        json!({
            "content": [
                {
                    "type": "text",
                    "text": text
                }
            ],
            "isError": is_error
        }),
    )
}
