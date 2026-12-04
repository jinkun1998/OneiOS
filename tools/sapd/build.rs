//! Links the static Unicorn library that `scripts/sapd/build.sh` builds
//! (pinned Unicorn 2.1.4 + ipatool's iOS patch, tools/sapd/patches/
//! unicorn-ios.patch). The path is taken from `SAPD_UNICORN_LIB`; without it
//! the default host build location under `out/unicorn/` is used. Fails with a
//! clear message so a missing library is never silently linked.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=SAPD_UNICORN_LIB");
    println!("cargo:rerun-if-changed=build.rs");

    let lib = match env::var_os("SAPD_UNICORN_LIB") {
        Some(p) => PathBuf::from(p),
        None => {
            // Default host build location (repo out/unicorn/build/libunicorn.a).
            let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
            crate_dir.join("../../out/unicorn/build/libunicorn.a")
        }
    };

    if !lib.is_file() {
        panic!(
            "no Unicorn static library at {} — run scripts/sapd/build.sh (it builds \
             pinned Unicorn 2.1.4 with the iOS patch) or set SAPD_UNICORN_LIB to a built libunicorn.a",
            lib.display()
        );
    }

    let dir = lib.parent().unwrap();
    println!("cargo:rustc-link-search=native={}", dir.display());
    let name = lib.file_name().unwrap().to_string_lossy();
    if name.ends_with(".so") {
        // e.g. libunicorn.so.2 — the reference's prebuilt host library
        println!("cargo:rustc-link-lib=dylib=unicorn");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
    } else {
        println!("cargo:rustc-link-lib=static=unicorn");
    }

    // Unicorn's TCG uses 16-byte atomics (cputlb.c); on Linux x86-64 those come
    // from libatomic. aarch64 targets provide them natively, so iOS needs none.
    let target = env::var("TARGET").unwrap_or_default();
    if target.contains("linux") && target.contains("x86_64") {
        println!("cargo:rustc-link-lib=dylib=atomic");
    }
}
