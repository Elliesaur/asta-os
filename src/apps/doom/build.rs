//! Build the Doom engine (C, in engine/) as a static program; asta-doom
//! carries it inside itself and runs it as a child process.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    if let Err(e) = build() {
        println!("cargo:warning=building the Doom engine failed: {}", e);
        std::process::exit(1);
    }
}

fn build() -> Result<(), String> {
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").map_err(|e| e.to_string())?).join("engine");
    let out = PathBuf::from(std::env::var("OUT_DIR").map_err(|e| e.to_string())?).join("doom-engine");
    println!("cargo:rerun-if-changed=engine");
    println!("cargo:rerun-if-env-changed=CC");
    let mut sources: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {}", dir.display(), e))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "c"))
        .collect();
    sources.sort();
    let cc = std::env::var("CC").unwrap_or_else(|_unset| "cc".into());
    let status = Command::new(&cc)
        .args(["-O2", "-std=gnu99", "-w", "-static", "-fno-strict-aliasing"])
        .args(["-Wno-error=implicit-function-declaration", "-Wno-error=int-conversion", "-Wno-error=incompatible-pointer-types"])
        .args(["-DNORMALUNIX", "-DLINUX", "-D_DEFAULT_SOURCE", "-DDOOMGENERIC_RESX=320", "-DDOOMGENERIC_RESY=200", "-DFEATURE_SOUND"])
        .arg("-o")
        .arg(&out)
        .args(&sources)
        .arg("-lm")
        .status()
        .map_err(|e| format!("{}: {}", cc, e))?;
    if !status.success() {
        return Err(format!("{} exited with {}", cc, status));
    }
    Ok(())
}
