//! Gives the Windows programs their icon and description.

use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let numbers = version.replace('.', ",");
    let resources = format!(
        r#"1 ICON "assets/icon.ico"
1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "S3 Sealed Sync"
      VALUE "ProductName", "S3 Sealed Sync"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let folder = PathBuf::from(env::var("OUT_DIR").unwrap());
    let (source, object) = (folder.join("windows.rc"), folder.join("windows.o"));
    fs::write(&source, resources).unwrap();
    // Part of the GNU toolchain that also links the program.
    let status = Command::new("windres").arg(&source).arg(&object).status();
    assert!(status.expect("windres is needed").success());
    println!("cargo:rustc-link-arg-bins={}", object.display());
}
