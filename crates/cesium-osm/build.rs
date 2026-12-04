use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=LIBDEFLATE_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LIBDEFLATE_LIB_NAME");
    println!("cargo:rerun-if-env-changed=CONDA_PREFIX");

    if env::var_os("CARGO_FEATURE_LIBDEFLATE").is_none() {
        return;
    }

    if let Ok(dir) = env::var("LIBDEFLATE_LIB_DIR") {
        if !dir.is_empty() {
            println!("cargo:rustc-link-search=native={dir}");
        }
    } else if let Ok(conda) = env::var("CONDA_PREFIX") {
        let win_lib = PathBuf::from(&conda).join("Library").join("lib");
        let unix_lib = PathBuf::from(&conda).join("lib");
        if win_lib.is_dir() {
            println!("cargo:rustc-link-search=native={}", win_lib.display());
        } else if unix_lib.is_dir() {
            println!("cargo:rustc-link-search=native={}", unix_lib.display());
        }
    } else if cfg!(target_os = "macos") {
        for cand in ["/opt/homebrew/lib", "/usr/local/lib"] {
            if PathBuf::from(cand).is_dir() {
                println!("cargo:rustc-link-search=native={cand}");
            }
        }
    }

    let lib_name = env::var("LIBDEFLATE_LIB_NAME").unwrap_or_else(|_| "deflate".to_string());
    println!("cargo:rustc-link-lib={lib_name}");
}
