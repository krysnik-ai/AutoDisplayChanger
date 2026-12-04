fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=assets/autodisplaychanger.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/autodisplaychanger.ico")
            .set("ProductName", "AutoDisplayChanger (Experimental)")
            .set("FileDescription", "AutoDisplayChanger (Experimental)")
            .set("OriginalFilename", "AutoDisplayChanger.exe")
            .set(
                "LegalCopyright",
                "Unofficial modified version; original Display Hot Keys by Jonathan R. Miller",
            )
            .compile()?;
    }
    Ok(())
}
