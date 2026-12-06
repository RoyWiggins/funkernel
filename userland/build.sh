#!/bin/bash
# Builds build/flashbox.swf: the flashbox userland (shell + uutils + an
# in-memory file system), compiled to wasm and then to Flash.
# Needs Rust with the wasm32-wasip1 target, and Binaryen's wasm-opt
# (npm install in the repository root provides it).
set -euo pipefail
cd "$(dirname "$0")"
WASM_OPT=${WASM_OPT:-$(pwd)/../node_modules/.bin/wasm-opt}
W2F=${W2F:-../wasm2flash}
FEATURES="--enable-bulk-memory --enable-bulk-memory-opt --enable-sign-ext --enable-nontrapping-float-to-int --enable-mutable-globals --enable-reference-types --enable-multivalue"
ASYNC_IMPORTS="flash.fb_wait,flash.fb_yield,flash.fb_spawn,flash.fb_exit_fiber"
mkdir -p build

# 1. The userland, as one WASI program.
cargo build --release --manifest-path flashbox/Cargo.toml --target wasm32-wasip1
# 2. Point its WASI imports at its own in-memory file system.
cargo build --release --manifest-path selfwasi/Cargo.toml
selfwasi/target/release/selfwasi flashbox/target/wasm32-wasip1/release/flashbox.wasm build/self.wasm 2>/dev/null
# 3. Asyncify the host calls that suspend (waiting for keys, yielding a
#    frame, running a program on its own fiber, ending one).
"$WASM_OPT" build/self.wasm $FEATURES --llvm-nontrapping-fptoint-lowering --asyncify --pass-arg=asyncify-imports@$ASYNC_IMPORTS -O2 -o build/async.wasm
# 4. Lower i64 to i32 (AVM2 has no 64-bit integers).
WASM_OPT="$WASM_OPT" "$W2F/tools/lower.sh" build/async.wasm build/flashbox32.wasm
# 5. Compile to a SWF with the terminal host.
cargo build --release --manifest-path "$W2F/Cargo.toml"
"$W2F/target/release/wasm2flash" build/flashbox32.wasm build/flashbox.swf --host term
echo "Built userland/build/flashbox.swf"
