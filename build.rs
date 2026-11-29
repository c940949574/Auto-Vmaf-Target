fn main() {
    println!("cargo:rerun-if-changed=assets/AutoVmafTarget.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/AutoVmafTarget.ico");
    res.set("ProductName", "AutoVmafTarget");
    res.set(
        "FileDescription",
        "AutoVmafTarget - find lowest bitrate for a target VMAF",
    );
    res.set("OriginalFilename", "AutoVmafTarget.exe");
    res.set("LegalCopyright", "MIT");
    if let Err(e) = res.compile() {
        println!("cargo:warning=图标资源写入失败（不影响功能）: {e}");
    }
}
