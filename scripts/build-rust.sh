#!/bin/bash
# Build libselfsync_rppairing.a and libselfsync_connection.a for iOS arm64.
# Adapted from Husk's scripts/build_rppairing_ios.sh.
#
# Needs rustup with the aarch64-apple-ios target:
#   rustup target add aarch64-apple-ios
# Dependencies come from crates.io at the versions in Cargo.lock (idevice is MIT,
# jkcoxson/idevice). This step needs macOS: it produces a Darwin static library.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/Rust/build/ios-arm64/lib"
TARGET=aarch64-apple-ios

# Match the app's deployment target, or the linker warns on every object.
export IPHONEOS_DEPLOYMENT_TARGET=17.0

mkdir -p "$OUT"

# Build rppairing-ios
echo "Building selfsync_rppairing..."
cd "$ROOT/Rust/rppairing-ios"
cargo build --release --locked --target "$TARGET"
cp "target/$TARGET/release/libselfsync_rppairing.a" "$OUT/libselfsync_rppairing.a"
echo "-> $OUT/libselfsync_rppairing.a"

# Build selfsync-connection
echo "Building selfsync_connection..."
cd "$ROOT/Rust/selfsync-connection"
cargo build --release --locked --target "$TARGET"
cp "target/$TARGET/release/libselfsync_connection.a" "$OUT/libselfsync_connection.a"
echo "-> $OUT/libselfsync_connection.a"
