# Pinned userspace image tooling for make-usb-image.sh. The image is packed OUTSIDE the
# nix store (FAT32: mkfs.vfat + mcopy against the on-disk drive-root; exFAT: mkfs.exfat +
# a kernel loop-mount) so the multi-GB drive-root — launchers + components + seeded models —
# is never `nix store add-path`'d into /nix/store. Only these tools are pinned. unzip: the
# image carries Windows components UNPACKED, so make-usb-image.sh expands each per-component
# .zip into its target folder + removes the zip. exfatprogs (mkfs.exfat): for products whose
# image seeds files > FAT32's 4 GiB/file limit (e.g. multi-GB model weights) — `--fs exfat`.
{ pkgs }:
pkgs.buildEnv {
  name = "usb-image-tools";
  paths = [ pkgs.mtools pkgs.dosfstools pkgs.exfatprogs pkgs.coreutils pkgs.findutils pkgs.unzip ];
}
