# Pipedown Desktop

A native macOS desktop application that wraps the [Pipedown](https://github.com/niceguyyo/pipedown) dashboard in a Tauri v2 shell. It runs the `pd` server as a managed child process and adds native OS integration: menu bar icon, always-on-top pinning, notifications, auto-start on login, and bidirectional Unix socket IPC.

## Architecture

```
Tauri App (Rust)                     pd Server (Deno)
┌────────────────────┐               ┌──────────────────┐
│  System Tray       │               │  buildandserve.ts │
│  Window Manager    │◄──webview────►│  REST API + SSE   │
│  Notification Hub  │               │  Mithril.js UI    │
│  IPC Socket Server │◄──socket─────►│  Socket Client    │
│  Auto-start Agent  │               │  File Watcher     │
└────────────────────┘               └──────────────────┘
         │ (child process)                    ▲
         └────────────────────────────────────┘
```

The Tauri app spawns `pd` (with no arguments) in the first registered pipedown project directory. The existing Mithril.js dashboard loads unmodified in the Tauri webview at `http://127.0.0.1:8888`.

## Prerequisites

- **macOS** 10.15+
- **Rust** toolchain (`cargo`) — install via `rustup` or Homebrew
- **Node.js** 18+ and npm
- **Deno** 2.x
- **pd** CLI installed: `deno install -Arfg -n pd jsr:@pd/pdcli`
- At least one registered pipedown project (`cd your-project && pd` to register)

## Quick Start

```bash
# Install dependencies
npm install

# Run in development mode (with hot reload)
npm run dev

# Build for production (.app + .dmg)
npm run build
```

## Features

### Menu Bar Icon (System Tray)
The app runs as a macOS menu bar application. The tray icon provides:
- **Show / Hide Window** — toggle the dashboard window
- **Pin Window** — keep the window always-on-top (floating above other apps)
- **Start at Login** — toggle auto-start via macOS LaunchAgent
- **Quit Pipedown** — stop the pd server and exit

Clicking the tray icon toggles window visibility. Closing the window hides it to the tray (doesn't quit).

### Native Notifications
macOS notifications are fired when operations complete:
- Pipe runs (full or step-level)
- LLM actions (describe, schema, code generation)
- Test runs
- Pack operations

Notifications work via Unix socket IPC — the pd server sends events to the Tauri app after each operation.

### Always-on-Top (Pin)
Toggle from the tray menu or programmatically via:
```javascript
const isPinned = await window.__TAURI__.core.invoke('toggle_pin');
```

### Auto-Start on Login
When enabled (via tray menu), creates a macOS LaunchAgent at `~/Library/LaunchAgents/` that starts the app on login/restart.

### Bidirectional Socket IPC
Unix domain socket at `/tmp/pipedown.sock` with newline-delimited JSON:

**pd → Tauri** (events):
```json
{"type": "run_complete", "project": "myproj", "pipe": "fetch", "success": true, "message": "..."}
```

**Tauri → pd** (commands):
```json
{"command": "run", "project": "myproj", "pipe": "fetchData"}
```

Test with standard Unix tools:
```bash
echo '{"type":"ping"}' | nc -U /tmp/pipedown.sock
```

### Server Crash Recovery
The app monitors the pd child process and automatically restarts it if it crashes.

## Project Structure

```
pd-desktop/
├── src/                          # Frontend (loading splash screen)
│   └── index.html                # Shown while pd server boots
├── src-tauri/                    # Rust backend
│   ├── src/
│   │   ├── main.rs               # Entry point
│   │   ├── lib.rs                # App setup, plugins, lifecycle
│   │   ├── server.rs             # pd process management + health checks
│   │   ├── tray.rs               # macOS menu bar icon + menu
│   │   └── ipc.rs                # Unix socket IPC server
│   ├── capabilities/
│   │   └── default.json          # Tauri permission grants
│   ├── icons/                    # App + tray icons
│   ├── Cargo.toml                # Rust dependencies
│   ├── build.rs                  # Tauri build script
│   └── tauri.conf.json           # App configuration
├── package.json                  # npm scripts + Tauri CLI
└── README.md
```

## Tauri Commands (JS → Rust)

Available from the webview via `window.__TAURI__.core.invoke()`:

| Command | Arguments | Returns | Description |
|---------|-----------|---------|-------------|
| `toggle_pin` | none | `bool` | Toggle always-on-top, returns new state |
| `send_pd_command` | `command`, `project`, `pipe` | `()` | Send command to pd via socket |
| `get_server_port` | none | `u16` | Get the pd server's port number |

## Configuration

The pd server port defaults to 8888 (configurable in `server.rs`). The server discovers projects from `~/.pipedown/projects.json` and starts in the first valid project directory.

## Troubleshooting

**App shows loading screen indefinitely:**
- Ensure `pd` is installed and in PATH: `which pd`
- Ensure at least one project is registered: `cat ~/.pipedown/projects.json`
- Check if port 8888 is in use: `lsof -i :8888`
- Try running `pd` manually in a project directory

**No notifications appearing:**
- Check macOS notification permissions: System Settings → Notifications → Pipedown Desktop
- Ensure the socket exists while the app runs: `ls -la /tmp/pipedown.sock`

**Tray icon not visible:**
- Check if the app is running: `ps aux | grep pd-desktop`
- The icon uses template mode — it adapts to dark/light mode automatically

## Development

```bash
# Run with Rust debug output
RUST_LOG=debug npm run dev

# Check Rust code
cargo check --manifest-path src-tauri/Cargo.toml

# Build release
npm run build
```

The built `.app` bundle is at `src-tauri/target/release/bundle/macos/Pipedown Desktop.app`.

## License

ISC
