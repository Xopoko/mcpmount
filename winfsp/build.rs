fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let target = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let arch = match target.as_str() {
        "x86_64" => "x64",
        "x86" => "x86",
        "aarch64" => "a64",
        _ => panic!("unsupported WinFsp architecture: {target}"),
    };
    println!("cargo:rustc-link-lib=dylib=delayimp");
    println!("cargo:rustc-link-arg-bin=mcpfs-winfsp=/DELAYLOAD:winfsp-{arch}.dll");
}
