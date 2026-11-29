fn main() {
    // The interface is served by the engine on http://127.0.0.1, a "remote" origin for Tauri, so the
    // app's own command must be declared and granted explicitly (see capabilities/default.json).
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&["bridge"])),
    )
    .expect("failed to run tauri-build");
}
