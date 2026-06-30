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
  toolchains = import ./toolchains.nix { inherit pkgs; };
  macosx-sdk = import ./macosx-sdk.nix { inherit nixpkgs; };
  msvcRuntime = import ./msvc-runtime.nix { inherit pkgs; };
  # The zig duplicate-dylib fixup (repoints libobjc so dyld doesn't SIGABRT the binary
  # before main()), used by every macOS cross build (spinner/launcher/usbd). Owned here.
  machoDedupe = ../../scripts/macho-dedupe-dylibs.py;
in
packers // dev // toolchains // {
  inherit macosx-sdk machoDedupe;
  # buildFHSEnv builder; targetPkgNames from loader.toml [fhs].target_pkgs.
  mkNixosFhs = fhs;
  # dist/.stores reader (pass the consumer's dir).
  readStores = distStores: import ./stores.nix { inherit distStores; };
  # The build orchestrator, built from the loader's own crates (no consumer args).
  xtask = import ./xtask.nix { inherit pkgs lib; };
  # The splash spinner cross-builder. Pass at least { loaderToml }; rustToolchain,
  # dedupeScript and macosx-sdk default to the loader's own — then call the result
  # with { zigTarget, outDir }. Override any default for a non-standard consumer.
  mkSpinner = args:
    (import ./spinner.nix { inherit pkgs lib; }) {
      loaderToml = args.loaderToml;
      rustToolchain = args.rustToolchain or toolchains.rustToolchain;
      dedupeScript = args.dedupeScript or machoDedupe;
      macosx-sdk = args.macosx-sdk or macosx-sdk;
    };
  # libdmg-hfsplus: builds deterministic macOS dmgs on Linux (the `dmg` tool).
  libdmg-hfsplus = import ./libdmg-hfsplus.nix { inherit pkgs; };
  # Pinned userspace FAT32 tooling (mtools/dosfstools/…) for make-usb-image.sh.
  usb-image-tools = import ./usb-image-tools.nix { inherit pkgs; };
  # MSVC C++ redistributable runtime (the pip wheel + the extracted DLLs). `.dlls` ship
  # beside msvc-linked binaries (llmfit.exe) so they find VCRUNTIME140.dll without the
  # VC++ redist; `.wheel` is unzipped into the windows python runtime (torch needs
  # MSVCP140*.dll). Exposed whole so consumers don't reach into the file directly.
  inherit msvcRuntime;
  msvcDlls = msvcRuntime.dlls;
}
