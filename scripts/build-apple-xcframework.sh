#!/usr/bin/env bash
set -euo pipefail

# Build WlcastFFI.xcframework (macOS arm64 + iOS arm64 + iOS Simulator arm64)
# along with Swift UniFFI bindings and a ready-to-use SwiftPM Package.swift.
#
# Usage: scripts/build-apple-xcframework.sh [output_dir]

OUT_DIR="${1:-dist}"
BUILD_DIR="target/apple-sdk"
HEADERS_DIR="$BUILD_DIR/headers"
SWIFT_GEN_DIR="$BUILD_DIR/swift-gen"
PKG_DIR="$BUILD_DIR/WlcastFFIPackage"

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-16.0}"

TARGETS=(
  "aarch64-apple-darwin"
  "aarch64-apple-ios"
  "aarch64-apple-ios-sim"
)

for target in "${TARGETS[@]}"; do
  echo "==> Building wlcast-ffi staticlib for $target"
  cargo rustc --release -p wlcast-ffi --lib --target "$target" --crate-type staticlib
done

rm -rf "$BUILD_DIR"
mkdir -p "$HEADERS_DIR" "$SWIFT_GEN_DIR" "$PKG_DIR/Sources/WlcastFFI" "$OUT_DIR"

echo "==> Generating Swift UniFFI bindings"
cargo run --release -p wlcast-ffi --features bindgen-cli --bin uniffi-bindgen -- \
  generate \
  --library "target/aarch64-apple-darwin/release/libwlcast_ffi.a" \
  --language swift \
  --out-dir "$SWIFT_GEN_DIR"

cp "$SWIFT_GEN_DIR/wlcast_ffiFFI.h" "$HEADERS_DIR/"
cp "$SWIFT_GEN_DIR/wlcast_ffiFFI.modulemap" "$HEADERS_DIR/module.modulemap"
cp "$SWIFT_GEN_DIR/wlcast_ffi.swift" "$PKG_DIR/Sources/WlcastFFI/"

echo "==> Creating WlcastFFI.xcframework"
xcodebuild -create-xcframework \
  -library "target/aarch64-apple-darwin/release/libwlcast_ffi.a" -headers "$HEADERS_DIR" \
  -library "target/aarch64-apple-ios/release/libwlcast_ffi.a" -headers "$HEADERS_DIR" \
  -library "target/aarch64-apple-ios-sim/release/libwlcast_ffi.a" -headers "$HEADERS_DIR" \
  -output "$PKG_DIR/WlcastFFI.xcframework"

cat > "$PKG_DIR/Package.swift" <<'EOF'
// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "WlcastFFI",
    platforms: [
        .macOS(.v13),
        .iOS(.v16),
    ],
    products: [
        .library(
            name: "WlcastFFI",
            targets: ["WlcastFFI"]
        ),
    ],
    targets: [
        .binaryTarget(
            name: "wlcast_ffiFFI",
            path: "WlcastFFI.xcframework"
        ),
        .target(
            name: "WlcastFFI",
            dependencies: ["wlcast_ffiFFI"],
            path: "Sources/WlcastFFI",
            linkerSettings: [
                .linkedLibrary("c++"),
                .linkedFramework("CoreFoundation"),
                .linkedFramework("Security"),
                .linkedFramework("SystemConfiguration"),
                .linkedFramework("CoreVideo", .when(platforms: [.macOS])),
                .linkedFramework("CoreMedia", .when(platforms: [.macOS])),
                .linkedFramework("VideoToolbox", .when(platforms: [.macOS])),
            ]
        ),
    ]
)
EOF

ABS_OUT_DIR="$(cd "$OUT_DIR" && pwd)"
rm -f "$ABS_OUT_DIR/wlcast-ffi-apple-xcframework.zip"
(cd "$PKG_DIR" && zip -qr "$ABS_OUT_DIR/wlcast-ffi-apple-xcframework.zip" WlcastFFI.xcframework Package.swift Sources)

echo "==> Wrote $OUT_DIR/wlcast-ffi-apple-xcframework.zip"
