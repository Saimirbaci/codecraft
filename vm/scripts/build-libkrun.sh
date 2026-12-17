#!/bin/sh
# Builds libkrun (Apache-2.0) and libkrunfw (LGPL-2.1 library around a GPL-2.0 Linux kernel) and
# installs them into ~/.codecraft/engine/lib. No sudo, no Homebrew formula needed.
#
# macOS (Apple silicon): libkrunfw's release ships the pre-built guest kernel as C source
# (kernel.c), so only a host C compiler is needed. libkrun needs Rust and a Linux sysroot for its
# guest init (fetched by its Makefile rules from Debian); rust-lld stands in for ld.lld.
# Linux: builds the kernel from source is heavy; prefer the distro packages (Fedora:
# `dnf install libkrun libkrunfw`) and copy/symlink libkrun.so.1 and libkrunfw.so.5 into lib/.
set -eu
LIBKRUN_VERSION=${LIBKRUN_VERSION:-v1.19.8}
LIBKRUNFW_VERSION=${LIBKRUNFW_VERSION:-v5.6.4}   # libkrun 1.19 loads libkrunfw ABI 5
engine=${CODECRAFT_ENGINE_HOME:-$HOME/.codecraft/engine}
src="$engine/src"
mkdir -p "$src" "$engine/lib"

if [ "$(uname -s)" != Darwin ]; then
  echo "On Linux install libkrun + libkrunfw from your distribution and link them into $engine/lib:" >&2
  echo "  ln -s /usr/lib64/libkrun.so.1 /usr/lib64/libkrunfw.so.5 $engine/lib/" >&2
  exit 1
fi

# libkrunfw: pre-built kernel bundle -> dylib.
cd "$src"
rm -rf libkrunfw
curl -fsSL -o libkrunfw-prebuilt.tgz \
  "https://github.com/containers/libkrunfw/releases/download/$LIBKRUNFW_VERSION/libkrunfw-prebuilt-aarch64.tgz"
tar xzf libkrunfw-prebuilt.tgz && rm libkrunfw-prebuilt.tgz
(cd libkrunfw && touch kernel.c && make PREFIX="$engine" && make install PREFIX="$engine")
cp libkrunfw/LICENSE-* "$engine/lib/" 2>/dev/null || true

# libkrun with block devices (system/data disks) and the init blob.
if [ ! -d libkrun ]; then
  git clone --depth 1 -b "$LIBKRUN_VERSION" https://github.com/containers/libkrun.git
fi
cd libkrun
xcode_lib="$(xcode-select -p)/Toolchains/XcodeDefault.xctoolchain/usr/lib"
[ -e "$xcode_lib/libclang.dylib" ] || xcode_lib=/Library/Developer/CommandLineTools/usr/lib
rust_lld_dir="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/host: //p')/bin/gcc-ld"
export PATH="$rust_lld_dir:$PATH" LIBCLANG_PATH="$xcode_lib" DYLD_FALLBACK_LIBRARY_PATH="$xcode_lib"
export CARGO_TARGET_DIR="$PWD/target"
# The Makefile prepares the Linux sysroot used to cross-compile the guest init.
make linux-sysroot/.sysroot_ready
sysroot="$PWD/linux-sysroot"
gcc_dir="$sysroot/usr/lib/gcc/aarch64-linux-gnu/12"
export CC_LINUX="/usr/bin/clang -target aarch64-linux-gnu -fuse-ld=lld -Wl,-strip-debug --sysroot $sysroot -B$gcc_dir -L$gcc_dir -Wno-c23-extensions"
cargo build --release -p libkrun --features blk
install -m 755 target/release/libkrun.dylib "$engine/lib/libkrun.1.dylib"
ln -sf libkrun.1.dylib "$engine/lib/libkrun.dylib"
cp LICENSE "$engine/lib/LICENSE-libkrun"
echo "libkrun $LIBKRUN_VERSION + libkrunfw $LIBKRUNFW_VERSION installed in $engine/lib"
