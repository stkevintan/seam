#!/usr/bin/env bash
set -euo pipefail

# Build Android JNI libraries (arm64-v8a + x86_64) and Kotlin UniFFI bindings.
#
# Requirements:
#   - cargo-ndk (`cargo install cargo-ndk` or taiki-e/install-action@cargo-ndk)
#   - Android NDK (ANDROID_NDK_HOME / ANDROID_NDK_ROOT / ANDROID_NDK_LATEST_HOME)
#   - rustup targets: aarch64-linux-android, x86_64-linux-android
#
# Usage: scripts/build-android-sdk.sh [output_dir] [android_platform]

OUT_DIR="${1:-dist}"
ANDROID_PLATFORM="${2:-26}"
BUILD_DIR="target/android-sdk"
JNILIBS_DIR="$BUILD_DIR/jniLibs"
KOTLIN_DIR="$BUILD_DIR/kotlin"

if [ -z "${ANDROID_NDK_HOME:-}" ]; then
  if [ -n "${ANDROID_NDK_LATEST_HOME:-}" ]; then
    export ANDROID_NDK_HOME="$ANDROID_NDK_LATEST_HOME"
  elif [ -n "${ANDROID_NDK_ROOT:-}" ]; then
    export ANDROID_NDK_HOME="$ANDROID_NDK_ROOT"
  fi
fi

if [ -z "${ANDROID_NDK_HOME:-}" ]; then
  echo "error: ANDROID_NDK_HOME is not set" >&2
  exit 1
fi

rm -rf "$BUILD_DIR"
mkdir -p "$JNILIBS_DIR" "$KOTLIN_DIR" "$OUT_DIR"

echo "==> Building wlcast-ffi Android JNI libraries (API $ANDROID_PLATFORM)"
cargo ndk \
  --platform "$ANDROID_PLATFORM" \
  -t arm64-v8a \
  -t x86_64 \
  -o "$JNILIBS_DIR" \
  build --release --package wlcast-ffi --lib

echo "==> Bundling libc++_shared.so for each Android ABI"
NDK_SYSROOT_LIB="$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/sysroot/usr/lib)"
if [ ! -d "$NDK_SYSROOT_LIB" ]; then
  echo "error: could not locate NDK sysroot lib dir under $ANDROID_NDK_HOME" >&2
  exit 1
fi
cp "$NDK_SYSROOT_LIB/aarch64-linux-android/libc++_shared.so" "$JNILIBS_DIR/arm64-v8a/libc++_shared.so"
cp "$NDK_SYSROOT_LIB/x86_64-linux-android/libc++_shared.so" "$JNILIBS_DIR/x86_64/libc++_shared.so"

for abi in arm64-v8a x86_64; do
  test -f "$JNILIBS_DIR/$abi/libwlcast_ffi.so"
  test -f "$JNILIBS_DIR/$abi/libc++_shared.so"
  if command -v readelf >/dev/null 2>&1; then
    echo "==> DT_NEEDED for $abi/libwlcast_ffi.so:"
    readelf -d "$JNILIBS_DIR/$abi/libwlcast_ffi.so" | grep NEEDED || true
  fi
done

echo "==> Generating Kotlin UniFFI bindings"
cargo run --release -p wlcast-ffi --features bindgen-cli --bin uniffi-bindgen -- \
  generate \
  --library "$JNILIBS_DIR/arm64-v8a/libwlcast_ffi.so" \
  --language kotlin \
  --out-dir "$KOTLIN_DIR"

ABS_OUT_DIR="$(cd "$OUT_DIR" && pwd)"
rm -f "$ABS_OUT_DIR/wlcast-ffi-android.zip"
(cd "$BUILD_DIR" && zip -qr "$ABS_OUT_DIR/wlcast-ffi-android.zip" jniLibs kotlin)

echo "==> Wrote $OUT_DIR/wlcast-ffi-android.zip"
