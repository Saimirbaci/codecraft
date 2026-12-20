#!/bin/sh
# Builds libkrun (Apache-2.0) and libkrunfw (LGPL-2.1 library around a GPL-2.0 Linux kernel) and
# installs them into ~/.codecraft/engine/lib. No sudo, no Homebrew formula needed.
#
# macOS (Apple silicon): libkrunfw's release ships the pre-built guest kernel as C source
# (kernel.c), so only a host C compiler is needed. libkrun needs Rust and a Linux sysroot for its
# guest init (fetched by its Makefile rules from Debian); rust-lld stands in for ld.lld.
# Linux: building the kernel from source is heavy, so the script links the distribution's
# libkrun.so.1 and libkrunfw.so.5 (Fedora: `dnf install libkrun libkrunfw`) into lib/.
set -eu
LIBKRUN_VERSION=${LIBKRUN_VERSION:-v1.19.8}
LIBKRUNFW_VERSION=${LIBKRUNFW_VERSION:-v5.6.4}   # libkrun 1.19 loads libkrunfw ABI 5
engine=${CODECRAFT_ENGINE_HOME:-$HOME/.codecraft/engine}
here=$(cd "$(dirname "$0")" && pwd)
src="$engine/src"
mkdir -p "$src" "$engine/lib"

if [ "$(uname -s)" = Linux ]; then
  # Use the distribution's libkrun (built with block devices) and libkrunfw (ABI 5): link them
  # into lib/ so codecraft-vmm loads them by absolute path like on macOS.
  find_lib() {
    for d in ${LIBKRUN_LIB_DIR:-} /usr/lib64 /usr/lib /usr/local/lib64 /usr/local/lib \
      "/usr/lib/$(uname -m)-linux-gnu"; do
      [ -n "$d" ] && [ -e "$d/$1" ] && { echo "$d/$1"; return 0; }
    done
    return 1
  }
  if krun=$(find_lib libkrun.so.1) && krunfw=$(find_lib libkrunfw.so.5); then
    ln -sf "$krun" "$engine/lib/libkrun.so.1"
    ln -sf "$krunfw" "$engine/lib/libkrunfw.so.5"
    echo "linked $krun and $krunfw into $engine/lib"
    [ -r /dev/kvm ] && [ -w /dev/kvm ] || \
      echo "note: you cannot open /dev/kvm read-write yet: sudo usermod -aG kvm \$USER, then log in again" >&2
    exit 0
  fi
  echo "libkrun.so.1 and libkrunfw.so.5 were not found. Install them from your distribution" >&2
  echo "(Fedora: dnf install libkrun libkrunfw; others: build libkrun with BLK=1 and libkrunfw 5.x)," >&2
  echo "or set LIBKRUN_LIB_DIR to the folder that has them, and run this script again." >&2
  exit 1
fi
if [ "$(uname -s)" != Darwin ]; then
  echo "the CodeCraft engine runs on macOS and Linux hosts only" >&2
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
# Our small-file I/O patches (halt polling, no FUSE FLUSH; both off unless codecraft-vmm's
# environment turns them on): start from the pristine tree so re-running is safe.
git checkout -q -- .
for p in "$here"/patches/libkrun-"${LIBKRUN_VERSION#v}"-*.patch; do
  [ -e "$p" ] || continue
  git apply "$p"
  echo "applied $(basename "$p")"
done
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
