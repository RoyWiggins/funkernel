// extract.mjs KERNEL.wasm OUTDIR
// Writes the kernel's embedded boot files (custom sections unkernel.initrd and
// unkernel.cmdline) to OUTDIR/initrd and OUTDIR/cmdline.
import fs from "node:fs";
const [kernel, outDir] = process.argv.slice(2);
const mod = new WebAssembly.Module(fs.readFileSync(kernel));
for (const [section, file] of [["unkernel.initrd", "initrd"], ["unkernel.cmdline", "cmdline"]]) {
  const [data] = WebAssembly.Module.customSections(mod, section);
  if (!data) throw new Error(`${kernel} has no ${section} section`);
  fs.writeFileSync(`${outDir}/${file}`, new Uint8Array(data));
  console.log(`${file}: ${data.byteLength} bytes`);
}
