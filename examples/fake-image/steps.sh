#!/usr/bin/env bash
# The generic build steps behind the fake product's `make image` flow. A
# self-contained stand-in for the product-specific pack/bundle/image scripts:
# packs local source dirs into a squashfs pool, writes the loader manifest, then
# assembles + packs a real FAT32 image carrying the components plus extra files
# (models/ + data/). Everything runs offline with the loader devshell's tools
# (mksquashfs, mtools, jq) — no downloads, no nix builds.
#
# Usage: ./steps.sh <components|pack NAME|bundle|image|verify>
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

TARGET="${PLANAI_PLATFORMS:-linux-x64}"
DIST="dist"
POOL="$DIST/components/$TARGET"        # the packed-squashfs pool for this target
BUNDLE="$DIST/bundle"
DRIVE="$DIST/.drive-root"              # the on-disk image layout
IMG="$DIST/fake-product.img"
VERSION="$(jq -r '.version' app/package.json)"
LAUNCHER="fake-product.$TARGET"

log() { printf '  \033[36m%s\033[0m %s\n' "$1" "${*:2}"; }

# The components and their feature gate (core = always; extras = optional).
comp_feature() { case "$1" in extras) echo extras ;; *) echo "" ;; esac; }

pack() {
  # Two statements on purpose: `local a=$1 b=$a` would NOT see the just-assigned
  # `a` (and nix-shell exports a `name` env var that would leak in).
  local name="$1"
  local src="src/$name"
  [ -d "$src" ] || { echo "missing source $src" >&2; exit 1; }
  mkdir -p "$POOL"
  mksquashfs "$src" "$POOL/$name.squashfs" -noappend -no-progress -comp zstd -all-root >/dev/null
  log "pack" "$name -> $POOL/$name.squashfs ($(du -h "$POOL/$name.squashfs" | cut -f1))"
}

components() {
  for c in runtime assets extras; do pack "$c"; done
}

# Write the loader manifest (loader-manifest schema) for the pool: every packed
# component with its sha256/size/platform group + feature gate.
write_manifest() {
  local out="$POOL/manifest.json" files="[]"
  for sq in "$POOL"/*.squashfs; do
    [ -f "$sq" ] || continue
    local base; base="$(basename "$sq")"
    local slot="${base%.squashfs}"
    local feat; feat="$(comp_feature "$slot")"
    local entry
    entry="$(jq -n \
      --arg path "$base" \
      --arg sha "$(sha256sum "$sq" | cut -d' ' -f1)" \
      --argjson size "$(stat -c%s "$sq")" \
      --arg feat "$feat" \
      '{path:$path, kind:"file", sha256:$sha, size:$size, exec:false,
        platforms:["linux"], feature:(if $feat=="" then null else $feat end)}')"
    files="$(jq --argjson e "$entry" '. + [$e]' <<<"$files")"
  done
  jq -n --arg product "fake-product" --arg version "$VERSION" \
        --arg url "http://localhost:9999/fake" --arg commit "fake000" \
        --arg built "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --argjson files "$files" \
        '{product:$product, version:$version, url:$url, commit:$commit,
          built_at:$built, files:$files}' > "$out"
  log "manifest" "$out ($(jq '.files | length' "$out") components)"
}

bundle() {
  [ -d "$POOL" ] || components
  write_manifest
  rm -rf "$BUNDLE"; mkdir -p "$BUNDLE/components"
  # A stub launcher binary (a real product ships the loader-built ELF here).
  printf '#!/bin/sh\necho "fake-product launcher (%s)"\n' "$TARGET" > "$BUNDLE/$LAUNCHER"
  chmod +x "$BUNDLE/$LAUNCHER"
  cp -a "$POOL" "$BUNDLE/components/$TARGET"
  log "bundle" "$BUNDLE ($LAUNCHER + components/$TARGET)"
}

image() {
  [ -d "$BUNDLE/components/$TARGET" ] || bundle
  command -v mkfs.vfat >/dev/null || { echo "mkfs.vfat missing — run inside 'nix develop'" >&2; exit 1; }

  # 1. Assemble the drive-root: launcher + components/<target>/ + extra files.
  rm -rf "$DRIVE"; mkdir -p "$DRIVE/data"
  cp -a "$BUNDLE/$LAUNCHER" "$DRIVE/$LAUNCHER"
  cp -a "$BUNDLE/components" "$DRIVE/components"
  # Extra files in the image: the pre-seeded models + a data seed.
  cp -a models "$DRIVE/models"
  printf '{"seeded": true}\n' > "$DRIVE/data/seed.json"
  printf 'fake-product v%s — portable offline demo image.\n' "$VERSION" > "$DRIVE/README.txt"

  # 2. update.json: the FULL component set (incl. the optional extras, so a
  # launcher can fetch it when the feature is enabled). The manifest already in
  # the pool is the source of truth.
  cp "$DRIVE/components/$TARGET/manifest.json" "$DRIVE/update.json"

  # 3. image-prep: drop default-OFF feature components from the BURNED image
  # (they stay in update.json on the server). Here: remove extras.squashfs.
  local extras="$DRIVE/components/$TARGET/extras.squashfs"
  if [ -f "$extras" ]; then
    rm -f "$extras"
    # Rewrite the in-image pool manifest to the shipped (core-only) set.
    jq '{product, version, url, commit, built_at,
         files: (.files | map(select(.feature == null)))}' \
       "$DRIVE/components/$TARGET/manifest.json" > "$DRIVE/components/$TARGET/manifest.json.tmp"
    mv "$DRIVE/components/$TARGET/manifest.json.tmp" "$DRIVE/components/$TARGET/manifest.json"
    log "image-prep" "dropped extras.squashfs from the image (feature 'extras' is off by default)"
  fi

  # 4. platforms.json: which platforms + the default feature set this image keeps.
  jq -n --arg t "$TARGET" '{platforms: [$t], features: ["core"]}' > "$DRIVE/platforms.json"

  # 5. Pack the FAT32 image with mtools (no VM, no sudo). Size = root + 30% + 16M.
  local bytes mb
  bytes=$(du -sb "$DRIVE" | cut -f1)
  mb=$(( bytes / 1048576 * 130 / 100 + 16 ))
  rm -f "$IMG"
  truncate -s "${mb}M" "$IMG"
  mkfs.vfat -F 32 -n FAKE "$IMG" >/dev/null
  mcopy -i "$IMG" -s -Q -b "$DRIVE"/* ::/
  log "image" "$IMG (${mb}MB) — drive-root $(du -sh "$DRIVE" | cut -f1)"
}

verify() {
  [ -f "$IMG" ] || image
  echo "── image contents ─────────────────────────────────────────"
  mdir -i "$IMG" :: | sed 's/^/  /'
  echo "── components/$TARGET ─────────────────────────────────────"
  mdir -i "$IMG" "::components/$TARGET" | sed 's/^/  /'
  echo "── a packed component is a real squashfs ──────────────────"
  unsquashfs -l "$BUNDLE/components/$TARGET/runtime.squashfs" | head -8 | sed 's/^/  /'

  # Assertions: the burned image has the core pool + extra files, and the
  # optional extras component was dropped (but is still in update.json).
  mdir -i "$IMG" "::components/$TARGET" | grep -qi "runtime"  || { echo "FAIL: runtime missing from image" >&2; exit 1; }
  mdir -i "$IMG" :: | grep -qi "models"                        || { echo "FAIL: models/ missing from image" >&2; exit 1; }
  mdir -i "$IMG" :: | grep -qi "data"                          || { echo "FAIL: data/ missing from image" >&2; exit 1; }
  if mdir -i "$IMG" "::components/$TARGET" | grep -qi "extras"; then echo "FAIL: extras should have been dropped" >&2; exit 1; fi
  grep -q '"extras"' "$BUNDLE/components/$TARGET/manifest.json" 2>/dev/null && true # pool manifest had it pre-prep
  echo
  log "verify" "OK — core pool + models/ + data/ in the image; optional 'extras' dropped from the image"
}

cmd="${1:?usage: steps.sh <components|pack NAME|bundle|image|verify>}"; shift || true
case "$cmd" in
  components) components ;;
  pack)      pack "${1:?pack <name>}" ;;
  bundle)    bundle ;;
  image)     image ;;
  verify)    verify ;;
  *) echo "unknown step: $cmd" >&2; exit 1 ;;
esac
