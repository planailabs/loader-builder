# The loader build orchestrator (`xtask`), host-native and built offline so a
# consumer's Makefile can drive it via `nix run .#xtask`. Owns update-manifest +
# tarball generation and the ninja graph. Self-contained: the source is the loader's
# OWN xtask crate plus its loader-engine/loader-manifest path deps, sliced via fileset
# so unrelated loader changes don't trigger a rebuild. No consumer arguments — every
# input lives in the loader submodule.
{ pkgs, lib }:
let
  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [
      ../../crates/xtask
      ../../crates/loader-engine
      ../../crates/loader-manifest
    ];
  };
in
pkgs.rustPlatform.buildRustPackage {
  pname = "xtask";
  version = "0.1.0";
  inherit src;
  cargoRoot = "crates/xtask";
  buildAndTestSubdir = "crates/xtask";
  cargoLock.lockFile = ../../crates/xtask/Cargo.lock;
  doCheck = false;
  meta.mainProgram = "xtask";
}
