// Embed the splash spinner binary (all OSes) into loader-splash, fed by the consumer's
// build via env (the flake passes the cross-built store path as PLANAI_SPINNER_BIN).
// Empty when unset (dev / bare cargo); the file always exists so include_bytes! compiles
// everywhere — materialize_spinner then falls back to the PLANAI_SPINNER dev override.
use std::{env, fs, path::Path};

fn main() {
    let out = env::var("OUT_DIR").unwrap();
    let dst = Path::new(&out).join("spinner");
    let bytes = match env::var("PLANAI_SPINNER_BIN") {
        Ok(p) if !p.is_empty() => {
            fs::read(&p).unwrap_or_else(|e| panic!("read PLANAI_SPINNER_BIN={p}: {e}"))
        }
        _ => Vec::new(),
    };
    fs::write(&dst, bytes).unwrap();
    println!("cargo:rerun-if-env-changed=PLANAI_SPINNER_BIN");
    println!("cargo:rerun-if-changed=build.rs");
}
