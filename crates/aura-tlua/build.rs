use std::path::PathBuf;

fn main() {
    // Logic repo layout: crates/aura-tlua -> ../../vendor/tlua
    // Read CARGO_MANIFEST_DIR at run time (Cargo sets it for build scripts)
    // rather than baking it in with env!, so a shared CARGO_TARGET_DIR across
    // checkouts of this repo still resolves each checkout's own vendor/tlua.
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let dir = PathBuf::from(manifest_dir)
        .join("..")
        .join("..")
        .join("vendor")
        .join("tlua");
    let dir = dir.canonicalize().unwrap_or(dir);
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=static=tlua");
    // Go's c-archive runtime needs these on Linux.
    #[cfg(target_os = "linux")]
    {
        println!("cargo:rustc-link-lib=pthread");
        println!("cargo:rustc-link-lib=dl");
        println!("cargo:rustc-link-lib=m");
    }
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rustc-link-lib=resolv");
    }
    // Go's Windows c-archive runtime pulls in these system libraries.
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rustc-link-lib=ntdll");
        println!("cargo:rustc-link-lib=ws2_32");
        println!("cargo:rustc-link-lib=winmm");
    }
    println!("cargo:rerun-if-changed={}", dir.join("libtlua.a").display());
    println!("cargo:rerun-if-changed=build.rs");
}
