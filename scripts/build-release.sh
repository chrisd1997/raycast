#!/usr/bin/env bash
# Builds release packages into dist/.
#   macOS: a universal Beam.app (Apple Silicon + Intel), zipped as Beam-macOS.zip
#   Linux: dist/beam
# Fails instead of quietly producing a slow encoder if an x86 build lacks a
# working NASM (the Intel slice needs NASM 2.16; Apple Silicon doesn't).
set -euo pipefail
cd "$(dirname "$0")/.."

export BEAM_REQUIRE_NASM=1
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
mkdir -p dist

if [ "$(uname)" = "Darwin" ]; then
    targets="aarch64-apple-darwin x86_64-apple-darwin"
    rustup target add $targets
    for t in $targets; do
        # OpenH264's build script doesn't notice NASM changes, so always rebuild it.
        cargo clean --release -p openh264-sys2 --target "$t"
        cargo build --release -p beam-app --target "$t"
    done

    app=dist/Beam.app
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    lipo -create -output "$app/Contents/MacOS/beam" \
        target/aarch64-apple-darwin/release/beam target/x86_64-apple-darwin/release/beam
    sed "s/@VERSION@/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"
    cp packaging/macos/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
    # Ad-hoc signature: required on Apple Silicon, and gives macOS a stable
    # identity for the Screen Recording / Accessibility permissions.
    codesign --force --deep --sign - "$app"

    rm -f dist/Beam-macOS.zip
    (cd dist && ditto -c -k --keepParent Beam.app Beam-macOS.zip)
    echo "Built dist/Beam.app and dist/Beam-macOS.zip (version $version)"
else
    cargo clean --release -p openh264-sys2
    cargo build --release -p beam-app
    cp target/release/beam dist/beam
    echo "Built dist/beam (version $version)"
fi
