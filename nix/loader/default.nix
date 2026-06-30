# The loader nix library. A consumer applies it with its pinned pkgs + nixpkgs —
# normally via the loader flake's `loaderLib` output (the regular flake path):
#
#   loaderLib = inputs.loader.loaderLib { inherit pkgs; nixpkgs = inputs.nixpkgs; };
#   loaderLib.mkSqfs "ow-assets" (loaderLib.readStores ../dist/.stores).ow-assets;
#   loaderLib.mkNixosFhs { system = "x86_64-linux"; targetPkgNames = fhsPkgs; };
#   (loaderLib.mkDmg { inherit libdmg; }) { name = "ow-assets"; src = …; };
{ pkgs, nixpkgs }:
let
  lib = pkgs.lib;
  packers = import ./packers.nix { inherit pkgs; };
  fhs = import ./fhs.nix { inherit nixpkgs; };
  dev = import ./devshell.nix { inherit pkgs lib; };
in
packers // dev // {
  # buildFHSEnv builder; targetPkgNames from loader.toml [fhs].target_pkgs.
  mkNixosFhs = fhs;
  # dist/.stores reader (pass the consumer's dir).
  readStores = distStores: import ./stores.nix { inherit distStores; };
  # The build orchestrator, built from the loader's own crates (no consumer args).
  xtask = import ./xtask.nix { inherit pkgs lib; };
  # The splash spinner cross-builder. Curried: pass { loaderToml, rustToolchain,
  # dedupeScript, macosx-sdk ? } then call the result with { zigTarget, outDir }.
  mkSpinner = import ./spinner.nix { inherit pkgs lib; };
  # libdmg-hfsplus: builds deterministic macOS dmgs on Linux (the `dmg` tool).
  libdmg-hfsplus = import ./libdmg-hfsplus.nix { inherit pkgs; };
  # Pinned userspace FAT32 tooling (mtools/dosfstools/…) for make-usb-image.sh.
  usb-image-tools = import ./usb-image-tools.nix { inherit pkgs; };
  # macOS SDK source (Cocoa frameworks) for cross-compiling Apple-dep crates via SDKROOT.
  macosx-sdk = import ./macosx-sdk.nix { inherit nixpkgs; };
  # MSVC C++ redistributable DLLs (vcruntime140*.dll, …), shipped beside msvc-linked
  # binaries (llmfit.exe) so they find VCRUNTIME140.dll without the VC++ redist.
  msvcDlls = (import ./msvc-runtime.nix { inherit pkgs; }).dlls;
}
