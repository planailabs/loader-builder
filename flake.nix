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
      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          lib = pkgs.lib;
          onLinux = lib.optionals pkgs.stdenv.isLinux;

          # The spinner is a winit/softbuffer window — it needs X11/Wayland/GL at
          # RUNTIME (the bare cargo binary, not the steam-run/FHS path), so we put
          # them on LD_LIBRARY_PATH below. Linux-only.
          guiLibs = with pkgs; onLinux [
            xorg.libX11
            xorg.libXcursor
            xorg.libXi
            libxrandr
            libxcb
            libxkbcommon
            wayland
            libGL
            fontconfig
          ];

          # The mount/extract tools the loader drives (and the itest make-flow packs
          # with): mksquashfs/unsquashfs, squashfuse, and bubblewrap for the FHS path.
          mountTools = with pkgs; onLinux [ squashfsTools squashfuse bubblewrap ];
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

            # So the cargo-built spinner finds X11/Wayland/GL without steam-run.
            LD_LIBRARY_PATH = lib.makeLibraryPath guiLibs;

            shellHook = ''
              echo "loader devshell ready."
              echo "  build:  cargo build -p loader-core -p loader-splash -p plan-ai-spinner"
              echo "  test:   cargo test --manifest-path crates/loader-itest/Cargo.toml"
              echo "          cargo test -p loader-manifest -p loader-engine"
            '';
          };
        });
    };
}
