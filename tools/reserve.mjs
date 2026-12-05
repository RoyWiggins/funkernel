// reserve.mjs IN.wat OUT.wat PAGES
// The kernel sizes RAM from its single memory.size (in _start). Make it see
// PAGES fewer pages, so the top of memory is free for the host's Asyncify
// buffers.
import fs from "node:fs";
const [inp, out, pages] = process.argv.slice(2);
const text = fs.readFileSync(inp, "utf8");
const hits = text.split("(memory.size)").length - 1;
if (hits !== 1) throw new Error(`expected one memory.size, found ${hits}`);
if (text.includes("(memory.grow")) throw new Error("the kernel grows memory; the reserve would move");
fs.writeFileSync(out, text.replace("(memory.size)", `(i32.sub (memory.size) (i32.const ${Number(pages)}))`));
console.log(`memory.size now reports ${pages} fewer pages`);
