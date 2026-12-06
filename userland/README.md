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
  `__vfs_X` export, so std, wasi-libc and uutils all use `vfs.rs`. Only a
  few `flash.fb_*` imports are left for the host: terminal output, keys, the
  clock, waiting, fiber switching, and `fb_sys` for the host's system calls.
- **Programs:** 56 utilities from [uutils coreutils](https://github.com/uutils/coreutils)
  (ls, cat, sort, cp, mv, rm, date, seq, wc, head, tail, sha256sum, factor, ...)
  plus grep, find, xargs, whoami, hostname, clear, uptime and sh.
- **Shell:** pipes, redirections (`> >> < 2> 2>&1 &>`), `&& || ;`, quoting,
  `$VAR ${VAR:-x} $? $(cmd) $((math))`, globs, `if/elif/else`, `for`,
  `while/until`, `{ ...; }`, scripts with `$1...`, `read`, `cd`, `export`,
  history (Up/Down), Tab completion, Ctrl-C.

## On a real Linux: flashbox in Flash OS

In [Flash OS](https://github.com/RoyWiggins/flash_os)'s Ruffle
(`--fos-syscalls`), flashbox is plugged into the host's kernel instead of
its in-memory tree:

- **Files are the host's.** `vfs.rs` serves WASI from `fos.stat`, `list`,
  `read`, `write`, `mkdir`, `rename` and `remove` (`host.rs`). fos is
  1.1's descriptor calls (`open`, `pread`, `pwrite`, `ftruncate`,
  `lstat`, `symlink`, `readlink`, `utimes`...) make an open file a host file
  descriptor. With fos 1.0 (path-based, whole-file) an open file is read on
  first use and written back when its last fd closes, rewritten in place
  (truncate, then append) so its inode, mode and links survive.
  `/dev/null`, `/dev/tty`, `/dev/stdin` and the like stay flashbox's own.
- **Anything flashbox doesn't have runs on the host**, on a pty of its own
  (`fos.ptyOpen`): vim, git, python3, top... flashbox relays keys and output
  (Ctrl-C becomes SIGINT on the pty, window size changes follow) and routes
  a pipe or redirected file through a temporary host file. `host CMD`
  forces the host's version of a command flashbox also has; `uname` and
  `uptime` go to the host by default. Exported variables are passed on.
- **The environment** is the host's (`env -0` at startup), with `TERM`,
  `COLUMNS` and `LINES` from the terminal.
- **In Flash OS's Flash Terminal**, flashbox is the default shell: the
  terminal loads `flashbox.swf` as a child movie and gives it its screen
  (TermEmulator, a real xterm subset, so full-screen programs work), its keys
  and a `sys` bridge to the system calls (only the root movie holds the fos
  token). On an ANSI terminal the shell edits at the cursor (Left/Right,
  Home/End, Ctrl-A/E/K/U/W). See flash_os's `TerminalApp.as`.
- **Standalone**, `ruffle --fos-syscalls flashbox.swf` gets the token itself.

Without fos (Adobe's Flash Player, a web page) it falls back to the
in-memory tree described above.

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
node userland/host.mjs userland/build/async.wasm --fos            # host mode, with a stand-in
                                                                   # for fos 1.1 (--fos=1.0: 1.0)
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

- Without a host, files live in memory and are gone on reload.
- With fos 1.1 an open host file is a host file descriptor (`fos.open`,
  `pread`, `pwrite`...), so programs move only the bytes they ask for. With
  fos 1.0 (no offsets) a file is read and written whole (up to 64 MB), and
  symlinks, hard links and timestamps go through `fos.exec` (`ln`,
  `readlink`, `touch`).
- uutils `dd` needs threads, which WASI lacks, so flashbox has no `dd` (in
  Flash OS the host's runs).
- A host command's piped or redirected output arrives when it exits; only a
  terminal end streams.
- Programs run one at a time; a pipeline's stages run in turn, each buffering
  its output for the next (so `yes | head` works, but nothing streams).
- A program that computes for a long time without doing I/O still holds up
  the frame: fibers yield on I/O, not in the middle of computation.
- Standalone, the terminal is a TextField: no cursor addressing, so no
  full-screen programs (inside Flash OS's terminal they work).
