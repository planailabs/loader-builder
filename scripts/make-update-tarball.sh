#!/usr/bin/env bash
# Build the update-server tarball: manifest.json + files/<path>, the full set for
# ALL platforms. Drop + extract at the update URL's webroot; the launcher updater
# fetches <url>/manifest.json then <url>/files/<path>. Manifest generation +
# tarball assembly live in xtask (shared schema with the launcher updater).
#
# Project-agnostic: every name is read from loader.toml (like make-usb-image.sh).
#   - launchers   : [layout.launcher_artifact]   (target -> bundle filename)
#   - extra paths : [layout.extra_files]         (components, tools, README, …)
#   - out default : [manifest.upload].default_tarball
#   - update URL  : [manifest].update_url        (override: $PLANAI_UPDATE_URL)
#
# Usage: scripts/make-update-tarball.sh [out.tar.gz]
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

BUNDLE="$DIST_DIR/bundle"
OUT="${1:-$REPO_ROOT/$(loader_cfg '.manifest.upload.default_tarball')}"
VERSION="$(jq -r '.version' "$REPO_ROOT/app/package.json")"
UPDATE_URL="${PLANAI_UPDATE_URL:-$(loader_cfg '.manifest.update_url')}"
COMMIT="$(git -C "$REPO_ROOT" rev-parse HEAD 2>/dev/null || echo "")"
BUILT_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

# Curated symlink mirror of exactly the drive contents (NOT $BUNDLE wholesale —
# it holds electron-builder's *-unpacked dirs). xtask dereferences the symlinks
# (tar -h) so real content lands under files/<path>. Both the per-target launchers
# and the extra paths come from loader.toml [layout]; entries missing from the
# bundle are skipped.
MIRROR="$DIST_DIR/.update-mirror"; rm -rf "$MIRROR"; mkdir -p "$MIRROR"
n=0
add_link() { [ -e "$BUNDLE/$1" ] || return 0; ln -s "$BUNDLE/$1" "$MIRROR/$1"; n=$((n+1)); log "include $1"; }
while IFS= read -r f; do add_link "$f"; done < <(loader_cfg '.layout.launcher_artifact | .[]')
[ "$n" -gt 0 ] || die "no launchers in $BUNDLE — run 'make bundles' first"
while IFS= read -r f; do add_link "$f"; done < <(loader_cfg '.layout.extra_files | .[]?')

( cd "$REPO_ROOT" && nix run .#xtask -- tarball "$MIRROR" "$OUT" \
    --version "$VERSION" --commit "$COMMIT" --url "$UPDATE_URL" --built-at "$BUILT_AT" )
rm -rf "$MIRROR"
log "update tarball -> $OUT  (url=$UPDATE_URL commit=${COMMIT:0:8})"
