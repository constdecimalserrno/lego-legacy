//! Build-time zero-crate Rust-to-WASM compilation of `tools/tv-wasm` into
//! `$OUT_DIR/watch.wasm` for embedding in `lego-legacy-core` (`/watch`, #489).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

const WASM_MAGIC_HEADER: [u8; 8] = [0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];

fn fail(msg: &str) -> ! {
    eprintln!("lego-legacy-core build.rs error: {msg}");
    process::exit(1);
}

fn emit_rerun_tree(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            emit_rerun_tree(&path);
        } else {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn main() {
    let manifest_dir = match env::var("CARGO_MANIFEST_DIR") {
        Ok(val) => PathBuf::from(val),
        Err(err) => fail(&format!("CARGO_MANIFEST_DIR not set: {err}")),
    };
    let out_dir = match env::var("OUT_DIR") {
        Ok(val) => PathBuf::from(val),
        Err(err) => fail(&format!("OUT_DIR not set: {err}")),
    };

    let wasm_crate_dir = manifest_dir.join("../tools/tv-wasm");
    let wasm_src_dir = wasm_crate_dir.join("src");
    let wasm_lib_rs = wasm_src_dir.join("lib.rs");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RUSTC");
    println!(
        "cargo:rerun-if-changed={}",
        wasm_crate_dir.join("Cargo.toml").display()
    );
    emit_rerun_tree(&wasm_src_dir);

    if !wasm_lib_rs.is_file() {
        fail(&format!(
            "missing WASM crate entry point at {}",
            wasm_lib_rs.display()
        ));
    }

    let out_wasm = out_dir.join("watch.wasm");
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());

    let output = match Command::new(&rustc)
        .arg(&wasm_lib_rs)
        .arg("--crate-name")
        .arg("lego_watch_wasm")
        .arg("--crate-type")
        .arg("cdylib")
        .arg("--edition")
        .arg("2021")
        .arg("--target")
        .arg("wasm32-unknown-unknown")
        .arg("-C")
        .arg("opt-level=3")
        .arg("-C")
        .arg("lto=fat")
        .arg("-C")
        .arg("panic=abort")
        .arg("-C")
        .arg("strip=symbols")
        .arg("-o")
        .arg(&out_wasm)
        .output()
    {
        Ok(out) => out,
        Err(err) => fail(&format!("failed to execute `{rustc}`: {err}")),
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        fail(&format!(
            "compiling `tools/tv-wasm` for `wasm32-unknown-unknown` failed (exit {:?}).\n\
             Ensure the target is installed: `rustup target add wasm32-unknown-unknown`\n\
             stdout:\n{stdout}\nstderr:\n{stderr}",
            output.status.code()
        ));
    }

    let bytes = match fs::read(&out_wasm) {
        Ok(b) => b,
        Err(err) => fail(&format!(
            "compiled WASM artifact unreadable at {}: {err}",
            out_wasm.display()
        )),
    };
    if bytes.len() < WASM_MAGIC_HEADER.len()
        || bytes.get(..WASM_MAGIC_HEADER.len()) != Some(WASM_MAGIC_HEADER.as_slice())
    {
        fail(&format!(
            "compiled artifact at {} is not a valid WebAssembly v1 module ({} bytes)",
            out_wasm.display(),
            bytes.len()
        ));
    }
}
