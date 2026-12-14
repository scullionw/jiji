// Shared by the Windows desktop and CLI. jj operation IDs alone are 128
// characters, so even short workspace names can exceed MAX_PATH.
fn main() {
    println!("cargo:rerun-if-changed=../windows");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let dir = env!("CARGO_MANIFEST_DIR");
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{dir}/../windows/jiji.manifest");
    }
    #[cfg(windows)]
    embed_resources();
}

#[cfg(windows)]
fn embed_resources() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let resource = out.join("jiji.rc");
    let name = match env!("CARGO_PKG_NAME") {
        "jiji-cli" => "jiji.exe",
        _ => "jiji-desktop.exe",
    };
    let contents = include_str!("jiji.rc")
        .replace("@file@", name)
        .replace("@version@", env!("CARGO_PKG_VERSION"))
        .replace("@major@", env!("CARGO_PKG_VERSION_MAJOR"))
        .replace("@minor@", env!("CARGO_PKG_VERSION_MINOR"))
        .replace("@patch@", env!("CARGO_PKG_VERSION_PATCH"));
    std::fs::write(&resource, contents).unwrap();
    embed_resource::compile(&resource, embed_resource::ParamsIncludeDirs(["../windows"]))
        .manifest_required()
        .expect("could not compile the Jiji icon and version information");
}
