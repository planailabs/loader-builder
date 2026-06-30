# macOS SDK source (Cocoa headers + framework stubs) for cross-compiling crates with
# native Apple deps — e.g. notify-rust's mac-notification-sys #imports <Cocoa/Cocoa.h>,
# and the spinner links AppKit/CoreGraphics. Fed to a cross build via SDKROOT so zig cc
# finds the frameworks. Source-only (a fetch), so it builds on linux despite coming from
# the darwin package set.
{ nixpkgs }:
let darwinPkgs = import nixpkgs { system = "aarch64-darwin"; };
in darwinPkgs.apple-sdk_26.src
