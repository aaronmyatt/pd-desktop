// ── Unix Socket IPC ──
//
// Bidirectional communication channel between the Tauri desktop app and the
// pd server (or any pipedown CLI invocation). Uses a Unix domain socket at
// `/tmp/pipedown.sock` with newline-delimited JSON messages.
//
// **Message flow:**
//
//   pd server → Tauri:
//     Events like "pipe run completed", "LLM action finished", "test results ready"
//     → Tauri fires native macOS notifications
//
//   Tauri → pd server:
//     Commands like "run this pipe", "trigger test", "open project"
//     → pd executes the operation and sends back results
//
// **Protocol:**
//   Each message is a single JSON object followed by a newline (`\n`).
//   Messages are framed by newlines — no length prefix, no binary framing.
//   This keeps it simple and debuggable with standard Unix tools:
//     echo '{"type":"ping"}' | nc -U /tmp/pipedown.sock
//
// **Graceful degradation:**
//   If the socket doesn't exist (Tauri not running), the pd server's
//   socket writes silently fail — no crash, no error messages. This is
//   critical because pd must work standalone without Tauri.
//
// Ref: https://docs.rs/tokio/latest/tokio/net/struct.UnixListener.html
// Ref: https://man7.org/linux/man-pages/man7/unix.7.html

use std::path::Path;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::broadcast;

// ── Constants ──

/// Path to the Unix domain socket file.
/// `/tmp/` is used because:
///   1. It's writable by all users (no permission issues)
///   2. It's cleaned up on reboot (no stale sockets after crashes)
///   3. It's the conventional location for IPC sockets on macOS/Linux
///
/// Note: If multiple users run Pipedown, they'd need unique socket paths.
/// For now, single-user is assumed.
pub const SOCKET_PATH: &str = "/tmp/pipedown.sock";

// ── Message Types ──

/// An event message sent FROM the pd server TO the Tauri app.
///
/// These events trigger native macOS notifications and can also be
/// forwarded to the webview via Tauri's event system.
///
/// # Event Types
/// - `run_start` — A pipe is about to begin executing
/// - `run_complete` — A pipe finished executing (success or failure)
/// - `llm_complete` — An LLM action (describe, schema, code) finished
/// - `test_complete` — Project tests finished running
/// - `pack_complete` — Pipeline packaging finished
/// - `error` — An operation encountered an error
/// - `ping` — Health check / keepalive (no notification)
///
/// Ref: https://serde.rs/enum-representations.html (tagged enum serialization)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEvent {
    /// The event type identifier (e.g., "run_complete", "llm_complete")
    #[serde(rename = "type")]
    pub event_type: String,

    /// Human-readable title for the notification (e.g., "Pipe Run Complete")
    #[serde(default)]
    pub title: String,

    /// Detailed message body (e.g., "fetchData completed in 2.3s")
    #[serde(default)]
    pub message: String,

    /// The project name this event relates to (for context in notifications)
    #[serde(default)]
    pub project: String,

    /// The pipe name this event relates to
    #[serde(default)]
    pub pipe: String,

    /// Whether the operation succeeded
    #[serde(default = "default_true")]
    pub success: bool,
}

/// Default for the `success` field — operations are assumed successful
/// unless explicitly marked otherwise.
fn default_true() -> bool {
    true
}

/// A command message sent FROM the Tauri app TO the pd server.
///
/// These allow the desktop app to trigger pd operations without going
/// through the web UI — for example, from the system tray menu or
/// from a keyboard shortcut.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcCommand {
    /// The command to execute (e.g., "run", "test", "open")
    pub command: String,

    /// Target project name
    #[serde(default)]
    pub project: String,

    /// Target pipe name
    #[serde(default)]
    pub pipe: String,

    /// Optional input data (JSON string)
    #[serde(default)]
    pub input: Option<String>,
}

/// A channel sender for broadcasting commands to connected pd clients.
/// The pd server connects and listens for these commands.
pub type CommandSender = broadcast::Sender<String>;

// ── Socket Server ──

/// Start the Unix domain socket server.
///
/// This creates the socket at `/tmp/pipedown.sock` and listens for
/// incoming connections. Each connection is handled in its own tokio task.
///
/// The server runs for the lifetime of the Tauri app. When a new
/// connection arrives, it:
///   1. Reads newline-delimited JSON messages (pd → Tauri events)
///   2. Subscribes to the command broadcast channel (Tauri → pd commands)
///   3. Handles both directions concurrently using tokio::select!
///
/// # Arguments
/// * `app_handle` — Tauri app handle for emitting events and sending notifications
/// * `command_tx` — Broadcast sender for outgoing commands to pd
///
/// # Cleanup
/// The socket file is removed before binding to handle stale sockets
/// from a previous crash (where cleanup didn't run).
///
/// Ref: https://docs.rs/tokio/latest/tokio/net/struct.UnixListener.html#method.bind
pub async fn start_socket_server(
    app_handle: AppHandle,
    command_tx: CommandSender,
) {
    // Remove any stale socket file from a previous run.
    // This handles the case where the app crashed without cleanup.
    if Path::new(SOCKET_PATH).exists() {
        let _ = std::fs::remove_file(SOCKET_PATH);
    }

    // Bind the Unix domain socket
    let listener = match UnixListener::bind(SOCKET_PATH) {
        Ok(l) => {
            log::info!("IPC socket listening at {}", SOCKET_PATH);
            l
        }
        Err(e) => {
            log::error!("Failed to bind IPC socket at {}: {}", SOCKET_PATH, e);
            return;
        }
    };

    // Accept connections in a loop. Each connection gets its own task.
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let app = app_handle.clone();
                let cmd_tx = command_tx.clone();

                // Spawn a task per connection so multiple pd instances
                // (or diagnostic tools) can connect simultaneously.
                tokio::spawn(async move {
                    handle_connection(stream, app, cmd_tx).await;
                });
            }
            Err(e) => {
                log::error!("Failed to accept IPC connection: {}", e);
            }
        }
    }
}

/// Handle a single socket connection.
///
/// Reads incoming events (pd → Tauri) and writes outgoing commands
/// (Tauri → pd) concurrently. The connection stays open until the
/// remote end disconnects.
///
/// # Protocol
/// - Incoming: one JSON object per line, parsed as `IpcEvent`
/// - Outgoing: one JSON object per line, serialized from `IpcCommand`
///
/// Ref: https://docs.rs/tokio/latest/tokio/io/struct.BufReader.html
async fn handle_connection(
    stream: tokio::net::UnixStream,
    app_handle: AppHandle,
    command_tx: CommandSender,
) {
    // Split the stream into read and write halves so we can handle
    // both directions concurrently without borrowing conflicts.
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();

    // Subscribe to the command broadcast channel.
    // This receives commands that the Tauri app wants to send to pd.
    let mut cmd_rx = command_tx.subscribe();

    loop {
        // tokio::select! runs whichever branch completes first.
        // This allows us to simultaneously:
        //   1. Read events from pd (incoming)
        //   2. Forward commands to pd (outgoing)
        //
        // Ref: https://docs.rs/tokio/latest/tokio/macro.select.html
        tokio::select! {
            // ── Incoming: pd → Tauri ──
            result = buf_reader.read_line(&mut line) => {
                match result {
                    Ok(0) => {
                        // EOF — remote end closed the connection
                        log::debug!("IPC connection closed by remote");
                        break;
                    }
                    Ok(_) => {
                        // Parse the JSON event and handle it
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            handle_incoming_event(trimmed, &app_handle);
                        }
                        line.clear();
                    }
                    Err(e) => {
                        log::error!("IPC read error: {}", e);
                        break;
                    }
                }
            }

            // ── Outgoing: Tauri → pd ──
            result = cmd_rx.recv() => {
                match result {
                    Ok(cmd_json) => {
                        // Write the command as a newline-delimited JSON message
                        let msg = format!("{}\n", cmd_json);
                        if let Err(e) = writer.write_all(msg.as_bytes()).await {
                            log::error!("IPC write error: {}", e);
                            break;
                        }
                    }
                    Err(e) => {
                        log::error!("Command channel error: {}", e);
                        break;
                    }
                }
            }
        }
    }
}

/// Process an incoming event from the pd server.
///
/// Parses the JSON, determines the event type, and dispatches
/// the appropriate action:
///   - Fire a native macOS notification for completion events
///   - Forward the event to the webview via Tauri's event system
///   - Log the event for debugging
///
/// # Arguments
/// * `json_str` — The raw JSON string (one line, already trimmed)
/// * `app_handle` — For sending notifications and emitting webview events
fn handle_incoming_event(json_str: &str, app_handle: &AppHandle) {
    // Parse the JSON into our IpcEvent struct.
    // If parsing fails, log the error and skip — don't crash the connection.
    let event: IpcEvent = match serde_json::from_str(json_str) {
        Ok(e) => e,
        Err(e) => {
            log::warn!("Failed to parse IPC event: {} — raw: {}", e, json_str);
            return;
        }
    };

    log::info!(
        "IPC event received: type={}, project={}, pipe={}",
        event.event_type,
        event.project,
        event.pipe
    );

    // ── Dispatch by event type ──
    match event.event_type.as_str() {
        // Start and completion events → fire native macOS notification.
        // `run_start` notifies the user that a pipe has begun executing;
        // the corresponding `run_complete` arrives when it finishes.
        "run_start" | "run_complete" | "llm_complete" | "test_complete" | "pack_complete" => {
            send_notification(app_handle, &event);
        }

        // Error events → fire notification with error styling
        "error" => {
            send_notification(app_handle, &event);
        }

        // Ping/keepalive — no action needed, just log
        "ping" => {
            log::debug!("IPC ping received");
        }

        // Unknown event type — log for debugging
        other => {
            log::debug!("Unknown IPC event type: {}", other);
        }
    }

    // Forward ALL events to the webview so the frontend can react
    // (e.g., refresh data, show in-app toast, update status indicators).
    // The frontend can listen via: window.__TAURI__.event.listen('pd-event', ...)
    let _ = app_handle.emit("pd-event", &event);
}

/// Send a native macOS notification for a pd server event.
///
/// Uses the Tauri notification plugin which wraps macOS's
/// UserNotifications framework. Notifications appear in the
/// system notification center and as banner/alert popups.
///
/// # Arguments
/// * `app_handle` — Tauri app handle (needed by the notification plugin)
/// * `event` — The IPC event containing title and message
///
/// Ref: https://v2.tauri.app/plugin/notification/
/// Ref: https://developer.apple.com/documentation/usernotifications
fn send_notification(app_handle: &AppHandle, event: &IpcEvent) {
    use tauri_plugin_notification::NotificationExt;

    // Build the notification title — use the event's title if provided,
    // otherwise generate one from the event type.
    let title = if event.title.is_empty() {
        format_event_title(&event.event_type, event.success)
    } else {
        event.title.clone()
    };

    // Build the notification body — include project/pipe context if available.
    let body = if event.message.is_empty() {
        if !event.pipe.is_empty() {
            format!("{} / {}", event.project, event.pipe)
        } else if !event.project.is_empty() {
            event.project.clone()
        } else {
            String::from("Operation completed")
        }
    } else {
        event.message.clone()
    };

    // Fire the notification. Errors are logged but don't crash the app —
    // notification permission might not be granted yet.
    if let Err(e) = app_handle
        .notification()
        .builder()
        .title(&title)
        .body(&body)
        .show()
    {
        log::error!("Failed to send notification: {}", e);
    }
}

/// Generate a human-readable notification title from an event type string.
///
/// # Examples
/// - `"run_complete"` + success → "Pipe Run Complete"
/// - `"run_complete"` + failure → "Pipe Run Failed"
/// - `"llm_complete"` + success → "LLM Action Complete"
fn format_event_title(event_type: &str, success: bool) -> String {
    let action = match event_type {
        // `run_start` always carries an explicit title from the TypeScript side,
        // so this fallback rarely fires — but it's here for completeness.
        "run_start" => return String::from("Pipe Run Starting"),
        "run_complete" => "Pipe Run",
        "llm_complete" => "LLM Action",
        "test_complete" => "Tests",
        "pack_complete" => "Pack",
        "error" => return String::from("Pipedown Error"),
        _ => "Operation",
    };

    let status = if success { "Complete" } else { "Failed" };
    format!("{} {}", action, status)
}

/// Send a command to all connected pd server instances via the broadcast channel.
///
/// This is called from Tauri commands (invoked by the UI or tray menu)
/// to trigger operations in the pd server without going through the REST API.
///
/// # Arguments
/// * `command_tx` — The broadcast sender channel
/// * `command` — The command to serialize and send
///
/// # Returns
/// `Ok(())` if the command was sent, `Err` if serialization or sending fails.
pub fn send_command(
    command_tx: &CommandSender,
    command: &IpcCommand,
) -> Result<(), String> {
    let json = serde_json::to_string(command)
        .map_err(|e| format!("Failed to serialize IPC command: {}", e))?;

    command_tx
        .send(json)
        .map_err(|e| format!("No pd server connected to receive command: {}", e))?;

    Ok(())
}

/// Clean up the socket file on shutdown.
///
/// Called when the Tauri app exits to remove the socket file.
/// Without this, the next app launch would find a stale socket
/// (though start_socket_server handles that case too).
pub fn cleanup_socket() {
    if Path::new(SOCKET_PATH).exists() {
        match std::fs::remove_file(SOCKET_PATH) {
            Ok(_) => log::info!("Cleaned up IPC socket at {}", SOCKET_PATH),
            Err(e) => log::warn!("Failed to clean up IPC socket: {}", e),
        }
    }
}
