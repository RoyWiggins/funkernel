// Runs the flashbox userland in Node with the same host contract as the
// Flash terminal host (wasm2flash --host term): a fiber scheduler on Asyncify,
// a key queue and frame-sized time slices. Reference for the AVM2 glue, and a
// quick test of a build:
//   node host.mjs build/async.wasm --script 'ls -l\nseq 3 | tac\n'
//   node host.mjs build/flashbox32.wasm --script ...
// Without --script it reads keys from the terminal (Ctrl-] quits).
// TRAPSTACK=1 prints a trap's stack; INTR_AFTER_MS=N presses Ctrl-C after N ms.
// The i64-lowered module (flashbox32.wasm) relies on AVM2's wrapping
// float-to-int conversions, which V8 traps on, so test async.wasm here.
import fs from "node:fs";

const args = process.argv.slice(2);
const wasmPath = args[0];
const scriptArg = args.indexOf("--script");
const SLICE_MS = 60;

const module = new WebAssembly.Module(fs.readFileSync(wasmPath));
let ex, mem;
const u8 = () => new Uint8Array(mem.buffer);
const dv = () => new DataView(mem.buffer);
const state = () => ex.asyncify_get_state(); // 0 normal, 1 unwinding, 2 rewinding

// ---- keys and output ----
const keys = [];
let interrupted = false;
let out = "";
let script = scriptArg >= 0 ? args[scriptArg + 1].replace(/\\n/g, "\n").replace(/\\x03/g, "\x03") : null;
function feedScript() {
  // type the next scripted line once the shell (or a program) waits for input
  if (script === null || keys.length) return;
  if (!script.length) {
    process.stdout.write(`\n[host] script done after ${((Date.now() - t0) / 1000).toFixed(2)} s, ${spawns} programs\n`);
    process.exit(0);
  }
  const nl = script.indexOf("\n");
  const line = nl < 0 ? script : script.slice(0, nl + 1);
  script = nl < 0 ? "" : script.slice(nl + 1);
  for (const ch of Buffer.from(line)) {
    if (ch === 3) interrupted = true;
    else keys.push(ch === 10 ? 13 : ch);
  }
}

// ---- fibers ----
let bufs = [];
let fibers = []; // {id, buf, rewind, sp, resume}
let pending = null;
let sliceStart = 0;
let spawns = 0;
function unwind(p) {
  const f = fibers.at(-1);
  dv().setUint32(f.buf, f.buf + 8, true);
  dv().setUint32(f.buf + 4, f.buf + bufSize, true);
  pending = p;
  ex.asyncify_start_unwind(f.buf);
}
let bufSize = 0;

const t0 = Date.now();
const flash = {
  fb_write(p, l) {
    const s = Buffer.from(u8().subarray(p, p + l)).toString("utf8");
    out += s;
    process.stdout.write(s.replace(/\x08/g, "\x08 \x08").replace(/\x0c/g, "\n[clear]\n"));
  },
  fb_read_key: () => (keys.length ? keys.shift() : -1),
  fb_now: () => Date.now(),
  fb_interrupted() {
    const v = interrupted;
    interrupted = false;
    return v ? 1 : 0;
  },
  fb_wait(ms) {
    if (state() === 2) return void ex.asyncify_stop_rewind();
    if (keys.length || interrupted) return;
    unwind({ kind: "wait", until: ms < 0 ? Infinity : Date.now() + ms });
  },
  fb_yield() {
    if (state() === 2) return void ex.asyncify_stop_rewind();
    if (Date.now() - sliceStart >= SLICE_MS) unwind({ kind: "yield" });
  },
  fb_spawn(id) {
    if (state() === 2) {
      ex.asyncify_stop_rewind();
      return fibers.at(-1).resume;
    }
    unwind({ kind: "spawn", id });
    return 0;
  },
  fb_exit_fiber(code) {
    unwind({ kind: "exit", code });
  },
};

const scratch = new DataView(new ArrayBuffer(8));
let tempRet = 0;
const env = {
  setTempRet0: (v) => { tempRet = v; }, getTempRet0: () => tempRet,
  wasm2js_scratch_load_i32: (i) => scratch.getInt32(i * 4, true), wasm2js_scratch_store_i32: (i, v) => scratch.setInt32(i * 4, v, true),
  wasm2js_scratch_load_f64: () => scratch.getFloat64(0, true), wasm2js_scratch_store_f64: (v) => scratch.setFloat64(0, v, true),
  wasm2js_scratch_load_f32: () => scratch.getFloat32(0, true), wasm2js_scratch_store_f32: (v) => scratch.setFloat32(0, v, true),
};
for (const imp of WebAssembly.Module.imports(module)) {
  const have = { flash, env }[imp.module];
  if (!have || !(imp.name in have)) console.log("[host] missing import", imp.module, imp.name);
}
const inst = new WebAssembly.Instance(module, { flash, env });
ex = inst.exports;
mem = ex.memory;
bufSize = ex.fiber_buf_size();
for (let i = 0; i < ex.fiber_count(); i++) bufs.push(ex.fiber_bufs() + i * bufSize);
bufs.reverse();
fibers.push({ id: -1, buf: bufs.pop(), rewind: false, sp: 0, resume: 0 });

// Runs the top fiber until it unwinds or returns.
function step() {
  const f = fibers.at(-1);
  pending = null;
  if (f.rewind) ex.asyncify_start_rewind(f.buf);
  f.rewind = false;
  let r;
  try {
    r = f.id < 0 ? ex._start() : ex.fiber_entry(f.id);
  } catch (e) {
    console.log(`\n[host] trap in fiber ${fibers.length - 1}: ${process.env.TRAPSTACK ? e.stack : e.message}`);
    if (fibers.length === 1) process.exit(1);
    r = 134;
    if (state() !== 0) ex.asyncify_stop_unwind();
    pending = { kind: "exit", code: 134 };
  }
  if (state() === 1) ex.asyncify_stop_unwind();
  if (!pending) pending = { kind: "return", code: r | 0 };
  const p = pending;
  switch (p.kind) {
    case "wait":
    case "yield":
      f.rewind = true;
      return p;
    case "spawn": {
      f.rewind = true;
      spawns++;
      const buf = bufs.pop();
      if (buf === undefined) throw new Error("too many fibers");
      fibers.push({ id: p.id, buf, rewind: false, sp: ex.__get_sp(), resume: 0 });
      return p;
    }
    case "exit":
    case "return": {
      if (fibers.length === 1) {
        console.log(`\n[host] the shell returned (${p.code})`);
        process.exit(0);
      }
      fibers.pop();
      bufs.push(f.buf);
      if (p.kind === "exit") ex.__set_sp(f.sp);
      fibers.at(-1).resume = p.code;
      return p;
    }
  }
}

async function main() {
  // INTR_AFTER_MS: press Ctrl-C after that long (for testing interrupts)
  if (process.env.INTR_AFTER_MS) setTimeout(() => { interrupted = true; }, +process.env.INTR_AFTER_MS);
  if (script === null && process.stdin.isTTY) {
    process.stdin.setRawMode(true);
    process.stdin.on("data", (d) => {
      for (const c of d) {
        if (c === 3) interrupted = true;
        else if (c === 29) process.exit(0); // Ctrl-]
        else keys.push(c);
      }
    });
  }
  for (;;) {
    sliceStart = Date.now();
    let p;
    do {
      p = step();
    } while (p.kind !== "wait" && p.kind !== "yield" && Date.now() - sliceStart < SLICE_MS);
    if (p.kind === "wait") {
      feedScript();
      while (!keys.length && !interrupted && Date.now() < p.until) {
        await new Promise((r) => setTimeout(r, 5));
        feedScript();
      }
    } else await new Promise((r) => setImmediate(r));
  }
}
main().catch((e) => {
  console.log(`\n[host] error: ${e.stack}`);
  process.exit(1);
});
