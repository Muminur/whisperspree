fn main() {
    declare_common_controls_for_windows_tests();
    tauri_build::build();
}

/// `tauri-build` embeds the Windows application manifest in the app binary but
/// not in test executables. Without the Common-Controls v6 dependency, test
/// binaries that build a Tauri app fail to load (STATUS_ENTRYPOINT_NOT_FOUND on
/// `TaskDialogIndirect`). No-op for every other target.
fn declare_common_controls_for_windows_tests() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }
    println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-tests=/MANIFESTDEPENDENCY:type='win32' \
         name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
         processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
    );
}
