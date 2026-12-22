fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "PrimeCortex");
        res.set("FileDescription", "PrimeCortex Desktop");
        res.set("CompanyName", "PrimeCortex");
        if let Err(e) = res.compile() {
            println!("cargo:warning=winresource skipped: {e}");
        }
    }
}
