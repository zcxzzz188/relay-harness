fn main() {
    assert!(
        std::env::var("PROFILE").as_deref() != Ok("release")
            || std::env::var_os("CARGO_FEATURE_CUSTOM_PROTOCOL").is_some(),
        "release 构建必须启用 custom-protocol，以嵌入前端资源"
    );
    // Tauri's mock runtime links TaskDialogIndirect, which requires Common Controls v6.
    #[cfg(windows)]
    {
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-tests=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
    }
    tauri_build::build()
}
