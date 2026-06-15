// Bake the optional-feature catalog into `KNOWN_FEATURES` from loader.toml.
//
// loader.toml's `[[feature]]` (name + default) is the single source of truth. The
// flake reads it and passes it here as PLANAI_FEATURES="name=0|1 name=0|1 …"; we
// generate `pub const KNOWN_FEATURES` into OUT_DIR (lib.rs include!s it). A fallback
// (matching loader.toml's current defaults) keeps bare `cargo` builds + tests working
// when the env var isn't set (non-flake builds that don't consume it at runtime).
use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-env-changed=PLANAI_FEATURES");
    let spec =
        env::var("PLANAI_FEATURES").unwrap_or_else(|_| "openwebui=1 hermes=0 llamacpp=0".into());
    let mut entries = String::new();
    for tok in spec.split_whitespace() {
        let (name, on) = tok.rsplit_once('=').unwrap_or((tok, "0"));
        let on = matches!(on, "1" | "true");
        entries.push_str(&format!("    ({name:?}, {on}),\n"));
    }
    let code = format!(
        "/// `(name, enabled_by_default)` — generated from loader.toml via PLANAI_FEATURES.\n\
         pub const KNOWN_FEATURES: &[(&str, bool)] = &[\n{entries}];\n"
    );
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("features.rs");
    fs::write(&out, code).expect("write features.rs");
}
