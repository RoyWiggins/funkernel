# funkernel

[unkernel](https://github.com/pithings/unkernel), a real Linux kernel
compiled to WebAssembly, converted to Flash and booting to a busybox shell in
[Ruffle](https://ruffle.rs).

**Demo:** https://roywiggins.github.io/funkernel/ (or open `docs/unkernel.swf`
in Ruffle desktop)

Built with [wasm2flash](https://github.com/RoyWiggins/wasm2flash).

## What happens

```
unkernel.wasm (npm) ─▶ reserve memory ─▶ Asyncify ─▶ lower i64 ─▶ wasm2flash ─▶ unkernel.swf
```

1. **Boot files.** The published kernel carries its initramfs (busybox) and
   command line as custom sections. `tools/extract.mjs` writes them out,
   and the SWF embeds them.
2. **Reserve memory** (`tools/reserve.mjs`). The kernel uses all the memory
   it can see, and it sizes RAM from one `memory.size`. That instruction is
   patched to report 8 MiB less. The hidden top 8 MiB holds the host's
   Asyncify buffers.
3. **Asyncify** (`tools/asyncify.mjs`). unkernel switches kernel tasks with
   JSPI (browser stack switching): `wasm_switch_to` suspends one task's wasm
   stack and resumes another. Flash can't do that. After Binaryen's Asyncify
   pass, the host can switch in software. It unwinds the current task's call
   stack into that task's buffer, then rewinds the next task's buffer, or
   starts `ret_from_fork` fresh for a new task. Idle (`poll_oneoff`),
   `sched_yield` and clock reads (`clock_time_get`, once a frame's time is
   up) unwind too, which hands control back to Flash between frames.
4. **Lower i64.** The kernel is 64-bit internally (64-bit `long`s on 32-bit
   wasm memory). AVM2 has no 64-bit integers, so every i64 operation becomes
   several i32 ones.
5. **wasm2flash** compiles the result to AVM2 with its `unkernel` host: the
   fiber scheduler, WASI for the console, command line and initrd, "no
   device" stubs for every driver, and a terminal (console output with ANSI
   codes stripped, keyboard to stdin).

`tools/host.mjs` is the same scheduler in JavaScript, and a quick way to
check a build in Node:

```
node tools/host.mjs build/kernel-async.wasm --script          # after step 3
node tools/host.mjs build/kernel32.wasm --lowered --script     # after step 4
```

Both boot to the shell, run `uname -a`, and power off in about 3 s under V8.

## A distro: Linux with Flash OS as its desktop

`distro/` builds one Flash movie holding this kernel, an initramfs with `fosd` (Flash OS's
system calls, served from inside Linux), and [Flash OS](https://github.com/RoyWiggins/flash_os)'s
desktop, which runs beside the kernel in the same player. Its terminal runs flashbox from
`userland/`. See [distro/README.md](distro/README.md).

## Speed

In native Ruffle desktop on a 2-core cloud VM, with software GL:

| Milestone | Wall clock |
|---|---|
| First kernel message | ~1 s |
| Kernel reaches `Run /init` | ~8 s (7 s of kernel time) |
| Busybox shell prompt | ~30 s |
| A command like `uname -m` or `ls /` | 0.3–2 s |

No Ruffle flags are needed. The kernel yields back to Flash every 60 ms of
work (at its clock reads, task switches and idle waits), so the terminal
updates live and the player stays responsive.

Most of the speed comes from one wasm2flash fix. Ruffle optimizes each method
the first time it runs, and its dead-store pass took minutes on the kernel's
largest methods. Before that fix, the prompt took 3 min 15 s.

## Adobe Flash Player

`unkernel.swf` also runs in Adobe Flash Player 32 (tested with the
standalone debug projector). It's faster there: the shell prompt appears
after about 8 s, and commands answer in about 0.3 s.

## Building

```
git clone --recursive https://github.com/RoyWiggins/funkernel
cd funkernel
./build.sh          # about 15 minutes; RAM_MIB=128 ./build.sh for more guest RAM
```

You need Node.js 22+ and Rust. The script installs Binaryen and the pinned
`unkernel` package from npm.

## Limitations

- No disk, network, display or sound: only the base busybox system from the
  initramfs.
- No JIT. unkernel can compile hot aarch64 code to wasm at run time, but
  this host reports no JIT, so user programs are interpreted.
- Single CPU.
- Slow. User programs are aarch64 emulated by the kernel, which is itself
  interpreted by Ruffle, with 64-bit math emulated on top of that.

## License

The scripts in this repository are MIT. `docs/unkernel.swf` contains the
Linux kernel and busybox, both GPL-2.0, from
[unkernel](https://github.com/pithings/unkernel) (npm `unkernel`
0.3.0-261202-b033dc7). Their source, including unkernel's kernel patches, is
in that repository.
