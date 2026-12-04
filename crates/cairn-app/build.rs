//! Embeds the icon and version resource into the Windows executable.
//!
//! A shortcut without an icon is the first thing a new user sees, so the
//! resource is part of the build rather than a manual step. `windres` comes
//! with MinGW; on a machine without it the build still succeeds and simply
//! produces an executable with the default icon — that is a cosmetic loss,
//! not a broken artifact, so it must never fail the build.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn windres() -> Option<PathBuf> {
    for key in ["CAIRN_WINDRES", "WINDRES"] {
        if let Some(value) = env::var_os(key) {
            let path = PathBuf::from(value);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            for name in ["windres.exe", "x86_64-w64-mingw32-windres.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    // The repository's `.cargo/config.toml` points at this toolchain; keeping
    // the fallback here means a fresh clone builds with an icon without
    // having to export anything.
    let fallback = Path::new(r"D:\toolchain\mingw64\bin\windres.exe");
    fallback.is_file().then(|| fallback.to_path_buf())
}

fn main() {
    println!("cargo:rerun-if-changed=../../installer/cairn.ico");
    println!("cargo:rerun-if-env-changed=CAIRN_WINDRES");
    println!("cargo:rerun-if-env-changed=WINDRES");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate lives in <root>/crates/cairn-app")
        .to_path_buf();
    let icon = root.join("installer").join("cairn.ico");
    if !icon.is_file() {
        println!("cargo:warning=installer/cairn.ico is missing; building without an icon");
        return;
    }
    let Some(windres) = windres() else {
        println!(
            "cargo:warning=windres not found; building without an icon (set WINDRES to embed it)"
        );
        return;
    };

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let (major, minor, patch) = {
        let mut parts = version.split('.').map(|part| part.parse::<u32>().unwrap_or(0));
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        )
    };
    let icon_literal = icon.display().to_string().replace('\\', "\\\\");
    // The resource *name* must be 1: that is the id Windows looks up for
    // RT_VERSION (`VS_VERSION_INFO` is the id, not a name). Writing the literal
    // token here makes windres store a string-named resource, which leaves the
    // file's version properties empty even though the data block is valid.
    let rc = format!(
        r#"1 ICON "{icon_literal}"

1 VERSIONINFO
 FILEVERSION {major},{minor},{patch},0
 PRODUCTVERSION {major},{minor},{patch},0
 FILEFLAGSMASK 0x3fL
 FILEFLAGS 0x0L
 FILEOS 0x40004L
 FILETYPE 0x1L
 FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "Cairn contributors\0"
            VALUE "FileDescription", "Cairn - a Kubernetes IDE\0"
            VALUE "FileVersion", "{version}\0"
            VALUE "InternalName", "cairn-app\0"
            VALUE "LegalCopyright", "Copyright (C) 2026 Cairn contributors. Apache-2.0.\0"
            VALUE "OriginalFilename", "Cairn.exe\0"
            VALUE "ProductName", "Cairn\0"
            VALUE "ProductVersion", "{version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );

    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let rc_path = out.join("cairn.rc");
    let obj_path = out.join("cairn.res.o");
    if fs::write(&rc_path, rc).is_err() {
        println!("cargo:warning=could not write the resource script; building without an icon");
        return;
    }

    let status = Command::new(&windres)
        .arg("--input")
        .arg(&rc_path)
        .arg("--output")
        .arg(&obj_path)
        .arg("--output-format=coff")
        .arg("--include-dir")
        .arg(root.join("installer"))
        .status();
    match status {
        Ok(status) if status.success() => {
            println!("cargo:rustc-link-arg={}", obj_path.display());
        }
        _ => println!("cargo:warning=windres failed; building without an icon"),
    }
}
