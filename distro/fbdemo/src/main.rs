//! fbdemo: a little paint program for Linux's framebuffer (/dev/fb0) and input devices
//! (/dev/input/event*: a tablet and a keyboard). On funkernel the Flash machine shows the
//! framebuffer in Flash OS's Linux Display window and sends that window's mouse and keys.
//!
//! It draws only what changes: it runs as aarch64 interpreted inside the kernel.
//! Keys: 1-6 pick a colour, c clears, q quits. Draw with the mouse.

mod font;

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

const PALETTE: [u32; 6] = [0xFF8A1E, 0xFFD23F, 0x4ADE80, 0x38BDF8, 0xC084FC, 0xF5F5F5];
const BG: u32 = 0x1A1426;
const BAR: u32 = 0x2D2340;
const BAR_H: i32 = 34;

struct Fb {
    mem: *mut u32,
    w: i32,
    h: i32,
    stride: i32, // in pixels
}

impl Fb {
    fn open() -> std::io::Result<(Fb, File)> {
        let f = OpenOptions::new().read(true).write(true).open("/dev/fb0")?;
        let mut v = [0u32; 40]; // fb_var_screeninfo (160 bytes)
        let mut fi = [0u8; 80]; // fb_fix_screeninfo
        unsafe {
            if libc::ioctl(f.as_raw_fd(), 0x4600, v.as_mut_ptr()) != 0 { return Err(std::io::Error::last_os_error()); }
            if libc::ioctl(f.as_raw_fd(), 0x4602, fi.as_mut_ptr()) != 0 { return Err(std::io::Error::last_os_error()); }
        }
        let (w, h, bpp) = (v[0] as i32, v[1] as i32, v[6]);
        let line = u32::from_ne_bytes([fi[48], fi[49], fi[50], fi[51]]) as i32;
        let len = u32::from_ne_bytes([fi[24], fi[25], fi[26], fi[27]]) as usize;
        if bpp != 32 {
            return Err(std::io::Error::new(std::io::ErrorKind::Other, format!("{bpp} bits per pixel")));
        }
        let len = len.max((line * h) as usize);
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, f.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { return Err(std::io::Error::last_os_error()); }
        eprintln!("fbdemo: /dev/fb0 {w}x{h}, {line} bytes a line");
        Ok((Fb { mem: p as *mut u32, w, h, stride: line / 4 }, f))
    }

    fn rect(&self, x: i32, y: i32, w: i32, h: i32, c: u32) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.w), (y + h).min(self.h));
        for yy in y0..y1 {
            let row = unsafe { std::slice::from_raw_parts_mut(self.mem.add((yy * self.stride + x0) as usize), (x1 - x0).max(0) as usize) };
            row.fill(c);
        }
    }

    fn text(&self, x: i32, y: i32, s: &str, c: u32) {
        let mut cx = x;
        for ch in s.bytes() {
            if (32..127).contains(&ch) {
                let g = &font::GLYPHS[(ch - 32) as usize];
                for (gy, bits) in g.iter().enumerate() {
                    for gx in 0..font::W {
                        if bits & (1 << gx) != 0 {
                            self.rect(cx + gx, y + gy as i32, 1, 1, c);
                        }
                    }
                }
            }
            cx += font::W;
        }
    }

    /// A round brush stroke from (x0, y0) to (x1, y1).
    fn line(&self, x0: i32, y0: i32, x1: i32, y1: i32, r: i32, c: u32) {
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        let step = (r / 2).max(1);
        let mut i = 0;
        while i <= steps {
            let x = x0 + (x1 - x0) * i / steps;
            let y = y0 + (y1 - y0) * i / steps;
            for dy in -r..=r {
                let dx = ((r * r - dy * dy) as f32).sqrt() as i32;
                if y + dy >= BAR_H { self.rect(x - dx, y + dy, dx * 2 + 1, 1, c); }
            }
            i += step;
        }
    }
}

/// The first /dev/input/event* whose name contains `want`.
fn input(want: &str) -> Option<File> {
    for n in 0..16 {
        let path = format!("/dev/input/event{n}");
        let Ok(f) = OpenOptions::new().read(true).custom_nonblock().open(&path) else { continue };
        let mut name = [0u8; 64];
        // EVIOCGNAME(64)
        let req = (2u64 << 30) | (64u64 << 16) | ((b'E' as u64) << 8) | 0x06;
        let k = unsafe { libc::ioctl(f.as_raw_fd(), req as _, name.as_mut_ptr()) };
        let name = String::from_utf8_lossy(&name[..k.max(0) as usize]).trim_end_matches('\0').to_string();
        if name.contains(want) {
            eprintln!("fbdemo: {want}: {path} ({name})");
            return Some(f);
        }
    }
    eprintln!("fbdemo: no {want} in /dev/input");
    None
}

trait NonBlock { fn custom_nonblock(&mut self) -> &mut Self; }
impl NonBlock for OpenOptions {
    fn custom_nonblock(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.custom_flags(libc::O_NONBLOCK)
    }
}

/// struct input_event on 64-bit: timeval (16), type u16, code u16, value i32.
fn events(f: &mut Option<File>) -> Vec<(u16, u16, i32)> {
    let mut out = Vec::new();
    let Some(f) = f else { return out };
    let mut buf = [0u8; 24 * 64];
    while let Ok(k) = f.read(&mut buf) {
        if k == 0 { break; }
        for e in buf[..k].chunks_exact(24) {
            out.push((u16::from_ne_bytes([e[16], e[17]]), u16::from_ne_bytes([e[18], e[19]]), i32::from_ne_bytes([e[20], e[21], e[22], e[23]])));
        }
        if k < buf.len() { break; }
    }
    out
}

fn main() {
    let (fb, _file) = match Fb::open() {
        Ok(v) => v,
        Err(e) => { eprintln!("fbdemo: /dev/fb0: {e}"); std::process::exit(1); }
    };
    let mut tablet = input("tablet");
    let mut keys = input("keyboard");

    let swatch = |i: usize| (fb.w - (PALETTE.len() as i32 - i as i32) * 30 - 70, 6);
    let draw_bar = |colour: usize| {
        fb.rect(0, 0, fb.w, BAR_H, BAR);
        fb.text(10, 6, "fbdemo on funkernel", 0xFFFFFF);
        fb.text(10, 18, "draw with the mouse  1-6 colour  c clear  q quit", 0xA898C8);
        for (i, &c) in PALETTE.iter().enumerate() {
            let (x, y) = swatch(i);
            if i == colour { fb.rect(x - 2, y - 2, 26, 26, 0xFFFFFF); }
            fb.rect(x, y, 22, 22, c);
        }
        let (x, _) = swatch(PALETTE.len());
        fb.rect(x + 4, 6, 50, 22, 0x4A3D66);
        fb.text(x + 13, 12, "clear", 0xFFFFFF);
    };
    let clear = || fb.rect(0, BAR_H, fb.w, fb.h - BAR_H, BG);

    clear();
    let mut colour = 0usize;
    draw_bar(colour);

    let (mut px, mut py, mut down, mut last) = (0i32, 0i32, false, None::<(i32, i32)>);
    // a dot that goes round the corner: it is moving, so this is live
    let (mut bx, mut by, mut vx, mut vy) = (fb.w - 40, fb.h - 40, 3i32, 2i32);
    let mut tick = Instant::now();
    loop {
        for (t, c, v) in events(&mut tablet) {
            match (t, c) {
                (3, 0) => px = v * fb.w / 32768,
                (3, 1) => py = v * fb.h / 32768,
                (1, 0x110) => {
                    down = v != 0;
                    if down && py < BAR_H {
                        for i in 0..PALETTE.len() {
                            let (x, y) = swatch(i);
                            if px >= x && px < x + 22 && py >= y && py < y + 22 { colour = i; draw_bar(colour); }
                        }
                        let (x, _) = swatch(PALETTE.len());
                        if px >= x + 4 && px < x + 54 { clear(); }
                    }
                    if !down { last = None; }
                }
                (0, 0) => {
                    // SYN: one pointer update
                    if down && py >= BAR_H {
                        let (lx, ly) = last.unwrap_or((px, py));
                        fb.line(lx, ly, px, py, 4, PALETTE[colour]);
                        last = Some((px, py));
                    }
                }
                _ => {}
            }
        }
        for (t, c, v) in events(&mut keys) {
            if t != 1 || v != 1 { continue; }
            match c {
                2..=7 => { colour = (c - 2) as usize; draw_bar(colour); }
                46 => clear(),        // c
                16 => return,         // q
                _ => {}
            }
        }
        if tick.elapsed() >= Duration::from_millis(80) {
            tick = Instant::now();
            fb.rect(bx, by, 10, 10, BG);
            bx += vx; by += vy;
            if bx < fb.w - 120 || bx > fb.w - 14 { vx = -vx; bx += vx * 2; }
            if by < fb.h - 90 || by > fb.h - 14 { vy = -vy; by += vy * 2; }
            fb.rect(bx, by, 10, 10, PALETTE[colour]);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}
