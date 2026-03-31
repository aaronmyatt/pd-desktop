// ── System Tray (macOS Menu Bar) ──
//
// This module creates and manages the macOS menu bar icon for Pipedown Desktop.
// The tray icon appears next to other menu bar apps (like Claude, Tailscale, etc.)
// and provides quick access to window management and app controls.
//
// Tray menu structure:
//   - Show / Hide Window
//   - ──────────────────
//   - Pin Window (always on top toggle)
//   - Start at Login (autostart toggle)
//   - ──────────────────
//   - Quit Pipedown
//
// Clicking the tray icon toggles window visibility (standard macOS behavior).
// Closing the window hides it to the tray instead of quitting the app.
//
// Ref: https://v2.tauri.app/learn/system-tray/
// Ref: https://docs.rs/tauri/latest/tauri/tray/index.html

use tauri::{
    image::Image,
    menu::{MenuBuilder, MenuItemBuilder},
    tray::TrayIconBuilder,
    AppHandle, Manager,
};

/// Create and attach the system tray icon with its menu to the Tauri app.
///
/// This is called once during app setup in `lib.rs`. The tray icon persists
/// for the entire app lifetime and is the primary way users interact with
/// the app when the window is hidden.
///
/// # Arguments
/// * `app` — The Tauri AppHandle, needed to create menu items and access windows
///
/// # Returns
/// `Ok(())` on success, or an error string if tray creation fails.
///
/// # Menu Items
/// Each menu item has an `id` string that is matched in the `on_menu_event`
/// callback to determine which action to take.
pub fn create_tray(app: &AppHandle) -> Result<(), String> {
    // ── Build Menu Items ──
    // Each item gets a unique ID for event matching and a display label.
    // Ref: https://docs.rs/tauri/latest/tauri/menu/struct.MenuItemBuilder.html

    let show_hide = MenuItemBuilder::with_id("show_hide", "Show / Hide Window")
        .build(app)
        .map_err(|e| format!("Failed to build show/hide menu item: {}", e))?;

    let pin_window = MenuItemBuilder::with_id("pin_window", "Pin Window")
        .build(app)
        .map_err(|e| format!("Failed to build pin menu item: {}", e))?;

    let autostart = MenuItemBuilder::with_id("toggle_autostart", "Start at Login")
        .build(app)
        .map_err(|e| format!("Failed to build autostart menu item: {}", e))?;

    let quit = MenuItemBuilder::with_id("quit", "Quit Pipedown")
        .build(app)
        .map_err(|e| format!("Failed to build quit menu item: {}", e))?;

    // ── Assemble the Menu ──
    // PredefinedMenuItem::separator() adds the horizontal divider lines.
    // Ref: https://docs.rs/tauri/latest/tauri/menu/struct.PredefinedMenuItem.html
    let menu = MenuBuilder::new(app)
        .item(&show_hide)
        .separator()
        .item(&pin_window)
        .item(&autostart)
        .separator()
        .item(&quit)
        .build()
        .map_err(|e| format!("Failed to build tray menu: {}", e))?;

    // ── Create the Tray Icon ──
    // On macOS, `icon_as_template(true)` tells the OS to treat the icon as a
    // template image — it will be automatically colored to match the menu bar
    // theme (dark in dark mode, light in light mode). This is the standard
    // approach for menu bar icons on macOS.
    //
    // We use a simple 22x22 PNG icon. Template images should be black with
    // alpha transparency — macOS handles the rest.
    //
    // Ref: https://developer.apple.com/design/human-interface-guidelines/components/system-experiences/the-menu-bar#menu-bar-extras
    // Ref: https://docs.rs/tauri/latest/tauri/tray/struct.TrayIconBuilder.html
    let _tray = TrayIconBuilder::with_id("main-tray")
        // Image::from_bytes() decodes an image file (PNG, ICO, etc.) embedded at
        // compile time into raw RGBA pixel data for the tray icon.
        // Requires the "image-png" feature in Cargo.toml.
        // Ref: https://docs.rs/tauri/latest/tauri/image/struct.Image.html#method.from_bytes
        .icon(Image::from_bytes(include_bytes!("../icons/tray-icon.png")).map_err(|e| {
            format!(
                "Failed to load tray icon: {}. \
                 Ensure src-tauri/icons/tray-icon.png exists (22x22 black+alpha PNG).",
                e
            )
        })?)
        .icon_as_template(true)
        .menu(&menu)
        .tooltip("Pipedown Desktop")
        // ── Menu Event Handler ──
        // Dispatched when the user clicks a menu item. The `id` matches
        // the string passed to `MenuItemBuilder::with_id()`.
        .on_menu_event(move |app, event| {
            let id = event.id().as_ref();
            match id {
                "show_hide" => handle_show_hide(app),
                "pin_window" => handle_pin_window(app),
                "toggle_autostart" => handle_toggle_autostart(app),
                "quit" => handle_quit(app),
                _ => {
                    log::warn!("Unknown tray menu event: {}", id);
                }
            }
        })
        // ── Tray Icon Click Handler ──
        // A single left-click on the tray icon toggles window visibility.
        // This matches the behavior of apps like Tailscale and 1Password.
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Left,
                button_state: tauri::tray::MouseButtonState::Up,
                ..
            } = event
            {
                handle_show_hide(tray.app_handle());
            }
        })
        .build(app)
        .map_err(|e| format!("Failed to build tray icon: {}", e))?;

    Ok(())
}

// ── Menu Event Handlers ──

/// Toggle the main window's visibility.
///
/// If the window is currently visible, hide it. If hidden, show it and
/// bring it to focus. This is the primary interaction model for a
/// menu bar app — the window is ephemeral, the tray icon is persistent.
///
/// Ref: https://docs.rs/tauri/latest/tauri/window/struct.Window.html
fn handle_show_hide(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        // is_visible() returns Ok(true) if the window is shown.
        // We toggle to the opposite state.
        match window.is_visible() {
            Ok(true) => {
                let _ = window.hide();
            }
            Ok(false) => {
                let _ = window.show();
                // set_focus() brings the window to the front and makes it
                // the active window. Without this, the window might appear
                // behind other apps.
                let _ = window.set_focus();
            }
            Err(e) => {
                log::error!("Failed to check window visibility: {}", e);
            }
        }
    }
}

/// Toggle the "always on top" (pinned) state of the main window.
///
/// When pinned, the window floats above all other windows — useful for
/// monitoring pipe execution while working in another app. This maps to
/// macOS's `NSWindow.level` being set to `.floating`.
///
/// Ref: https://docs.rs/tauri/latest/tauri/window/struct.Window.html#method.set_always_on_top
fn handle_pin_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        // There's no direct "is_always_on_top" query in Tauri, so we
        // track the state ourselves using Tauri's state management.
        // We store a simple bool in the PinState managed state.
        let pin_state = app.state::<PinState>();
        let mut is_pinned = pin_state.0.lock().unwrap();
        *is_pinned = !*is_pinned;

        let _ = window.set_always_on_top(*is_pinned);

        log::info!(
            "Window pin state: {}",
            if *is_pinned { "pinned" } else { "unpinned" }
        );
    }
}

/// Toggle the auto-start on login setting.
///
/// Uses the tauri-plugin-autostart to create/remove a macOS LaunchAgent
/// plist file. When enabled, the app launches automatically when the
/// user logs in or restarts their Mac.
///
/// Ref: https://v2.tauri.app/plugin/autostart/
/// Ref: https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html
fn handle_toggle_autostart(app: &AppHandle) {
    use tauri_plugin_autostart::ManagerExt;

    let autostart_manager = app.autolaunch();

    match autostart_manager.is_enabled() {
        Ok(enabled) => {
            if enabled {
                match autostart_manager.disable() {
                    Ok(_) => log::info!("Auto-start disabled"),
                    Err(e) => log::error!("Failed to disable auto-start: {}", e),
                }
            } else {
                match autostart_manager.enable() {
                    Ok(_) => log::info!("Auto-start enabled"),
                    Err(e) => log::error!("Failed to enable auto-start: {}", e),
                }
            }
        }
        Err(e) => log::error!("Failed to check auto-start status: {}", e),
    }
}

/// Quit the application entirely.
///
/// This triggers Tauri's shutdown sequence, which will also run our
/// cleanup code in the `on_exit` handler (killing the pd server process).
///
/// Ref: https://docs.rs/tauri/latest/tauri/struct.AppHandle.html#method.exit
fn handle_quit(app: &AppHandle) {
    log::info!("User requested quit from tray menu");
    app.exit(0);
}

// ── State ──

/// Simple state wrapper for tracking the window's "pinned" (always-on-top) status.
/// Tauri doesn't expose an `is_always_on_top()` getter, so we track it ourselves.
///
/// Ref: https://v2.tauri.app/develop/state-management/
pub struct PinState(pub std::sync::Mutex<bool>);
