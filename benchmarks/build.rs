//! Records the compiler and build profile the benchmark code is compiled with, so every
//! result can state them (spec §2.4: "every result records ... build profile").

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RUSTC");

    // Cargo sets RUSTC for build scripts to the compiler it is using for this build.
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let version = Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=CONSOLE_BENCH_RUSTC={version}");

    for (var, key) in [
        ("TARGET", "CONSOLE_BENCH_TARGET"),
        ("PROFILE", "CONSOLE_BENCH_PROFILE"),
        ("OPT_LEVEL", "CONSOLE_BENCH_OPT_LEVEL"),
    ] {
        let value = std::env::var(var).unwrap_or_else(|_| "unknown".to_owned());
        println!("cargo:rustc-env={key}={value}");
    }
}
