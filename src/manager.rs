use crate::config::{load_config, ServerConfig};
use crate::transport::{TransportError, UpstreamTransport};
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::{Mutex, RwLock};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSummary {
    pub name: String,
    pub status: &'static str,
    pub description: String,
    pub offline_hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

enum ConnectionState {
    Idle,
    Connected {
        transport: UpstreamTransport,
        tools: Vec<ToolDefinition>,
    },
    Offline {
        last_error: String,
    },
}

struct ServerEntry {
    name: String,
    config: ServerConfig,
    state: ConnectionState,
}

impl ServerEntry {
    fn new(name: String, config: ServerConfig) -> Self {
        Self {
            name,
            config,
            state: ConnectionState::Idle,
        }
    }

    fn summary(&self) -> ServerSummary {
        let (status, tool_count, last_error) = match &self.state {
            ConnectionState::Idle => ("idle", None, None),
            ConnectionState::Connected { tools, .. } => ("connected", Some(tools.len()), None),
            ConnectionState::Offline { last_error } => ("offline", None, Some(last_error.clone())),
        };
        ServerSummary {
            name: self.name.clone(),
            status,
            description: self.config.description.clone(),
            offline_hint: self.config.offline_guidance(&self.name),
            tool_count,
            last_error,
        }
    }

    fn format_offline_error(&self, details: &str) -> String {
        format!(
            "Server '{}' is currently unavailable.\nHint: {}\nDetails: {}",
            self.name,
            self.config.offline_guidance(&self.name),
            details
        )
    }

    async fn disconnect(&mut self) {
        let prev = std::mem::replace(&mut self.state, ConnectionState::Idle);
        if let ConnectionState::Connected { mut transport, .. } = prev {
            transport.close().await;
        }
    }

    async fn connect_fresh(&mut self) -> Result<(), String> {
        self.disconnect().await;

        let resolved = self
            .config
            .resolve_transport(&self.name)
            .map_err(|e| self.format_offline_error(&e.to_string()))?;

        let connect_timeout = self.config.connect_timeout();
        let mut transport = match UpstreamTransport::connect(&resolved, connect_timeout).await {
            Ok(t) => t,
            Err(err) => {
                let details = err.to_string();
                self.state = ConnectionState::Offline {
                    last_error: details.clone(),
                };
                return Err(self.format_offline_error(&details));
            }
        };

        let tools = match fetch_all_tools(&transport, connect_timeout).await {
            Ok(t) => t,
            Err(err) => {
                transport.close().await;
                let details = err.to_string();
                self.state = ConnectionState::Offline {
                    last_error: details.clone(),
                };
                return Err(self.format_offline_error(&details));
            }
        };

        self.state = ConnectionState::Connected { transport, tools };
        Ok(())
    }

    async fn ensure_connected(&mut self) -> Result<(), String> {
        let needs_connect = match &self.state {
            ConnectionState::Connected { transport, .. } => !transport.is_alive().await,
            ConnectionState::Idle | ConnectionState::Offline { .. } => true,
        };

        if needs_connect {
            self.connect_fresh().await?;
        }
        Ok(())
    }

    async fn get_tools(&mut self, refresh: bool) -> Result<Vec<ToolDefinition>, String> {
        if refresh {
            self.connect_fresh().await?;
        } else {
            self.ensure_connected().await?;
        }

        match &self.state {
            ConnectionState::Connected { tools, .. } => Ok(tools.clone()),
            _ => Err(self.format_offline_error("Not connected")),
        }
    }

    async fn call_tool(&mut self, tool_name: &str, arguments: Value) -> Result<Value, String> {
        let was_already_connected = matches!(self.state, ConnectionState::Connected { .. });
        self.ensure_connected().await?;

        let tool_timeout = self.config.tool_timeout();
        let params = json!({
            "name": tool_name,
            "arguments": arguments
        });

        let first_attempt = match &self.state {
            ConnectionState::Connected { transport, .. } => {
                transport
                    .request("tools/call", Some(params.clone()), tool_timeout)
                    .await
            }
            _ => Err(TransportError::ConnectionLost("Not connected".to_string())),
        };

        match first_attempt {
            Ok(result) => Ok(result),
            Err(TransportError::Protocol(msg)) => Err(msg),
            Err(TransportError::ConnectionLost(err_msg)) => {
                // If we reused an existing connection (e.g., Unreal restarted mid-session
                // and invalidated Mcp-Session-Id, or a stdio server exited), reconnect once
                // and retry transparently.
                if was_already_connected {
                    self.connect_fresh().await?;
                    let retry = match &self.state {
                        ConnectionState::Connected { transport, .. } => {
                            transport
                                .request("tools/call", Some(params), tool_timeout)
                                .await
                        }
                        _ => Err(TransportError::ConnectionLost("Not connected".to_string())),
                    };

                    match retry {
                        Ok(result) => Ok(result),
                        Err(TransportError::Protocol(msg)) => Err(msg),
                        Err(TransportError::ConnectionLost(retry_err)) => {
                            self.disconnect().await;
                            self.state = ConnectionState::Offline {
                                last_error: retry_err.clone(),
                            };
                            Err(self.format_offline_error(&retry_err))
                        }
                    }
                } else {
                    self.disconnect().await;
                    self.state = ConnectionState::Offline {
                        last_error: err_msg.clone(),
                    };
                    Err(self.format_offline_error(&err_msg))
                }
            }
        }
    }
}

async fn fetch_all_tools(
    transport: &UpstreamTransport,
    timeout: std::time::Duration,
) -> Result<Vec<ToolDefinition>, TransportError> {
    let mut all_tools = Vec::new();
    let mut cursor: Option<String> = None;

    for _ in 0..32 {
        let params = cursor.as_ref().map(|c| json!({ "cursor": c }));
        let result = transport.request("tools/list", params, timeout).await?;

        if let Some(arr) = result.get("tools").and_then(|v| v.as_array()) {
            for item in arr {
                let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let description = item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let mut input_schema = item
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                if let Some(obj) = input_schema.as_object_mut() {
                    obj.remove("$schema");
                }
                all_tools.push(ToolDefinition {
                    name: name.to_string(),
                    description,
                    input_schema,
                });
            }
        }

        cursor = result
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);

        if cursor.is_none() {
            break;
        }
    }

    Ok(all_tools)
}

pub struct ServerManager {
    config_path: Option<PathBuf>,
    last_modified: Mutex<Option<SystemTime>>,
    entries: RwLock<BTreeMap<String, Arc<Mutex<ServerEntry>>>>,
}

impl ServerManager {
    pub fn from_file(path: PathBuf) -> Result<Self> {
        let config = load_config(&path)?;
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();

        let mut map = BTreeMap::new();
        for (name, server_cfg) in config.mcp_servers {
            if server_cfg.enabled {
                map.insert(
                    name.clone(),
                    Arc::new(Mutex::new(ServerEntry::new(name, server_cfg))),
                );
            }
        }

        Ok(Self {
            config_path: Some(path),
            last_modified: Mutex::new(modified),
            entries: RwLock::new(map),
        })
    }

    pub fn from_configs(servers: BTreeMap<String, ServerConfig>) -> Result<Self> {
        let mut map = BTreeMap::new();
        for (name, server_cfg) in servers {
            if server_cfg.enabled {
                server_cfg.resolve_transport(&name)?;
                map.insert(
                    name.clone(),
                    Arc::new(Mutex::new(ServerEntry::new(name, server_cfg))),
                );
            }
        }
        Ok(Self {
            config_path: None,
            last_modified: Mutex::new(None),
            entries: RwLock::new(map),
        })
    }

    /// Reloads the config file if its modification timestamp changed.
    /// Keeps unaffected already-connected servers alive; drops removed or modified ones.
    pub async fn reload_if_changed(&self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        let Ok(modified) = meta.modified() else {
            return;
        };

        {
            let mut last = self.last_modified.lock().await;
            if *last == Some(modified) {
                return;
            }
            *last = Some(modified);
        }

        let Ok(new_cfg) = load_config(path) else {
            return;
        };

        let mut stale_entries = Vec::new();
        {
            let mut map = self.entries.write().await;

            // Remove deleted or disabled servers
            let to_remove: Vec<String> = map
                .keys()
                .filter(|name| {
                    new_cfg
                        .mcp_servers
                        .get(*name)
                        .map(|c| !c.enabled)
                        .unwrap_or(true)
                })
                .cloned()
                .collect();

            for name in to_remove {
                if let Some(entry) = map.remove(&name) {
                    stale_entries.push(entry);
                }
            }

            // Insert new servers or replace ones whose config changed
            for (name, server_cfg) in new_cfg.mcp_servers {
                if !server_cfg.enabled {
                    continue;
                }
                let replace = match map.get(&name) {
                    Some(existing) => {
                        let guard = existing.lock().await;
                        guard.config != server_cfg
                    }
                    None => true,
                };
                if replace {
                    if let Some(old) = map.insert(
                        name.clone(),
                        Arc::new(Mutex::new(ServerEntry::new(name, server_cfg))),
                    ) {
                        stale_entries.push(old);
                    }
                }
            }
        }

        for old in stale_entries {
            old.lock().await.disconnect().await;
        }
    }

    pub async fn list_servers(&self) -> Vec<ServerSummary> {
        self.reload_if_changed().await;
        let entries: Vec<Arc<Mutex<ServerEntry>>> =
            self.entries.read().await.values().cloned().collect();

        let mut summaries = Vec::with_capacity(entries.len());
        for entry in entries {
            summaries.push(entry.lock().await.summary());
        }
        summaries
    }

    pub async fn get_server_tools(
        &self,
        server_name: &str,
        refresh: bool,
    ) -> Result<Vec<ToolDefinition>, String> {
        self.reload_if_changed().await;
        let entry = self.get_entry(server_name).await?;
        let mut guard = entry.lock().await;
        guard.get_tools(refresh).await
    }

    pub async fn call_server_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, String> {
        self.reload_if_changed().await;
        let entry = self.get_entry(server_name).await?;
        let mut guard = entry.lock().await;
        guard.call_tool(tool_name, arguments).await
    }

    pub async fn shutdown(&self) {
        let entries: Vec<Arc<Mutex<ServerEntry>>> =
            self.entries.read().await.values().cloned().collect();
        for entry in entries {
            entry.lock().await.disconnect().await;
        }
    }

    async fn get_entry(&self, server_name: &str) -> Result<Arc<Mutex<ServerEntry>>, String> {
        let map = self.entries.read().await;
        map.get(server_name).cloned().ok_or_else(|| {
            let available: Vec<&str> = map.keys().map(String::as_str).collect();
            format!(
                "Unknown MCP server '{}'. Configured servers: {}",
                server_name,
                if available.is_empty() {
                    "(none)".to_string()
                } else {
                    available.join(", ")
                }
            )
        })
    }

    pub async fn server_names(&self) -> Result<Vec<String>> {
        let map = self.entries.read().await;
        if map.is_empty() {
            bail!("No enabled MCP servers configured");
        }
        Ok(map.keys().cloned().collect())
    }
}
