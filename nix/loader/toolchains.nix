# Rust toolchains for the loader's cross-build targets — the single source of truth for
# WHICH platforms the loader cross-builds (win/mac + linux x64/arm64, gnu + musl). The
# launcher/usbd/spinner cross builds and their makeRustPlatform wrappers all draw from
# here. Requires the consumer's pkgs to carry the rust-overlay (pkgs.rust-bin); these
# attrs are lazy, so a consumer that never cross-builds never forces rust-bin.
{ pkgs }:
let
  # The cross-std targets the native launcher/usbd/spinner need (cargo-zigbuild links
  # the C side; rustc needs the matching std). musl for the static linux launcher; gnu
  # for the dynamic linux spinner; win-gnu + apple-darwin for the cross legs.
  crossTargets = [
    "x86_64-pc-windows-gnu" "aarch64-apple-darwin"
    "x86_64-unknown-linux-gnu" "x86_64-unknown-linux-musl"
    "aarch64-unknown-linux-gnu" "aarch64-unknown-linux-musl"
  ];
  rustCross = pkgs.rust-bin.stable.latest.minimal.override { targets = crossTargets; };
  # Full stable toolchain + wasm32 for Dioxus SPAs (dx/cargo need a full rustc for wasm).
  wasm = pkgs.rust-bin.stable.latest.default.override { targets = [ "wasm32-unknown-unknown" ]; };
in
{
  rustToolchain = rustCross;
  wasmToolchain = wasm;
  crossRustPlatform = pkgs.makeRustPlatform { cargo = rustCross; rustc = rustCross; };
  wasmRustPlatform = pkgs.makeRustPlatform { cargo = wasm; rustc = wasm; };
}
