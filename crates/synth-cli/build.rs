//! Embed the Synth Sync app icon (assets/icons/out/app.ico) in the Windows executables, so
//! Explorer, the taskbar and shortcuts show it.
fn main() {
    let ico =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/icons/out/app.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let abs = std::fs::canonicalize(&ico).expect("assets/icons/out/app.ico exists");
    let abs = abs.to_string_lossy();
    let abs = abs
        .strip_prefix(r"\\?\")
        .unwrap_or(&abs)
        .replace('\\', "\\\\");
    let rc =
        std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("synth-sync.rc");
    std::fs::write(&rc, format!("1 ICON \"{abs}\"\n")).expect("write .rc");
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_optional()
        .expect("compile icon resource");
}
