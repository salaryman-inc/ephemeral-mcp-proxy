use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

const DEFAULT_HTTP_CONNECT_TIMEOUT_SECS: u64 = 5;
const DEFAULT_STDIO_CONNECT_TIMEOUT_SECS: u64 = 30;
const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyConfig {
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, ServerConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    /// Short description shown to agents so they know when to use this server.
    pub description: String,

    /// Optional message returned to agents when the server cannot be reached
    /// (e.g., instructing the agent to boot up the host editor first).
    #[serde(default)]
    pub offline_hint: Option<String>,

    /// Optional explicit transport type ("stdio" or "http"). Inferred from `url` vs `command` if omitted.
    #[serde(rename = "type", default)]
    pub transport_type: Option<String>,

    /// Stdio executable command.
    #[serde(default)]
    pub command: Option<String>,

    /// Stdio command arguments.
    #[serde(default)]
    pub args: Vec<String>,

    /// Extra environment variables for stdio processes.
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Working directory for stdio processes.
    #[serde(default)]
    pub cwd: Option<String>,

    /// Streamable HTTP endpoint URL.
    #[serde(default)]
    pub url: Option<String>,

    /// Extra HTTP headers.
    #[serde(default)]
    pub headers: HashMap<String, String>,

    /// Whether this server is enabled (defaults to true).
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Timeout in seconds for connecting + MCP initialize handshake.
    #[serde(default)]
    pub connect_timeout_secs: Option<u64>,

    /// Timeout in seconds for individual tool calls.
    #[serde(default)]
    pub tool_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: HashMap<String, String>,
    },
}

fn default_true() -> bool {
    true
}

impl ServerConfig {
    pub fn resolve_transport(&self, server_name: &str) -> Result<ResolvedTransport> {
        let explicit = self
            .transport_type
            .as_deref()
            .map(|t| t.trim().to_ascii_lowercase());

        match explicit.as_deref() {
            Some("http") | Some("streamable-http") | Some("streamable_http") => {
                let url = self
                    .url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .with_context(|| format!("Server '{server_name}' is http but missing 'url'"))?;
                Ok(ResolvedTransport::Http {
                    url: expand_env(url),
                    headers: expand_env_map(&self.headers),
                })
            }
            Some("stdio") => {
                let command = self
                    .command
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .with_context(|| {
                        format!("Server '{server_name}' is stdio but missing 'command'")
                    })?;
                Ok(ResolvedTransport::Stdio {
                    command: expand_env(command),
                    args: self.args.iter().map(|a| expand_env(a)).collect(),
                    env: expand_env_map(&self.env),
                    cwd: self.cwd.as_deref().map(expand_env),
                })
            }
            Some(other) => {
                bail!("Server '{server_name}' has unsupported transport type '{other}' (expected 'stdio' or 'http')")
            }
            None => {
                if let Some(url) = self.url.as_deref().filter(|s| !s.trim().is_empty()) {
                    Ok(ResolvedTransport::Http {
                        url: expand_env(url),
                        headers: expand_env_map(&self.headers),
                    })
                } else if let Some(command) =
                    self.command.as_deref().filter(|s| !s.trim().is_empty())
                {
                    Ok(ResolvedTransport::Stdio {
                        command: expand_env(command),
                        args: self.args.iter().map(|a| expand_env(a)).collect(),
                        env: expand_env_map(&self.env),
                        cwd: self.cwd.as_deref().map(expand_env),
                    })
                } else {
                    bail!("Server '{server_name}' must specify either 'url' (http) or 'command' (stdio)")
                }
            }
        }
    }

    pub fn connect_timeout(&self) -> Duration {
        let default = if self.url.is_some() {
            DEFAULT_HTTP_CONNECT_TIMEOUT_SECS
        } else {
            DEFAULT_STDIO_CONNECT_TIMEOUT_SECS
        };
        Duration::from_secs(self.connect_timeout_secs.unwrap_or(default).max(1))
    }

    pub fn tool_timeout(&self) -> Duration {
        Duration::from_secs(
            self.tool_timeout_secs
                .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS)
                .max(1),
        )
    }

    pub fn offline_guidance(&self, server_name: &str) -> String {
        if let Some(hint) = self.offline_hint.as_deref().filter(|s| !s.trim().is_empty()) {
            hint.trim().to_string()
        } else if let Some(url) = self.url.as_deref() {
            format!(
                "Server '{server_name}' ({url}) is not reachable. Ensure the host application is running with its MCP server enabled, then retry."
            )
        } else {
            format!(
                "Server '{server_name}' could not be started or connected. Verify its command/environment and host application, then retry."
            )
        }
    }
}

pub fn load_config(path: &Path) -> Result<ProxyConfig> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;
    let config: ProxyConfig = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse JSON config: {}", path.display()))?;

    for (name, server) in &config.mcp_servers {
        if server.enabled {
            server.resolve_transport(name)?;
        }
    }

    Ok(config)
}

/// Expands `${VAR}` references using current process environment variables.
/// Undefined variables are preserved verbatim so literal `${...}` values aren't silently eaten.
pub fn expand_env(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find('}') {
            let var_name = &after_open[..end];
            if !var_name.is_empty()
                && var_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                if let Ok(val) = std::env::var(var_name) {
                    out.push_str(&val);
                } else {
                    out.push_str(&rest[start..start + 2 + end + 1]);
                }
                rest = &after_open[end + 1..];
                continue;
            }
        }
        out.push_str("${");
        rest = after_open;
    }

    out.push_str(rest);
    out
}

fn expand_env_map(map: &HashMap<String, String>) -> HashMap<String, String> {
    map.iter()
        .map(|(k, v)| (k.clone(), expand_env(v)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_defined_env_vars_and_preserves_unknown() {
        std::env::set_var("EMP_TEST_VAR", "hello");
        assert_eq!(
            expand_env("prefix-${EMP_TEST_VAR}-${EMP_UNDEFINED_XYZ}"),
            "prefix-hello-${EMP_UNDEFINED_XYZ}"
        );
        std::env::remove_var("EMP_TEST_VAR");
    }

    #[test]
    fn infers_http_and_stdio_transports() {
        let json = r#"{
            "mcpServers": {
                "unreal": {
                    "description": "Unreal Engine",
                    "offlineHint": "Boot Unreal first",
                    "url": "http://127.0.0.1:8000/mcp"
                },
                "godot": {
                    "description": "Godot",
                    "command": "npx",
                    "args": ["--yes", "@tugcantopaloglu/godot-mcp@latest"],
                    "env": { "GODOT_MCP_TOOL_MODE": "compact" }
                }
            }
        }"#;
        let cfg: ProxyConfig = serde_json::from_str(json).unwrap();
        assert!(matches!(
            cfg.mcp_servers["unreal"].resolve_transport("unreal").unwrap(),
            ResolvedTransport::Http { .. }
        ));
        assert!(matches!(
            cfg.mcp_servers["godot"].resolve_transport("godot").unwrap(),
            ResolvedTransport::Stdio { .. }
        ));
        assert_eq!(
            cfg.mcp_servers["unreal"].offline_guidance("unreal"),
            "Boot Unreal first"
        );
    }
}
