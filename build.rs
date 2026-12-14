fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // Target OS, not host: the icon resource only exists in Windows builds.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        #[cfg(windows)]
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .compile()
            .expect("embedding the icon");
    }
}
