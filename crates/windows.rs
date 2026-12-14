// jj operation IDs alone are 128 characters. A workspace under a user
// profile can exceed MAX_PATH even with a short project name.
fn main() {
    println!("cargo:rerun-if-changed=../windows.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{dir}/../windows.manifest");
    }
}
