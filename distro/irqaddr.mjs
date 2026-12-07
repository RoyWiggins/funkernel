// Prints the address of unkernel's wasm_host_irqs word (an exported global) in a kernel .wasm.
import fs from "fs";
const b = fs.readFileSync(process.argv[2]);
let p = 8;
const u = () => { let r = 0, s = 0, x; do { x = b[p++]; r |= (x & 127) << s; s += 7; } while (x & 128); return r >>> 0; };
const sleb = () => { let r = 0n, s = 0n, x; do { x = b[p++]; r |= BigInt(x & 127) << s; s += 7n; } while (x & 128); if (x & 64) r -= 1n << s; return r; };
let nimp = 0; const globals = []; let addr;
while (p < b.length) {
  const id = b[p++], len = u(), end = p + len;
  if (id === 2) {
    for (let i = 0, n = u(); i < n; i++) {
      { const l = u(); p += l; } { const l = u(); p += l; } const k = b[p++];
      if (k === 0) u(); else if (k === 1) { p++; const f = b[p++]; u(); if (f & 1) u(); }
      else if (k === 2) { const f = b[p++]; u(); if (f & 1) u(); } else { p += 2; nimp++; }
    }
  } else if (id === 6) {
    for (let i = 0, n = u(); i < n; i++) { p += 2; const op = b[p++]; globals.push(op === 0x41 || op === 0x42 ? sleb() : null); while (b[p] !== 0x0b) p++; p++; }
  } else if (id === 7) {
    for (let i = 0, n = u(); i < n; i++) {
      const nl = u(); const nm = b.slice(p, p + nl).toString(); p += nl; const k = b[p++]; const ix = u();
      if (k === 3 && nm === "wasm_host_irqs") addr = globals[ix - nimp];
    }
  }
  p = end;
}
if (addr === undefined || addr === null) { console.error("no wasm_host_irqs export"); process.exit(1); }
console.log(String(addr));
