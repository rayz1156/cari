//! Embeds Windows resources in cari.exe: version information (product,
//! company, description, version) and an application manifest (asInvoker,
//! Windows 10 and 11). Without them the exe has no resource section at all,
//! which Windows shows as a nameless program and which antivirus heuristics
//! count against unknown exes.
//!
//! The resources are compiled with binutils' `windres` (the `WINDRES`
//! environment variable, else `windres` on PATH), the same binutils the
//! build already needs for dlltool and as.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=WINDRES");
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" || target_env != "gnu" {
        return;
    }

    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let numbers = version_numbers(&version);
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    let manifest = out.join("cari.exe.manifest");
    fs::write(&manifest, MANIFEST).expect("write the manifest");

    let rc = out.join("cari.rc");
    fs::write(&rc, resource_script(&version, numbers, &manifest)).expect("write cari.rc");

    let windres = env::var("WINDRES").unwrap_or_else(|_| "windres".to_string());
    let object = out.join("cari-resources.o");
    let status = Command::new(&windres)
        .args([
            "--input-format=rc",
            "--output-format=coff",
            "-c",
            "65001",
            "-i",
        ])
        .arg(&rc)
        .arg("-o")
        .arg(&object)
        .status()
        .unwrap_or_else(|e| panic!("cannot run {windres} (binutils, as for dlltool): {e}"));
    assert!(status.success(), "{windres} failed on {}", rc.display());

    println!("cargo:rustc-link-arg-bins={}", object.display());
}

/// `major.minor.patch` (any pre-release or build suffix dropped).
fn version_numbers(version: &str) -> [u16; 3] {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts = core.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    [
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    ]
}

fn resource_script(
    version: &str,
    [major, minor, patch]: [u16; 3],
    manifest: &std::path::Path,
) -> String {
    // windres reads the path inside a C string: forward slashes need no escaping.
    let manifest = manifest.display().to_string().replace('\\', "/");
    format!(
        r#"#pragma code_page(65001)
1 24 "{manifest}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3f
FILEFLAGS 0x0
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Dr Hariz"
      VALUE "FileDescription", "Cari - fast file search"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "cari"
      VALUE "LegalCopyright", "Copyright (c) 2026 Dr Hariz. MIT licence."
      VALUE "OriginalFilename", "cari.exe"
      VALUE "ProductName", "Cari"
      VALUE "ProductVersion", "{version}"
      VALUE "Comments", "https://github.com/rayz1156/cari"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}

/// asInvoker: Cari starts unelevated and asks for administrator rights only
/// when it launches its indexer. supportedOS: Windows 10 and 11. DPI
/// awareness is left to the window toolkit, which sets it at run time.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <description>Cari - fast file search</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;
