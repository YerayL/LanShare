#[cfg(windows)]
fn main() {
    println!("cargo:rerun-if-changed=LanShare.ico");
    println!("cargo:rerun-if-changed=LanShare.manifest");
    println!("cargo:rerun-if-changed=THIRD_PARTY.txt");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("LanShare.ico")
        .set_manifest_file("LanShare.manifest")
        .set("FileDescription", "LanShare 局域网文件共享")
        .set("ProductName", "LanShare")
        .set("CompanyName", "YerayL")
        .set("OriginalFilename", "LanShare.exe")
        .append_rc_content("100 RCDATA \"THIRD_PARTY.txt\"")
        .compile()
        .expect("Windows SDK 资源编译失败");
}

#[cfg(not(windows))]
fn main() {}
