#!/bin/sh
# Builds libkrunfw (ABI 5) with a guest kernel that has the CodeCraft additions
# (kernel/libkrunfw-5.6.4-codecraft.config: policy routing, xtables/iptables, nftables numgen,
# WireGuard, ...) and installs it into the engine's lib/ (the stock library is kept next to it as
# libkrunfw.5.dylib.stock / libkrunfw.so.5.stock).
#
# Why: the stock libkrunfw 5.6.4 kernel cannot run gluetun (iptables conntrack match, `ip rule`)
# or kind's kube-proxy (xtables matches, or nftables numgen). See docs/engine-design.md, "Guest
# kernel".
#
# How: the Linux kernel is compiled in an Alpine container on a running engine (or any Docker
# that runs arm64/x86_64 Linux containers natively), from libkrun's kernel tree for this
# libkrunfw release, with libkrunfw's own config plus our additions; libkrunfw's bin2cbundle.py
# turns the Image into kernel.c, which the host compiler links into the library, as
# build-libkrun.sh does with the release's pre-built bundle. ~25 min on 2 vCPUs, ~1.6 GB in a
# Docker volume (removed afterwards; KEEP_BUILD=1 keeps it for faster rebuilds).
#
# Restart the engine afterwards: ccengine shutdown && ccengine start.
set -eu
LIBKRUNFW_VERSION=${LIBKRUNFW_VERSION:-5.6.4}
KERNEL_VERSION=${KERNEL_VERSION:-6.12.115}
engine=${CODECRAFT_ENGINE_HOME:-$HOME/.codecraft/engine}
here=$(cd "$(dirname "$0")" && pwd)
fragment="$here/kernel/libkrunfw-$LIBKRUNFW_VERSION-codecraft.config"
docker=${DOCKER:-$engine/bin/docker}
export DOCKER_HOST="${DOCKER_HOST:-unix://$engine/docker.sock}"
volume=${KERNEL_BUILD_VOLUME:-codecraft-kernel-build}

[ -e "$fragment" ] || { echo "no kernel config additions for libkrunfw $LIBKRUNFW_VERSION ($fragment)" >&2; exit 1; }
case "$(uname -m)" in
  arm64|aarch64) guest_arch=aarch64; image_path=arch/arm64/boot/Image; bundle_type=Image ;;
  x86_64) guest_arch=x86_64; image_path=vmlinux; bundle_type=vmlinux ;;
  *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
case "$(uname -s)" in
  Darwin) os=Darwin; lib=libkrunfw.5.dylib; link="-shared -Wl,-install_name,libkrunfw.5.dylib" ;;
  Linux) os=Linux; lib=libkrunfw.so.5; link="-shared -Wl,-soname,libkrunfw.so.5" ;;
  *) echo "the CodeCraft engine runs on macOS and Linux hosts only" >&2; exit 1 ;;
esac

# The build directory is bind-mounted into the container, so it must be under a shared path
# ($HOME is shared by default).
io="$engine/src/kernel-build"
rm -rf "$io" && mkdir -p "$io"
curl -fsSL -o "$io/libkrunfw.tgz" \
  "https://github.com/containers/libkrunfw/archive/refs/tags/v$LIBKRUNFW_VERSION.tar.gz"
tar xzf "$io/libkrunfw.tgz" -C "$io" && rm "$io/libkrunfw.tgz"
src="$io/libkrunfw-$LIBKRUNFW_VERSION"
cp "$src/config-libkrunfw_$guest_arch" "$io/config"
cat "$fragment" >> "$io/config"
cp "$fragment" "$io/additions.config"
cp "$src/bin2cbundle.py" "$io/"

"$docker" volume create "$volume" >/dev/null
"$docker" run --rm -v "$volume:/work" -v "$io:/io" \
  -e "TARBALL=https://github.com/libkrun/linux/archive/refs/tags/v$LIBKRUNFW_VERSION-$KERNEL_VERSION.tar.gz" \
  -e "IMAGE_PATH=$image_path" -e "BUNDLE_TYPE=$bundle_type" -e "OS=$os" \
  alpine:3.25 sh -euc '
apk add -q build-base bc flex bison perl linux-headers elfutils-dev openssl-dev curl tar xz \
  findutils diffutils python3 py3-elftools >/dev/null
cd /work
if [ ! -f linux/.tarball ] || [ "$(cat linux/.tarball)" != "$TARBALL" ]; then
  rm -rf linux && mkdir linux
  curl -fsSL "$TARBALL" | tar xz -C linux --strip-components=1
  echo "$TARBALL" > linux/.tarball
fi
cd linux
cp /io/config .config
make olddefconfig >/dev/null
missing=0
for line in $(grep "^CONFIG_" /io/additions.config); do
  grep -qx "$line" .config || { echo "kernel config: $line did not take effect" >&2; missing=1; }
done
[ "$missing" = 0 ]
rm -f .version
make -j"$(nproc)" KBUILD_BUILD_TIMESTAMP="Thu Dec 24 00:00:00 UTC 2026" KBUILD_BUILD_USER=root KBUILD_BUILD_HOST=codecraft \
  "$(basename "$IMAGE_PATH")" >/dev/null
python3 /io/bin2cbundle.py --os "$OS" -t "$BUNDLE_TYPE" "$IMAGE_PATH" /io/kernel.c
cp .config /io/kernel.config
'
[ -n "${KEEP_BUILD:-}" ] || "$docker" volume rm "$volume" >/dev/null

cc -fPIC -DABI_VERSION=5 $link -O2 -o "$io/$lib" "$io/kernel.c"
mkdir -p "$engine/lib"
if [ -e "$engine/lib/$lib" ] && [ ! -e "$engine/lib/$lib.stock" ]; then
  cp -P "$engine/lib/$lib" "$engine/lib/$lib.stock"
fi
install -m 755 "$io/$lib" "$engine/lib/$lib.new"
mv -f "$engine/lib/$lib.new" "$engine/lib/$lib"
cp "$io/kernel.config" "$engine/lib/libkrunfw-kernel.config"
cp "$src"/LICENSE-* "$engine/lib/" 2>/dev/null || true
rm -rf "$io"
echo "installed $engine/lib/$lib (kernel config: $engine/lib/libkrunfw-kernel.config)"
echo "restart the engine to use it: ccengine shutdown && ccengine start"
echo "back to the stock kernel: mv $engine/lib/$lib.stock $engine/lib/$lib && rm $engine/lib/libkrunfw-kernel.config"
