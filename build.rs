//! Embeds the application icon into the Windows executable.

#[cfg(windows)]
fn main() {
    use std::{env, fs, path::Path};

    println!("cargo:rerun-if-changed=src/logo.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // ID 1 is the icon Explorer shows; "app-icon" is loaded by the tray.
    // Written to OUT_DIR so that building never modifies the source tree.
    let icon = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("src/logo.ico");
    let icon = icon.display().to_string().replace('\\', "/");
    let rc = Path::new(&env::var("OUT_DIR").unwrap()).join("app.rc");
    fs::write(&rc, format!("1 ICON \"{icon}\"\napp-icon ICON \"{icon}\"")).unwrap();
    embed_resource::compile(&rc, embed_resource::NONE).manifest_optional().unwrap();
}

#[cfg(not(windows))]
fn main() {}
