fn main() {
    println!("cargo:rerun-if-changed=windows.rc");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    // The WebGPU library ships beside the program (and in usr/bin of the AppImage).
    if os == "linux" {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
    }
    if os == "windows" {
        embed_resource::compile("windows.rc", embed_resource::NONE)
            .manifest_required()
            .expect("could not embed the Windows icon");
    }
}
