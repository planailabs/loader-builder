// Embed the static squashfuse_ll + unsquashfs (linux mount) and the static bubblewrap
// (NixOS FHS namespace) into loader-core, fed by the consumer's build via env (the flake
// passes the cross-built store paths; the devshell points them at nixpkgs tools). On
// linux the two mount tools are REQUIRED — the build panics rather than silently ship
// a launcher that can't mount (bare `cargo check` outside the devshell: point them at
// /dev/null). Non-linux targets and the optional bwrap/fuse-overlayfs embed empty; the
// files always exist so include_bytes! compiles everywhere. (The splash spinner moved
// to loader-splash, which embeds it the same way.)
use std::{env, fs, path::Path};

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out = env::var("OUT_DIR").unwrap();
    for (var, name) in [
        ("PLANAI_SQUASHFUSE_LL", "squashfuse_ll"),
        ("PLANAI_UNSQUASHFS", "unsquashfs"),
    ] {
        let dst = Path::new(&out).join(name);
        let bytes = if target_os == "linux" {
            match env::var(var) {
                Ok(p) if !p.is_empty() => {
                    fs::read(&p).unwrap_or_else(|e| panic!("read {var}={p}: {e}"))
                }
                _ => panic!("{var} must point at the static {name} for the linux launcher"),
            }
        } else {
            Vec::new()
        };
        fs::write(&dst, bytes).unwrap();
        println!("cargo:rerun-if-env-changed={var}");
    }
    // Optional linux tools embedded only when the flake points them at a static binary;
    // empty otherwise (the include_bytes! target always exists so the crate compiles).
    for (var, name) in [
        ("PLANAI_BWRAP_BIN", "bwrap"),
        ("PLANAI_FUSE_OVERLAYFS", "fuse-overlayfs"),
    ] {
        let dst = Path::new(&out).join(name);
        let bytes = match env::var(var) {
            Ok(p) if !p.is_empty() && target_os == "linux" => {
                fs::read(&p).unwrap_or_else(|e| panic!("read {var}={p}: {e}"))
            }
            _ => Vec::new(),
        };
        fs::write(&dst, bytes).unwrap();
        println!("cargo:rerun-if-env-changed={var}");
    }
    // Bake the product id from loader.toml [manifest].product (flake passes PLANAI_PRODUCT).
    // The launcher asserts a component pool's manifest `product` matches this before adopting
    // it, so a bundle dropped beside ANOTHER product on the same drive never runs its
    // components. Empty when unset (bare cargo / dev) → the assertion is skipped so tests build.
    println!("cargo:rerun-if-env-changed=PLANAI_PRODUCT");
    let product = env::var("PLANAI_PRODUCT").unwrap_or_default();
    fs::write(
        Path::new(&out).join("product.rs"),
        format!(
            "/// This launcher's product id — baked from loader.toml `[manifest].product` via\n\
             /// PLANAI_PRODUCT (see build.rs). Empty in non-flake/dev builds (assertion skipped).\n\
             pub const EXPECTED_PRODUCT: &str = {product:?};\n"
        ),
    )
    .expect("write product.rs");
    println!("cargo:rerun-if-changed=build.rs");
}
