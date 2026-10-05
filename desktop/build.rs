fn main() {
    // `DEP_TAURI_DEV` is emitted by the `tauri` crate's own build script, so
    // it exists only when the optional `ui` dependency is being built. In
    // headless `cargo test` runs (lib only) the codegen call would panic
    // without it; there is nothing to generate for a serve.rs-only build.
    if std::env::var_os("DEP_TAURI_DEV").is_some() {
        tauri_build::build();
    }
}
