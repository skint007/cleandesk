//! Checks that the video encoder gets its fast code. Without it, encoding takes twice as long, and the
//! encoder's own build does not say so.

use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // Turns the fast code off, for those who want that.
    println!("cargo::rerun-if-env-changed=OPENH264_NO_ASM");
    // Where the encoder's build looks for it.
    println!("cargo::rerun-if-env-changed=NASM");
    let nasm = std::env::var_os("NASM").unwrap_or_else(|| "nasm".into());
    let needs_nasm = std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|arch| arch.starts_with("x86"));
    if !needs_nasm || std::env::var_os("OPENH264_NO_ASM").is_some() {
        return;
    }
    if !Command::new(nasm).arg("-v").output().is_ok_and(|nasm| nasm.status.success()) {
        println!(
            "cargo::error=nasm is missing, without which video encoding is slow. Install it, run `cargo clean \
             -p openh264-sys2`, and build again."
        );
    }
}
