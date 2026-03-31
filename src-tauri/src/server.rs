// ── Server Process Manager ──
//
// This module is responsible for the entire lifecycle of the `pd` server:
//
//   1. **Discover** a pipedown project directory from ~/.pipedown/projects.json
//   2. **Spawn** the `pd` CLI as a child process (which starts buildandserve.ts)
//   3. **Health-check** by polling GET /api/projects until the server responds
//   4. **Monitor** the process and restart it if it crashes unexpectedly
//   5. **Shutdown** gracefully by sending SIGTERM when the Tauri app exits
//
// The pd server is a Deno HTTP server that serves the Mithril.js dashboard
// and REST API on http://127.0.0.1:PORT (default 8888).
//
// Ref: https://doc.rust-lang.org/std/process/struct.Command.html
// Ref: https://docs.rs/tokio/latest/tokio/process/index.html
// Ref: https://docs.rs/reqwest/latest/reqwest/

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager};

// ── Constants ──

/// Default port that the pd server listens on.
/// The pd server's `findOpenPort()` function starts searching from 8888
/// and increments if the port is occupied.
/// Ref: buildandserve.ts line ~247: `function findOpenPort(defaultPort = 8000)`
/// Note: The default in the actual code is 8888 when called from serve().
const DEFAULT_PORT: u16 = 8888;

/// Maximum number of health-check attempts before giving up.
/// At 500ms intervals, 60 attempts = 30 seconds timeout.
const MAX_HEALTH_CHECK_ATTEMPTS: u32 = 60;

/// Delay between health-check polls in milliseconds.
const HEALTH_CHECK_INTERVAL_MS: u64 = 500;

/// Delay before attempting to restart a crashed server, in seconds.
const RESTART_DELAY_SECS: u64 = 2;

// ── Types ──

/// Represents a single project entry in ~/.pipedown/projects.json.
/// The registry file is a JSON array of these objects.
///
/// Example entry:
/// ```json
/// { "name": "pd-assist", "path": "/Users/aaron/pipes/pd-assist" }
/// ```
///
/// Ref: pdCli/mod.ts lines 115-152 (registerProject function)
#[derive(Debug, Deserialize, Clone)]
#[allow(dead_code)] // `name` is present in the JSON schema but we only use `path`
pub struct ProjectEntry {
    /// Human-readable project name (often the directory basename)
    pub name: String,
    /// Absolute filesystem path to the project directory
    pub path: String,
}

/// Thread-safe handle to the pd server child process.
/// Wrapped in Arc<Mutex<>> so it can be shared between the main thread
/// (for spawning/killing) and the monitor thread (for crash detection).
///
/// Ref: https://doc.rust-lang.org/std/sync/struct.Mutex.html
pub type ServerHandle = Arc<Mutex<Option<Child>>>;

/// Holds all server-related state that needs to be shared across the app.
/// Stored as Tauri managed state via `app.manage()`.
///
/// Ref: https://v2.tauri.app/develop/state-management/
pub struct ServerState {
    /// Handle to the child process (None if not yet started or after cleanup)
    pub process: ServerHandle,
    /// The port the server is running on
    pub port: Mutex<u16>,
    /// The project directory the server was started in
    pub project_dir: Mutex<Option<PathBuf>>,
    /// True once shutdown has begun so monitors stop restarting the server.
    pub shutting_down: AtomicBool,
}

// ── Project Discovery ──

/// Read the pipedown project registry and return the first valid project path.
///
/// The registry lives at `~/.pipedown/projects.json` and is maintained by the
/// `pd` CLI — every time you run `pd` in a directory, it registers that
/// directory as a project.
///
/// We pick the first project whose path actually exists on disk, since entries
/// can become stale if directories are moved or deleted.
///
/// # Returns
/// - `Some(PathBuf)` — path to the first valid project directory
/// - `None` — if no registry exists or no valid project paths found
///
/// Ref: pdCli/mod.ts lines 115-152 (registerProject writes this file)
pub fn find_project_directory() -> Option<PathBuf> {
    // Construct the path: $HOME/.pipedown/projects.json
    let home = dirs::home_dir()?;
    let registry_path = home.join(".pipedown").join("projects.json");

    // Read and parse the registry file
    let contents = std::fs::read_to_string(&registry_path).ok()?;
    let projects: Vec<ProjectEntry> = serde_json::from_str(&contents).ok()?;

    // Return the first project whose directory still exists on disk.
    // This handles the case where a user has deleted or moved a project
    // but the registry hasn't been cleaned up yet.
    projects
        .into_iter()
        .map(|p| PathBuf::from(p.path))
        .find(|p| p.exists() && p.is_dir())
}

// ── Server Lifecycle ──

/// Candidate directories to search for the `pd` and `deno` executables.
///
/// macOS GUI apps (launched from Finder, the Dock, or login items) do NOT
/// inherit the user's shell PATH. Binaries installed by Deno (`~/.deno/bin`),
/// Homebrew (`/opt/homebrew/bin`), or nvm (`~/.nvm/versions/...`) are
/// invisible to the app unless we add them explicitly.
///
/// We build a PATH string by merging the current process PATH, the user's
/// login-shell PATH, and a few common user/system bin directories before
/// injecting it into the child process environment. That lets `pd` and any
/// downstream CLI tools inherit the same command resolution users expect in
/// their shell.
///
/// Ref: https://developer.apple.com/forums/thread/13143 (macOS PATH for GUI apps)
/// Ref: https://doc.rust-lang.org/std/process/struct.Command.html#method.env
fn build_path_for_child() -> String {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut path_entries = Vec::<PathBuf>::new();
    let mut seen = HashSet::<PathBuf>::new();

    let mut push_paths = |raw_path: &str| {
        for entry in std::env::split_paths(raw_path) {
            if entry.as_os_str().is_empty() || !entry.exists() {
                continue;
            }

            if seen.insert(entry.clone()) {
                path_entries.push(entry);
            }
        }
    };

    if let Some(existing_path) = std::env::var_os("PATH") {
        push_paths(&existing_path.to_string_lossy());
    }

    if let Some(login_shell_path) = read_login_shell_path() {
        push_paths(&login_shell_path);
    }

    // Candidate dirs in priority order.
    // Each entry is checked for existence before being added.
    let candidates = vec![
        format!("{}/.local/bin", home),
        // Deno installs pd and deno itself here
        format!("{}/.deno/bin", home),
        format!("{}/.cargo/bin", home),
        format!("{}/bin", home),
        // Homebrew on Apple Silicon
        "/opt/homebrew/bin".to_string(),
        "/opt/homebrew/sbin".to_string(),
        // Homebrew on Intel Mac
        "/usr/local/bin".to_string(),
        "/usr/local/sbin".to_string(),
        // Standard system paths always needed
        "/usr/bin".to_string(),
        "/bin".to_string(),
        "/usr/sbin".to_string(),
        "/sbin".to_string(),
    ];

    // Collect existing directories into a colon-separated PATH string.
    // Non-existent directories are silently skipped.
    for candidate in candidates {
        let candidate_path = PathBuf::from(candidate);
        if candidate_path.exists() && seen.insert(candidate_path.clone()) {
            path_entries.push(candidate_path);
        }
    }

    std::env::join_paths(path_entries)
        .map(|paths| paths.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".to_string())
}

fn read_login_shell_path() -> Option<String> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|value| Path::new(value).exists())
        .unwrap_or_else(|| "/bin/zsh".to_string());

    let output = Command::new(shell)
        .args(["-ilc", "printf '%s' \"$PATH\""])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8(output.stdout).ok()?;
    let login_path = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())?
        .trim()
        .to_string();

    if login_path.is_empty() {
        None
    } else {
        Some(login_path)
    }
}

/// Find the absolute path to the `pd` executable.
///
/// `pd` is a shell script installed by `deno install`. We look in the
/// known Deno bin directory first, then fall back to searching PATH.
///
/// # Returns
/// - `Ok(PathBuf)` — absolute path to the pd script
/// - `Err(String)` — helpful error message if pd is not found
fn find_pd_executable() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or("Cannot determine home directory")?;

    // Primary location: ~/.deno/bin/pd (standard deno install location)
    let deno_bin = home.join(".deno").join("bin").join("pd");
    if deno_bin.exists() {
        log::info!("Found pd at {}", deno_bin.display());
        return Ok(deno_bin);
    }

    // Fallback: search each candidate PATH directory
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let candidate = PathBuf::from(dir).join("pd");
        if candidate.exists() {
            log::info!("Found pd at {}", candidate.display());
            return Ok(candidate);
        }
    }

    Err(format!(
        "Could not find `pd` executable. Searched ~/.deno/bin/pd and common PATH locations. \
         Install with: deno install -Arfg -n pd jsr:@pd/pdcli"
    ))
}

/// Spawn the `pd` server as a child process.
///
/// This runs `pd` with no arguments from `project_dir`, which triggers:
///   pdCli/mod.ts → `defaultCommand` → `serve(input)` (buildandserve.ts)
///   → HTTP dashboard on port 8888.
///
/// ## macOS PATH problem
/// GUI apps on macOS start with a minimal PATH that excludes `~/.deno/bin`
/// and Homebrew paths. `pd` is a shell script that calls `deno run`, so
/// both `pd` and `deno` must be findable. We solve this by:
///   1. Resolving the absolute path to `pd` directly
///   2. Injecting a rich PATH (including `~/.deno/bin`) into the child env
///      so `deno` (called by the pd shell script) can also be found
///
/// # Arguments
/// * `project_dir` — The working directory for pd. Becomes the current project.
///
/// # Returns
/// The spawned child process handle, or an error string if spawning fails.
///
/// Ref: https://doc.rust-lang.org/std/process/struct.Command.html
pub fn spawn_server(project_dir: &PathBuf) -> Result<Child, String> {
    log::info!(
        "Spawning pd server in directory: {}",
        project_dir.display()
    );

    // Resolve the absolute path to `pd` so we don't rely on PATH.
    let pd_path = find_pd_executable()?;

    // Build an enriched PATH string for the child process.
    // The pd shell script calls `exec deno run ...`, so `deno` must also
    // be findable within this PATH.
    let child_path = build_path_for_child();
    log::info!("Child process PATH: {}", child_path);

    // Spawn `pd` with no arguments. The pd CLI pipeline (pdCli/mod.ts):
    //   1. pdInit() — ensures ~/.pd exists
    //   2. scaffoldTemplates() — creates templates/ if missing
    //   3. registerProject() — registers cwd in ~/.pipedown/projects.json
    //   4. gatherProjectContext() — walks .md files in cwd
    //   5. checkMinFlags(["none"], defaultCommand) → serve() — starts dashboard
    //
    // Ref: pdCli/mod.ts lines 209-235
    let mut command = Command::new(&pd_path);
    command
        .current_dir(project_dir)
        // Inject the enriched PATH so `deno` is findable when the pd
        // shell script calls `exec deno run ...`.
        // env() adds/overrides a single env var without clearing others.
        // Ref: https://doc.rust-lang.org/std/process/struct.Command.html#method.env
        .env("PATH", &child_path)
        // Also set HOME so Deno can find ~/.deno/cache and pd can find
        // ~/.pipedown/projects.json
        .env(
            "HOME",
            dirs::home_dir()
                .map(|h| h.to_string_lossy().to_string())
                .unwrap_or_default(),
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    unsafe {
        command.pre_exec(|| {
            // Give pd its own process group so shutdown can terminate the
            // whole tree, not just the direct child pid.
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    command.spawn().map_err(|e| {
        format!(
            "Failed to spawn pd at {}: {}",
            pd_path.display(),
            e
        )
    })
}

/// Poll the pd server's health endpoint until it responds successfully.
///
/// The `/api/projects` endpoint is the lightest available — it reads
/// `~/.pipedown/projects.json` and returns a JSON array. A 200 response
/// means the server is fully initialized and ready to serve the dashboard.
///
/// This function emits `server-status` events to the Tauri frontend so
/// the loading screen can show progress ("Waiting for pd server... (3/60)").
///
/// # Arguments
/// * `port` — The port to check (default 8888)
/// * `app_handle` — Tauri app handle for emitting events to the webview
///
/// # Returns
/// - `Ok(())` — server is ready
/// - `Err(String)` — server didn't respond within the timeout
///
/// Ref: https://docs.rs/reqwest/latest/reqwest/struct.Client.html
pub async fn wait_for_server(port: u16, app_handle: &AppHandle) -> Result<(), String> {
    let client = reqwest::Client::builder()
        // Short timeout per request — we don't want to wait long on each poll,
        // we'd rather retry quickly.
        .timeout(Duration::from_millis(HEALTH_CHECK_INTERVAL_MS))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    let url = format!("http://127.0.0.1:{}/api/projects", port);

    for attempt in 1..=MAX_HEALTH_CHECK_ATTEMPTS {
        // Emit progress to the loading screen so the user sees feedback
        let _ = app_handle.emit(
            "server-status",
            serde_json::json!({
                "state": "checking",
                "attempt": attempt,
                "max": MAX_HEALTH_CHECK_ATTEMPTS
            }),
        );

        // Try to reach the health endpoint
        match client.get(&url).send().await {
            Ok(response) if response.status().is_success() => {
                log::info!(
                    "pd server is ready on port {} (attempt {}/{})",
                    port,
                    attempt,
                    MAX_HEALTH_CHECK_ATTEMPTS
                );

                // Tell the loading screen we're connected
                let _ = app_handle.emit(
                    "server-status",
                    serde_json::json!({ "state": "ready", "port": port }),
                );

                return Ok(());
            }
            Ok(response) => {
                log::debug!(
                    "Health check attempt {}: got status {}",
                    attempt,
                    response.status()
                );
            }
            Err(e) => {
                log::debug!("Health check attempt {}: {}", attempt, e);
            }
        }

        // Wait before retrying. tokio::time::sleep is non-blocking and
        // won't freeze the Tauri event loop.
        // Ref: https://docs.rs/tokio/latest/tokio/time/fn.sleep.html
        tokio::time::sleep(Duration::from_millis(HEALTH_CHECK_INTERVAL_MS)).await;
    }

    // Server didn't come up within the timeout
    let error_msg = format!(
        "pd server did not respond on port {} after {} seconds",
        port,
        (MAX_HEALTH_CHECK_ATTEMPTS as u64 * HEALTH_CHECK_INTERVAL_MS) / 1000
    );

    let _ = app_handle.emit(
        "server-status",
        serde_json::json!({
            "state": "error",
            "message": &error_msg
        }),
    );

    Err(error_msg)
}

/// Navigate the main webview to the pd server's dashboard URL.
///
/// This is called after the health check passes. It replaces the loading
/// splash screen with the real Mithril.js dashboard served by pd.
///
/// # Arguments
/// * `app_handle` — Tauri app handle to access the webview
/// * `port` — The port the pd server is running on
///
/// Ref: https://docs.rs/tauri/latest/tauri/webview/struct.Webview.html
pub fn navigate_to_server(app_handle: &AppHandle, port: u16) {
    let url = format!("http://127.0.0.1:{}", port);
    log::info!("Navigating webview to {}", url);

    // Get the main window's webview and navigate it to the server URL.
    // The webview replaces the loading HTML with the full pd dashboard.
    if let Some(webview) = app_handle.get_webview_window("main") {
        // Parse the URL — Tauri's navigate() expects a tauri::Url
        if let Ok(parsed_url) = url.parse::<tauri::Url>() {
            let _ = webview.navigate(parsed_url);
        }
        // Make the window visible now that we have content to show.
        // The window starts hidden (visible: false in tauri.conf.json)
        // to avoid showing a blank white flash before the loading screen.
        let _ = webview.show();
    }
}

/// Monitor the pd server child process and restart it if it crashes.
///
/// This runs as a background tokio task. It periodically checks whether
/// the child process is still alive. If it has exited (crashed or was killed),
/// it waits briefly and then spawns a new instance.
///
/// # Arguments
/// * `server_state` — Shared state containing the process handle
/// * `app_handle` — For emitting status events and navigating after restart
///
/// Ref: https://doc.rust-lang.org/std/process/struct.Child.html#method.try_wait
pub async fn monitor_server(
    server_state: Arc<ServerState>,
    app_handle: AppHandle,
) {
    loop {
        if server_state.shutting_down.load(Ordering::SeqCst) {
            log::info!("Server monitor stopping because shutdown is in progress");
            return;
        }

        // Check every 5 seconds whether the process is still running
        tokio::time::sleep(Duration::from_secs(5)).await;

        let mut needs_restart = false;

        // Lock the process handle briefly to check status
        if let Ok(mut guard) = server_state.process.lock() {
            if let Some(ref mut child) = *guard {
                // try_wait() returns:
                //   Ok(Some(status)) — process has exited
                //   Ok(None) — process is still running
                //   Err(e) — couldn't check (shouldn't happen)
                match child.try_wait() {
                    Ok(Some(status)) => {
                        log::warn!("pd server exited with status: {}", status);
                        needs_restart = true;
                        *guard = None; // Clear the dead handle
                    }
                    Ok(None) => {
                        // Still running, all good
                        continue;
                    }
                    Err(e) => {
                        log::error!("Failed to check pd server status: {}", e);
                        continue;
                    }
                }
            }
        }

        if needs_restart {
            if server_state.shutting_down.load(Ordering::SeqCst) {
                log::info!("Skipping pd restart because shutdown is in progress");
                return;
            }

            log::info!(
                "Restarting pd server in {} seconds...",
                RESTART_DELAY_SECS
            );
            tokio::time::sleep(Duration::from_secs(RESTART_DELAY_SECS)).await;

            // Read the project directory from state
            let project_dir = server_state
                .project_dir
                .lock()
                .ok()
                .and_then(|guard| guard.clone());

            if let Some(dir) = project_dir {
                match spawn_server(&dir) {
                    Ok(child) => {
                        if let Ok(mut guard) = server_state.process.lock() {
                            *guard = Some(child);
                        }

                        let port = server_state
                            .port
                            .lock()
                            .map(|p| *p)
                            .unwrap_or(DEFAULT_PORT);

                        // Wait for the restarted server to be ready
                        if wait_for_server(port, &app_handle).await.is_ok() {
                            navigate_to_server(&app_handle, port);
                        }
                    }
                    Err(e) => {
                        log::error!("Failed to restart pd server: {}", e);
                    }
                }
            }
        }
    }
}

/// Gracefully shut down the pd server by killing the child process.
///
/// Called when the Tauri app is exiting. Sends SIGKILL to ensure the
/// process doesn't linger. On macOS, child processes are also cleaned
/// up when the parent exits, but explicit cleanup is more reliable.
///
/// # Arguments
/// * `server_state` — Shared state containing the process handle
pub fn shutdown_server(server_state: &ServerState) {
    server_state.shutting_down.store(true, Ordering::SeqCst);

    if let Ok(mut guard) = server_state.process.lock() {
        if let Some(ref mut child) = *guard {
            let pid = child.id() as i32;
            let process_group_id = -pid;

            log::info!(
                "Shutting down pd server process group (pid: {}, pgid: {})",
                pid,
                pid
            );

            // Signal the entire pd process group first so any grandchildren
            // spawned under the server are terminated together.
            let _ = unsafe { libc::kill(process_group_id, libc::SIGTERM) };

            match child.try_wait() {
                Ok(Some(status)) => {
                    log::info!("pd server exited after SIGTERM with status: {}", status);
                }
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(250));
                    if matches!(child.try_wait(), Ok(None)) {
                        log::warn!("pd server still running after SIGTERM, sending SIGKILL");
                        let _ = unsafe { libc::kill(process_group_id, libc::SIGKILL) };
                    }
                }
                Err(e) => {
                    log::warn!("Failed to inspect pd server after SIGTERM: {}", e);
                    let _ = unsafe { libc::kill(process_group_id, libc::SIGKILL) };
                }
            }

            // Wait for the process to fully exit to avoid zombie processes.
            // Ref: https://doc.rust-lang.org/std/process/struct.Child.html#method.wait
            let _ = child.wait();
        }
        *guard = None;
    }
}

/// Get the default port for the pd server.
/// Exposed so other modules can reference the port.
pub fn default_port() -> u16 {
    DEFAULT_PORT
}
