//! Links libghostty-vt when the `ghostty` feature is on (spec §5.7, §13.5).
//!
//! The library is built by `cargo xtask vt` into the developer cache (see `vt_pin.rs`). This
//! script only checks that the installed library carries the stamp of the pinned build for the
//! target and emits the link lines. It never downloads or builds anything; when the library is
//! missing it fails with the command to run.

#[allow(dead_code, reason = "the pin is shared with `cargo xtask vt`, which uses the rest")]
#[path = "vt_pin.rs"]
mod vt_pin;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    println!("cargo:rerun-if-changed=vt_pin.rs");
    if env::var_os("CARGO_FEATURE_GHOSTTY").is_none() {
        return ExitCode::SUCCESS;
    }
    println!("cargo:rerun-if-env-changed={}", vt_pin::LIB_DIR_ENV);
    for name in vt_pin::CACHE_ENV {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let target = env::var("TARGET").unwrap_or_default();
    let dir = match env::var_os(vt_pin::LIB_DIR_ENV).filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => match vt_pin::cache_root(|name| env::var(name).ok()) {
            Some(root) => vt_pin::lib_dir(&root, &target),
            None => {
                eprintln!(
                    "console-terminal (feature `ghostty`): none of {} is set, so the libghostty-vt \
                     cache cannot be found. Set {} to the directory `cargo xtask vt` printed.",
                    vt_pin::CACHE_ENV.join(", "),
                    vt_pin::LIB_DIR_ENV
                );
                return ExitCode::FAILURE;
            }
        },
    };
    let stamp = dir.join(vt_pin::STAMP_FILE);
    let lib = dir.join("lib").join(vt_pin::static_lib_file(&target));
    println!("cargo:rerun-if-changed={}", stamp.display());
    println!("cargo:rerun-if-changed={}", lib.display());
    let stamped = std::fs::read_to_string(&stamp).is_ok_and(|s| s == vt_pin::stamp_text(&target));
    if !stamped || !lib.is_file() {
        eprintln!(
            "console-terminal (feature `ghostty`): libghostty-vt {} for {target} is not built \
             (expected {} with the stamp of the pinned build).\nRun `cargo xtask vt{}` once; it \
             downloads the pinned Zig and libghostty-vt source, verifies them, and builds the \
             library. `cargo build` itself never downloads anything.",
            vt_pin::GHOSTTY_VERSION,
            lib.display(),
            if target.is_empty() { String::new() } else { format!(" --target {target}") },
        );
        return ExitCode::FAILURE;
    }
    println!("cargo:rustc-link-search=native={}", dir.join("lib").display());
    println!("cargo:rustc-link-lib=static={}", vt_pin::static_lib_name(&target));
    if target.contains("windows") {
        // The static library imports from ntdll (Zig's standard library on Windows).
        println!("cargo:rustc-link-lib=dylib=ntdll");
    }
    ExitCode::SUCCESS
}
