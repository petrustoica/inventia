//! Embeds the logo (`assets/inventia.ico`, generated from `assets/inventia-minimal.svg` by
//! `logo::ico_bytes`) as the Windows `.exe` icon resource.

use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico = manifest.join("..").join("..").join("assets").join("inventia.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if !ico.exists() {
        println!("cargo:warning=assets/inventia.ico is missing: the .exe gets no icon (INVENTIA_WRITE_ICO=1 cargo test -p inventia-client logo)");
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let rc = out.join("inventia-client.rc");
    // RC string literal: forward slashes avoid backslash escapes.
    let ico_path = ico.display().to_string().replace('\\', "/");
    // File properties: Explorer shows the version, product and license.
    let version = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let numbers = ["MAJOR", "MINOR", "PATCH"].map(|p| std::env::var(format!("CARGO_PKG_VERSION_{p}")).expect("version part")).join(",");
    let info = format!(
        r#"1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "ProductName", "Inventia CAD"
      VALUE "FileDescription", "Inventia CAD"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version} alpha"
      VALUE "LegalCopyright", "AGPL-3.0-or-later"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    std::fs::write(&rc, format!("1 ICON \"{ico_path}\"\n{info}")).expect("write .rc");
    embed_resource::compile(&rc, embed_resource::NONE).manifest_optional().expect("compile the icon resource");
}
