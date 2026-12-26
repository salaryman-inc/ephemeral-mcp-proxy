use crate::config::ResolvedTransport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const PREFERRED_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_STDERR_BYTES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone)]
pub enum TransportError {
    /// Upstream could not be reached, session expired, or process died.
    /// Caller should drop this transport and may reconnect on demand.
    ConnectionLost(String),
    /// Upstream responded cleanly with a protocol/application error.
    Protocol(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::ConnectionLost(msg) => write!(f, "{msg}"),
            TransportError::Protocol(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for TransportError {}

pub enum UpstreamTransport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

impl UpstreamTransport {
    pub async fn connect(
        resolved: &ResolvedTransport,
        connect_timeout: Duration,
    ) -> Result<Self, TransportError> {
        let mut transport = match resolved {
            ResolvedTransport::Stdio {
                command,
                args,
                env,
                cwd,
            } => UpstreamTransport::Stdio(
                StdioTransport::spawn(command, args, env, cwd.as_deref())?,
            ),
            ResolvedTransport::Http { url, headers } => {
                UpstreamTransport::Http(HttpTransport::new(url, headers, connect_timeout)?)
            }
        };

        if let Err(err) = transport.handshake(connect_timeout).await {
            transport.close().await;
            return Err(err);
        }

        Ok(transport)
    }

    async fn handshake(&mut self, timeout: Duration) -> Result<(), TransportError> {
        let init_params = json!({
            "protocolVersion": PREFERRED_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "ephemeral-mcp-proxy",
                "version": env!("CARGO_PKG_VERSION")
            }
        });

        let init_result = self
            .request("initialize", Some(init_params), timeout)
            .await?;

        let negotiated_version = init_result
            .get("protocolVersion")
            .and_then(|v| v.as_str())
            .unwrap_or(PREFERRED_PROTOCOL_VERSION)
            .to_string();

        if let UpstreamTransport::Http(http) = self {
            http.set_protocol_version(negotiated_version).await;
        }

        // Send notifications/initialized per MCP spec (best-effort for quirky servers)
        let _ = self
            .notify("notifications/initialized", None, timeout)
            .await;

        Ok(())
    }

    pub async fn is_alive(&self) -> bool {
        match self {
            UpstreamTransport::Stdio(stdio) => stdio.is_alive().await,
            UpstreamTransport::Http(_) => true,
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        match self {
            UpstreamTransport::Stdio(stdio) => stdio.request(method, params, timeout).await,
            UpstreamTransport::Http(http) => http.request(method, params, timeout).await,
        }
    }

    pub async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), TransportError> {
        match self {
            UpstreamTransport::Stdio(stdio) => stdio.notify(method, params).await,
            UpstreamTransport::Http(http) => http.notify(method, params, timeout).await,
        }
    }

    pub async fn close(&mut self) {
        match self {
            UpstreamTransport::Stdio(stdio) => stdio.close().await,
            UpstreamTransport::Http(_) => {}
        }
    }
}

pub struct StdioTransport {
    child: Mutex<Child>,
    pid: Option<u32>,
    io: Mutex<StdioIo>,
    next_id: AtomicU64,
    stderr_tail: Arc<Mutex<String>>,
}

struct StdioIo {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioTransport {
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&str>,
    ) -> Result<Self, TransportError> {
        let mut cmd = build_command(command, args);
        cmd.envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }

        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW prevents flashing console windows when spawning .cmd/node tools.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| {
            TransportError::ConnectionLost(format!("Failed to spawn '{command}': {e}"))
        })?;

        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| {
            TransportError::ConnectionLost(format!("Failed to capture stdin for '{command}'"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            TransportError::ConnectionLost(format!("Failed to capture stdout for '{command}'"))
        })?;
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        if let Some(mut stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            let mut guard = tail.lock().await;
                            guard.push_str(&chunk);
                            if guard.len() > MAX_STDERR_BYTES {
                                let trim_at = guard.len() - MAX_STDERR_BYTES;
                                // Advance to a valid UTF-8 char boundary
                                let mut idx = trim_at;
                                while idx < guard.len() && !guard.is_char_boundary(idx) {
                                    idx += 1;
                                }
                                guard.drain(..idx);
                            }
                        }
                    }
                }
            });
        }

        Ok(Self {
            child: Mutex::new(child),
            pid,
            io: Mutex::new(StdioIo {
                stdin,
                stdout: BufReader::new(stdout),
            }),
            next_id: AtomicU64::new(1),
            stderr_tail,
        })
    }

    pub async fn is_alive(&self) -> bool {
        let mut child = self.child.lock().await;
        matches!(child.try_wait(), Ok(None))
    }

    async fn stderr_suffix(&self) -> String {
        let tail = self.stderr_tail.lock().await;
        let trimmed = tail.trim();
        if trimmed.is_empty() {
            String::new()
        } else {
            format!(" (stderr: {trimmed})")
        }
    }

    pub async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), TransportError> {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: method.to_string(),
            params,
        };
        let payload = serde_json::to_string(&req)
            .map_err(|e| TransportError::Protocol(format!("Failed to serialize notification: {e}")))?;

        let mut io = self.io.lock().await;
        io.stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| TransportError::ConnectionLost(format!("Failed to write to stdin: {e}")))?;
        io.stdin
            .write_all(b"\n")
            .await
            .map_err(|e| TransportError::ConnectionLost(format!("Failed to write newline: {e}")))?;
        io.stdin
            .flush()
            .await
            .map_err(|e| TransportError::ConnectionLost(format!("Failed to flush stdin: {e}")))?;
        Ok(())
    }

    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id_val = Value::from(id);

        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(id_val.clone()),
            method: method.to_string(),
            params,
        };
        let payload = serde_json::to_string(&req)
            .map_err(|e| TransportError::Protocol(format!("Failed to serialize request: {e}")))?;

        let mut io = self.io.lock().await;

        let write_res = tokio::time::timeout(timeout, async {
            io.stdin.write_all(payload.as_bytes()).await?;
            io.stdin.write_all(b"\n").await?;
            io.stdin.flush().await
        })
        .await;

        match write_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let suffix = self.stderr_suffix().await;
                return Err(TransportError::ConnectionLost(format!(
                    "Stdio write failed: {e}{suffix}"
                )));
            }
            Err(_) => {
                return Err(TransportError::ConnectionLost(format!(
                    "Timed out writing '{method}' after {}s",
                    timeout.as_secs()
                )));
            }
        }

        let read_res = tokio::time::timeout(timeout, async {
            let mut line = String::new();
            loop {
                line.clear();
                let n = io.stdout.read_line(&mut line).await.map_err(|e| {
                    TransportError::ConnectionLost(format!("Stdio read failed: {e}"))
                })?;
                if n == 0 {
                    return Err(TransportError::ConnectionLost(
                        "Upstream stdio process closed stdout".to_string(),
                    ));
                }

                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }

                let parsed: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                // Skip server notifications / requests that don't carry our matching id
                match parsed.get("id") {
                    Some(resp_id) if *resp_id == id_val => {}
                    _ => continue,
                }

                if let Some(err) = parsed.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("Unknown JSON-RPC error");
                    let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(-32603);
                    return Err(TransportError::Protocol(format!(
                        "Upstream error (code {code}): {msg}"
                    )));
                }

                return Ok(parsed.get("result").cloned().unwrap_or(json!({})));
            }
        })
        .await;

        match read_res {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(TransportError::ConnectionLost(msg))) => {
                let suffix = self.stderr_suffix().await;
                Err(TransportError::ConnectionLost(format!("{msg}{suffix}")))
            }
            Ok(Err(err)) => Err(err),
            Err(_) => {
                let suffix = self.stderr_suffix().await;
                Err(TransportError::ConnectionLost(format!(
                    "Timed out waiting for '{method}' response after {}s{suffix}",
                    timeout.as_secs()
                )))
            }
        }
    }

    pub async fn close(&mut self) {
        if let Some(pid) = self.pid {
            kill_process_tree(pid);
        }
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            kill_process_tree(pid);
        }
    }
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(not(windows))]
fn kill_process_tree(_pid: u32) {}

#[cfg(windows)]
fn build_command(command: &str, args: &[String]) -> Command {
    let resolved = resolve_windows_command(command);
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    if matches!(ext.as_deref(), Some("cmd") | Some("bat")) {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/D").arg("/C").arg(&resolved).args(args);
        cmd
    } else {
        let mut cmd = Command::new(&resolved);
        cmd.args(args);
        cmd
    }
}

#[cfg(not(windows))]
fn build_command(command: &str, args: &[String]) -> Command {
    let mut cmd = Command::new(command);
    cmd.args(args);
    cmd
}

#[cfg(windows)]
fn resolve_windows_command(command: &str) -> PathBuf {
    let path = Path::new(command);

    // If explicitly pathed or already has an extension, use directly (or check .exe/.cmd/.bat alongside).
    if path.components().count() > 1 || path.extension().is_some() {
        if path.exists() {
            return path.to_path_buf();
        }
        if path.extension().is_none() {
            for ext in ["exe", "cmd", "bat"] {
                let candidate = path.with_extension(ext);
                if candidate.exists() {
                    return candidate;
                }
            }
        }
        return path.to_path_buf();
    }

    // Bare command name (like "npx" or "node"): search PATH preferring .exe, .cmd, .bat
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for ext in ["exe", "cmd", "bat"] {
                let candidate = dir.join(format!("{command}.{ext}"));
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }

    PathBuf::from(command)
}

pub struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<String>,
    next_id: AtomicU64,
}

impl HttpTransport {
    pub fn new(
        url: &str,
        headers: &HashMap<String, String>,
        connect_timeout: Duration,
    ) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| TransportError::ConnectionLost(format!("Failed to build HTTP client: {e}")))?;

        Ok(Self {
            client,
            url: url.to_string(),
            headers: headers.clone(),
            session_id: Mutex::new(None),
            protocol_version: Mutex::new(PREFERRED_PROTOCOL_VERSION.to_string()),
            next_id: AtomicU64::new(1),
        })
    }

    pub async fn set_protocol_version(&self, version: String) {
        let mut guard = self.protocol_version.lock().await;
        *guard = version;
    }

    async fn build_post(&self, timeout: Duration) -> reqwest::RequestBuilder {
        let version = self.protocol_version.lock().await.clone();
        let session = self.session_id.lock().await.clone();

        let mut req = self
            .client
            .post(&self.url)
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", version);

        if let Some(sid) = session {
            req = req.header("Mcp-Session-Id", sid);
        }

        for (k, v) in &self.headers {
            req = req.header(k, v);
        }

        req
    }

    pub async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), TransportError> {
        let body = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: method.to_string(),
            params,
        };

        let resp = self
            .build_post(timeout)
            .await
            .json(&body)
            .send()
            .await
            .map_err(|e| TransportError::ConnectionLost(format!("HTTP notify failed: {e}")))?;

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            *self.session_id.lock().await = Some(sid.to_string());
        }

        Ok(())
    }

    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id_val = Value::from(id);

        let body = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(id_val.clone()),
            method: method.to_string(),
            params,
        };

        let resp = self
            .build_post(timeout)
            .await
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                TransportError::ConnectionLost(format!(
                    "Could not reach {} ({e})",
                    self.url
                ))
            })?;

        let status = resp.status();

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            *self.session_id.lock().await = Some(sid.to_string());
        }

        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let text = resp.text().await.map_err(|e| {
            TransportError::ConnectionLost(format!("Failed to read HTTP response body: {e}"))
        })?;

        if !status.is_success() {
            let msg = format!("HTTP {status} from {}: {}", self.url, text.trim());
            // 404 (expired MCP session) or 502/503/504 indicate a broken/restarted upstream
            if status.as_u16() == 404 || matches!(status.as_u16(), 502 | 503 | 504) {
                return Err(TransportError::ConnectionLost(msg));
            }
            return Err(TransportError::Protocol(msg));
        }

        let parsed = if content_type.contains("text/event-stream")
            || text.trim_start().starts_with("event:")
            || text.trim_start().starts_with("data:")
        {
            parse_sse_response(&text, &id_val)?
        } else {
            serde_json::from_str::<Value>(&text).map_err(|e| {
                TransportError::Protocol(format!(
                    "Invalid JSON response from {}: {e} (body: {})",
                    self.url,
                    truncate(&text, 300)
                ))
            })?
        };

        if let Some(err) = parsed.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("Unknown JSON-RPC error");
            let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(-32603);
            // Treat "Session not found" JSON-RPC errors as ConnectionLost so we reconnect cleanly
            if msg.to_ascii_lowercase().contains("session")
                && msg.to_ascii_lowercase().contains("not found")
            {
                return Err(TransportError::ConnectionLost(format!(
                    "Upstream session expired (code {code}): {msg}"
                )));
            }
            return Err(TransportError::Protocol(format!(
                "Upstream error (code {code}): {msg}"
            )));
        }

        Ok(parsed.get("result").cloned().unwrap_or(json!({})))
    }
}

/// Parses an SSE stream (possibly containing multiple events/notifications) and returns
/// the JSON-RPC response matching `expected_id` (or the last valid JSON-RPC result/error frame).
pub fn parse_sse_response(body: &str, expected_id: &Value) -> Result<Value, TransportError> {
    let mut current_data = Vec::new();
    let mut fallback: Option<Value> = None;

    let mut process_event = |lines: &mut Vec<String>| -> Option<Value> {
        if lines.is_empty() {
            return None;
        }
        let joined = lines.join("\n");
        lines.clear();
        let val: Value = serde_json::from_str(joined.trim()).ok()?;
        if val.get("id") == Some(expected_id) {
            return Some(val);
        }
        if val.get("result").is_some() || val.get("error").is_some() {
            fallback = Some(val);
        }
        None
    };

    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(matched) = process_event(&mut current_data) {
                return Ok(matched);
            }
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            current_data.push(data.trim_start().to_string());
        }
    }

    if let Some(matched) = process_event(&mut current_data) {
        return Ok(matched);
    }

    fallback.ok_or_else(|| {
        TransportError::Protocol(format!(
            "No JSON-RPC response found in SSE body: {}",
            truncate(body, 300)
        ))
    })
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        let mut end = max_len;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_event_sse_and_picks_matching_id() {
        let sse = "\
event: message\n\
data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n\
event: message\n\
data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[{\"name\":\"ping\"}]}}\n\n";

        let val = parse_sse_response(sse, &Value::from(7)).unwrap();
        assert_eq!(val["id"], 7);
        assert_eq!(val["result"]["tools"][0]["name"], "ping");
    }
}
