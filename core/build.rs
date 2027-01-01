fn main() {
    println!("cargo:rerun-if-changed=../.git/HEAD");

    built::write_built_file().expect("Failed to acquire build-time information");

    // The Ethernet links of this build, for the target it is for (cfg(target_os) in a build
    // script is the host's)
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let feature = |f: &str| std::env::var_os(format!("CARGO_FEATURE_{f}")).is_some();
    println!("cargo::rustc-check-cfg=cfg(snow_tap)");
    println!("cargo::rustc-check-cfg=cfg(snow_vmnet)");
    println!("cargo::rustc-check-cfg=cfg(snow_bridge)");
    let tap = feature("ETHERNET_TAP") && (os == "linux" || os == "windows");
    let vmnet = feature("ETHERNET_VMNET") && os == "macos";
    if tap {
        println!("cargo::rustc-cfg=snow_tap");
    }
    if vmnet {
        println!("cargo::rustc-cfg=snow_vmnet");
        println!("cargo:rerun-if-changed=src/net/vmnet_shim.c");
        cc::Build::new()
            .file("src/net/vmnet_shim.c")
            .flag("-fblocks")
            .compile("snow_vmnet");
        println!("cargo:rustc-link-lib=framework=vmnet");
    }
    // A link that runs on threads of its own, taking and giving whole frames
    if tap || vmnet {
        println!("cargo::rustc-cfg=snow_bridge");
    }
}
