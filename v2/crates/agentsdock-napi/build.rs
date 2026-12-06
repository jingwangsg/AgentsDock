fn main() {
    // load-bearing: inspect CARGO_CFG_TARGET_OS / CARGO_CFG_TARGET_ARCH (NOT cfg!()), so
    // cross-compilation emits linker flags for the TARGET platform rather than the build host.
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ARCH");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    if target_os == "macos" {
        let node_arch = match target_arch.as_str() {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            other => other,
        };
        println!("cargo:rustc-cdylib-link-arg=-Wl,-undefined,dynamic_lookup");
        println!(
            "cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/agentsdock_core.darwin-{}.node",
            node_arch
        );
    }
}
