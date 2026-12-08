# funkernel + Flash OS: one Flash movie

A small distro: funkernel's Linux kernel (unkernel, compiled to Flash) with
[Flash OS](https://github.com/RoyWiggins/flash_os)'s desktop as its screen, all running
in one Flash player. The desktop and its Flash apps run natively in the player, beside
the kernel. Linux answers their system calls.

```
ruffle --filesystem-access-mode allow distro/out/flashos-machine.swf
```

## What's in the movie

```
flashos-machine.swf (flash_os src/FlashMachine.as)
 ├─ funkernel.swf           Linux 7.3 + busybox initramfs + fosd, a slice per frame
 │    └─ /dev/ttyACM0  ◀── serial port served by the machine (JSON lines) ──▶ fos calls
 └─ flashos-desktop.swf     Flash OS's desktop, no Sway: built-in windows, start menu
      ├─ Flash Terminal     flashbox.swf: shell + 64 utilities in Flash; files and
      │                     programs are the guest's (busybox over a pty)
      ├─ Files              the guest's file tree
      ├─ Flash Web Server   AS3 HTTP server listening on the guest's 127.0.0.1:8080
      ├─ Flash Web Browser  tinybrowser.swf; http://localhost/ is the guest's
      ├─ Flash Store        Flash games from Flashpoint, installed onto the desktop
      ├─ SWF windows        any .swf on the desktop or run in Linux; each one a process
      └─ Linux Display      the guest's /dev/fb0 (640x480), with the window's mouse
                            and keys as its /dev/input tablet and keyboard
```

- **fosd** (`fosd/`, a static aarch64 binary in the initramfs, started by `inittab`)
  answers Flash OS's `fos.*` system calls: files, `exec`, ptys, sockets, TCP. They are
  the same calls Flash OS's patched Ruffle answers on a Linux host, so flash_os's apps
  and flashbox run unchanged. Ptys and sockets push their output as it arrives.
- **The serial port** is unkernel's own `kwserial` driver. wasm2flash's kernel host
  hands the `wasm_driver_serial_*` imports to a parent movie's `uk_bridge`. The machine
  answers them and raises IRQ 12 in the kernel's `wasm_host_irqs` word.
- **A system call** from the desktop sends one JSON line, then runs the kernel
  (`uk_frame`) until fosd's reply comes back: about 80 ms in Ruffle.
- **The Linux console** (hvc0, a root shell) is on Ctrl+Alt+C, and in
  Applications ▸ Linux Console.
- **The display** is unkernel's `kwfb` and `kwinput` drivers, served the same way. The
  machine copies the framebuffer into a BitmapData each frame while a Linux Display
  window is open, and queues the window's input as Linux input events (IRQ 5).
  `fbdemo` (`fbdemo/`, in the initramfs) is a small paint program for it: run it in the
  Flash Terminal, then open Applications ▸ Linux Display.

- **The desktop** is `/root/Desktop`, seeded on first boot from
  `/usr/share/flashos/desktop` (EZPlatformer, MIT, by Adam Saltsman; a link to the
  wallpapers) by `/etc/flashos/rc`.
- **Flash movies as processes.** `/etc/flashos/rc` registers the `FWS`, `CWS` and `ZWS`
  magic with binfmt_misc, so `./game.swf` runs `flashrun` (`flashrun/`). flashrun tells
  fosd over `/run/flashos.sock`, fosd tells the desktop (`swfOpen`), and the movie opens
  in a window. flashrun stays running, named after the movie, until the window closes;
  killing it closes the window (`procGone`). A movie opened from the desktop gets a
  flashrun too (`procSpawn`, `flashrun --attach`).
- **Wallpapers**: Flash OS's wallpaper movies are in `/usr/share/flashos/wallpapers`.

## On the web

`docs/flashos/` is the same movie with Ruffle's web player (GitHub Pages:
`/flashos/`). In Ruffle 0.8.0 in Chrome, the desktop is up about 45 s after the page
opens. The page passes `allowScriptAccess` so the machine can show its progress
(`flashosStatus`), and `?ruffle=URL` picks another Ruffle build.

The page's **Keyboard** button focuses a hidden text field, so a phone shows its
keyboard; what's typed goes to the focused window (`flashosType`). **Upload to desktop**
(or dropping files on the player) copies files into `/root/Desktop` (`flashosUpload`).
On a small screen the desktop takes the screen's shape: the player is laid out larger
(about 640 pixels on the short side) and scaled down with CSS.

## Building

```
./build.sh                         # once, in the repository root: the kernel (~15 min)
FLASH_OS=../flash_os distro/build.sh
```

Needs Rust with the `aarch64-unknown-linux-musl` target (linked with rust-lld), cpio, and
a built flash_os checkout with `dist/tinybrowser.swf` from tinybrowser-as3.

## Speed (Ruffle desktop, 2-core cloud VM, software GL)

| | |
|---|---|
| Kernel to `Run /init` | ~7 s |
| Desktop up | ~30 s after start |
| One system call (stat, open, …) | 45–90 ms, ~80 ms on average |
| Flash Terminal: `ls /`, `uname -a` | a second or two |
| A page from the Flash Web Server | ~1.5 s per request |

## Limits

- There are no graphical Linux programs beyond `fbdemo`. The initramfs is busybox only,
  and there's no framebuffer console. X or Wayland apps would need a distro image on a
  virtual disk, and would run as interpreted aarch64.
- Files you add (uploads, Flash Store installs) are in the initramfs and are gone
  when the page reloads.
- The guest has no network. `localhost` works (the browser and server above). Other
  URLs in the browser go out over Flash's own network.
- fosd runs as aarch64 interpreted by the kernel (unkernel's JIT needs runtime wasm,
  which Flash doesn't have). Most of a call's time is kernel work, which is compiled.
