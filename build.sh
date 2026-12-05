#!/bin/bash
# Builds docs/unkernel.swf: unkernel's published kernel, made to run in Flash.
# Needs Node.js 22+, Rust (cargo), and git submodules (wasm2flash).
# Takes about 15 minutes, mostly Asyncify and i64 lowering.
set -euo pipefail
cd "$(dirname "$0")"
RESERVE_PAGES=128   # top 8 MiB of memory, hidden from the kernel, for Asyncify buffers
RAM_MIB=${RAM_MIB:-96}
FEATURES="--enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int --enable-mutable-globals --enable-reference-types --enable-multivalue"
BIN=node_modules/.bin

git submodule update --init
npm install --no-audit --no-fund
mkdir -p build
KERNEL=node_modules/unkernel/dist/unkernel.wasm

# 1. Boot files embedded in the kernel (busybox initramfs, command line).
node tools/extract.mjs "$KERNEL" build

# 2. Hide the top of memory from the kernel.
$BIN/wasm-dis "$KERNEL" -o build/kernel.wat
node tools/reserve.mjs build/kernel.wat build/kernel-res.wat $RESERVE_PAGES
$BIN/wasm-as $FEATURES build/kernel-res.wat -o build/kernel-res.wasm

# 3. Asyncify the task switch and idle imports (replaces JSPI).
node --max-old-space-size=6000 tools/asyncify.mjs build/kernel-res.wasm build/kernel-async.wasm
node tools/sigs.mjs build/kernel-async.wasm build/sigs.json

# 4. Lower i64 to i32 (AVM2 has no 64-bit integers).
WASM_OPT=$BIN/wasm-opt wasm2flash/tools/lower.sh build/kernel-async.wasm build/kernel32.wasm

# 5. Compile to a SWF with the unkernel host.
cargo build --release --manifest-path wasm2flash/Cargo.toml
wasm2flash/target/release/wasm2flash build/kernel32.wasm docs/unkernel.swf \
  --host unkernel --initrd build/initrd --cmdline "$(cat build/cmdline)" \
  --ram-mib "$RAM_MIB" --reserve-pages $RESERVE_PAGES
echo "Built docs/unkernel.swf"
