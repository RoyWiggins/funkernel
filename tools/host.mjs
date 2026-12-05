// Runs the Asyncify'd unkernel in Node without JSPI: a fiber scheduler built
// on asyncify unwind/rewind. It is the reference for the Flash glue
// (wasm2flash src/glue_uk.rs) and a quick test of a build:
//   node tools/host.mjs build/kernel-async.wasm --script
//   node tools/host.mjs build/kernel32.wasm --lowered --script
// Boot files come from build/initrd and build/cmdline, signatures from
// build/sigs.json.
import fs from "node:fs";

const args = process.argv.slice(2);
const kernelPath = args[0];
const mib = Number(args[args.indexOf("--mib") + 1] || 96);
const RESERVE_PAGES = 128; // top of memory hidden from the kernel (prep step)
const BUF_SIZE = 64 * 1024; // asyncify buffer per task
const initrd = fs.readFileSync(new URL("../build/initrd", import.meta.url));
const cmdline = fs.readFileSync(new URL("../build/cmdline", import.meta.url), "utf8");

const pages = Math.ceil((mib * 1048576) / 65536) + RESERVE_PAGES;
const memory = new WebAssembly.Memory({ initial: pages, maximum: pages });
const dv = () => new DataView(memory.buffer);
const u8 = () => new Uint8Array(memory.buffer);
const t0 = performance.now();

// ---- asyncify buffers in the reserved region ----
const reserveBase = (pages - RESERVE_PAGES) * 65536;
const freeBufs = [];
for (let p = reserveBase + BUF_SIZE; p + BUF_SIZE <= pages * 65536; p += BUF_SIZE) freeBufs.push(p);
const scratchBuf = reserveBase; // for unwinding a dead task
function allocBuf() {
  const p = freeBufs.pop();
  if (p === undefined) throw new Error("out of asyncify buffers");
  return p;
}
function armBuf(p) {
  dv().setUint32(p, p + 8, true);
  dv().setUint32(p + 4, p + BUF_SIZE, true);
}

// ---- console ----
let stdinQueue = [];
let out = "";
const script = args.includes("--script") ? [[/ # $/, "uname -a; echo done-$((6*7))\n"], [/done-42/, "poweroff\n"]] : [];
function onOutput(s) {
  process.stdout.write(s);
  out += s;
  if (script.length && script[0][0].test(out)) {
    const [, text] = script.shift();
    out = "";
    stdinQueue.push(...Buffer.from(text));
  }
}

// ---- scheduler state ----
let ex;
let running; // {kind, a, b, buf}
let pending = null;
let resumeValue = 0n;
const parked = new Map(); // task ptr -> ctx
let sliceStart = 0;
const state = () => ex.asyncify_get_state(); // 0 normal, 1 unwinding, 2 rewinding

function unwindCurrent(p) {
  if (!running.buf) running.buf = allocBuf();
  armBuf(running.buf);
  pending = p;
  ex.asyncify_start_unwind(running.buf);
}

const ENODEV = 19;
const unkernel = {
  wasm_switch_to(prev, next, isNew, prevDead) {
    if (state() === 2) {
      ex.asyncify_stop_rewind();
      return resumeValue;
    }
    if (prevDead) {
      if (running.buf) freeBufs.push(running.buf);
      running.buf = null;
      armBufScratch();
      pending = { kind: "switch", prev, next, isNew };
      ex.asyncify_start_unwind(scratchBuf);
    } else {
      parked.set(prev, running);
      unwindCurrent({ kind: "switch", prev, next, isNew });
    }
    return 0n;
  },
  wasm_snapshot_point: () => -95,
  wasm_dump_stacktrace: () => {},
  wasm_driver_console_size: () => 0,
  wasm_driver_block_info: () => -ENODEV, wasm_driver_block_submit: () => -ENODEV, wasm_driver_block_reap: () => 0n,
  wasm_driver_net_init: () => -BigInt(ENODEV), wasm_driver_net_rx_len: () => 0n, wasm_driver_net_recv: () => 0n, wasm_driver_net_send: () => 0n,
  wasm_driver_fb_init: () => -BigInt(ENODEV), wasm_driver_fb_attach: () => 0, wasm_driver_fb_mode: () => 0,
  wasm_driver_input_init: () => -BigInt(ENODEV), wasm_driver_input_read: () => 0n, wasm_driver_input_state: () => {},
  wasm_driver_sound_init: () => -BigInt(ENODEV), wasm_driver_sound_event: () => {}, wasm_driver_sound_write: () => 0n,
  wasm_driver_sound_capture_event: () => {}, wasm_driver_sound_read: () => 0n,
  wasm_driver_camera_init: () => -BigInt(ENODEV), wasm_driver_camera_stream: () => {}, wasm_driver_camera_frame: () => 0n,
  wasm_driver_vsock_init: () => -ENODEV, wasm_driver_vsock_send: () => -ENODEV, wasm_driver_vsock_rx_len: () => 0,
  wasm_driver_vsock_recv: () => 0, wasm_driver_vsock_keep: () => 0,
  wasm_driver_shm_init: () => -ENODEV, wasm_driver_shm_request: () => 0, wasm_driver_shm_attach: () => {},
  wasm_driver_shm_detach: () => {}, wasm_driver_shm_reply: () => {},
  wasm_driver_virtio_init: () => 0, wasm_driver_virtio_features: () => 0n, wasm_driver_virtio_set_features: () => -ENODEV,
  wasm_driver_virtio_config: () => {}, wasm_driver_virtio_status: () => {}, wasm_driver_virtio_queue_max: () => 0,
  wasm_driver_virtio_queue_set: () => -ENODEV, wasm_driver_virtio_notify: () => {}, wasm_driver_virtio_interrupt: () => 0,
  wasm_driver_serial_init: () => -ENODEV, wasm_driver_serial_open: () => -ENODEV, wasm_driver_serial_close: () => {},
  wasm_driver_serial_config: () => {}, wasm_driver_serial_write: () => 0, wasm_driver_serial_read: () => 0,
  wasm_driver_serial_set_signals: () => {}, wasm_driver_serial_status: () => 0,
  wasm_driver_bt_init: () => -ENODEV, wasm_driver_bt_status: () => 0, wasm_driver_bt_info: () => -ENODEV,
  wasm_driver_bt_open: () => -ENODEV, wasm_driver_bt_close: () => {}, wasm_driver_bt_send: () => -ENODEV,
  wasm_driver_bt_rx_len: () => 0, wasm_driver_bt_recv: () => 0,
  wasm_driver_usb_init: () => -ENODEV, wasm_driver_usb_port: () => 0, wasm_driver_usb_port_op: () => -ENODEV,
  wasm_driver_usb_changed: () => 0, wasm_driver_usb_submit: () => -ENODEV, wasm_driver_usb_cancel: () => {},
  wasm_driver_usb_reap: () => 0,
  kw_host_jit_caps: () => 0, kw_host_jit_compile: () => -1, kw_host_jit_free: () => {},
};
function armBufScratch() {
  dv().setUint32(scratchBuf, scratchBuf + 8, true);
  dv().setUint32(scratchBuf + 4, scratchBuf + BUF_SIZE, true);
}

// ---- WASI preview1 (just what the kernel uses) ----
const argv = ["vmlinux", cmdline.trim()];
const enc = new TextEncoder();
let initrdPos = 0;
const nowNs = () => BigInt(Math.round((performance.now() - t0) * 1e6)) + 1_700_000_000_000_000_000n;
const wasi = {
  args_sizes_get(argcP, sizeP) {
    dv().setUint32(argcP, argv.length, true);
    dv().setUint32(sizeP, argv.reduce((n, a) => n + enc.encode(a).length + 1, 0), true);
    return 0;
  },
  args_get(argvP, bufP) {
    let p = bufP;
    argv.forEach((a, i) => {
      dv().setUint32(argvP + 4 * i, p, true);
      const b = enc.encode(a);
      u8().set(b, p);
      u8()[p + b.length] = 0;
      p += b.length + 1;
    });
    return 0;
  },
  fd_prestat_get(fd, buf) {
    if (fd !== 3) return 8;
    dv().setUint8(buf, 0);
    dv().setUint32(buf + 4, 1, true);
    return 0;
  },
  path_open(dirfd, dirflags, path, len, oflags, rb, ri, fdflags, outFd) {
    const name = new TextDecoder().decode(u8().subarray(path, path + len));
    if (dirfd !== 3 || name !== "initrd") return 44;
    dv().setUint32(outFd, 4, true);
    initrdPos = 0;
    return 0;
  },
  fd_filestat_get(fd, buf) {
    if (fd !== 4) return 8;
    u8().fill(0, buf, buf + 64);
    dv().setUint8(buf + 16, 4);
    dv().setBigUint64(buf + 32, BigInt(initrd.length), true);
    return 0;
  },
  fd_close: () => 0,
  fd_read(fd, iovs, n, nreadP) {
    let total = 0;
    for (let i = 0; i < n; i++) {
      const p = dv().getUint32(iovs + 8 * i, true), l = dv().getUint32(iovs + 8 * i + 4, true);
      if (fd === 4) {
        const chunk = initrd.subarray(initrdPos, initrdPos + l);
        u8().set(chunk, p);
        initrdPos += chunk.length;
        total += chunk.length;
      } else if (fd === 0) {
        const k = Math.min(l, stdinQueue.length);
        u8().set(stdinQueue.splice(0, k), p);
        total += k;
        if (!k && !total) { dv().setUint32(nreadP, 0, true); return 6; } // EAGAIN
      } else return 8;
    }
    dv().setUint32(nreadP, total, true);
    return 0;
  },
  fd_write(fd, iovs, n, nwP) {
    let total = 0, s = "";
    for (let i = 0; i < n; i++) {
      const p = dv().getUint32(iovs + 8 * i, true), l = dv().getUint32(iovs + 8 * i + 4, true);
      s += Buffer.from(u8().subarray(p, p + l)).toString("latin1");
      total += l;
    }
    onOutput(s);
    dv().setUint32(nwP, total, true);
    return 0;
  },
  poll_oneoff(inP, outP, nsubs, neventsP) {
    if (state() === 2) {
      ex.asyncify_stop_rewind();
      return finishPoll(inP, outP, nsubs, neventsP, true);
    }
    // Ready now? (stdin data, or a zero timeout)
    let minTimeout = Infinity, wantsStdin = false;
    for (let i = 0; i < nsubs; i++) {
      const s = inP + 48 * i, tag = dv().getUint8(s + 8);
      if (tag === 0) minTimeout = Math.min(minTimeout, Number(dv().getBigUint64(s + 24, true)) / 1e6);
      else if (tag === 1 && dv().getUint32(s + 16, true) === 0) wantsStdin = true;
    }
    if ((wantsStdin && stdinQueue.length) || minTimeout <= 0) return finishPoll(inP, outP, nsubs, neventsP, minTimeout <= 0);
    unwindCurrent({ kind: "idle", ms: minTimeout });
    return 0;
  },
  sched_yield() {
    if (state() === 2) {
      ex.asyncify_stop_rewind();
      return 0;
    }
    if (performance.now() - sliceStart > 20) unwindCurrent({ kind: "idle", ms: 0 });
    return 0;
  },
  clock_time_get(id, prec, outP) {
    // Also a yield point (it is in the Asyncify import list): the kernel
    // reads the clock often, even before its scheduler runs.
    if (state() === 2) ex.asyncify_stop_rewind();
    else if (performance.now() - sliceStart > 20) {
      unwindCurrent({ kind: "idle", ms: 0 });
      return 0;
    }
    dv().setBigUint64(outP, nowNs(), true);
    return 0;
  },
  random_get(p, l) {
    for (let i = 0; i < l; i++) u8()[p + i] = (Math.random() * 256) | 0;
    return 0;
  },
  proc_exit(code) {
    console.log(`\n[host] proc_exit(${code}) after ${((performance.now() - t0) / 1000).toFixed(2)} s`);
    process.exit(0);
  },
};
function finishPoll(inP, outP, nsubs, neventsP, clockFired) {
  let n = 0;
  for (let i = 0; i < nsubs; i++) {
    const s = inP + 48 * i, tag = dv().getUint8(s + 8);
    const fire = tag === 0 ? clockFired || true : stdinQueue.length > 0;
    if (!fire) continue;
    const e = outP + 32 * n++;
    u8().fill(0, e, e + 32);
    dv().setBigUint64(e, dv().getBigUint64(s, true), true);
    dv().setUint8(e + 10, tag);
    if (tag === 1) dv().setBigUint64(e + 16, BigInt(stdinQueue.length), true);
  }
  dv().setUint32(neventsP, n, true);
  return 0;
}

const module = new WebAssembly.Module(fs.readFileSync(kernelPath));
const lowered = args.includes("--lowered");
let tempRet = 0;
const sigs = JSON.parse(fs.readFileSync(new URL("../build/sigs.json", import.meta.url)));
const scratch = new DataView(new ArrayBuffer(8));
// i64-lowered module: i64 params arrive as (lo, hi), i64 results return lo
// and leave hi for getTempRet0.
function legalize(modName, obj) {
  const outObj = {};
  for (const [name, fn] of Object.entries(obj)) {
    const sig = sigs[modName + "." + name];
    if (!sig) { outObj[name] = fn; continue; }
    outObj[name] = (...raw) => {
      const a = []; let k = 0;
      for (const t of sig.p) {
        if (t === "i64") { a.push(BigInt.asIntN(64, (BigInt(raw[k + 1] >>> 0) << 32n) | BigInt(raw[k] >>> 0))); k += 2; }
        else a.push(raw[k++]);
      }
      let r = fn(...a);
      if (sig.r === "i64") { r = BigInt.asIntN(64, BigInt(r ?? 0)); tempRet = Number(BigInt.asIntN(32, r >> 32n)); return Number(BigInt.asIntN(32, r)); }
      return r;
    };
  }
  return outObj;
}
const wasiP = new Proxy(wasi, { get: (t, k) => t[k] ?? (() => { console.log("[host] missing wasi", k); return 52; }) });
const imports = lowered ? {
  env: { memory, setTempRet0: (v) => { tempRet = v; }, getTempRet0: () => tempRet,
    wasm2js_scratch_load_i32: (i) => scratch.getInt32(i * 4, true), wasm2js_scratch_store_i32: (i, v) => scratch.setInt32(i * 4, v, true),
    wasm2js_scratch_load_f64: () => scratch.getFloat64(0, true), wasm2js_scratch_store_f64: (v) => scratch.setFloat64(0, v, true),
    wasm2js_scratch_load_f32: () => scratch.getFloat32(0, true), wasm2js_scratch_store_f32: (v) => scratch.setFloat32(0, v, true) },
  unkernel: legalize("unkernel", unkernel),
  wasi_snapshot_preview1: legalize("wasi_snapshot_preview1", Object.fromEntries(Object.keys(sigs).filter(k => k.startsWith("wasi_")).map(k => k.split(".")[1]).map(n => [n, wasiP[n]]))),
} : { env: { memory }, unkernel, wasi_snapshot_preview1: new Proxy(wasi, { get: (t, k) => t[k] ?? (() => { console.log("[host] missing wasi", k); return 52; }) }) };
for (const imp of WebAssembly.Module.imports(module)) {
  if (imp.kind === "function" && !(imports[imp.module] && imp.name in imports[imp.module]) && imp.module !== "wasi_snapshot_preview1")
    console.log("[host] missing import", imp.module, imp.name);
}
const inst = new WebAssembly.Instance(module, imports);
ex = inst.exports;
console.log(`[host] instantiated in ${(performance.now() - t0).toFixed(0)} ms, ${mib} MiB + ${RESERVE_PAGES} reserved pages`);

// ---- the driver ----
function enter(ctx, rewind) {
  running = ctx;
  pending = null;
  if (rewind) ex.asyncify_start_rewind(ctx.buf);
  if (ctx.kind === "start") ex._start();
  else if (lowered) ex.ret_from_fork(Number(BigInt.asIntN(32, ctx.a)), Number(BigInt.asIntN(32, ctx.a >> 32n)), Number(BigInt.asIntN(32, ctx.b)), Number(BigInt.asIntN(32, ctx.b >> 32n)));
  else ex.ret_from_fork(ctx.a, ctx.b);
  if (state() !== 1) throw new Error(`${ctx.kind} returned`);
  ex.asyncify_stop_unwind();
  return pending;
}

let next = { ctx: { kind: "start", buf: null }, rewind: false };
let switches = 0;
async function main() {
  for (;;) {
    sliceStart = performance.now();
    const p = enter(next.ctx, next.rewind);
    if (p.kind === "switch") {
      switches++;
      resumeValue = p.prev;
      if (p.isNew) {
        const old = parked.get(p.next);
        if (old) { parked.delete(p.next); if (old.buf) freeBufs.push(old.buf); }
        next = { ctx: { kind: "rff", a: p.prev, b: p.next, buf: null }, rewind: false };
      } else {
        const c = parked.get(p.next);
        if (!c) throw new Error(`switch to unknown task 0x${p.next.toString(16)}`);
        parked.delete(p.next);
        next = { ctx: c, rewind: true };
      }
    } else {
      // idle or yield: give the event loop a turn, then resume the same task
      const wait = Math.min(p.ms, 20);
      await new Promise((r) => setTimeout(r, Math.max(0, wait)));
      next = { ctx: running, rewind: true };
    }
  }
}
main().catch((e) => { console.log(`\n[host] error after ${switches} switches: ${e.stack}`); process.exit(1); });
