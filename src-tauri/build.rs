use std::env;
use std::path::Path;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os == "windows" && target_env == "msvc" {
        // tauri-build embeds its Common Controls v6 manifest only into the app binary
        // (resource linked via `rustc-link-arg-bins`). Lib unit-test executables from
        // `cargo test --lib` get no manifest, so comctl32 v5 is loaded and imports such as
        // `TaskDialogIndirect` fail with STATUS_ENTRYPOINT_NOT_FOUND (0xc0000139).
        // `rustc-link-arg-tests` only reaches integration tests (`tests/`), not lib unit
        // tests, so the manifest is embedded into every linked artifact instead, and
        // tauri-build's own manifest is disabled to avoid a duplicate manifest resource.
        embed_manifest();
        let windows = tauri_build::WindowsAttributes::new_without_app_manifest();
        let attributes = tauri_build::Attributes::new().windows_attributes(windows);
        if let Err(error) = tauri_build::try_build(attributes) {
            panic!("tauri-build failed: {error:#}");
        }
    } else {
        tauri_build::build()
    }
}

/// Same content as tauri-build's default manifest: a Common Controls v6 dependency.
fn embed_manifest() {
    let manifest = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("windows-app-manifest.xml");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
}
