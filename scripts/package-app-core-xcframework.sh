#!/usr/bin/env bash
# Builds SwiftPM's static binary dependency from this exact Rust checkout.
set -euo pipefail
[[ "$(uname -s)" == Darwin ]] || { echo "Full Xcode on macOS is required." >&2; exit 1; }
[[ $# == 1 ]] || { echo "Usage: $0 NEW_OUTPUT_DIRECTORY" >&2; exit 2; }
mkdir "$1"
out="$(cd "$1" && pwd)"
cd "$(dirname "$0")/.."
staging="$(mktemp -d "${TMPDIR:-/tmp}/vapor-app-core.XXXXXX")"
trap 'rm -rf "$staging"' EXIT
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export MACOSX_DEPLOYMENT_TARGET=14.0 IPHONEOS_DEPLOYMENT_TARGET=17.0

mkdir -p "$staging"/{macos,simulator,device,headers}
cp crates/vapor-app-core/include/vapor_app_core.h "$staging/headers/"
cat > "$staging/headers/module.modulemap" <<'MODULE'
module CVaporAppCore {
  header "vapor_app_core.h"
  header "CVaporAppCore.h"
  export *
}
MODULE

build_slice() {
    rustup run "$toolchain" cargo build --locked --release -p vapor-app-core --features native-session --target "$1"
    test -s "$CARGO_TARGET_DIR/$1/release/libvapor_app_core.a"
}
targets=(aarch64-apple-darwin x86_64-apple-darwin aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios)
toolchain="$(rustup show active-toolchain | cut -d' ' -f1)"
export RUSTC="$(rustup which rustc)"
rustup target add --toolchain "$toolchain" "${targets[@]}"
for target in "${targets[@]}"; do build_slice "$target"; done

archive=libvapor_app_core.a
# Extract the exact compiled metadata and put both C APIs in SwiftPM's one C module.
if [[ -n "${VAPOR_UNIFFI_BINDGEN:-}" ]]; then
    bindgen="$VAPOR_UNIFFI_BINDGEN"
else
    cargo install --locked --version 0.33.0 --features cli --bin uniffi-bindgen --root "$staging/tools" uniffi
    bindgen="$staging/tools/bin/uniffi-bindgen"
fi
mkdir -p "$staging/generated"
"$bindgen" generate --metadata-no-deps --language swift --no-format --out-dir "$staging/generated" \
    "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/$archive"
cp "$staging/generated/CVaporAppCore.h" "$staging/headers/"
cp "$staging/generated/vapor_app_core.swift" specs/ui/VaporSurfaceTokens.swift "$out/"
python3 scripts/sdk-notices.py "$out/VaporAppCore-NOTICES.txt"
lipo -create "$CARGO_TARGET_DIR"/{aarch64,x86_64}-apple-darwin/release/"$archive" -output "$staging/macos/$archive"
lipo -create "$CARGO_TARGET_DIR"/{aarch64-apple-ios-sim,x86_64-apple-ios}/release/"$archive" -output "$staging/simulator/$archive"
cp "$CARGO_TARGET_DIR/aarch64-apple-ios/release/$archive" "$staging/device/$archive"
xcodebuild -create-xcframework \
    -library "$staging/macos/$archive" -headers "$staging/headers" \
    -library "$staging/simulator/$archive" -headers "$staging/headers" \
    -library "$staging/device/$archive" -headers "$staging/headers" \
    -output "$staging/CVaporAppCore.xcframework"
ditto -c -k --keepParent "$staging/CVaporAppCore.xcframework" "$out/VaporAppCore.xcframework.zip"
(cd "$out" && shasum -a 256 VaporAppCore.xcframework.zip > VaporAppCore.xcframework.zip.sha256)
