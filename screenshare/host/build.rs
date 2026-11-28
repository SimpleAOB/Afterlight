fn main() {
    // The Tauri window only exists on Windows. On other systems the crate
    // builds a headless test binary (see src/testsrc.rs).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        tauri_build::build();
    }
}
