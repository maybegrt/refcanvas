//! Links assets/icons/refcanvas.ico into the Windows executable so Explorer,
//! the taskbar and Alt-Tab show the app icon. A no-op on every other target.
//!
//! No extra crates: the resource script is compiled with `llvm-rc` (bundled
//! with LLVM and present in cargo-xwin setups) or the Windows SDK's `rc.exe`.
//! Both take the same `/fo <out> <in.rc>` arguments.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/icons/refcanvas.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // Hide the console window on Windows for release builds. `/SUBSYSTEM:WINDOWS`
    // makes the MSVC CRT look for `WinMain`; Rust still enters at `main`.
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        println!("cargo:rustc-link-arg=/SUBSYSTEM:WINDOWS");
        println!("cargo:rustc-link-arg=/ENTRY:mainCRTStartup");
    }

    let icon = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/icons/refcanvas.ico");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));

    // One-line resource script. rc.exe treats `\` as an escape (`\r` in
    // `\refcanvas` becomes a carriage return), so the path uses forward slashes.
    let rc = out.join("refcanvas.rc");
    let icon_rc = icon.display().to_string().replace('\\', "/");
    std::fs::write(&rc, format!("APP_ICON ICON \"{icon_rc}\"\n")).expect("write resource script");

    let res = out.join("refcanvas.res");
    let mut tools: Vec<PathBuf> = ["llvm-rc", "rc"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    // The Windows SDK ships rc.exe, but a winget Build Tools install does not
    // put it on PATH. Prefer the newest x64 copy.
    if let Some(sdk_rc) = newest_windows_rc() {
        tools.insert(0, sdk_rc);
    }
    for tool in &tools {
        let status = Command::new(tool)
            .args(["/nologo", "/fo"])
            .arg(&res)
            .arg(&rc)
            .status();
        match status {
            Ok(s) if s.success() => {
                // Hand the compiled resource to the linker for the binaries only.
                println!("cargo:rustc-link-arg-bins={}", res.display());
                return;
            }
            Ok(s) => eprintln!("refcanvas: {} failed ({s}), trying the next tool", tool.display()),
            Err(_) => {} // not installed: try the next one
        }
    }

    // Cosmetic only: never break the build over the icon.
    println!("cargo:warning=no working rc.exe/llvm-rc found, the .exe has no icon");
}

/// Newest `x64\rc.exe` under the Windows 10/11 SDK, if one is installed.
fn newest_windows_rc() -> Option<PathBuf> {
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join("x64").join("rc.exe"))
        .filter(|path| path.is_file())
        .collect();
    found.sort();
    found.pop()
}
