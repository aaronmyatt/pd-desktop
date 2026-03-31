// ── Pipedown Desktop — Application Entry Point ──
//
// This is the standard Tauri v2 entry point. It delegates to `lib.rs`
// which contains the actual application setup (server management,
// system tray, IPC, etc.).
//
// The `#![cfg_attr(...)]` attribute hides the console window on Windows
// in release builds. On macOS this is a no-op but is included for
// cross-platform correctness.
//
// Ref: https://v2.tauri.app/develop/#entry-point
// Ref: https://doc.rust-lang.org/reference/conditional-compilation.html

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // run() is defined in lib.rs and returns a Result.
    // Any startup error is printed to stderr and causes a non-zero exit.
    pd_desktop::run();
}
