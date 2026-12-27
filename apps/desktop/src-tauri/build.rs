fn main() {
    println!("cargo:rerun-if-changed=objc/promotion_120hz.m");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
    }

    #[cfg(target_os = "macos")]
    {
        let is_mas = std::env::var_os("CARGO_FEATURE_MAS").is_some();

        if target_os == "macos" && !is_mas {
            cc::Build::new()
                .file("objc/promotion_120hz.m")
                .flag("-fobjc-arc")
                .flag("-ObjC")
                .compile("bondsmith_macos_promotion");

            println!("cargo:rustc-link-lib=framework=WebKit");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
    }

    tauri_build::build();
}
