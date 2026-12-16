fn main() {
    println!("cargo:rerun-if-changed=README.md");
    println!("cargo:rerun-if-changed=SKILL.md");
    println!("cargo:rerun-if-changed=Cargo.toml");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "Colab CLI");
        res.set("InternalName", "colab");
        res.set("CompanyName", "dedsecorg");
        res.set("FileDescription", "Native Windows Google Colab CLI in Rust");
        res.set("OriginalFilename", "colab.exe");
        res.set(
            "LegalCopyright",
            "Copyright (c) 2026 dedsecorg and contributors (Apache-2.0)",
        );
        if let Err(err) = res.compile() {
            println!("cargo:warning=Failed compiling Windows PE VERSIONINFO resource: {err}");
        }
    }
}
