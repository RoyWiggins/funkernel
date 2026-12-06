//! An in-memory filesystem that implements WASI preview1 inside the module.
//!
//! `selfwasi` (the link step) rewrites every `wasi_snapshot_preview1.X`
//! import into a call to the export `__vfs_X` defined here, so Rust std,
//! wasi-libc and the uutils programs all talk to this file system. The only
//! imports left are the few `flash.fb_*` functions the Flash host provides:
//! terminal output, keys, the clock and fiber switching.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

// ---- host imports ----
#[link(wasm_import_module = "flash")]
extern "C" {
    fn fb_write(ptr: *const u8, len: usize);
    /// Next key byte, or -1 when none is queued.
    fn fb_read_key() -> i32;
    /// Suspends this fiber until a key arrives or `ms` pass (ms < 0: no timeout).
    fn fb_wait(ms: f64);
    /// Suspends this fiber until the next frame, if this frame's time is up.
    fn fb_yield();
    /// Runs job `id` on a new fiber (calls the export `fiber_entry(id)`) and
    /// returns its exit code.
    fn fb_spawn(id: i32) -> i32;
    /// Ends the current fiber; its parent's `fb_spawn` returns `code`.
    fn fb_exit_fiber(code: i32);
    /// Milliseconds since the epoch.
    fn fb_now() -> f64;
    /// 1 if Ctrl-C was pressed since the last call.
    fn fb_interrupted() -> i32;
}

/// Raw bytes to the terminal.
pub fn host_write(b: &[u8]) {
    if !b.is_empty() {
        unsafe { fb_write(b.as_ptr(), b.len()) }
    }
}

/// Program output to the terminal: on an ANSI terminal, LF becomes CR LF
/// (what a pty's onlcr does).
pub fn term_write(b: &[u8]) {
    if st().ansi && b.contains(&b'\n') {
        let mut v = Vec::with_capacity(b.len() + 16);
        for &c in b {
            if c == b'\n' {
                v.push(b'\r');
            }
            v.push(c);
        }
        host_write(&v);
    } else {
        host_write(b);
    }
}

/// Erases the character before the cursor.
pub fn term_erase() {
    host_write(if st().ansi { b"\x08 \x08" } else { b"\x08" });
}
pub fn now_ms() -> f64 {
    unsafe { fb_now() }
}
pub fn spawn(id: i32) -> i32 {
    unsafe { fb_spawn(id) }
}
pub fn yield_now() {
    unsafe { fb_yield() }
}
pub fn wait(ms: f64) {
    unsafe { fb_wait(ms) }
}
fn now_ns() -> u64 {
    (now_ms() * 1e6) as u64
}

// ---- errno ----
pub const ESUCCESS: i32 = 0;
pub const EIO: i32 = 29;
pub const EBADF: i32 = 8;
pub const EEXIST: i32 = 20;
pub const EINVAL: i32 = 28;
pub const EISDIR: i32 = 31;
pub const ELOOP: i32 = 32;
pub const ENOENT: i32 = 44;
pub const ENOSYS: i32 = 52;
pub const ENOTDIR: i32 = 54;
pub const ENOTEMPTY: i32 = 55;
pub const EPERM: i32 = 63;
pub const EPIPE: i32 = 64;
pub const ESPIPE: i32 = 70;

const FT_CHAR: u8 = 2;
const FT_DIR: u8 = 3;
const FT_FILE: u8 = 4;
const FT_LINK: u8 = 7;

const RIGHT_FD_READ: u64 = 1 << 1;
const RIGHT_FD_SEEK: u64 = 1 << 2;
const RIGHT_FD_TELL: u64 = 1 << 5;
const RIGHT_FD_WRITE: u64 = 1 << 6;
const RIGHTS_ALL: u64 = 0x1FFF_FFFF;

// ---- the tree ----
#[derive(Clone, Copy, PartialEq)]
pub enum Dev {
    Null,
    Zero,
    Random,
    Tty,
}

pub enum Node {
    File(Vec<u8>),
    Dir(BTreeMap<String, u32>),
    Link(String),
    Dev(Dev),
}

pub struct Inode {
    pub node: Node,
    pub parent: u32,
    pub nlink: u64,
    pub atim: u64,
    pub mtim: u64,
    pub ctim: u64,
}

impl Inode {
    fn ft(&self) -> u8 {
        match self.node {
            Node::File(_) => FT_FILE,
            Node::Dir(_) => FT_DIR,
            Node::Link(_) => FT_LINK,
            Node::Dev(_) => FT_CHAR,
        }
    }
    fn size(&self) -> u64 {
        match &self.node {
            Node::File(d) => d.len() as u64,
            Node::Dir(_) => 4096,
            Node::Link(t) => t.len() as u64,
            Node::Dev(_) => 0,
        }
    }
}

pub struct Pipe {
    pub buf: VecDeque<u8>,
}
pub type PipeRef = Rc<RefCell<Pipe>>;

pub fn new_pipe() -> PipeRef {
    Rc::new(RefCell::new(Pipe { buf: VecDeque::new() }))
}

#[derive(Clone)]
pub enum Fd {
    Tty,
    PipeR(PipeRef),
    PipeW(PipeRef),
    File { ino: u32, pos: u64, append: bool, read: bool, write: bool },
    Dir { ino: u32, preopen: bool },
    /// A host file (host mode); dups share it, the last one writes it back.
    HFile(Rc<RefCell<crate::host::HFile>>),
    /// A host directory (host mode).
    HDir { path: String, preopen: bool },
}

/// Where a path-based call starts.
enum Base {
    /// In memory: resolve this path from this directory.
    Mem(u32, String),
    Host(String),
}

/// /dev/stdin, /dev/stdout, /dev/stderr (from the root): their fd.
fn std_stream(dir: u32, p: &str) -> Option<i32> {
    if dir != ROOT {
        return None;
    }
    match p.trim_start_matches('/') {
        "dev/stdin" | "dev/fd/0" => Some(0),
        "dev/stdout" | "dev/fd/1" => Some(1),
        "dev/stderr" | "dev/fd/2" => Some(2),
        _ => None,
    }
}

/// Host paths flashbox serves itself, even in host mode.
fn special(abs: &str) -> bool {
    // (/dev/fd on the host would be the player's own fds)
    matches!(abs, "/dev/null" | "/dev/zero" | "/dev/urandom" | "/dev/random" | "/dev/tty" | "/dev/stdin" | "/dev/stdout" | "/dev/stderr")
        || abs == "/dev/fd"
        || abs.starts_with("/dev/fd/")
}

pub struct State {
    pub inodes: Vec<Option<Inode>>,
    pub fds: Vec<Option<Fd>>,
    pub env: Vec<String>,
    /// Ctrl-C seen: the running program's reads hit EOF and its writes fail.
    pub intr: bool,
    /// Completed tty input lines not yet read.
    tty_ready: VecDeque<u8>,
    rng: u64,
    /// Files are the host's (through fos), not the in-memory tree.
    pub host: bool,
    /// The terminal understands ANSI escapes (and wants CR LF).
    pub ansi: bool,
}

pub const ROOT: u32 = 1;
static mut STATE: Option<State> = None;

#[allow(static_mut_refs)]
pub fn st() -> &'static mut State {
    unsafe {
        if STATE.is_none() {
            STATE = Some(State::new());
        }
        STATE.as_mut().unwrap()
    }
}

impl State {
    fn new() -> State {
        let t = now_ns();
        let root = Inode { node: Node::Dir(BTreeMap::new()), parent: ROOT, nlink: 2, atim: t, mtim: t, ctim: t };
        let host = crate::host::available();
        let (_, _, ansi) = crate::host::term_info();
        let mut s = State {
            inodes: vec![None, Some(root)],
            fds: vec![
                Some(Fd::Tty),
                Some(Fd::Tty),
                Some(Fd::Tty),
                Some(if host { Fd::HDir { path: "/".into(), preopen: true } } else { Fd::Dir { ino: ROOT, preopen: true } }),
            ],
            env: vec![],
            intr: false,
            tty_ready: VecDeque::new(),
            rng: t | 1,
            host,
            ansi,
        };
        crate::seed::populate(&mut s);
        s
    }

    pub fn ino(&self, i: u32) -> &Inode {
        self.inodes[i as usize].as_ref().unwrap()
    }
    pub fn ino_mut(&mut self, i: u32) -> &mut Inode {
        self.inodes[i as usize].as_mut().unwrap()
    }
    fn alloc(&mut self, node: Node, parent: u32) -> u32 {
        let t = now_ns();
        let nlink = if matches!(node, Node::Dir(_)) { 2 } else { 1 };
        let ino = Inode { node, parent, nlink, atim: t, mtim: t, ctim: t };
        if let Some(k) = self.inodes.iter().skip(2).position(|x| x.is_none()) {
            self.inodes[k + 2] = Some(ino);
            (k + 2) as u32
        } else {
            self.inodes.push(Some(ino));
            (self.inodes.len() - 1) as u32
        }
    }
    fn children(&self, d: u32) -> Result<&BTreeMap<String, u32>, i32> {
        match &self.ino(d).node {
            Node::Dir(m) => Ok(m),
            _ => Err(ENOTDIR),
        }
    }
    fn children_mut(&mut self, d: u32) -> Result<&mut BTreeMap<String, u32>, i32> {
        match &mut self.ino_mut(d).node {
            Node::Dir(m) => Ok(m),
            _ => Err(ENOTDIR),
        }
    }

    /// Resolves `path` from directory `dir`.
    pub fn resolve(&self, dir: u32, path: &str, follow: bool) -> Result<u32, i32> {
        self.resolve_depth(dir, path, follow, 0)
    }
    fn resolve_depth(&self, dir: u32, path: &str, follow: bool, depth: u32) -> Result<u32, i32> {
        if depth > 32 {
            return Err(ELOOP);
        }
        let mut cur = if path.starts_with('/') { ROOT } else { dir };
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        for (i, p) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            match *p {
                "." => {
                    self.children(cur)?;
                }
                ".." => {
                    self.children(cur)?;
                    cur = self.ino(cur).parent;
                }
                name => {
                    let next = *self.children(cur)?.get(name).ok_or(ENOENT)?;
                    if let Node::Link(t) = &self.ino(next).node {
                        if !last || follow {
                            cur = self.resolve_depth(cur, &t.clone(), true, depth + 1)?;
                            continue;
                        }
                    }
                    cur = next;
                }
            }
        }
        if path.ends_with('/') && !matches!(self.ino(cur).node, Node::Dir(_)) {
            return Err(ENOTDIR);
        }
        Ok(cur)
    }

    /// Splits `path` into (resolved parent directory, last name).
    pub fn resolve_parent(&self, dir: u32, path: &str) -> Result<(u32, String), i32> {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(if path.is_empty() { ENOENT } else { EPERM });
        }
        let (head, name) = match trimmed.rfind('/') {
            Some(k) => (&trimmed[..k + 1], &trimmed[k + 1..]),
            None => ("", trimmed),
        };
        let parent = if head.is_empty() { dir } else { self.resolve(dir, head, true)? };
        self.children(parent)?;
        Ok((parent, name.to_string()))
    }

    pub fn lookup(&self, parent: u32, name: &str) -> Option<u32> {
        self.children(parent).ok()?.get(name).copied()
    }

    pub fn mkdir_at(&mut self, parent: u32, name: &str) -> Result<u32, i32> {
        if name == "." || name == ".." || self.lookup(parent, name).is_some() {
            return Err(EEXIST);
        }
        let d = self.alloc(Node::Dir(BTreeMap::new()), parent);
        self.children_mut(parent)?.insert(name.to_string(), d);
        self.ino_mut(parent).nlink += 1;
        self.touch(parent);
        Ok(d)
    }
    pub fn create_at(&mut self, parent: u32, name: &str, node: Node) -> Result<u32, i32> {
        if name == "." || name == ".." || self.lookup(parent, name).is_some() {
            return Err(EEXIST);
        }
        let f = self.alloc(node, parent);
        self.children_mut(parent)?.insert(name.to_string(), f);
        self.touch(parent);
        Ok(f)
    }
    fn touch(&mut self, i: u32) {
        let t = now_ns();
        let n = self.ino_mut(i);
        n.mtim = t;
        n.ctim = t;
    }
    fn is_open(&self, ino: u32) -> bool {
        self.fds.iter().any(|f| matches!(f, Some(Fd::File { ino: i, .. }) | Some(Fd::Dir { ino: i, .. }) if *i == ino))
    }
    fn drop_link(&mut self, ino: u32) {
        let n = self.ino_mut(ino);
        n.nlink = n.nlink.saturating_sub(1);
        if n.nlink == 0 && !self.is_open(ino) {
            self.inodes[ino as usize] = None;
        }
    }
    fn is_ancestor(&self, a: u32, mut b: u32) -> bool {
        loop {
            if a == b {
                return true;
            }
            if b == ROOT {
                return false;
            }
            b = self.ino(b).parent;
        }
    }

    /// Path-level helpers for the shell and the seed.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<u32, i32> {
        let (p, name) = self.resolve_parent(ROOT, path)?;
        match self.lookup(p, &name) {
            Some(i) => {
                if let Node::File(d) = &mut self.ino_mut(i).node {
                    *d = data.to_vec();
                }
                self.touch(i);
                Ok(i)
            }
            None => self.create_at(p, &name, Node::File(data.to_vec())),
        }
    }
    pub fn mkdir_p(&mut self, path: &str) -> u32 {
        let mut cur = ROOT;
        for p in path.split('/').filter(|p| !p.is_empty()) {
            cur = match self.lookup(cur, p) {
                Some(i) => i,
                None => self.mkdir_at(cur, p).unwrap(),
            };
        }
        cur
    }

    fn rand(&mut self) -> u8 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 24) as u8
    }

    pub fn fd(&self, fd: i32) -> Result<Fd, i32> {
        self.fds.get(fd as usize).and_then(|f| f.clone()).ok_or(EBADF)
    }
    pub fn set_fd(&mut self, fd: usize, f: Option<Fd>) {
        while self.fds.len() <= fd {
            self.fds.push(None);
        }
        self.fds[fd] = f;
    }
    fn new_fd(&mut self, f: Fd) -> i32 {
        for (i, slot) in self.fds.iter_mut().enumerate().skip(4) {
            if slot.is_none() {
                *slot = Some(f);
                return i as i32;
            }
        }
        self.fds.push(Some(f));
        (self.fds.len() - 1) as i32
    }

    /// Opens a path for the shell's redirections.
    pub fn open_path(&mut self, cwd: &str, path: &str, write: bool, append: bool) -> Result<Fd, i32> {
        let abs_special;
        let path = if self.host {
            let abs = crate::host::join(cwd, path);
            if !special(&abs) {
                use crate::host;
                match host::stat(&abs) {
                    Ok(st) if st.ft == FT_DIR => return Err(EISDIR),
                    Ok(_) | Err(ENOENT) => {}
                    Err(e) => return Err(e),
                }
                let f = host::HFile::open(abs, !write, write && !append, append, write, false, write && !append)?;
                return Ok(Fd::HFile(Rc::new(RefCell::new(f))));
            }
            // /dev/null and friends: flashbox's own, below
            abs_special = abs;
            abs_special.as_str()
        } else {
            path
        };
        let dir = self.resolve(ROOT, cwd, true).unwrap_or(ROOT);
        let ino = match self.resolve(dir, path, true) {
            Ok(i) => {
                if write && !append {
                    if let Node::File(d) = &mut self.ino_mut(i).node {
                        d.clear();
                    }
                }
                i
            }
            Err(ENOENT) if write => {
                let (p, name) = self.resolve_parent(dir, path)?;
                self.create_at(p, &name, Node::File(vec![]))?
            }
            Err(e) => return Err(e),
        };
        match &self.ino(ino).node {
            Node::Dir(_) => Err(EISDIR),
            Node::Dev(Dev::Tty) => Ok(Fd::Tty),
            _ => Ok(Fd::File { ino, pos: 0, append, read: !write, write }),
        }
    }
}

// ---- tty ----

/// Checks for Ctrl-C from the host and latches it.
pub fn poll_intr() -> bool {
    let s = st();
    if unsafe { fb_interrupted() } != 0 {
        s.intr = true;
    }
    s.intr
}

/// Next key byte, waiting for one; None on Ctrl-C.
pub fn get_key() -> Option<u8> {
    loop {
        if poll_intr() {
            return None;
        }
        let k = unsafe { fb_read_key() };
        if k >= 0 {
            return Some(k as u8);
        }
        wait(-1.0);
    }
}

/// A queued key byte, without waiting.
pub fn key_now() -> Option<u8> {
    let k = unsafe { fb_read_key() };
    if k >= 0 { Some(k as u8) } else { None }
}

/// Cooked-mode read: echoes, handles backspace, returns whole lines.
fn tty_read(max: usize) -> Vec<u8> {
    loop {
        let s = st();
        if !s.tty_ready.is_empty() {
            let n = max.min(s.tty_ready.len());
            return s.tty_ready.drain(..n).collect();
        }
        let mut line: Vec<u8> = vec![];
        loop {
            let Some(k) = get_key() else {
                term_write(b"^C\n");
                return vec![];
            };
            match k {
                b'\r' | b'\n' => {
                    term_write(b"\n");
                    line.push(b'\n');
                    break;
                }
                4 => {
                    if line.is_empty() {
                        return vec![];
                    }
                    break;
                }
                8 | 127 => {
                    if line.pop().is_some() {
                        term_erase();
                    }
                }
                27 => {
                    // drop escape sequences (arrows) in cooked mode
                    let _ = get_key();
                    let _ = get_key();
                }
                k if k >= 32 || k == b'\t' => {
                    line.push(k);
                    host_write(&[k]);
                }
                _ => {}
            }
        }
        st().tty_ready.extend(line);
    }
}

fn tty_write(b: &[u8]) -> Result<usize, i32> {
    if poll_intr() {
        return Err(EPIPE);
    }
    term_write(b);
    yield_now();
    Ok(b.len())
}

// ---- memory helpers ----
unsafe fn bytes<'a>(p: i32, len: i32) -> &'a mut [u8] {
    if len == 0 {
        return &mut [];
    }
    std::slice::from_raw_parts_mut(p as usize as *mut u8, len as usize)
}
unsafe fn put_u8(p: i32, v: u8) {
    *(p as usize as *mut u8) = v;
}
unsafe fn put_u16(p: i32, v: u16) {
    std::ptr::write_unaligned(p as usize as *mut u16, v);
}
unsafe fn put_u32(p: i32, v: u32) {
    std::ptr::write_unaligned(p as usize as *mut u32, v);
}
unsafe fn put_u64(p: i32, v: u64) {
    std::ptr::write_unaligned(p as usize as *mut u64, v);
}
unsafe fn get_u32(p: i32) -> u32 {
    std::ptr::read_unaligned(p as usize as *const u32)
}
unsafe fn get_u64(p: i32) -> u64 {
    std::ptr::read_unaligned(p as usize as *const u64)
}
unsafe fn str_at(p: i32, len: i32) -> String {
    String::from_utf8_lossy(bytes(p, len)).into_owned()
}
unsafe fn iovecs<'a>(iovs: i32, n: i32) -> Vec<&'a mut [u8]> {
    (0..n).map(|i| bytes(get_u32(iovs + 8 * i) as i32, get_u32(iovs + 8 * i + 4) as i32)).collect()
}
fn ret(r: Result<(), i32>) -> i32 {
    match r {
        Ok(()) => ESUCCESS,
        Err(e) => e,
    }
}

unsafe fn write_filestat(buf: i32, ino: u32, n: &Inode) {
    bytes(buf, 64).fill(0);
    put_u64(buf, 1);
    put_u64(buf + 8, ino as u64);
    put_u8(buf + 16, n.ft());
    put_u64(buf + 24, n.nlink);
    put_u64(buf + 32, n.size());
    put_u64(buf + 40, n.atim);
    put_u64(buf + 48, n.mtim);
    put_u64(buf + 56, n.ctim);
}

fn dir_of(fd: i32) -> Result<u32, i32> {
    match st().fd(fd)? {
        Fd::Dir { ino, .. } => Ok(ino),
        _ => Err(ENOTDIR),
    }
}

/// Where `path` (relative to `dirfd`) lives: the in-memory tree (with the
/// directory to resolve it from) or the host (as an absolute path).
fn base_of(dirfd: i32, path: &str) -> Result<Base, i32> {
    match st().fd(dirfd)? {
        Fd::Dir { ino, .. } => Ok(Base::Mem(ino, path.to_string())),
        Fd::HDir { path: dir, .. } => {
            let abs = crate::host::join(&dir, path);
            if special(&abs) {
                Ok(Base::Mem(ROOT, abs))
            } else {
                Ok(Base::Host(abs))
            }
        }
        _ => Err(ENOTDIR),
    }
}

unsafe fn write_hstat(buf: i32, path: &str, s: &crate::host::Stat, follow: bool) {
    bytes(buf, 64).fill(0);
    put_u64(buf, s.dev);
    put_u64(buf + 8, s.ino.unwrap_or_else(|| crate::host::ino_of(path)));
    put_u8(buf + 16, if s.link && !follow { FT_LINK } else { s.ft });
    put_u64(buf + 24, s.nlink);
    put_u64(buf + 32, s.size);
    put_u64(buf + 40, s.atime_ns);
    put_u64(buf + 48, s.mtime_ns);
    put_u64(buf + 56, s.ctime_ns);
}

// ---- read / write on an fd ----
pub fn read_fd(fd: i32, max: usize, at: Option<u64>) -> Result<Vec<u8>, i32> {
    let s = st();
    match s.fd(fd)? {
        Fd::Tty => {
            if s.intr {
                return Ok(vec![]);
            }
            Ok(tty_read(max))
        }
        Fd::PipeR(p) => {
            if s.intr {
                return Ok(vec![]);
            }
            let mut p = p.borrow_mut();
            let n = max.min(p.buf.len());
            Ok(p.buf.drain(..n).collect())
        }
        Fd::PipeW(_) => Err(EBADF),
        Fd::Dir { .. } | Fd::HDir { .. } => Err(EISDIR),
        Fd::HFile(f) => {
            if s.intr {
                return Ok(vec![]);
            }
            let r = f.borrow_mut().read_at(at, max);
            r
        }
        Fd::File { ino, pos, read, .. } => {
            if !read {
                return Err(EBADF);
            }
            let start = at.unwrap_or(pos);
            let out = match &s.ino(ino).node {
                Node::File(d) => {
                    let a = (start as usize).min(d.len());
                    let b = (a + max).min(d.len());
                    d[a..b].to_vec()
                }
                Node::Dev(Dev::Null) => vec![],
                Node::Dev(Dev::Zero) => vec![0; max],
                Node::Dev(Dev::Random) => (0..max).map(|_| s.rand()).collect(),
                Node::Dev(Dev::Tty) => tty_read(max),
                _ => return Err(EINVAL),
            };
            if at.is_none() {
                if let Some(Some(Fd::File { pos, .. })) = st().fds.get_mut(fd as usize) {
                    *pos = start + out.len() as u64;
                }
            }
            if out.len() > 4096 {
                yield_now();
            }
            Ok(out)
        }
    }
}

pub fn write_fd(fd: i32, data: &[u8], at: Option<u64>) -> Result<usize, i32> {
    let s = st();
    match s.fd(fd)? {
        Fd::Tty => tty_write(data),
        Fd::PipeW(p) => {
            if poll_intr() {
                return Err(EPIPE);
            }
            let mut p = p.borrow_mut();
            if p.buf.len() > 64 << 20 {
                return Err(EPIPE);
            }
            p.buf.extend(data);
            drop(p);
            yield_now();
            Ok(data.len())
        }
        Fd::PipeR(_) => Err(EBADF),
        Fd::Dir { .. } | Fd::HDir { .. } => Err(EISDIR),
        Fd::HFile(f) => {
            if poll_intr() {
                return Err(EPIPE);
            }
            let r = f.borrow_mut().write_at(at, data);
            r
        }
        Fd::File { ino, pos, append, write, .. } => {
            if !write {
                return Err(EBADF);
            }
            if poll_intr() {
                return Err(EPIPE);
            }
            let t = now_ns();
            let n = s.ino_mut(ino);
            let newpos = match &mut n.node {
                Node::File(d) => {
                    let start = match at {
                        Some(a) => a as usize,
                        None if append => d.len(),
                        None => pos as usize,
                    };
                    if d.len() < start + data.len() {
                        d.resize(start + data.len(), 0);
                    }
                    d[start..start + data.len()].copy_from_slice(data);
                    n.mtim = t;
                    (start + data.len()) as u64
                }
                Node::Dev(Dev::Tty) => return tty_write(data),
                Node::Dev(_) => pos,
                _ => return Err(EINVAL),
            };
            if at.is_none() {
                if let Some(Some(Fd::File { pos, .. })) = st().fds.get_mut(fd as usize) {
                    *pos = newpos;
                }
            }
            Ok(data.len())
        }
    }
}

// ---- WASI exports ----
macro_rules! wasi {
    ($name:ident ( $($a:ident : $t:ty),* ) $body:block) => {
        #[no_mangle]
        pub unsafe extern "C" fn $name($($a: $t),*) -> i32 $body
    };
}

wasi!(__vfs_args_sizes_get(argc: i32, size: i32) {
    put_u32(argc, 1);
    put_u32(size, 3);
    0
});
wasi!(__vfs_args_get(argv: i32, buf: i32) {
    put_u32(argv, buf as u32);
    bytes(buf, 3).copy_from_slice(b"sh\0");
    0
});
wasi!(__vfs_environ_sizes_get(cnt: i32, size: i32) {
    let s = st();
    put_u32(cnt, s.env.len() as u32);
    put_u32(size, s.env.iter().map(|e| e.len() as u32 + 1).sum());
    0
});
wasi!(__vfs_environ_get(env: i32, buf: i32) {
    let mut p = buf;
    for (i, e) in st().env.iter().enumerate() {
        put_u32(env + 4 * i as i32, p as u32);
        bytes(p, e.len() as i32).copy_from_slice(e.as_bytes());
        put_u8(p + e.len() as i32, 0);
        p += e.len() as i32 + 1;
    }
    0
});
wasi!(__vfs_clock_res_get(_id: i32, out: i32) {
    put_u64(out, 1_000_000);
    0
});
wasi!(__vfs_clock_time_get(_id: i32, _prec: i64, out: i32) {
    put_u64(out, now_ns());
    0
});
wasi!(__vfs_random_get(buf: i32, len: i32) {
    let s = st();
    for b in bytes(buf, len) {
        *b = s.rand();
    }
    0
});
wasi!(__vfs_sched_yield() {
    yield_now();
    0
});

#[no_mangle]
pub unsafe extern "C" fn __vfs_proc_exit(code: i32) {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    fb_exit_fiber(code);
    // The host never returns here.
    std::arch::wasm32::unreachable()
}

wasi!(__vfs_fd_prestat_get(fd: i32, buf: i32) {
    match st().fd(fd) {
        Ok(Fd::Dir { preopen: true, .. }) | Ok(Fd::HDir { preopen: true, .. }) => {
            put_u32(buf, 0);
            put_u32(buf + 4, 1);
            0
        }
        _ => EBADF,
    }
});
wasi!(__vfs_fd_prestat_dir_name(fd: i32, path: i32, len: i32) {
    match st().fd(fd) {
        Ok(Fd::Dir { preopen: true, .. }) | Ok(Fd::HDir { preopen: true, .. }) if len >= 1 => {
            put_u8(path, b'/');
            0
        }
        _ => EBADF,
    }
});
wasi!(__vfs_fd_fdstat_get(fd: i32, buf: i32) {
    let s = st();
    let f = match s.fd(fd) { Ok(f) => f, Err(e) => return e };
    let (ft, flags, rights) = match &f {
        Fd::Tty => (FT_CHAR, 0u16, RIGHTS_ALL & !(RIGHT_FD_SEEK | RIGHT_FD_TELL)),
        Fd::PipeR(_) | Fd::PipeW(_) => (0, 0, RIGHTS_ALL & !(RIGHT_FD_SEEK | RIGHT_FD_TELL)),
        Fd::Dir { .. } | Fd::HDir { .. } => (FT_DIR, 0, RIGHTS_ALL),
        Fd::HFile(f) => (FT_FILE, if f.borrow().append { 1 } else { 0 }, RIGHTS_ALL),
        Fd::File { ino, append, .. } => {
            let n = s.ino(*ino);
            if let Node::Dev(Dev::Tty) = n.node {
                (FT_CHAR, 0, RIGHTS_ALL & !(RIGHT_FD_SEEK | RIGHT_FD_TELL))
            } else {
                (n.ft(), if *append { 1 } else { 0 }, RIGHTS_ALL)
            }
        }
    };
    bytes(buf, 24).fill(0);
    put_u8(buf, ft);
    put_u16(buf + 2, flags);
    put_u64(buf + 8, rights);
    put_u64(buf + 16, rights);
    0
});
wasi!(__vfs_fd_fdstat_set_flags(fd: i32, flags: i32) {
    match st().fds.get_mut(fd as usize) {
        Some(Some(Fd::File { append, .. })) => *append = flags & 1 != 0,
        Some(Some(Fd::HFile(f))) => f.borrow_mut().append = flags & 1 != 0,
        _ => {}
    }
    0
});
wasi!(__vfs_fd_filestat_get(fd: i32, buf: i32) {
    let s = st();
    match s.fd(fd) {
        Ok(Fd::File { ino, .. }) | Ok(Fd::Dir { ino, .. }) => {
            write_filestat(buf, ino, s.ino(ino));
            0
        }
        Ok(Fd::HDir { path, .. }) => match crate::host::stat(&path) {
            Ok(h) => { write_hstat(buf, &path, &h, true); 0 }
            Err(e) => e,
        },
        Ok(Fd::HFile(f)) => {
            let path = f.borrow().path.clone();
            let st = f.borrow_mut().stat();
            match st {
                Ok(h) => { write_hstat(buf, &path, &h, true); 0 }
                Err(e) => e,
            }
        }
        Ok(_) => {
            bytes(buf, 64).fill(0);
            put_u8(buf + 16, FT_CHAR);
            put_u64(buf + 24, 1);
            0
        }
        Err(e) => e,
    }
});
wasi!(__vfs_fd_filestat_set_size(fd: i32, size: i64) {
    let s = st();
    if let Ok(Fd::HFile(f)) = s.fd(fd) {
        return ret(f.borrow_mut().truncate(size as u64));
    }
    match s.fd(fd) {
        Ok(Fd::File { ino, .. }) => {
            if let Node::File(d) = &mut s.ino_mut(ino).node {
                d.resize(size as usize, 0);
            }
            s.touch(ino);
            0
        }
        Ok(_) => EINVAL,
        Err(e) => e,
    }
});
/// The times to set on a host file, from WASI's fst_flags
/// (1 atime, 2 atime now, 4 mtime, 8 mtime now).
fn host_times(atim: i64, mtim: i64, flags: i32) -> (crate::host::Time, crate::host::Time) {
    use crate::host::Time;
    let one = |set: i32, now: i32, v: i64| if flags & now != 0 { Time::Now } else if flags & set != 0 { Time::At(v as u64) } else { Time::Omit };
    (one(1, 2, atim), one(4, 8, mtim))
}

fn set_times(ino: u32, atim: i64, mtim: i64, flags: i32) {
    let t = now_ns();
    let n = st().ino_mut(ino);
    if flags & 2 != 0 { n.atim = t } else if flags & 1 != 0 { n.atim = atim as u64 }
    if flags & 8 != 0 { n.mtim = t } else if flags & 4 != 0 { n.mtim = mtim as u64 }
    n.ctim = t;
}
wasi!(__vfs_fd_filestat_set_times(fd: i32, atim: i64, mtim: i64, flags: i32) {
    match st().fd(fd) {
        Ok(Fd::HFile(f)) => {
            let _ = f.borrow_mut().flush();
            let p = f.borrow().path.clone();
            let (at, mt) = host_times(atim, mtim, flags);
            return ret(crate::host::set_times(&p, at, mt, true));
        }
        Ok(Fd::HDir { path, .. }) => {
            let (at, mt) = host_times(atim, mtim, flags);
            return ret(crate::host::set_times(&path, at, mt, true));
        }
        _ => {}
    }
    match st().fd(fd) {
        Ok(Fd::File { ino, .. }) | Ok(Fd::Dir { ino, .. }) => {
            set_times(ino, atim, mtim, flags);
            0
        }
        Ok(_) => 0,
        Err(e) => e,
    }
});
wasi!(__vfs_fd_advise(_fd: i32, _off: i64, _len: i64, _adv: i32) { 0 });
wasi!(__vfs_fd_allocate(_fd: i32, _off: i64, _len: i64) { 0 });
wasi!(__vfs_fd_sync(fd: i32) {
    match st().fd(fd) {
        Ok(Fd::HFile(f)) => ret(f.borrow_mut().flush()),
        _ => 0,
    }
});
wasi!(__vfs_fd_datasync(fd: i32) { __vfs_fd_sync(fd) });
wasi!(__vfs_fd_close(fd: i32) {
    let s = st();
    match s.fds.get_mut(fd as usize) {
        Some(slot @ Some(_)) => {
            let old = slot.take();
            if let Some(Fd::File { ino, .. }) = old {
                if s.inodes[ino as usize].as_ref().map_or(false, |n| n.nlink == 0) && !s.is_open(ino) {
                    s.inodes[ino as usize] = None;
                }
            }
            0
        }
        _ => EBADF,
    }
});
wasi!(__vfs_fd_renumber(from: i32, to: i32) {
    let s = st();
    match s.fd(from) {
        Ok(f) => {
            s.set_fd(to as usize, Some(f));
            s.fds[from as usize] = None;
            0
        }
        Err(e) => e,
    }
});
wasi!(__vfs_fd_seek(fd: i32, off: i64, whence: i32, out: i32) {
    let s = st();
    if let Ok(Fd::HFile(f)) = s.fd(fd) {
        let r = f.borrow_mut().seek(whence, off);
        return match r { Ok(p) => { put_u64(out, p); 0 } Err(e) => e };
    }
    let size = match s.fd(fd) {
        Ok(Fd::File { ino, .. }) => s.ino(ino).size() as i64,
        Ok(Fd::Dir { .. }) | Ok(Fd::HDir { .. }) => return EISDIR,
        Ok(_) => return ESPIPE,
        Err(e) => return e,
    };
    if let Some(Some(Fd::File { pos, .. })) = s.fds.get_mut(fd as usize) {
        let base = match whence { 0 => 0, 1 => *pos as i64, 2 => size, _ => return EINVAL };
        let np = base + off;
        if np < 0 { return EINVAL; }
        *pos = np as u64;
        put_u64(out, np as u64);
    }
    0
});
wasi!(__vfs_fd_tell(fd: i32, out: i32) {
    match st().fd(fd) {
        Ok(Fd::File { pos, .. }) => { put_u64(out, pos); 0 }
        Ok(Fd::HFile(f)) => { put_u64(out, f.borrow().pos); 0 }
        Ok(_) => ESPIPE,
        Err(e) => e,
    }
});
wasi!(__vfs_fd_read(fd: i32, iovs: i32, n: i32, nread: i32) {
    let vs = iovecs(iovs, n);
    let mut total = 0usize;
    for v in vs {
        if v.is_empty() { continue; }
        match read_fd(fd, v.len(), None) {
            Ok(d) => {
                v[..d.len()].copy_from_slice(&d);
                total += d.len();
                if d.len() < v.len() { break; }
            }
            Err(e) => { if total == 0 { return e; } break; }
        }
    }
    put_u32(nread, total as u32);
    0
});
wasi!(__vfs_fd_pread(fd: i32, iovs: i32, n: i32, off: i64, nread: i32) {
    let mut total = 0usize;
    for v in iovecs(iovs, n) {
        match read_fd(fd, v.len(), Some(off as u64 + total as u64)) {
            Ok(d) => { v[..d.len()].copy_from_slice(&d); total += d.len(); if d.len() < v.len() { break; } }
            Err(e) => return e,
        }
    }
    put_u32(nread, total as u32);
    0
});
wasi!(__vfs_fd_write(fd: i32, iovs: i32, n: i32, nwritten: i32) {
    let mut data = Vec::new();
    for v in iovecs(iovs, n) { data.extend_from_slice(v); }
    match write_fd(fd, &data, None) {
        Ok(k) => { put_u32(nwritten, k as u32); 0 }
        Err(e) => e,
    }
});
wasi!(__vfs_fd_pwrite(fd: i32, iovs: i32, n: i32, off: i64, nwritten: i32) {
    let mut data = Vec::new();
    for v in iovecs(iovs, n) { data.extend_from_slice(v); }
    match write_fd(fd, &data, Some(off as u64)) {
        Ok(k) => { put_u32(nwritten, k as u32); 0 }
        Err(e) => e,
    }
});
wasi!(__vfs_fd_readdir(fd: i32, buf: i32, len: i32, cookie: i64, used: i32) {
    let s = st();
    // (name, ino, filetype)
    let entries: Vec<(String, u64, u8)> = match s.fd(fd) {
        Ok(Fd::HDir { path, .. }) => {
            let list = match crate::host::list(&path) { Ok(l) => l, Err(e) => return e };
            let mut v = vec![(".".to_string(), crate::host::ino_of(&path), FT_DIR), ("..".to_string(), crate::host::ino_of(&crate::host::parent(&path)), FT_DIR)];
            v.extend(list.into_iter().map(|(n, t)| { let i = crate::host::ino_of(&crate::host::join(&path, &n)); (n, i, t) }));
            v
        }
        _ => {
            let ino = match dir_of(fd) { Ok(i) => i, Err(e) => return e };
            let mut v = vec![(".".to_string(), ino as u64, FT_DIR), ("..".to_string(), s.ino(ino).parent as u64, FT_DIR)];
            if let Ok(m) = s.children(ino) {
                v.extend(m.iter().map(|(k, c)| (k.clone(), *c as u64, s.ino(*c).ft())));
            }
            v
        }
    };
    let out = bytes(buf, len);
    let mut p = 0usize;
    for (i, (name, child, ft)) in entries.iter().enumerate().skip(cookie as usize) {
        let mut ent = vec![0u8; 24];
        ent[0..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        ent[8..16].copy_from_slice(&child.to_le_bytes());
        ent[16..20].copy_from_slice(&(name.len() as u32).to_le_bytes());
        ent[20] = *ft;
        ent.extend_from_slice(name.as_bytes());
        let k = ent.len().min(out.len() - p);
        out[p..p + k].copy_from_slice(&ent[..k]);
        p += k;
        if p == out.len() { break; }
    }
    put_u32(used, p as u32);
    0
});

wasi!(__vfs_path_open(dirfd: i32, dirflags: i32, path: i32, plen: i32, oflags: i32,
                      rights: i64, _inh: i64, fdflags: i32, outfd: i32) {
    let s = st();
    let p0 = str_at(path, plen);
    let rights = rights as u64;
    let (dir, p) = match base_of(dirfd, &p0) {
        Ok(Base::Mem(d, rp)) => (d, rp),
        Ok(Base::Host(abs)) => {
            use crate::host;
            let want_write = rights & RIGHT_FD_WRITE != 0;
            let (creat, excl, trunc) = (oflags & 1 != 0, oflags & 4 != 0, oflags & 8 != 0);
            let open_file = |abs: String| -> Result<Fd, i32> {
                let append = fdflags & 1 != 0;
                let f = host::HFile::open(abs, rights & RIGHT_FD_READ != 0, want_write && !append, want_write && append, creat, excl, trunc)?;
                Ok(Fd::HFile(Rc::new(RefCell::new(f))))
            };
            let f = match host::stat(&abs) {
                Ok(h) => {
                    if creat && excl { return EEXIST; }
                    if h.ft == FT_DIR {
                        if want_write && oflags & 2 == 0 && rights & RIGHT_FD_READ == 0 { return EISDIR; }
                        Fd::HDir { path: abs, preopen: false }
                    } else if oflags & 2 != 0 {
                        return ENOTDIR;
                    } else {
                        match open_file(abs) { Ok(f) => f, Err(e) => return e }
                    }
                }
                Err(ENOENT) if creat => match open_file(abs) { Ok(f) => f, Err(e) => return e },
                Err(e) => return e,
            };
            let fd = s.new_fd(f);
            put_u32(outfd, fd as u32);
            return 0;
        }
        Err(e) => return e,
    };
    if let Some(k) = std_stream(dir, &p) {
        let f = match s.fd(k) { Ok(f) => f, Err(e) => return e };
        let fd = s.new_fd(f);
        put_u32(outfd, fd as u32);
        return 0;
    }
    let follow = dirflags & 1 != 0;
    let ino = match s.resolve(dir, &p, follow) {
        Ok(i) => {
            if oflags & 1 != 0 && oflags & 4 != 0 { return EEXIST; }
            i
        }
        Err(ENOENT) if oflags & 1 != 0 => {
            let (parent, name) = match s.resolve_parent(dir, &p) { Ok(x) => x, Err(e) => return e };
            if let Some(existing) = s.lookup(parent, &name) {
                // a dangling symlink: create its target
                if let Node::Link(t) = &s.ino(existing).node {
                    let t = t.clone();
                    match s.resolve_parent(parent, &t) {
                        Ok((pp, nn)) => match s.create_at(pp, &nn, Node::File(vec![])) { Ok(i) => i, Err(e) => return e },
                        Err(e) => return e,
                    }
                } else { return EEXIST; }
            } else {
                match s.create_at(parent, &name, Node::File(vec![])) { Ok(i) => i, Err(e) => return e }
            }
        }
        Err(e) => return e,
    };
    let want_write = rights & RIGHT_FD_WRITE != 0;
    let f = match &s.ino(ino).node {
        Node::Dir(_) => {
            if want_write && oflags & 2 == 0 && rights & RIGHT_FD_READ == 0 { return EISDIR; }
            Fd::Dir { ino, preopen: false }
        }
        _ if oflags & 2 != 0 => return ENOTDIR,
        Node::Link(_) => return ELOOP,
        Node::Dev(Dev::Tty) => Fd::Tty,
        Node::Dev(_) | Node::File(_) => {
            if oflags & 8 != 0 {
                if let Node::File(d) = &mut s.ino_mut(ino).node { d.clear(); }
                s.touch(ino);
            }
            Fd::File { ino, pos: 0, append: fdflags & 1 != 0, read: rights & RIGHT_FD_READ != 0, write: want_write }
        }
    };
    let fd = s.new_fd(f);
    put_u32(outfd, fd as u32);
    0
});
wasi!(__vfs_path_create_directory(dirfd: i32, path: i32, plen: i32) {
    let s = st();
    ret((|| match base_of(dirfd, &str_at(path, plen))? {
        Base::Host(abs) => crate::host::mkdir(&abs),
        Base::Mem(dir, rp) => {
            let (p, name) = s.resolve_parent(dir, &rp)?;
            s.mkdir_at(p, &name).map(|_| ())
        }
    })())
});
wasi!(__vfs_path_filestat_get(dirfd: i32, flags: i32, path: i32, plen: i32, buf: i32) {
    let s = st();
    let (dir, p) = match base_of(dirfd, &str_at(path, plen)) {
        Ok(Base::Mem(d, rp)) => (d, rp),
        Ok(Base::Host(abs)) => {
            let follow = flags & 1 != 0;
            let st = if follow { crate::host::stat(&abs) } else { crate::host::lstat(&abs) };
            return match st {
                Ok(h) => { write_hstat(buf, &abs, &h, follow); 0 }
                Err(e) => e,
            };
        }
        Err(e) => return e,
    };
    if let Some(k) = std_stream(dir, &p) {
        return __vfs_fd_filestat_get(k, buf);
    }
    match s.resolve(dir, &p, flags & 1 != 0) {
        Ok(i) => { write_filestat(buf, i, s.ino(i)); 0 }
        Err(e) => e,
    }
});
wasi!(__vfs_path_filestat_set_times(dirfd: i32, flags: i32, path: i32, plen: i32, atim: i64, mtim: i64, fst: i32) {
    let s = st();
    let (dir, p) = match base_of(dirfd, &str_at(path, plen)) {
        Ok(Base::Mem(d, rp)) => (d, rp),
        Ok(Base::Host(abs)) => {
            let (at, mt) = host_times(atim, mtim, fst);
            return ret(crate::host::set_times(&abs, at, mt, flags & 1 != 0));
        }
        Err(e) => return e,
    };
    match s.resolve(dir, &p, flags & 1 != 0) {
        Ok(i) => { set_times(i, atim, mtim, fst); 0 }
        Err(e) => e,
    }
});
wasi!(__vfs_path_readlink(dirfd: i32, path: i32, plen: i32, buf: i32, blen: i32, used: i32) {
    let s = st();
    let (dir, p) = match base_of(dirfd, &str_at(path, plen)) {
        Ok(Base::Mem(d, rp)) => (d, rp),
        Ok(Base::Host(abs)) => return match crate::host::readlink(&abs) {
            Ok(t) => {
                let k = t.len().min(blen as usize);
                bytes(buf, k as i32).copy_from_slice(&t.as_bytes()[..k]);
                put_u32(used, k as u32);
                0
            }
            Err(e) => e,
        },
        Err(e) => return e,
    };
    match s.resolve(dir, &p, false) {
        Ok(i) => match &s.ino(i).node {
            Node::Link(t) => {
                let k = t.len().min(blen as usize);
                bytes(buf, k as i32).copy_from_slice(&t.as_bytes()[..k]);
                put_u32(used, k as u32);
                0
            }
            _ => EINVAL,
        },
        Err(e) => e,
    }
});
wasi!(__vfs_path_symlink(old: i32, olen: i32, dirfd: i32, path: i32, plen: i32) {
    let s = st();
    ret((|| match base_of(dirfd, &str_at(path, plen))? {
        Base::Host(abs) => crate::host::symlink(&str_at(old, olen), &abs),
        Base::Mem(dir, rp) => {
            let (p, name) = s.resolve_parent(dir, &rp)?;
            s.create_at(p, &name, Node::Link(str_at(old, olen))).map(|_| ())
        }
    })())
});
wasi!(__vfs_path_link(ofd: i32, oflags: i32, old: i32, olen: i32, nfd: i32, new: i32, nlen: i32) {
    let s = st();
    ret((|| {
        if let (Base::Host(a), Base::Host(b)) = (base_of(ofd, &str_at(old, olen))?, base_of(nfd, &str_at(new, nlen))?) {
            return crate::host::hardlink(&a, &b);
        }
        let src = s.resolve(dir_of(ofd)?, &str_at(old, olen), oflags & 1 != 0)?;
        if matches!(s.ino(src).node, Node::Dir(_)) { return Err(EPERM); }
        let (p, name) = s.resolve_parent(dir_of(nfd)?, &str_at(new, nlen))?;
        if s.lookup(p, &name).is_some() { return Err(EEXIST); }
        s.children_mut(p)?.insert(name, src);
        s.ino_mut(src).nlink += 1;
        Ok(())
    })())
});
wasi!(__vfs_path_unlink_file(dirfd: i32, path: i32, plen: i32) {
    let s = st();
    ret((|| {
        let (dir, p) = match base_of(dirfd, &str_at(path, plen))? {
            Base::Host(abs) => return crate::host::unlink(&abs),
            Base::Mem(d, rp) => (d, rp),
        };
        let (parent, name) = s.resolve_parent(dir, &p)?;
        let ino = s.lookup(parent, &name).ok_or(ENOENT)?;
        if matches!(s.ino(ino).node, Node::Dir(_)) { return Err(EISDIR); }
        if p.ends_with('/') { return Err(ENOTDIR); }
        s.children_mut(parent)?.remove(&name);
        s.touch(parent);
        s.drop_link(ino);
        Ok(())
    })())
});
wasi!(__vfs_path_remove_directory(dirfd: i32, path: i32, plen: i32) {
    let s = st();
    ret((|| {
        let (dir, p) = match base_of(dirfd, &str_at(path, plen))? {
            Base::Host(abs) => return crate::host::rmdir(&abs),
            Base::Mem(d, rp) => (d, rp),
        };
        let (parent, name) = s.resolve_parent(dir, &p)?;
        if name == "." { return Err(EINVAL); }
        let ino = s.lookup(parent, &name).ok_or(ENOENT)?;
        if !s.children(ino)?.is_empty() { return Err(ENOTEMPTY); }
        s.children_mut(parent)?.remove(&name);
        s.ino_mut(parent).nlink -= 1;
        s.touch(parent);
        s.inodes[ino as usize] = None;
        Ok(())
    })())
});
wasi!(__vfs_path_rename(ofd: i32, old: i32, olen: i32, nfd: i32, new: i32, nlen: i32) {
    let s = st();
    ret((|| {
        if let (Base::Host(a), Base::Host(b)) = (base_of(ofd, &str_at(old, olen))?, base_of(nfd, &str_at(new, nlen))?) {
            return crate::host::rename(&a, &b);
        }
        let (op, oname) = s.resolve_parent(dir_of(ofd)?, &str_at(old, olen))?;
        let src = s.lookup(op, &oname).ok_or(ENOENT)?;
        let (np, nname) = s.resolve_parent(dir_of(nfd)?, &str_at(new, nlen))?;
        let src_dir = matches!(s.ino(src).node, Node::Dir(_));
        if src_dir && s.is_ancestor(src, np) { return Err(EINVAL); }
        if let Some(dst) = s.lookup(np, &nname) {
            if dst == src { return Ok(()); }
            match (&s.ino(dst).node, src_dir) {
                (Node::Dir(m), true) => {
                    if !m.is_empty() { return Err(ENOTEMPTY); }
                    s.ino_mut(np).nlink -= 1;
                    s.inodes[dst as usize] = None;
                }
                (Node::Dir(_), false) => return Err(EISDIR),
                (_, true) => return Err(ENOTDIR),
                _ => s.drop_link(dst),
            }
            s.children_mut(np)?.remove(&nname);
        }
        s.children_mut(op)?.remove(&oname);
        s.children_mut(np)?.insert(nname, src);
        if src_dir {
            s.ino_mut(op).nlink -= 1;
            s.ino_mut(np).nlink += 1;
            s.ino_mut(src).parent = np;
        }
        s.touch(op);
        s.touch(np);
        Ok(())
    })())
});
wasi!(__vfs_poll_oneoff(inp: i32, out: i32, nsubs: i32, nevents: i32) {
    // Clock subscriptions sleep (other fibers and Flash keep running);
    // fd subscriptions are always ready.
    let start = now_ms();
    let mut deadline = f64::INFINITY;
    let mut fd_sub = false;
    for i in 0..nsubs {
        let sp = inp + 48 * i;
        match *(sp as usize as *const u8).add(8) {
            0 => {
                let t = get_u64(sp + 24) as f64 / 1e6;
                let abs = std::ptr::read_unaligned((sp + 40) as usize as *const u16) & 1 != 0;
                deadline = deadline.min(if abs { t } else { start + t });
            }
            _ => fd_sub = true,
        }
    }
    if !fd_sub {
        while now_ms() < deadline {
            if poll_intr() { break; }
            wait(deadline - now_ms());
        }
    }
    let mut n = 0;
    for i in 0..nsubs {
        let sp = inp + 48 * i;
        let tag = *(sp as usize as *const u8).add(8);
        let ep = out + 32 * n;
        bytes(ep, 32).fill(0);
        put_u64(ep, get_u64(sp));
        put_u8(ep + 10, tag);
        if tag != 0 { put_u64(ep + 16, 1); }
        n += 1;
    }
    put_u32(nevents, n as u32);
    0
});
wasi!(__vfs_sock_accept(_a: i32, _b: i32, _c: i32) { ENOSYS });
wasi!(__vfs_sock_shutdown(_a: i32, _b: i32) { ENOSYS });
