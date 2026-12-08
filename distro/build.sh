#!/bin/bash
# Builds the funkernel distro: Linux (unkernel, compiled to Flash) with Flash OS as its
# desktop, all in one Flash movie. Output in distro/out:
#   flashos-machine.swf   open this one (Ruffle: ruffle distro/out/flashos-machine.swf)
#   funkernel.swf         the kernel and its initramfs (busybox + fosd)
#   flashos-desktop.swf, flashbox.swf   Flash OS's desktop and its terminal's shell
# Needs: ../build.sh run once (for build/kernel32.wasm and build/initrd), Rust with the
# aarch64-unknown-linux-musl target, cpio, and a built flash_os checkout ($FLASH_OS).
set -euo pipefail
cd "$(dirname "$0")"
ROOT=$(cd .. && pwd)
FLASH_OS=${FLASH_OS:-$ROOT/../flash_os}
W2F=${W2F:-$ROOT/wasm2flash}
RAM_MIB=${RAM_MIB:-96}
RESERVE_PAGES=128
OUT=out
mkdir -p "$OUT" "$ROOT/build"
for f in "$ROOT/build/kernel32.wasm" "$ROOT/build/kernel-async.wasm" "$ROOT/build/initrd"; do
  [ -s "$f" ] || { echo "missing $f: run ./build.sh first"; exit 1; }
done
for f in flashos-machine.swf flashos-desktop.swf flashbox.swf tinybrowser.swf; do
  [ -s "$FLASH_OS/dist/$f" ] || { echo "missing $FLASH_OS/dist/$f: build flash_os (./build.sh) or set FLASH_OS"; exit 1; }
done

# 1. fosd, flashrun and fbdemo, for the guest (static aarch64)
rustup target add aarch64-unknown-linux-musl >/dev/null 2>&1 || true
(cd fosd && cargo build --release --target aarch64-unknown-linux-musl)   # fosd/.cargo: rust-lld, static
(cd fbdemo && cargo build --release --target aarch64-unknown-linux-musl)   # a framebuffer demo
(cd flashrun && cargo build --release --target aarch64-unknown-linux-musl) # Flash windows as processes
mkdir -p overlay/usr/sbin overlay/usr/bin overlay/usr/share/flashos/wallpapers
cp fosd/target/aarch64-unknown-linux-musl/release/fosd overlay/usr/sbin/fosd
cp fbdemo/target/aarch64-unknown-linux-musl/release/fbdemo overlay/usr/bin/fbdemo
cp flashrun/target/aarch64-unknown-linux-musl/release/flashrun overlay/usr/bin/flashrun
cp "$FLASH_OS"/dist/wallpapers/*.swf overlay/usr/share/flashos/wallpapers/ 2>/dev/null || true
chmod 755 overlay/usr/share/flashos/wallpapers/*.swf overlay/usr/share/flashos/desktop/*.swf   # Flash movies are programs (binfmt_misc)

# 2. The initramfs: unkernel's, with the overlay appended (a later cpio member wins)
(cd overlay && find . -mindepth 1 | LC_ALL=C sort | cpio -o -H newc -R 0:0 --quiet) > "$ROOT/build/overlay.cpio"
cat "$ROOT/build/initrd" "$ROOT/build/overlay.cpio" > "$ROOT/build/distro-initrd"

# 3. The kernel, with a serial port a parent movie can serve (wasm2flash's uk_bridge)
cargo build --release --manifest-path "$W2F/Cargo.toml"
IRQ=$(node irqaddr.mjs "$ROOT/build/kernel-async.wasm")
"$W2F/target/release/wasm2flash" "$ROOT/build/kernel32.wasm" "$OUT/funkernel.swf" \
  --host unkernel --initrd "$ROOT/build/distro-initrd" --cmdline "$(cat "$ROOT/build/cmdline")" \
  --ram-mib "$RAM_MIB" --reserve-pages $RESERVE_PAGES --uk-irq-addr "$IRQ"

# 4. Flash OS
for f in flashos-machine.swf flashos-desktop.swf flashbox.swf tinybrowser.swf; do cp "$FLASH_OS/dist/$f" "$OUT/"; done
# 5. The web demo (GitHub Pages: docs/flashos/, with Ruffle's web player)
mkdir -p "$ROOT/docs/flashos"
cp "$OUT"/*.swf "$ROOT/docs/flashos/"
echo "Built $OUT/ (open $OUT/flashos-machine.swf) and docs/flashos/"
