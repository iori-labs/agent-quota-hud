// Compiles the Windows resource script (icon, version info, manifest) with
// windres.exe (GNU) or rc.exe (MSVC) and links the result into the binary.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=resources/app.rc");
    println!("cargo:rerun-if-changed=resources/app.manifest");
    println!("cargo:rerun-if-changed=resources/assets/app.ico");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
        let object = out.join("app.o");
        let status = Command::new("windres.exe")
            .args([
                "--codepage=65001",
                "--output-format=coff",
                "--include-dir=resources",
                "--input=resources/app.rc",
                "--output",
            ])
            .arg(&object)
            .status()
            .expect("failed to run windres.exe");
        assert!(status.success(), "windres.exe failed");
        println!("cargo:rustc-link-arg-bins={}", object.display());
        return;
    }
    let res = out.join("app.res");
    let rc = find_rc().unwrap_or_else(|| PathBuf::from("rc.exe"));
    let status = Command::new(&rc)
        .args(["/nologo", "/fo"])
        .arg(&res)
        .arg("resources/app.rc")
        .status()
        .unwrap_or_else(|error| panic!("failed to run {}: {error}", rc.display()));
    assert!(status.success(), "rc.exe failed");
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

fn find_rc() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("rc.exe");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<_> = std::fs::read_dir(&kits).ok()?.flatten().map(|e| e.path()).collect();
    versions.sort();
    versions.into_iter().rev().map(|v| v.join("x64").join("rc.exe")).find(|p| p.exists())
}
