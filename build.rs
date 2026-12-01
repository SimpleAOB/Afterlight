fn main() {
    // Rebuild when the app icon changes (it's baked into the exe and the window).
    println!("cargo:rerun-if-changed=icons/icon.ico");
    // Window config (tauri.conf.json), app icon and manifest.
    tauri_build::build();
}
