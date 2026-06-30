# Pinned userspace FAT32 tooling for make-usb-image.sh. The image is packed OUTSIDE
# the nix store (mkfs.vfat + mcopy run against the on-disk drive-root) so the multi-GB
# drive-root — launchers + components + seeded models — is never `nix store add-path`'d
# into /nix/store. Only these tools are pinned. unzip: the image carries Windows
# components UNPACKED, so make-usb-image.sh expands each per-component .zip into its
# target folder + removes the zip.
{ pkgs }:
pkgs.buildEnv {
  name = "usb-image-tools";
  paths = [ pkgs.mtools pkgs.dosfstools pkgs.coreutils pkgs.findutils pkgs.unzip ];
}
