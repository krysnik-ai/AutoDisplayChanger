fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=assets/autodisplaychanger.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/autodisplaychanger.ico")
            .set("ProductName", "AutoDisplayChanger")
            .set("ProductVersion", env!("CARGO_PKG_VERSION"))
            .set("FileDescription", "AutoDisplayChanger")
            .set("OriginalFilename", "AutoDisplayChanger.exe")
            .set(
                "LegalCopyright",
                "Copyright © 2024-2026 Jonathan R. Miller; modified by krysnik-ai",
            )
            .compile()?;
    }
    Ok(())
}
