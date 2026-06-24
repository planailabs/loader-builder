# fake-image — the loader's full make→image flow, faked end to end

A self-contained example product that runs the **complete** loader build pipeline
— render → pack components → manifest → bundle → assemble + pack a real FAT32
image — with **stub data**, offline, using only the loader devshell's tools
(`mksquashfs`, `mtools`, `jq`). No downloads, no nix builds.

It exercises everything the real flow does:

- **Multiple components**: `runtime` (core, per-target), `assets` (core, shared),
  and `extras` (optional, `feature = "extras"`, off by default).
- **Feature gating**: `extras` is packed and listed in `update.json` (so a launcher
  could fetch it when enabled) but the **image-prep** step drops it from the burned
  image because its feature is off by default.
- **Extra files in the image**: a pre-seeded `models/` tree and a `data/` seed land
  at the drive root alongside the launcher, the per-target component pool, the
  manifest, `update.json`, `platforms.json`, and a README.
- **A real FAT32 image** built with `mkfs.vfat` + `mcopy` (no VM, no sudo).
- **Consumption by the real loader**: `resolve_pool` + `provide` discover and
  extract a component from the produced pool (see the
  `example_make_image_end_to_end` test in `crates/loader-itest`).

## Run it

```sh
cd third_party/loader
nix develop                      # the loader devshell (provides the tools)
cd examples/fake-image
make image                       # render is committed; this packs + builds the .img
make verify                      # inspect the image + a packed component
```

Output lands under `examples/fake-image/dist/`:

```
dist/components/linux-x64/*.squashfs   # packed components + manifest.json
dist/bundle/                           # launcher + per-target component pool
dist/fake-product.img                  # the burnable FAT32 image
```

`make clean` removes `dist/`.

## How it maps to the real pipeline

| Real flow                              | Here                                            |
|----------------------------------------|-------------------------------------------------|
| `loader.toml` → `xtask gen-makefile`   | committed `Makefile` (regenerate with xtask)    |
| `pack-component.sh` (product-specific) | `steps.sh pack` (generic mksquashfs)            |
| `xtask components-manifest`            | `steps.sh` writes the loader-manifest JSON      |
| `bundle.sh`                            | `steps.sh bundle`                               |
| `make-usb-image.sh`                    | `steps.sh image` (mtools, drops off-features)   |

The real product scripts are coupled to plan.ai component names and consumer-flake
outputs; this example reimplements the same *stages* generically so the whole flow
runs from the loader repo alone.
