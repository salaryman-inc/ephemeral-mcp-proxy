# ephemeral-mcp-proxy

> Lightweight local Rust MCP proxy for intermittently running desktop apps. Lazily connects and reconnects on demand with custom offline hints.

Built for local workflows where desktop apps (like **Unreal Engine**, **Blender**, or **Godot**) are only open when you're actively working in them — without noisy startup errors, background daemons, OAuth bloat, or dead connections when an editor restarts mid-session.

## How It Works

1. **Zero eager connections on startup:** `ephemeral-mcp-proxy` reads your config file and responds immediately to your MCP host (`initialize` + `tools/list`), exposing only **3 lightweight meta-tools**:
   - `list_servers` — Lists configured servers, descriptions, current status (`idle`, `connected`, `offline`), and offline hints.
   - `get_server_tools` — Lazily connects to a server on demand (or reconnects if previously offline) and returns its full tool schemas.
   - `call_server_tool` — Executes an upstream tool, lazily connecting or transparently recovering if an HTTP session expired after an editor restart.
2. **Custom `offlineHint` per server:** When an upstream app isn't open, tool calls return a clear error containing your configured `offlineHint` so the agent knows to boot up (or ask you to boot up) the app first.
3. **Instant dynamic reconnect:** No retry cap and no session restart needed. Open Unreal Engine an hour into a chat, call `get_server_tools` or `call_server_tool`, and it connects immediately. Close and reopen the editor, and the next tool call transparently re-establishes the MCP session.
4. **Automatic config reload:** Editing your `config.json` takes effect on the next tool call without restarting the proxy or dropping unaffected connections.

## Installation

```bash
cargo install --path .
```

## Configuration

Create a JSON config file (for example `~/.config/ephemeral-mcp-proxy/config.json`):

```json
{
  "mcpServers": {
    "unreal-engine": {
      "description": "Unreal Engine Editor MCP for inspecting and editing the open Unreal project.",
      "offlineHint": "Unreal Engine Editor is not running (http://127.0.0.1:8000/mcp refused connection). Launch Unreal Engine Editor with the MCP plugin enabled, then retry.",
      "url": "http://127.0.0.1:8000/mcp",
      "connectTimeoutSecs": 3,
      "toolTimeoutSecs": 120
    },
    "blender": {
      "description": "Blender MCP for inspecting scenes, running bpy Python code, and searching Blender docs.",
      "offlineHint": "Start Blender with the Blender Lab MCP add-on enabled (localhost:9876), then retry.",
      "command": "blender-mcp",
      "connectTimeoutSecs": 15,
      "toolTimeoutSecs": 300
    },
    "godot": {
      "description": "Godot 4.x MCP (compact mode) for inspecting and editing Godot projects and scenes.",
      "offlineHint": "Ensure Godot is installed and retry. For live editor tools, open the Godot Editor first.",
      "command": "npx",
      "args": ["--yes", "@tugcantopaloglu/godot-mcp@latest"],
      "env": {
        "GODOT_MCP_TOOL_MODE": "compact"
      },
      "connectTimeoutSecs": 45,
      "toolTimeoutSecs": 120
    }
  }
}
```

### Supported Server Fields

| Field | Required | Default | Description |
| --- | --- | --- | --- |
| `description` | Yes | — | Shown to agents in `get_server_tools` / `call_server_tool` / `list_servers` |
| `offlineHint` | No | Auto-generated | Custom guidance returned to agents when the server cannot be reached |
| `url` | For HTTP | — | Streamable HTTP MCP endpoint URL (`type: "http"` inferred automatically) |
| `headers` | No | `{}` | Extra HTTP headers (supports `${ENV_VAR}` expansion) |
| `command` | For stdio | — | Stdio executable (Windows `.cmd`/`.bat` shims like `npx` are resolved automatically) |
| `args` | No | `[]` | Command arguments (supports `${ENV_VAR}` expansion) |
| `env` | No | `{}` | Extra environment variables (supports `${ENV_VAR}` expansion) |
| `cwd` | No | — | Working directory for stdio process |
| `enabled` | No | `true` | Set to `false` to disable a server without deleting it |
| `connectTimeoutSecs` | No | `5` (HTTP) / `30` (stdio) | Timeout for initial connect, MCP `initialize`, and `tools/list` |
| `toolTimeoutSecs` | No | `120` | Timeout per upstream `tools/call` |

## Registering in an MCP Client

Works identically on **Windows, macOS, and Linux** (`~/` and `${ENV_VAR}` paths are expanded automatically). Pass the config path as the first argument (or set `EPHEMERAL_MCP_CONFIG`):

**macOS / Linux:**

```json
{
  "mcpServers": {
    "ephemeral-mcp-proxy": {
      "command": "ephemeral-mcp-proxy",
      "args": ["~/.config/ephemeral-mcp-proxy/config.json"]
    }
  }
}
```

**Windows:**

```json
{
  "mcpServers": {
    "ephemeral-mcp-proxy": {
      "command": "ephemeral-mcp-proxy",
      "args": ["C:\\Users\\you\\.config\\ephemeral-mcp-proxy\\config.json"]
    }
  }
}
```
