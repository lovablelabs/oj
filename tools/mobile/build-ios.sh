#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Raphael Amorim
#
# Builds oj_mobile for iOS as an XCFramework an app vendors: a static library
# for the device (aarch64-apple-ios) and, unless OJ_IOS_DEVICE_ONLY is set,
# one for the simulator on Apple silicon (aarch64-apple-ios-sim), with
# include/oj_mobile.h and its module map as the framework's headers. Runs on
# a Mac with Xcode; writes dist/mobile/OjMobile.xcframework.
#
# What the build needs beyond Xcode and the two rustup targets:
# - V8 for the target. rusty_v8 publishes prebuilt iOS static libraries from
#   v152.0.0 on; the version oj pins (see Cargo.lock) may be older, in which
#   case the v8 crate builds V8 from source (V8_FROM_SOURCE=1, depot_tools,
#   hours) or RUSTY_V8_ARCHIVE names a prebuilt archive for the target.
# - libclang, for rquickjs's bindgen on these targets: Xcode's is used unless
#   LIBCLANG_PATH is set.
set -euo pipefail

cd "$(dirname "$0")/../.."

targets=(aarch64-apple-ios)
if [ -z "${OJ_IOS_DEVICE_ONLY:-}" ]; then
  targets+=(aarch64-apple-ios-sim)
fi

if [ -z "${LIBCLANG_PATH:-}" ]; then
  toolchain="$(xcode-select -p)/Toolchains/XcodeDefault.xctoolchain/usr/lib"
  if [ -f "$toolchain/libclang.dylib" ]; then
    export LIBCLANG_PATH="$toolchain"
  fi
fi

for target in "${targets[@]}"; do
  rustup target add "$target"
  cargo build --release -p oj_mobile --target "$target"
done

out=dist/mobile
rm -rf "$out/OjMobile.xcframework"
mkdir -p "$out"
args=()
for target in "${targets[@]}"; do
  args+=(-library "target/$target/release/liboj_mobile.a" -headers include)
done
xcodebuild -create-xcframework "${args[@]}" -output "$out/OjMobile.xcframework"
echo "wrote $out/OjMobile.xcframework"
