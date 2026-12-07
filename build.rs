fn main() {
    // Embed version info (FileDescription is what Windows shows for the tray icon / Task Manager)
    // and the application icon.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        res.set_manifest_file("assets/app.manifest");
        res.set("FileDescription", "Plex Offline");
        res.set("ProductName", "Plex Offline");
        res.set("OriginalFilename", "plex-offline.exe");
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed Windows resources: {e}");
        }
    }
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=build.rs");
}
