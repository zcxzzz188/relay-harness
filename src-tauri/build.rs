fn main() {
    println!("cargo:rustc-check-cfg=cfg(desktop_assets)");
    if !matches!(std::env::var("CARGO_CFG_TARGET_OS").as_deref(), Ok("android" | "ios")) {
        println!("cargo:rerun-if-changed=../dist/index.html");
        if std::path::Path::new("../dist/index.html").is_file() {
            println!("cargo:rustc-cfg=desktop_assets");
        }
    }
    assert!(
        std::env::var("PROFILE").as_deref() != Ok("release")
            || std::env::var_os("CARGO_FEATURE_CUSTOM_PROTOCOL").is_some(),
        "release 构建必须启用 custom-protocol，以嵌入前端资源"
    );
    // Tauri's mock runtime links TaskDialogIndirect, which requires Common Controls v6.
    // The build script itself also runs on Windows when the target is Android.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // The desktop dispatch restart test links Wry into the library unit-test binary.
        // rustc-link-arg-tests alone only covers the separate integration tests.
        let scope = if std::env::var("PROFILE").as_deref() == Ok("debug") {
            "rustc-link-arg"
        } else {
            "rustc-link-arg-tests"
        };
        println!("cargo:{scope}=/MANIFEST:EMBED");
        if scope == "rustc-link-arg" {
            // The desktop binary already embeds the Tauri manifest via resource.lib.
            println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
        }
        println!("cargo:{scope}=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
    }
    tauri_build::build()
}
