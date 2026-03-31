// ── Pipedown Desktop — Application Core ──
//
// This is the central module that wires together all components of the
// Tauri desktop application:
//
//   1. **Server Manager** (`server.rs`) — spawns and monitors the pd process
//   2. **System Tray** (`tray.rs`) — macOS menu bar icon and menu
//   3. **IPC Socket** (`ipc.rs`) — bidirectional communication with pd
//   4. **Tauri Plugins** — notifications, autostart, shell
//
// The application lifecycle:
//   1. App starts → show loading splash screen (hidden window)
//   2. Spawn pd server as child process
//   3. Poll health endpoint until server is ready
//   4. Navigate webview to localhost:PORT (the pd dashboard)
//   5. Show the window + create system tray
//   6. Start IPC socket listener
//   7. Start server health monitor (crash recovery)
//   8. On quit → kill pd server → clean up socket → exit
//
// Ref: https://v2.tauri.app/develop/
// Ref: https://docs.rs/tauri/latest/tauri/

// ── Module declarations ──
// Each module handles a specific concern, keeping the codebase organized.
mod ipc;
mod server;
mod tray;

use std::sync::{Arc, Mutex};
use std::sync::atomic::AtomicBool;

// Emitter trait must be in scope for app_handle.emit() to work.
// Ref: https://docs.rs/tauri/latest/tauri/trait.Emitter.html
use tauri::{Emitter, Manager};
use tokio::sync::broadcast;

async fn install_shutdown_signal_handlers(
    app_handle: tauri::AppHandle,
    server_state: Arc<server::ServerState>,
) {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigint = match signal(SignalKind::interrupt()) {
        Ok(stream) => stream,
        Err(e) => {
            log::error!("Failed to install SIGINT handler: {}", e);
            return;
        }
    };
    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(stream) => stream,
        Err(e) => {
            log::error!("Failed to install SIGTERM handler: {}", e);
            return;
        }
    };
    let mut sighup = match signal(SignalKind::hangup()) {
        Ok(stream) => stream,
        Err(e) => {
            log::error!("Failed to install SIGHUP handler: {}", e);
            return;
        }
    };
    let mut sigquit = match signal(SignalKind::quit()) {
        Ok(stream) => stream,
        Err(e) => {
            log::error!("Failed to install SIGQUIT handler: {}", e);
            return;
        }
    };

    tokio::select! {
        _ = sigint.recv() => log::info!("Received SIGINT, shutting down app"),
        _ = sigterm.recv() => log::info!("Received SIGTERM, shutting down app"),
        _ = sighup.recv() => log::info!("Received SIGHUP, shutting down app"),
        _ = sigquit.recv() => log::info!("Received SIGQUIT, shutting down app"),
    }

    server::shutdown_server(&server_state);
    ipc::cleanup_socket();
    app_handle.exit(0);
}

// ── Tauri Commands ──
// These are Rust functions callable from the webview JavaScript via
// `window.__TAURI__.core.invoke('command_name', { args })`.
// Ref: https://v2.tauri.app/develop/calling-rust/

/// Toggle the window's "always on top" (pinned) state.
///
/// Called from the frontend or system tray to pin/unpin the window.
/// When pinned, the window floats above all other windows — useful
/// for monitoring pipeline execution while working in another app.
///
/// # Returns
/// The new pin state (`true` = pinned, `false` = unpinned).
///
/// # Frontend Usage
/// ```javascript
/// // Toggle pin state from JavaScript
/// const isPinned = await window.__TAURI__.core.invoke('toggle_pin');
/// ```
///
/// Ref: https://docs.rs/tauri/latest/tauri/window/struct.Window.html#method.set_always_on_top
#[tauri::command]
async fn toggle_pin(app: tauri::AppHandle) -> Result<bool, String> {
    let pin_state = app.state::<tray::PinState>();
    let mut is_pinned = pin_state
        .0
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;

    *is_pinned = !*is_pinned;

    if let Some(window) = app.get_webview_window("main") {
        window
            .set_always_on_top(*is_pinned)
            .map_err(|e| format!("Failed to set always-on-top: {}", e))?;
    }

    Ok(*is_pinned)
}

/// Send a command to the pd server via the Unix socket IPC channel.
///
/// This allows the frontend to trigger pd operations through the socket
/// instead of (or in addition to) the REST API. Useful for operations
/// that should trigger notifications even when initiated from the UI.
///
/// # Arguments
/// * `command` — The operation to perform (e.g., "run", "test")
/// * `project` — Target project name
/// * `pipe` — Target pipe name (optional for some commands)
///
/// # Frontend Usage
/// ```javascript
/// await window.__TAURI__.core.invoke('send_pd_command', {
///   command: 'run',
///   project: 'my-project',
///   pipe: 'fetch-data'
/// });
/// ```
#[tauri::command]
async fn send_pd_command(
    app: tauri::AppHandle,
    command: String,
    project: String,
    pipe: String,
) -> Result<(), String> {
    let cmd_tx = app.state::<CommandTxState>();
    let ipc_command = ipc::IpcCommand {
        command,
        project,
        pipe,
        input: None,
    };
    ipc::send_command(&cmd_tx.0, &ipc_command)
}

/// Get the current server port.
///
/// The frontend might need this to construct API URLs directly
/// (though typically it just uses relative paths on localhost).
#[tauri::command]
async fn get_server_port(app: tauri::AppHandle) -> Result<u16, String> {
    let server_state = app.state::<Arc<server::ServerState>>();
    server_state
        .port
        .lock()
        .map(|p| *p)
        .map_err(|e| format!("Lock error: {}", e))
}

// ── State Wrappers ──
// Tauri's state management requires types to be unique. We wrap the
// broadcast sender in a newtype so it can be managed alongside other state.

/// Wrapper for the IPC command broadcast sender.
/// Used as Tauri managed state so commands can send messages to pd.
struct CommandTxState(broadcast::Sender<String>);

// ── Application Entry Point ──

/// Build, configure, and run the Tauri application.
///
/// This is the main setup function called from `main.rs`. It:
///   1. Registers all Tauri plugins (notification, autostart, shell)
///   2. Registers Tauri commands (toggle_pin, send_pd_command, etc.)
///   3. Sets up the app lifecycle in the `setup` callback
///   4. Configures window close behavior (hide to tray, not quit)
///   5. Starts the event loop (blocks until app exits)
///
/// Ref: https://v2.tauri.app/develop/
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // ── Build the Tauri Application ──
    tauri::Builder::default()
        // ── Plugin Registration ──
        // Each plugin must be registered before the app starts.
        // The order doesn't matter — they're initialized in parallel.

        // Notification plugin — for native macOS notifications when pipes finish.
        // After registration, use `app.notification().builder()...show()`.
        // Ref: https://v2.tauri.app/plugin/notification/
        .plugin(tauri_plugin_notification::init())
        // Autostart plugin — registers as a macOS LaunchAgent.
        // MacosLauncher::LaunchAgent creates a plist in ~/Library/LaunchAgents/
        // that tells macOS to start this app when the user logs in.
        //
        // The `args` parameter passes CLI flags to the app on auto-launch.
        // We pass an empty array since no special flags are needed.
        //
        // Ref: https://v2.tauri.app/plugin/autostart/
        // Ref: https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![]), // No extra CLI args on auto-launch
        ))
        // Shell plugin — for opening URLs and files in external apps.
        // Used when the pd dashboard's "Edit" button opens a file in VS Code.
        // Ref: https://v2.tauri.app/plugin/shell/
        .plugin(tauri_plugin_shell::init())
        // ── Register Tauri Commands ──
        // These Rust functions become callable from JavaScript.
        // The handler name matches the function name in snake_case.
        // Ref: https://v2.tauri.app/develop/calling-rust/
        .invoke_handler(tauri::generate_handler![
            toggle_pin,
            send_pd_command,
            get_server_port,
        ])
        // ── Application Setup ──
        // This callback runs once after the app window is created but before
        // the event loop starts. It's where we initialize all our custom logic.
        .setup(|app| {
            let app_handle = app.handle().clone();

            // ── Initialize Managed State ──

            // Pin state — tracks whether the window is "always on top"
            app.manage(tray::PinState(Mutex::new(false)));

            // Server state — holds the child process handle and port
            let server_state = Arc::new(server::ServerState {
                process: Arc::new(Mutex::new(None)),
                port: Mutex::new(server::default_port()),
                project_dir: Mutex::new(None),
                shutting_down: AtomicBool::new(false),
            });
            app.manage(Arc::clone(&server_state));

            let signal_handle = app_handle.clone();
            let signal_state = Arc::clone(&server_state);
            tauri::async_runtime::spawn(async move {
                install_shutdown_signal_handlers(signal_handle, signal_state).await;
            });

            // IPC command channel — used to send commands from Tauri to pd.
            // broadcast::channel creates a multi-producer, multi-consumer channel.
            // Capacity of 100 messages should be more than enough — commands
            // are infrequent (user-triggered actions).
            // Ref: https://docs.rs/tokio/latest/tokio/sync/broadcast/fn.channel.html
            let (command_tx, _) = broadcast::channel::<String>(100);
            app.manage(CommandTxState(command_tx.clone()));

            // ── Create System Tray ──
            // Must happen before the async setup because tray creation
            // needs to run on the main thread.
            if let Err(e) = tray::create_tray(&app_handle) {
                log::error!("Failed to create system tray: {}", e);
                // Non-fatal — the app can still work without a tray icon
            }

            // ── Async Startup Sequence ──
            // The rest of setup (spawning pd, health checks, socket server)
            // is async and runs on the tokio runtime that Tauri provides.
            let server_state_clone = Arc::clone(&server_state);
            let app_handle_clone = app_handle.clone();

            tauri::async_runtime::spawn(async move {
                // Step 1: Find a pipedown project directory to serve
                let project_dir = match server::find_project_directory() {
                    Some(dir) => {
                        log::info!("Found pipedown project at: {}", dir.display());
                        dir
                    }
                    None => {
                        log::error!(
                            "No pipedown projects found in ~/.pipedown/projects.json. \
                             Run `pd` in a project directory first to register it."
                        );
                        let _ = app_handle_clone.emit(
                            "server-status",
                            serde_json::json!({
                                "state": "error",
                                "message": "No pipedown projects found. Run `pd` in a project directory first."
                            }),
                        );
                        // Still show the window with the error message
                        if let Some(window) = app_handle_clone.get_webview_window("main") {
                            let _ = window.show();
                        }
                        return;
                    }
                };

                // Store the project directory in state for crash recovery
                if let Ok(mut dir_guard) = server_state_clone.project_dir.lock() {
                    *dir_guard = Some(project_dir.clone());
                }

                // Step 2: Spawn the pd server process
                match server::spawn_server(&project_dir) {
                    Ok(mut child) => {
                        // ── Pipe pd's stdout/stderr to the Tauri console ──
                        // Without this, startup errors from `pd` are silently
                        // swallowed. Capturing and logging them makes debugging
                        // much easier in `tauri dev` and in production logs.
                        //
                        // We take the stdout/stderr handles BEFORE moving the
                        // child into the shared state (can't borrow after move).
                        if let Some(stdout) = child.stdout.take() {
                            tokio::spawn(async move {
                                use tokio::io::{AsyncBufReadExt, BufReader};
                                // Wrap the std::process::ChildStdout in a
                                // tokio-compatible async reader.
                                // Ref: https://docs.rs/tokio/latest/tokio/process/struct.ChildStdout.html
                                let async_stdout = tokio::process::ChildStdout::from_std(stdout)
                                    .expect("Convert stdout to async");
                                let mut lines = BufReader::new(async_stdout).lines();
                                while let Ok(Some(line)) = lines.next_line().await {
                                    log::info!("[pd] {}", line);
                                }
                            });
                        }
                        if let Some(stderr) = child.stderr.take() {
                            tokio::spawn(async move {
                                use tokio::io::{AsyncBufReadExt, BufReader};
                                let async_stderr = tokio::process::ChildStderr::from_std(stderr)
                                    .expect("Convert stderr to async");
                                let mut lines = BufReader::new(async_stderr).lines();
                                while let Ok(Some(line)) = lines.next_line().await {
                                    log::warn!("[pd stderr] {}", line);
                                }
                            });
                        }
                        if let Ok(mut guard) = server_state_clone.process.lock() {
                            *guard = Some(child);
                        }
                    }
                    Err(e) => {
                        log::error!("Failed to spawn pd server: {}", e);
                        let _ = app_handle_clone.emit(
                            "server-status",
                            serde_json::json!({
                                "state": "error",
                                "message": e
                            }),
                        );
                        if let Some(window) = app_handle_clone.get_webview_window("main") {
                            let _ = window.show();
                        }
                        return;
                    }
                }

                // Step 3: Wait for the server to be ready
                let port = server::default_port();
                match server::wait_for_server(port, &app_handle_clone).await {
                    Ok(()) => {
                        // Step 4: Navigate webview to the pd dashboard
                        server::navigate_to_server(&app_handle_clone, port);
                    }
                    Err(e) => {
                        log::error!("Server health check failed: {}", e);
                        // The loading screen already shows the error via events
                        if let Some(window) = app_handle_clone.get_webview_window("main") {
                            let _ = window.show();
                        }
                        return;
                    }
                }

                // Step 5: Start the IPC socket server (runs forever in background)
                let ipc_app_handle = app_handle_clone.clone();
                let ipc_cmd_tx = command_tx.clone();
                tokio::spawn(async move {
                    ipc::start_socket_server(ipc_app_handle, ipc_cmd_tx).await;
                });

                // Step 6: Start the server health monitor (runs forever in background)
                let monitor_state = Arc::clone(&server_state_clone);
                let monitor_handle = app_handle_clone.clone();
                tokio::spawn(async move {
                    server::monitor_server(monitor_state, monitor_handle).await;
                });

                log::info!("Pipedown Desktop fully initialized");
            });

            Ok(())
        })
        // ── Window Close Behavior ──
        // Override the default close behavior: instead of quitting the app,
        // hide the window to the system tray. This is standard for menu bar
        // apps — the tray icon is the primary interface, the window is secondary.
        //
        // The user can quit via the tray menu "Quit Pipedown" item.
        //
        // Ref: https://v2.tauri.app/develop/window-customization/#close-behavior
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // Prevent the default close behavior (which would quit the app)
                api.prevent_close();
                // Hide the window instead — it can be re-shown from the tray
                let _ = window.hide();
            }
        })
        // ── Application Exit ──
        // This runs when the app is actually quitting (via tray menu or OS).
        // We use it to clean up:
        //   1. Kill the pd server child process
        //   2. Remove the IPC socket file
        .build(tauri::generate_context!())
        .expect("Failed to build Tauri application")
        .run(|app_handle, event| {
            // RunEvent::Exit fires when the app is shutting down.
            // This is our last chance to clean up resources.
            // Ref: https://docs.rs/tauri/latest/tauri/enum.RunEvent.html
            if let tauri::RunEvent::Exit = event {
                log::info!("Pipedown Desktop shutting down...");

                // Kill the pd server child process
                if let Some(state) = app_handle.try_state::<Arc<server::ServerState>>() {
                    server::shutdown_server(&state);
                }

                // Remove the IPC socket file
                ipc::cleanup_socket();

                log::info!("Cleanup complete. Goodbye!");
            }
        });
}
