#!/bin/sh
# Builds the binary for this computer and puts it in the npm package.
set -e
cd "$(dirname "$0")"
# Keeps the home folder of this computer out of the binary.
RUSTFLAGS="--remap-path-prefix=$HOME=/home" cargo build --release
target=$(node -p 'process.platform + "-" + process.arch')
mkdir -p "binaries/$target"
cp ../target/release/testchurn* "binaries/$target/"
rm -f "binaries/$target/"*.d
npm pack
