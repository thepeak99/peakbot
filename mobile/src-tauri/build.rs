fn main() {
    // Exactly the two push app commands are exposed to the loopback SPA;
    // the native push plugin itself has no JS surface.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&["push_status", "push_set_enabled"]),
    ))
    .expect("tauri-build failed");
}
