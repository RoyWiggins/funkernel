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
// --fos: emulate Flash OS's fos.* system calls with Node's fs and
// child_process (pipes, not real ptys), to test host mode.
// --ansi: report an ANSI terminal (as when embedded in Flash OS's terminal).
const FOS = args.some((a) => a.startsWith("--fos"));
const FOS_VERSION = args.includes("--fos=1.0") ? 1.0 : 1.1; // 1.1: descriptor calls
const ANSI = args.includes("--ansi");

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
    process.stdout.write(`\n[host] script done after ${((Date.now() - t0) / 1000).toFixed(2)} s, ${spawns} programs` + (FOS ? `, ${fosCalls} fos calls moving ${(fosBytes / 1048576).toFixed(1)} MB` : "") + "\n");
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

// ---- a stand-in for fos.* ----
import cp from "node:child_process";
import os from "node:os";
const fosHandles = new Map();
let fosNext = 1, fosErr = "";
function fos(op, a) {
  const b64 = (buf) => Buffer.from(buf).toString("base64");
  const info = (m, l) => {
    const t = l.isSymbolicLink() ? (m.isDirectory() ? "L" : "l") : m.isDirectory() ? "d" : m.isFile() ? "f" : "o";
    const v = { type: t, size: m.size, mtime: m.mtimeMs / 1000, mode: m.mode & 0o7777 };
    if (FOS_VERSION >= 1.1) Object.assign(v, { ino: m.ino, dev: m.dev, nlink: m.nlink, atime: m.atimeMs / 1000, ctime: m.ctimeMs / 1000 });
    return v;
  };
  const meta = (p) => {
    const l = fs.lstatSync(p);
    let m = l;
    try { m = fs.statSync(p); } catch {}
    return info(m, l);
  };
  const fileOf = (h) => { const f = fosHandles.get(h); if (!f || f.fd === undefined) throw Object.assign(new Error("bad handle"), { errno: -9 }); return f; };
  if (FOS_VERSION < 1.1 && ["open", "pread", "pwrite", "fstat", "ftruncate", "fsync", "lstat", "truncate", "symlink", "link", "readlink", "utimes", "unlink", "rmdir"].includes(op))
    throw new Error("unknown call fos." + op);
  switch (op) {
    case "hello": return { version: FOS_VERSION, pid: process.pid };
    case "open": {
      const f = a[1] || "r", has = (c) => f.includes(c);
      let fl = (has("r") && (has("w") || has("a"))) ? fs.constants.O_RDWR : (has("w") || has("a")) ? fs.constants.O_WRONLY : fs.constants.O_RDONLY;
      if (has("a")) fl |= fs.constants.O_APPEND;
      if (has("x")) fl |= fs.constants.O_CREAT | fs.constants.O_EXCL; else if (has("c")) fl |= fs.constants.O_CREAT;
      if (has("t")) fl |= fs.constants.O_TRUNC;
      fosHandles.set(fosNext, { fd: fs.openSync(a[0], fl), append: has("a") });
      return fosNext++;
    }
    case "pread": { const f = fileOf(a[0]); const buf = Buffer.alloc(a[2]); const n = fs.readSync(f.fd, buf, 0, a[2], a[1]); return b64(buf.subarray(0, n)); }
    case "pwrite": { const f = fileOf(a[0]); const d = Buffer.from(a[2], "base64"); fs.writeSync(f.fd, d, 0, d.length, f.append ? null : a[1]); return d.length; }
    case "fstat": { const m = fs.fstatSync(fileOf(a[0]).fd); return info(m, m); }
    case "ftruncate": fs.ftruncateSync(fileOf(a[0]).fd, a[1]); return true;
    case "fsync": fs.fsyncSync(fileOf(a[0]).fd); return true;
    case "lstat": { const l = fs.lstatSync(a[0]); return info(l, l); }
    case "truncate": fs.truncateSync(a[0], a[1]); return true;
    case "symlink": fs.symlinkSync(a[0], a[1]); return true;
    case "link": fs.linkSync(a[0], a[1]); return true;
    case "readlink": return fs.readlinkSync(a[0]);
    case "utimes": {
      const cur = fs.statSync(a[0]);
      const t = (v, old) => v === null ? old / 1000 : v === "now" ? Date.now() / 1000 : v;
      fs.utimesSync(a[0], t(a[1], cur.atimeMs), t(a[2], cur.mtimeMs));
      return true;
    }
    case "unlink": fs.unlinkSync(a[0]); return true;
    case "rmdir": fs.rmdirSync(a[0]); return true;
    case "cwd": return process.cwd();
    case "home": return os.homedir();
    case "getenv": return process.env[a[0]] ?? null;
    case "stat": return meta(a[0]);
    case "list": return fs.readdirSync(a[0]).map((n) => { try { return { name: n, ...meta(a[0] + "/" + n) }; } catch { return null; } }).filter(Boolean);
    case "read": { const d = fs.readFileSync(a[0]); return b64(a[1] ? d.subarray(0, a[1]) : d); }
    case "readText": return fs.readFileSync(a[0], "utf8");
    case "write": {
      const d = Buffer.from(a[1], "base64");
      if (a[2]) fs.appendFileSync(a[0], d); else { fs.writeFileSync(a[0] + ".fos-tmp", d); fs.renameSync(a[0] + ".fos-tmp", a[0]); }
      return true;
    }
    case "mkdir": fs.mkdirSync(a[0], { recursive: a[1] !== false }); return true;
    case "rename": fs.renameSync(a[0], a[1]); return true;
    case "remove": fs.rmSync(a[0], { recursive: true }); return true;
    case "exec": {
      const r = cp.spawnSync("/bin/sh", ["-c", a[0]], { timeout: a[1] || 10000 });
      return { code: r.status ?? -9, stdout: String(r.stdout), stderr: String(r.stderr) };
    }
    case "ptyOpen": {
      const ch = cp.spawn("/bin/sh", ["-c", a[3]], { cwd: a[2] || undefined, env: { ...process.env, TERM: "xterm-256color" } });
      const h = { ch, buf: [], exit: null, closed: false };
      ch.stdout.on("data", (d) => h.buf.push(d));
      ch.stderr.on("data", (d) => h.buf.push(d));
      ch.on("close", (c) => { h.exit = c ?? -1; h.closed = true; });
      fosHandles.set(fosNext, h);
      return fosNext++;
    }
    case "recv": {
      const h = fosHandles.get(a[0]);
      if (!h) return null;
      const d = Buffer.concat(h.buf); h.buf = [];
      if (!d.length && h.closed) return null;
      return b64(d);
    }
    case "send": { const h = fosHandles.get(a[0]); h?.ch.stdin.write(Buffer.from(a[1], "base64")); return true; }
    case "status": { const h = fosHandles.get(a[0]); return h ? { open: true, exitCode: h.exit } : { open: false }; }
    case "ptyResize": return true;
    case "close": { const f = fosHandles.get(a[0]); if (f?.fd !== undefined) fs.closeSync(f.fd); fosHandles.delete(a[0]); return true; }
    default: throw new Error("unknown call fos." + op);
  }
}
let sysReply = Buffer.alloc(0);
let fosCalls = 0, fosBytes = 0; // reported at the end of a --script run

const t0 = Date.now();
const flash = {
  fb_term_info: () => (ANSI ? 100 | (30 << 12) | (1 << 24) : 96 | (38 << 12)),
  fb_sys(p, l) {
    if (!FOS) return -1;
    const req = JSON.parse(Buffer.from(u8().subarray(p, p + l)).toString("utf8"));
    let r = null, e = null;
    try { r = fos(req.op, req.args); } catch (err) { e = `${err.message} (os error ${err.errno !== undefined ? -err.errno : 5})`; }
    sysReply = Buffer.from(JSON.stringify({ r, e }));
    fosCalls++; fosBytes += sysReply.length + l;
    return sysReply.length;
  },
  fb_sys_read(dst) { u8().set(sysReply, dst); },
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
      // type the next scripted line only when something waits for input
      // with no timeout (the shell's prompt, a program reading the tty)
      const typing = p.until === Infinity;
      if (typing) feedScript();
      while (!keys.length && !interrupted && Date.now() < p.until) {
        await new Promise((r) => setTimeout(r, 5));
        if (typing) feedScript();
      }
    } else await new Promise((r) => setImmediate(r));
  }
}
main().catch((e) => {
  console.log(`\n[host] error: ${e.stack}`);
  process.exit(1);
});
