# flashbox: a Unix userland for Flash, without a kernel

funkernel runs the Linux kernel in Flash and emulates an aarch64 userland on
top of it. flashbox goes the other way: it keeps only the userland, compiled
straight to WebAssembly and then to AVM2 by wasm2flash, so there is no kernel
and no CPU emulator. It starts in about a second.

```
 shell (shell.rs) ─┐
 uutils coreutils ─┼─ Rust std / wasi-libc ── WASI calls ── vfs.rs (in-memory file system,
 grep, find, xargs ┘                                          tty, pipes) ── flash.fb_* imports
                                                                              │
                                              wasm2flash --host term: terminal, keys, fibers
```

- **One wasm program.** The shell and every utility are linked into one
  `wasm32-wasip1` binary. Programs are called in-process, each on its own
  *fiber* (an Asyncify stack switched by the host), so `exit()`, `--help` and
  panics end only that program.
- **WASI implemented inside the module.** `selfwasi` rewrites each
  `wasi_snapshot_preview1.X` import into a call to the module's own
  `__vfs_X` export, so std, wasi-libc and uutils all use `vfs.rs`. Only eight
  `flash.fb_*` imports are left for the host: terminal output, keys, the clock,
  waiting and fiber switching.
- **Programs:** 57 utilities from [uutils coreutils](https://github.com/uutils/coreutils)
  (ls, cat, sort, cp, mv, rm, date, seq, wc, head, tail, sha256sum, factor, ...)
  plus grep, find, xargs, whoami, hostname, clear, uptime and sh.
- **Shell:** pipes, redirections (`> >> < 2> 2>&1 &>`), `&& || ;`, quoting,
  `$VAR ${VAR:-x} $? $(cmd) $((math))`, globs, `if/elif/else`, `for`,
  `while/until`, `{ ...; }`, scripts with `$1...`, `read`, `cd`, `export`,
  history (Up/Down), Tab completion, Ctrl-C.

## Build and run

```sh
npm install                  # in the repository root: Binaryen's wasm-opt
rustup target add wasm32-wasip1
userland/build.sh            # -> userland/build/flashbox.swf (about 5 MB)
```

Open `build/flashbox.swf` in a Flash Player (tested with the Linux
`flashplayerdebugger` 32.0.0.465 projector). To try the wasm in Node with the
same host contract:

```sh
node userland/host.mjs userland/build/async.wasm                  # interactive
node userland/host.mjs userland/build/async.wasm --script 'ls -l\nseq 3 | tac\n'
```

## How the pieces fit

| Step | Tool | Output |
|---|---|---|
| 1 | `cargo build --target wasm32-wasip1` | `flashbox.wasm` (WASI program) |
| 2 | `selfwasi` | WASI imports bound to `__vfs_*`; `__get_sp`/`__set_sp` added |
| 3 | `wasm-opt --llvm-nontrapping-fptoint-lowering --asyncify` | `async.wasm` |
| 4 | `wasm2flash/tools/lower.sh` | `flashbox32.wasm` (no i64) |
| 5 | `wasm2flash --host term` | `flashbox.swf` |

The host contract (`flash.fb_*` and the fiber exports) is documented in
`wasm2flash/src/glue_term.rs`; `host.mjs` is the same host in JavaScript.

Two vendored crates carry small patches (see the comments marked
`flashbox:`):

- `vendor/uucore`: uucore caches the process's `argv[0]` once; with many
  utilities in one process the shell now sets it per program, and WASI files
  show Unix-style permissions in `ls -l`.
- `vendor/bytecount`: it used wasm SIMD unconditionally. With LTO, LLVM's wasm
  backend then turns SIMD on for the whole module, which AVM2 cannot run.

## Limits

- Files live in memory and are gone on reload.
- Programs run one at a time; a pipeline's stages run in turn, each buffering
  its output for the next (so `yes | head` works, but nothing streams).
- A program that computes for a long time without doing I/O still holds up
  the frame: fibers yield on I/O, not in the middle of computation.
- The terminal is a TextField: no cursor addressing, so no full-screen
  programs.
