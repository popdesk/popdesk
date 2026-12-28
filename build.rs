//! Gives the program its icon and the details that Windows shows about a file.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/popdesk.ico");
    println!("cargo:rerun-if-env-changed=POPDESK_BUILD");
    let env = |name| std::env::var(name).ok();
    let folder = env("CARGO_MANIFEST_DIR")
        .expect("set by cargo")
        .replace('\\', "/");
    let version = env("CARGO_PKG_VERSION").expect("set by cargo");
    let build = env("POPDESK_BUILD").unwrap_or_else(|| "0".into());
    // Cargo wants 0.1.4-b, and people see 0.1.4b. Windows only takes numbers.
    let numbers = version.split('-').next().unwrap_or_default();
    let numbers = format!("{},{build}", numbers.replace('.', ","));
    let version = version.replace('-', "");
    println!("cargo:rustc-env=POPDESK_VERSION={version}");
    if env("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let resources = format!(
        r#"1 ICON "{folder}/assets/popdesk.ico"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "popdesk"
      VALUE "FileDescription", "popdesk"
      VALUE "ProductName", "popdesk"
      VALUE "OriginalFilename", "popdesk.exe"
      VALUE "FileVersion", "{version}.{build}"
      VALUE "ProductVersion", "{version}.{build}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let file = Path::new(&env("OUT_DIR").expect("set by cargo")).join("popdesk.rc");
    std::fs::write(&file, resources).expect("the build folder is writable");
    embed_resource::compile(&file, embed_resource::NONE)
        .manifest_optional()
        .expect("the icon and file details compile");
}
