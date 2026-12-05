// sigs.mjs KERNEL.wasm OUT.json
// Import signatures before i64 lowering, for tools/host.mjs --lowered.
import binaryen from "binaryen";
import fs from "node:fs";
const [inp, out] = process.argv.slice(2);
const m = binaryen.readBinary(fs.readFileSync(inp));
const name = (t) => (t === binaryen.none ? "nil" : t === binaryen.i64 ? "i64" : t === binaryen.i32 ? "i32" : t === binaryen.f64 ? "f64" : "f32");
const sigs = {};
for (let i = 0; i < m.getNumFunctions(); i++) {
  const f = binaryen.getFunctionInfo(m.getFunctionByIndex(i));
  if (!f.module) continue;
  sigs[`${f.module}.${f.base}`] = { p: binaryen.expandType(f.params).map(name), r: name(f.results) };
}
fs.writeFileSync(out, JSON.stringify(sigs, null, 0));
console.log(`${Object.keys(sigs).length} import signatures`);
