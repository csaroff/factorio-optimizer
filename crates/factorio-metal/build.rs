// Compiles the Objective-C Metal bridge and links the Apple frameworks it uses.
//
// The Metal shader itself is *not* compiled here: it is embedded as source and
// compiled at runtime by the Metal driver (newLibraryWithSource:), which keeps
// the crate buildable without the Metal toolchain.

fn main() {
    println!("cargo:rerun-if-changed=src/metal_bridge.m");
    println!("cargo:rerun-if-changed=src/metal_bridge.h");
    println!("cargo:rerun-if-changed=shaders/eval_batch.metal");
    println!("cargo:rerun-if-changed=shaders/eval_proposals.metal");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        // The Metal bridge only exists on macOS; the Rust side is cfg-gated, so
        // there is nothing to build or link elsewhere.
        return;
    }

    cc::Build::new()
        .file("src/metal_bridge.m")
        .include("src")
        .flag("-fno-objc-arc")
        .flag("-Wall")
        .flag("-Wextra")
        .compile("factorio_metal_bridge");

    println!("cargo:rustc-link-lib=framework=Metal");
    println!("cargo:rustc-link-lib=framework=Foundation");
}
