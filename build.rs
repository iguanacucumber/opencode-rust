//! Enable identical-code folding when the active ELF linker supports it.
//!
//! GNU ld does not support `--icf=all`, so probe the configured linker first
//! and only emit the flag on success. This keeps default GNU-ld builds working
//! while allowing mold/lld builds (including the repository's usual mold
//! `RUSTFLAGS`) to fold duplicate functions.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for name in ["CARGO_CFG_TARGET_OS", "CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS", "RUSTC_LINKER"] {
        println!("cargo:rerun-if-env-changed={name}");
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let Ok(out_dir) = env::var("OUT_DIR") else {
        return;
    };
    let linker = env::var("RUSTC_LINKER").unwrap_or_else(|_| "cc".to_string());
    let mut link_args = Vec::new();
    if let Ok(encoded) = env::var("CARGO_ENCODED_RUSTFLAGS") {
        let flags: Vec<&str> = encoded.split('\x1f').collect();
        collect_link_args(&flags, &mut link_args);
    } else if let Ok(plain) = env::var("RUSTFLAGS") {
        let flags: Vec<&str> = plain.split_whitespace().collect();
        collect_link_args(&flags, &mut link_args);
    }

    let source = PathBuf::from(&out_dir).join("icf-probe.c");
    let output = PathBuf::from(&out_dir).join("icf-probe");
    if fs::write(&source, "int main(void) { return 0; }\n").is_err() {
        return;
    }
    let status = Command::new(&linker)
        .args(&link_args)
        .arg("-Wl,--icf=all")
        .arg("-x")
        .arg("c")
        .arg(&source)
        .arg("-o")
        .arg(&output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = fs::remove_file(&source);
    let _ = fs::remove_file(&output);
    if status.is_ok_and(|status| status.success()) {
        println!("cargo:rustc-link-arg-bins=-Wl,--icf=all");
    }
}

fn collect_link_args(flags: &[&str], out: &mut Vec<String>) {
    let mut index = 0;
    while index < flags.len() {
        let flag = flags[index];
        if flag == "-C" && index + 1 < flags.len() {
            if let Some(arg) = flags[index + 1].strip_prefix("link-arg=") {
                out.push(arg.to_string());
            }
            index += 2;
            continue;
        }
        if let Some(rest) = flag.strip_prefix("-C")
            && let Some(arg) = rest.strip_prefix("link-arg=")
        {
            out.push(arg.to_string());
        }
        index += 1;
    }
}
