# The native splash spinner (softbuffer/winit), cross-built per arch via cargo-zigbuild
# — shown while the launcher mounts the runtime, before the app window appears. Unlike
# the launcher it CANNOT be static-musl (a GUI needs a dynamic loader), so linux targets
# gnu; the binary carries no nix-store paths and resolves the TARGET machine's system
# libs at runtime. mac links AppKit/CoreGraphics etc. from the Apple SDK via SDKROOT.
#
# Curried: the loader knows where its OWN spinner crate + Cargo.lock live, so the only
# per-build inputs the consumer supplies are
#   loaderToml    its [spinner] block bakes the brand colours via the crate's build.rs
#                 (rrggbb hex; empty/absent -> the crate's plan.ai defaults).
#   rustToolchain the consumer's cross-target toolchain (carries the win/mac/linux std).
#   macosx-sdk    Apple SDK source for darwin targets (Cocoa frameworks via SDKROOT).
#   dedupeScript  macho-dedupe-dylibs.py — repoints zig's duplicate libobjc load command
#                 so modern dyld doesn't SIGABRT the GUI before main() (darwin only).
# Returns a `{ zigTarget, outDir }` -> derivation builder, one spinner per arch.
{ pkgs, lib }:
{ loaderToml, rustToolchain, dedupeScript, macosx-sdk ? null }:
let
  spinnerSrc = ../../crates/spinner;
  spinnerVendor = pkgs.rustPlatform.importCargoLock {
    lockFile = spinnerSrc + "/Cargo.lock";
  };
  # Splash colour scheme from loader.toml [spinner], baked at build time (read by the
  # crate's build.rs). Empty strings -> the crate keeps its built-in defaults.
  spinnerColors = let s = loaderToml.spinner or { }; in {
    PLANAI_SPINNER_CANVAS = s.canvas or "";
    PLANAI_SPINNER_BRAND = s.brand or "";
    PLANAI_SPINNER_TEXT = s.text or "";
    PLANAI_SPINNER_TRACK = s.track or "";
  };
in
{ zigTarget, outDir }:
  pkgs.runCommand "plan-ai-spinner-${outDir}"
    ({
      nativeBuildInputs = [ rustToolchain pkgs.cargo-zigbuild pkgs.zig ]
        ++ lib.optionals (lib.hasInfix "apple-darwin" zigTarget) [ pkgs.python3 pkgs.rcodesign ];
    } // spinnerColors // lib.optionalAttrs (lib.hasInfix "apple-darwin" zigTarget) {
      SDKROOT = macosx-sdk;
    })
    ''
      export HOME="$TMPDIR" CARGO_HOME="$TMPDIR/cargo" XDG_CACHE_HOME="$TMPDIR/cache"
      cp -r ${spinnerSrc}/. src && chmod -R u+w src && cd src
      mkdir -p .cargo
      printf '[source.crates-io]\nreplace-with = "vendored-sources"\n[source.vendored-sources]\ndirectory = "%s"\n' "${spinnerVendor}" > .cargo/config.toml
      cargo zigbuild --release --offline --target ${zigTarget}
      mkdir -p "$out"
      for b in plan-ai-spinner plan-ai-spinner.exe; do
        if [ -f "target/${outDir}/release/$b" ]; then cp "target/${outDir}/release/$b" "$out/"; fi
      done
      ${lib.optionalString (lib.hasInfix "apple-darwin" zigTarget) ''
        # zig links libobjc.A.dylib twice -> modern dyld SIGABRTs before main()
        # ("duplicate linked dylib"), so the GUI spinner never starts on macOS.
        # Repoint the duplicate to its symlink alias (ordinals preserved) and
        # re-sign ad-hoc (the edit voids zig's linker signature).
        chmod +w "$out/plan-ai-spinner"
        python3 ${dedupeScript} "$out/plan-ai-spinner"
        rcodesign sign "$out/plan-ai-spinner" "$out/plan-ai-spinner"
      ''}
    ''
