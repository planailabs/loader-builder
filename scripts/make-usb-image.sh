#!/usr/bin/env bash
# Generate a ready-to-burn FAT32 disk image with every platform artifact + the
# pre-seeded ollama models. With the per-OS component groups + CPU-only runtime,
# each file stays under FAT32's 4 GiB per-file limit, so a plain FAT32 image (no
# exFAT, no splitting) holds everything and reads on every OS.
#
# Two stages:
#   1. IMPERATIVE: assemble a drive-root DIR with exactly the on-disk layout
#      (launchers + components/<os>/ + models + update.json + platforms.json +
#      README), generate the update manifest (xtask), enforce the FAT32 4 GiB guard.
#   2. IMPERATIVE (outside the nix store): mkfs.vfat + mcopy the drive-root into the
#      image OFFLINE with the PINNED userspace mtools/dosfstools from the flake
#      (.#usb-image-tools) — no VM, no sudo. We deliberately do NOT store-import the
#      drive-root: it's launchers + components + multi-GB seeded models, and a
#      `nix store add-path` would duplicate ALL of it into /nix/store. The image is
#      a pure file transform of a folder we already have on disk, so packing it in
#      place avoids that heap of duplicated data. Only the tools come from nix.
#
# Usage: scripts/make-usb-image.sh [out.img] [--label NAME] [--size-mb N]
#   --label/--size-mb are accepted for back-compat but ignored: the volume is
#   PLANAI and the size is derived from the drive-root inside the derivation.
#
# Layout (everything at the image root; each tiny launcher finds the per-TARGET group
# components/<target>/ beside it, and models/ + data/ via USB-relative paths). The
# Electron app itself ships inside its group as app-<target>:
#   /node-mgmt.linux-x64.exe   linux x64 launcher (static musl ELF; chmod +x)
#   /node-mgmt.linux-arm64.exe linux arm64 launcher (static musl ELF; chmod +x)
#   /node-mgmt.exe             windows launcher
#   /node-mgmt.dmg             macOS launcher (dmg holding plan.ai.app; FAT32-safe)
#   /components/<target>/    that target's component group (runtime, ollama, ow-assets,
#                            app, llmfit, manifest.json; linux also nixos-fhs.closure)
#   /models/   /data/   /README.txt   /update.json   /platforms.json
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
need nix

OUT="$DIST_DIR/$(loader_cfg '.layout.image_name')"
# Filesystem: fat32 (default; sudo-free, mtools) or exfat (large-file, kernel loop-mount).
# FAT32 caps each file at 4 GiB — fine for split component groups, but a product that seeds
# multi-GB model weights onto the image needs exfat. Default + per-project default come from
# loader.toml [layout].image_fs; --fs overrides.
IMAGE_FS="$(loader_opt '.layout.image_fs' 'fat32')"
# Optional project hook to populate the drive-root with product scaffolding/assets before the
# image is packed (e.g. a prepare-drive script). Run as `<cmd> --target <drive-root> --force`
# AFTER the update manifest is generated, so its files ship on the image without being tracked
# as updatable components. From loader.toml [layout].prepare_cmd; --prepare overrides.
PREPARE_CMD="$(loader_opt '.layout.prepare_cmd' '')"
while [ $# -gt 0 ]; do
  case "$1" in
    --size-mb) shift 2 ;;   # accepted + ignored (size derived from the drive-root)
    --label)   shift 2 ;;   # accepted + ignored (volume from loader.toml)
    --fs)      IMAGE_FS="$2"; shift 2 ;;
    --prepare) PREPARE_CMD="$2"; shift 2 ;;
    -*) die "unknown flag: $1" ;;
    *) OUT="$1"; shift ;;
  esac
done
case "$IMAGE_FS" in fat32|exfat) ;; *) die "--fs must be fat32 or exfat (got '$IMAGE_FS')" ;; esac

VERSION="$(app_version)"
BUNDLE="$DIST_DIR/bundle"
UPDATE_URL="${PLANAI_UPDATE_URL:-$(loader_cfg '.manifest.update_url')}"
VOLUME="$(loader_cfg '.layout.volume_label')"
PRODUCT="$(loader_cfg '.manifest.product')"
COMMIT="$(git -C "$REPO_ROOT" rev-parse HEAD 2>/dev/null || echo "")"
BUILT_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

declare -a FILES=()
add_if() { [ -e "$1" ] || return 0; FILES+=("$1"); log "include $(basename "$1")"; }
shopt -s nullglob
# the standalone launchers, one per target — names from loader.toml
# [layout.launcher_artifact] (the app itself rides inside components/<target>/).
while IFS= read -r name; do add_if "$BUNDLE/$name"; done < <(loader_cfg '.layout.launcher_artifact | .[]')
shopt -u nullglob
[ "${#FILES[@]}" -gt 0 ] || die "no launchers in $BUNDLE — run scripts/bundle.sh <target> first"

# the per-OS component groups (components/<os>/) that ship beside the launchers
POOL="$BUNDLE/components"; TOOLSDIR="$BUNDLE/tools"
[ -d "$POOL" ] || die "no component groups at $POOL — run scripts/bundle.sh <target> first"

# FAT32 4 GiB per-file guard — applies to launchers AND every component file. exFAT has no
# practical per-file limit, so the guard is skipped there (that is the reason to pick exfat).
if [ "$IMAGE_FS" = fat32 ]; then
  FOURGIB=$((4*1024*1024*1024 - 1))
  check_size() { local f; for f in "$@"; do [ -f "$f" ] || continue
    local sz; sz=$(stat -c%s "$f")
    [ "$sz" -le "$FOURGIB" ] || die "$(basename "$f") = $((sz/1024/1024))MB exceeds FAT32's 4 GiB/file limit (use --fs exfat)"
  done; }
  check_size "${FILES[@]}"
  big="$(find "$POOL" -type f -size +"${FOURGIB}c" 2>/dev/null | head -1)"
  [ -z "$big" ] || die "$(basename "$big") = $(( $(stat -c%s "$big")/1024/1024 ))MB exceeds FAT32's 4 GiB/file limit (use --fs exfat)"
fi

# Models are seeded from the PROJECT (app_root), under [layout].models_dir. With app_root="."
# (the default) this is $REPO_ROOT/models as before; a subdirectory loader reaches ../models.
MODELS="$(app_root)/$(loader_opt '.layout.models_dir' 'models')"
HAVE_MODELS=no; [ -d "$MODELS" ] && [ -n "$(ls -A "$MODELS" 2>/dev/null)" ] && HAVE_MODELS=yes

# --- stage 1: assemble the drive-root (real on-disk layout) -----------------
# Hardlink the big trees (launchers + component groups + models) so assembly is
# near-free; store-import below copies them into the store once. README/update.json/
# platforms.json are written fresh (small, not hardlinked — they're modified here).
DRIVE="$DIST_DIR/.drive-root"; rm -rf "$DRIVE"; mkdir -p "$DRIVE/data"
log "assembling drive-root -> $DRIVE  (launchers=${#FILES[@]} models=$HAVE_MODELS)"
for f in "${FILES[@]}"; do cp -al "$f" "$DRIVE/$(basename "$f")" 2>/dev/null || cp -a "$f" "$DRIVE/"; done
cp -al "$POOL" "$DRIVE/components" 2>/dev/null || cp -a "$POOL" "$DRIVE/components"
[ -d "$TOOLSDIR" ] && { cp -al "$TOOLSDIR" "$DRIVE/tools" 2>/dev/null || cp -a "$TOOLSDIR" "$DRIVE/tools"; }
[ "$HAVE_MODELS" = yes ] && { cp -al "$MODELS" "$DRIVE/models" 2>/dev/null || cp -a "$MODELS" "$DRIVE/models"; }

# README: product + launcher list from loader.toml [layout.launcher_artifact].
{
  echo "$PRODUCT — portable offline app, v$VERSION"
  echo
  echo "Launchers on this drive (each mounts its app + runtime from /components/<target>/):"
  loader_toml_json | jq -er '.layout.launcher_artifact | to_entries[] | "  \(.key): \(.value)"'
  echo
  echo "First launch unpacks/mounts the runtime for your machine into a local cache;"
  echo "models and your data live in /models and /data on this drive. Everything runs"
  echo "offline. (On FAT32 the unix exec bit is not stored — Linux may need a chmod +x"
  echo "on the launcher; macOS ships a .dmg so the .app keeps its bit + signature.)"
  echo
  echo "Update server: $UPDATE_URL"
} > "$DRIVE/README.txt"

# update manifest: scan the assembled drive-root directly (it IS exactly the drive
# contents — no electron *-unpacked dirs, unlike $BUNDLE). xtask shares the schema +
# per-OS platform tagging with the launcher updater; models/data/update.json/
# platforms.json are excluded by the manifest. Written into the drive-root.
( cd "$REPO_ROOT" && nix run "$FLAKE_DIR#xtask" -- gen-manifest "$DRIVE" \
    --version "$VERSION" --commit "$COMMIT" --url "$UPDATE_URL" --built-at "$BUILT_AT" \
    --out "$DRIVE/update.json" )
log "update.json -> drive root (url=$UPDATE_URL commit=${COMMIT:0:8})"

# platforms.json: which platforms this USB keeps. The image ships ALL the platforms
# it was built with, so seed it with all of them — otherwise the launcher would
# create it with only the CURRENT platform on first run and prune the others.
# map each present launcher filename back to its target via [layout.launcher_artifact].
PLATS=()
for f in "${FILES[@]}"; do
  t="$(loader_toml_json | jq -er --arg b "$(basename "$f")" \
        '.layout.launcher_artifact | to_entries[] | select(.value==$b) | .key' 2>/dev/null || true)"
  [ -n "$t" ] && PLATS+=("$t")
done
printf '%s\n' "${PLATS[@]}" | jq -Rsc '{platforms: (split("\n") | map(select(length>0)))}' > "$DRIVE/platforms.json"
log "platforms.json -> drive root ($(jq -c .platforms "$DRIVE/platforms.json"))"

# image-only: drop default-off feature components (hermes, …) — they stay in the
# manifest + on the update server; the launcher downloads them when the user
# enables the feature. Also seeds the default feature set into platforms.json.
( cd "$REPO_ROOT" && nix run "$FLAKE_DIR#xtask" -- image-prep "$DRIVE" )

# project drive-population hook: lay out the product's drive scaffolding (and optionally seed
# assets) into the drive-root so the burned image is a ready-to-run drive. Runs AFTER the
# manifest so the scaffolding ships on the image without being tracked as updatable components.
if [ -n "$PREPARE_CMD" ]; then
  log "drive prepare hook: (cd app_root) $PREPARE_CMD --target <drive-root> --force"
  # Runs from the PROJECT root (app_root), so a project's own prepare script + its data
  # (model-manifests, docs, skills) resolve relative to the project, not the loader dir.
  # shellcheck disable=SC2086  # PREPARE_CMD may carry flags (e.g. --with-assets); intentional split.
  ( cd "$(app_root)" && eval "$PREPARE_CMD" --target "$DRIVE" --force ) || die "drive prepare hook failed: $PREPARE_CMD"
fi

# --- stage 2: pack the image directly, OUTSIDE the nix store -----------------
# Realise the pinned tools once (cached after the first build), then mkfs.vfat +
# mcopy the on-disk drive-root straight into the image. No store-import → the big
# drive-root never lands in /nix/store. Size = drive-root + 15% + 128M slack.
mkdir -p "$(dirname "$OUT")"
log "realising pinned image tools (.#usb-image-tools) …"
TOOLS="$(cd "$REPO_ROOT" && nix build --no-link --print-out-paths "$FLAKE_DIR#usb-image-tools")"
if [ "$IMAGE_FS" = fat32 ]; then
  [ -x "$TOOLS/bin/mkfs.vfat" ] && [ -x "$TOOLS/bin/mcopy" ] || die "usb-image-tools missing mkfs.vfat/mcopy"
else
  [ -x "$TOOLS/bin/mkfs.exfat" ] || die "usb-image-tools missing mkfs.exfat (add pkgs.exfatprogs)"
fi

# Windows components ship as .zip in the update tarball, but the burned image carries
# them UNPACKED. The manifest (update.json) was generated above WITH the zip entries
# (so the launcher can diff against them on update); now expand each component zip into
# its target folder (path minus .zip), wiping it first, and remove the zip — the image
# then holds only the unpacked tree. (Linux/mac components are single squashfs/dmg
# files and stay as-is; only Windows produces zips.)
shopt -s globstar nullglob
for z in "$DRIVE"/components/**/*.zip; do
  [ -f "$z" ] || continue
  tgt="${z%.zip}"
  log "unpack $(basename "$z") -> ${tgt#"$DRIVE/"}"
  rm -rf "$tgt"; mkdir -p "$tgt"
  "$TOOLS/bin/unzip" -qo "$z" -d "$tgt" || die "unzip failed: $z"
  rm -f "$z"
done
shopt -u globstar nullglob

# Re-run the FAT32 per-file guard over the UNPACKED tree: the earlier guard saw the
# component zips compressed (< 4 GiB) but a single file inside one can exceed the
# limit once expanded, and FAT32 can't hold it. Catch it here, before we mkfs.
if [ "$IMAGE_FS" = fat32 ]; then
  big="$(find "$DRIVE" -type f -size +"${FOURGIB}c" 2>/dev/null | head -1)"
  [ -z "$big" ] || die "$(basename "$big") = $(( $(stat -c%s "$big")/1024/1024 ))MB (unpacked) exceeds FAT32's 4 GiB/file limit (use --fs exfat)"
fi

bytes=$(du -sb "$DRIVE" | cut -f1)
mb=$(( bytes / 1048576 * 115 / 100 + 128 ))
log "$IMAGE_FS image: ${mb}MB from drive-root $(du -sh "$DRIVE" | cut -f1) -> $OUT"
rm -f "$OUT"
"$TOOLS/bin/truncate" -s "${mb}M" "$OUT"

if [ "$IMAGE_FS" = fat32 ]; then
  "$TOOLS/bin/mkfs.vfat" -F 32 -n "$VOLUME" "$OUT" >/dev/null
  # Copy the drive-root CONTENTS (not the dir) to the image root. `*` skips dotfiles —
  # the drive-root has none. mcopy -s recurses incl. empty dirs. No sudo, no mount.
  "$TOOLS/bin/mcopy" -i "$OUT" -s -Q -b "$DRIVE"/* ::/
  "$TOOLS/bin/mmd" -i "$OUT" ::/data 2>/dev/null || true
  echo "contents:"; "$TOOLS/bin/mdir" -i "$OUT" :: 2>/dev/null | sed 's/^/    /' || true
else
  # exFAT has no userspace mcopy equivalent (relan's fuse driver forces allow_other, which
  # needs root-level /etc/fuse.conf), so populate via a kernel loop-mount. This is the one
  # step that needs privilege; the rest of the build stays sudo-free. SUDO is empty when
  # already root.
  SUDO=""; [ "$(id -u)" -eq 0 ] || SUDO="sudo"
  command -v mount >/dev/null 2>&1 || die "exfat image needs 'mount' (kernel loop-mount)"
  "$TOOLS/bin/mkfs.exfat" -L "$VOLUME" "$OUT" >/dev/null
  MNT="$(mktemp -d)"
  cleanup_mnt() { $SUDO umount "$MNT" 2>/dev/null || true; rmdir "$MNT" 2>/dev/null || true; }
  trap 'cleanup_mnt; rm -rf "$DRIVE"' EXIT
  $SUDO mount -o "loop,uid=$(id -u),gid=$(id -g)" "$OUT" "$MNT" \
    || die "exfat loop-mount failed (need sudo or kernel exfat support)"
  cp -a "$DRIVE"/. "$MNT"/
  mkdir -p "$MNT/data"
  sync
  echo "contents:"; ls -1 "$MNT" | sed 's/^/    /'
  cleanup_mnt; trap 'rm -rf "$DRIVE"' EXIT
fi
log "done — burn with:  sudo dd if=$OUT of=/dev/sdX bs=4M status=progress conv=fsync"
