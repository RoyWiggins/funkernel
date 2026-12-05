// asyncify.mjs IN.wasm OUT.wasm
// Asyncify, so task switches (wasm_switch_to), idle waits (poll_oneoff,
// sched_yield) and clock reads (clock_time_get, the host's yield point when a
// frame's time is up) can unwind to the host and resume later, without JSPI.
import binaryen from "binaryen";
import fs from "node:fs";
const [inp, out] = process.argv.slice(2);
const m = binaryen.readBinary(fs.readFileSync(inp));
const F = binaryen.Features; m.setFeatures(F.MVP | F.MutableGlobals | F.NontrappingFPToInt | F.BulkMemory | (F.BulkMemoryOpt || 0) | (F.CallIndirectOverlong || 0) | F.SignExt | F.ReferenceTypes | F.Multivalue);
binaryen.setOptimizeLevel(2);
binaryen.setShrinkLevel(0);
binaryen.setPassArgument("asyncify-imports", "unkernel.wasm_switch_to,wasi_snapshot_preview1.poll_oneoff,wasi_snapshot_preview1.sched_yield,wasi_snapshot_preview1.clock_time_get");
m.runPasses(["asyncify"]);
m.optimize();
fs.writeFileSync(out, m.emitBinary());
console.log("wrote", out);
