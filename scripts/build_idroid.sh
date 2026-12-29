#!/bin/bash
# Run inside the offline Darwin guest after the Linux host has staged the tools.
set -euo pipefail
cd /work/workspace
rust_version=$(cat guest-rust/version)
export PATH="$PWD/python/bin:$PWD/guest-rust/toolchains/$rust_version-aarch64-apple-darwin/bin:$PATH"
export CARGO_HOME="$PWD/guest-cargo" CARGO_NET_OFFLINE=true CODE_SIGNING_ALLOWED=NO
git config --global --add safe.directory "$PWD/source"
if [[ "$1" == ios ]]; then
  git config --global --add safe.directory "$PWD/bindings"
fi
cd source
uname -sm
python3 --version
rustc -vV
cargo -V
xcodebuild -version

case "$1" in
  ios)
    xcrun --sdk iphoneos --show-sdk-version
    xcrun --sdk iphonesimulator --show-sdk-version
    targets=(ios-arm64 ios-sim-arm64 ios-sim-x86_64)
    ;;
  macos)
    xcrun --sdk macosx --show-sdk-version
    # Guest cc does not infer a macOS sysroot for native dependencies such as ring.
    SDKROOT=$(xcrun --sdk macosx --show-sdk-path)
    export SDKROOT
    export CFLAGS="-isysroot $SDKROOT"
    targets=(macos-arm64 macos-x86_64)
    ;;
  *) echo "Unknown platform: $1" >&2; exit 1 ;;
esac

for platform in "${targets[@]}"; do
  echo "Building $platform"
  # Match the two +224 release deployment targets independently of the guest OS.
  case "$platform" in
    macos-arm64) export MACOSX_DEPLOYMENT_TARGET=11.0 ;;
    macos-x86_64) export MACOSX_DEPLOYMENT_TARGET=10.12 ;;
  esac
  start=$(date +%s)
  python3 scripts/build_core.py build --platform "$platform"
  compiled=$(date +%s)
  if [[ "$1" == ios ]]; then
    python3 scripts/build_core.py verify-ios-static --platform "$platform" --shell ../bindings
  else
    # build_core.py checks MH_DYLIB and CPU type. Inspect the linked system libraries too.
    xcrun otool -L "dist/$platform/"*.dylib
  fi
  end=$(date +%s)
  printf '| %s | %s | %s |\n' "$platform" "$((compiled-start))" "$((end-compiled))" | tee -a ../timings.md
done
