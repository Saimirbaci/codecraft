#!/bin/sh
# Builds the engine and installs it into ~/.codecraft/engine (or $CODECRAFT_ENGINE_HOME):
#   bin/   ccengine, codecraft-engined, codecraft-vmm (signed with the hypervisor entitlement on macOS)
#   guest/ codecraft-guest (static Linux binary, runs inside the VM)
# libkrun/libkrunfw must already be in lib/ (see scripts/build-libkrun.sh).
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
engine=${CODECRAFT_ENGINE_HOME:-$HOME/.codecraft/engine}
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$here/target}"
export CARGO_INCREMENTAL=0

case "$(uname -m)" in
  arm64|aarch64) guest_target=aarch64-unknown-linux-musl ;;
  x86_64) guest_target=x86_64-unknown-linux-musl ;;
  *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac

# codecraft-vmm dlopens libkrun: on a musl host (Alpine) link the host binaries dynamically.
host_rustflags=${RUSTFLAGS:-}
case "$(rustc -vV | sed -n 's/host: //p')" in
  *-musl) host_rustflags="$host_rustflags -C target-feature=-crt-static" ;;
esac
RUSTFLAGS="$host_rustflags" cargo build --release --manifest-path "$here/Cargo.toml" \
  -p codecraft-vmm -p codecraft-engined -p ccengine

if ! rustup target list --installed 2>/dev/null | grep -qx "$guest_target"; then
  rustup target add "$guest_target"
fi
# rust-lld links static musl binaries without a cross toolchain.
linker_var=CARGO_TARGET_$(echo "$guest_target" | tr 'a-z-' 'A-Z_')_LINKER
env "$linker_var=rust-lld" cargo build --release --manifest-path "$here/Cargo.toml" -p codecraft-guest --target "$guest_target"

mkdir -p "$engine/bin" "$engine/guest" "$engine/lib"
for b in ccengine codecraft-engined codecraft-vmm; do
  install -m 755 "$CARGO_TARGET_DIR/release/$b" "$engine/bin/$b.new"
  mv -f "$engine/bin/$b.new" "$engine/bin/$b"
done
if [ "$(uname -s)" = Darwin ]; then
  codesign --force --entitlements "$here/hvf-entitlements.plist" -s - "$engine/bin/codecraft-vmm"
fi
install -m 755 "$CARGO_TARGET_DIR/$guest_target/release/codecraft-guest" "$engine/guest/codecraft-guest.new"
mv -f "$engine/guest/codecraft-guest.new" "$engine/guest/codecraft-guest"

if [ ! -e "$engine/lib/libkrun.1.dylib" ] && [ ! -e "$engine/lib/libkrun.so.1" ]; then
  echo "note: libkrun is not installed in $engine/lib yet; run $here/scripts/build-libkrun.sh" >&2
fi
echo "installed to $engine/bin"
echo "next: $engine/bin/ccengine install-cli   # docker + docker compose, if you need them"
echo "      $engine/bin/ccengine start && $engine/bin/ccengine env"
