// ── Tauri Build Script ──
// This build script is required by Tauri v2 to generate compile-time context
// (application icons, config validation, code generation for IPC commands).
// It runs automatically before `cargo build` via Cargo's build script mechanism.
//
// Ref: https://v2.tauri.app/develop/#build-scripts
// Ref: https://doc.rust-lang.org/cargo/reference/build-scripts.html

fn main() {
    // tauri_build::build() reads tauri.conf.json and generates the necessary
    // Rust code for the Tauri application context (window labels, plugin configs, etc.).
    tauri_build::build();
}
