fn main() {
    // The smoke harness builds the engine without the desktop feature; Tauri's
    // build script only applies to the desktop binary.
    if std::env::var_os("CARGO_FEATURE_DESKTOP").is_some() {
        tauri_build::build();
    }
}
