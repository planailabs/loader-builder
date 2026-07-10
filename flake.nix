{
  description = "plan.ai loader — devshell for hacking on the loader crates and the loader-itest harness";

  # Matches the consumer repo's pin (nixos-unstable) so the toolchain agrees.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      # The loader nix library, as a function a consumer applies with its OWN pinned
      # pkgs + nixpkgs (the lib is system-agnostic — the consumer picks the system):
      #   loaderLib = inputs.loader.loaderLib { inherit pkgs; nixpkgs = inputs.nixpkgs; };
      #   loaderLib.xtask / .mkSpinner / .libdmg-hfsplus / .usb-image-tools / .macosx-sdk
      #   / .mkNixosFhs / .mkSqfs / .mkDmg / .readStores …
      # Builders that slice loader source (xtask, mkSpinner) reference the loader's OWN
      # tree (this flake), so their relative paths resolve here regardless of consumer.
      loaderLib = import ./nix/loader;

      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          lib = pkgs.lib;
          onLinux = lib.optionals pkgs.stdenv.isLinux;

          # The spinner is a winit/softbuffer window — it needs X11/Wayland/GL at
          # RUNTIME (the bare cargo binary, not the steam-run/FHS path), so we put
          # them on LD_LIBRARY_PATH below. Linux-only.
          guiLibs = with pkgs; onLinux [
            libx11
            libxcursor
            libxi
            libxrandr
            libxcb
            libxkbcommon
            wayland
            libGL
            fontconfig
          ];

          # The mount/extract tools the loader drives (and the itest make-flow packs
          # with): mksquashfs/unsquashfs, squashfuse, bubblewrap for the FHS path,
          # and mtools/dosfstools so the fake make-image example builds a real FAT32
          # image (mkfs.vfat + mcopy) without a VM or sudo. jq for the manifest steps.
          mountTools = with pkgs; onLinux [ squashfsTools squashfuse bubblewrap fuse-overlayfs mtools dosfstools jq ];
        in
        {
          default = pkgs.mkShell {
            packages = (with pkgs; [
              cargo
              rustc
              rustfmt
              clippy
              rust-analyzer
              pkg-config
            ]) ++ mountTools ++ guiLibs;

            # loader-core's build.rs embeds these blobs on Linux (it panics if the
            # squashfuse_ll/unsquashfs paths are unset); point them at the nixpkgs
            # tools so `cargo build`/`cargo test` work here and the itest make-flow
            # test can actually pack + extract a squashfs.
            PLANAI_UNSQUASHFS = lib.optionalString pkgs.stdenv.isLinux "${pkgs.squashfsTools}/bin/unsquashfs";
            PLANAI_SQUASHFUSE_LL = lib.optionalString pkgs.stdenv.isLinux "${pkgs.squashfuse}/bin/squashfuse_ll";
            PLANAI_BWRAP_BIN = lib.optionalString pkgs.stdenv.isLinux "${pkgs.bubblewrap}/bin/bwrap";
            PLANAI_FUSE_OVERLAYFS = lib.optionalString pkgs.stdenv.isLinux "${pkgs.fuse-overlayfs}/bin/fuse-overlayfs";

            # So the cargo-built spinner finds X11/Wayland/GL without steam-run.
            LD_LIBRARY_PATH = lib.makeLibraryPath guiLibs;
            # Mark us as inside the devshell, so the generated example Makefile's
            # "run inside nix develop" guard passes.
            PLANAI_DEVSHELL = "1";

            shellHook = ''
              echo "loader devshell ready."
              echo "  build:  cargo build --manifest-path crates/loader-core/Cargo.toml   # per-crate, no workspace"
              echo "  test:   cargo test --manifest-path crates/loader-itest/Cargo.toml"
              echo "          cargo test --manifest-path crates/loader-manifest/Cargo.toml"
              echo "          cargo test --manifest-path crates/loader-engine/Cargo.toml"
              echo "  demo:   ( cd examples/fake-image && make image )   # full fake make→image flow"
            '';
          };
        });
    };
}
