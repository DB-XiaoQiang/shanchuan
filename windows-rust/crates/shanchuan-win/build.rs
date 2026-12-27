fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        res.set("ProductName", "闪传");
        res.set("FileDescription", "闪传 Windows Rust 原生版");
        res.set("InternalName", "Shanchuan");
        res.set("OriginalFilename", "Shanchuan.exe");
        if let Err(err) = res.compile() {
            println!("cargo:warning=winresource failed: {err}");
        }
    }
}
