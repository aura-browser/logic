use std::path::PathBuf;

fn main() {
    // Logic repo layout: crates/aura-tlua -> ../../vendor/tlua
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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
    println!("cargo:rerun-if-changed={}", dir.join("libtlua.a").display());
    println!("cargo:rerun-if-changed=build.rs");
}
