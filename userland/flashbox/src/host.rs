//! The host Linux, reached through the player's system calls (Flash OS's
//! `fos.*`, see flash_os/patches/ruffle-fos-syscalls.patch) via the
//! `flash.fb_sys` import. When there is no host (a plain Flash Player, a web
//! page), `available()` is false and flashbox keeps its in-memory tree.
//!
//! fos's calls are path-based and whole-file (no offsets), so an open host
//! file is read in full on first use and written back when its last fd closes
//! (see `HFile`).

use crate::vfs::{self, EEXIST, EINVAL, EISDIR, ENOENT, ENOTDIR, ENOTEMPTY};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};

#[link(wasm_import_module = "flash")]
extern "C" {
    /// A system call: `req` is JSON {"op", "args"}; returns the reply's
    /// length (read it with fb_sys_read), or -1 when there is no host.
    fn fb_sys(req: *const u8, len: usize) -> i32;
    fn fb_sys_read(dst: *mut u8);
    /// cols | rows << 12 | (ANSI terminal) << 24
    fn fb_term_info() -> i32;
}

static mut AVAILABLE: Option<bool> = None;

/// Calls `fos.<op>(token, ...args)`. Err carries the host's error message.
pub fn call(op: &str, args: Value) -> Result<Value, String> {
    let req = json!({ "op": op, "args": args }).to_string();
    let n = unsafe { fb_sys(req.as_ptr(), req.len()) };
    if n < 0 {
        return Err("no host system calls".into());
    }
    let mut buf = vec![0u8; n as usize];
    unsafe { fb_sys_read(buf.as_mut_ptr()) };
    let mut v: Value = serde_json::from_slice(&buf).map_err(|e| format!("bad reply: {e}"))?;
    if v["r"].is_null() {
        return Err(v["e"].as_str().unwrap_or("failed").to_string());
    }
    Ok(v["r"].take())
}

#[allow(static_mut_refs)]
pub fn available() -> bool {
    unsafe {
        if AVAILABLE.is_none() {
            AVAILABLE = Some(call("cwd", json!([])).is_ok());
        }
        AVAILABLE.unwrap()
    }
}

/// (columns, rows, is an ANSI terminal)
pub fn term_info() -> (usize, usize, bool) {
    let v = unsafe { fb_term_info() };
    ((v & 0xFFF).max(10) as usize, ((v >> 12) & 0xFFF).max(3) as usize, v >> 24 & 1 != 0)
}

/// A Linux errno, from a message like "path: No such file (os error 2)",
/// as a WASI errno.
pub fn errno(msg: &str) -> i32 {
    let n: i32 = msg
        .rsplit("(os error ")
        .next()
        .filter(|_| msg.contains("(os error "))
        .and_then(|t| t.trim_end_matches(')').parse().ok())
        .unwrap_or(5);
    match n {
        1 => 63,   // EPERM
        2 => 44,   // ENOENT
        5 => 29,   // EIO
        9 => 8,    // EBADF
        13 => 2,   // EACCES
        16 => 10,  // EBUSY
        17 => 20,  // EEXIST
        18 => 75,  // EXDEV
        20 => 54,  // ENOTDIR
        21 => 31,  // EISDIR
        22 => 28,  // EINVAL
        26 => 74,  // ETXTBSY
        28 => 51,  // ENOSPC
        30 => 69,  // EROFS
        36 => 37,  // ENAMETOOLONG
        39 => 55,  // ENOTEMPTY
        40 => 32,  // ELOOP
        _ => 29,
    }
}

fn err(e: String) -> i32 {
    errno(&e)
}

pub fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Lexically normalized absolute path.
pub fn join(dir: &str, rel: &str) -> String {
    let full = if rel.starts_with('/') { rel.to_string() } else { format!("{dir}/{rel}") };
    let mut parts: Vec<&str> = vec![];
    for p in full.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

pub fn parent(p: &str) -> String {
    match p.rfind('/') {
        Some(0) | None => "/".into(),
        Some(k) => p[..k].to_string(),
    }
}

// ---- metadata ----
pub struct Stat {
    pub ft: u8,      // WASI filetype of the target
    pub link: bool,  // the path itself is a symlink
    pub size: u64,
    pub mtime_ns: u64,
}

pub fn stat(path: &str) -> Result<Stat, i32> {
    let v = call("stat", json!([path])).map_err(err)?;
    Ok(stat_of(&v))
}

fn stat_of(v: &Value) -> Stat {
    let t = v["type"].as_str().unwrap_or("o");
    Stat {
        ft: match t {
            "d" | "L" => 3,
            "f" | "l" => 4,
            _ => 2,
        },
        link: t == "l" || t == "L",
        size: v["size"].as_f64().unwrap_or(0.0) as u64,
        mtime_ns: (v["mtime"].as_f64().unwrap_or(0.0) * 1e9) as u64,
    }
}

pub fn ino_of(path: &str) -> u64 {
    // FNV-1a: stable per path (cp and friends compare dev+ino)
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h | 1
}

/// Directory entries: (name, WASI filetype of the entry itself).
pub fn list(dir: &str) -> Result<Vec<(String, u8)>, i32> {
    let v = call("list", json!([dir])).map_err(err)?;
    let mut out: Vec<(String, u8)> = v
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| {
                    let ft = match e["type"].as_str().unwrap_or("o") {
                        "d" => 3,
                        "f" => 4,
                        "l" | "L" => 7,
                        _ => 0,
                    };
                    (e["name"].as_str().unwrap_or("").to_string(), ft)
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    Ok(out)
}

pub fn read(path: &str, max: Option<usize>) -> Result<Vec<u8>, i32> {
    let args = match max {
        Some(m) => json!([path, m]),
        None => json!([path]),
    };
    let v = call("read", args).map_err(err)?;
    B64.decode(v.as_str().unwrap_or("")).map_err(|_| vfs::EIO)
}

fn write_raw(path: &str, data: &[u8], append: bool) -> Result<(), i32> {
    call("write", json!([path, B64.encode(data), append])).map(|_| ()).map_err(err)
}

/// Creates an empty file (fails if `path` names a directory).
pub fn create(path: &str) -> Result<(), i32> {
    write_raw(path, b"", true)
}

/// Replaces a file's contents in place (keeping its inode, mode and links):
/// truncate with the shell, then append.
pub fn replace(path: &str, data: &[u8]) -> Result<(), i32> {
    let r = exec(&format!(": > {}", shq(path)), 10_000)?;
    if r.0 != 0 {
        return Err(errno_from_shell(&r.2));
    }
    if !data.is_empty() {
        write_raw(path, data, true)?;
    }
    Ok(())
}

pub fn append(path: &str, data: &[u8]) -> Result<(), i32> {
    write_raw(path, data, true)
}

/// A WASI errno from a shell's error message.
pub fn errno_from_shell(msg: &str) -> i32 {
    let m = msg.to_lowercase();
    if m.contains("no such file") {
        ENOENT
    } else if m.contains("permission denied") {
        2
    } else if m.contains("is a directory") {
        EISDIR
    } else if m.contains("not a directory") {
        ENOTDIR
    } else if m.contains("file exists") {
        EEXIST
    } else if m.contains("not empty") {
        ENOTEMPTY
    } else if m.contains("read-only") {
        69
    } else {
        vfs::EIO
    }
}

pub fn mkdir(path: &str) -> Result<(), i32> {
    if stat(path).is_ok() {
        return Err(EEXIST);
    }
    match stat(&parent(path)) {
        Ok(s) if s.ft == 3 => {}
        Ok(_) => return Err(ENOTDIR),
        Err(e) => return Err(e),
    }
    call("mkdir", json!([path])).map(|_| ()).map_err(err)
}

pub fn unlink(path: &str) -> Result<(), i32> {
    let s = stat(path)?;
    if s.ft == 3 && !s.link {
        return Err(EISDIR);
    }
    call("remove", json!([path])).map(|_| ()).map_err(err)
}

pub fn rmdir(path: &str) -> Result<(), i32> {
    let s = stat(path)?;
    if s.ft != 3 || s.link {
        return Err(ENOTDIR);
    }
    if !list(path)?.is_empty() {
        return Err(ENOTEMPTY);
    }
    call("remove", json!([path])).map(|_| ()).map_err(err)
}

pub fn rename(from: &str, to: &str) -> Result<(), i32> {
    call("rename", json!([from, to])).map(|_| ()).map_err(err)
}

/// Runs a shell command and waits: (exit code, stdout, stderr).
pub fn exec(cmd: &str, timeout_ms: u32) -> Result<(i32, String, String), i32> {
    let v = call("exec", json!([cmd, timeout_ms])).map_err(err)?;
    Ok((
        v["code"].as_f64().unwrap_or(-1.0) as i32,
        v["stdout"].as_str().unwrap_or("").to_string(),
        v["stderr"].as_str().unwrap_or("").to_string(),
    ))
}

fn shell_op(cmd: String) -> Result<(), i32> {
    let (code, _, e) = exec(&cmd, 10_000)?;
    if code == 0 {
        Ok(())
    } else {
        Err(errno_from_shell(&e))
    }
}

pub fn symlink(target: &str, path: &str) -> Result<(), i32> {
    shell_op(format!("ln -s -- {} {}", shq(target), shq(path)))
}
pub fn hardlink(from: &str, to: &str) -> Result<(), i32> {
    shell_op(format!("ln -- {} {}", shq(from), shq(to)))
}
pub fn readlink(path: &str) -> Result<String, i32> {
    let (code, out, _) = exec(&format!("readlink -- {}", shq(path)), 10_000)?;
    if code != 0 {
        return Err(EINVAL);
    }
    Ok(out.trim_end_matches('\n').to_string())
}
pub fn set_mtime(path: &str, ns: Option<u64>) -> Result<(), i32> {
    let when = match ns {
        Some(ns) => format!("-d @{}.{:09}", ns / 1_000_000_000, ns % 1_000_000_000),
        None => String::new(),
    };
    shell_op(format!("touch -c -m {when} -- {}", shq(path)))
}

// ---- ptys ----
pub fn pty_open(cols: usize, rows: usize, cwd: &str, cmd: &str) -> Result<i32, String> {
    call("ptyOpen", json!([cols, rows, cwd, cmd])).map(|v| v.as_f64().unwrap_or(0.0) as i32)
}
/// What arrived (empty if nothing yet); None once closed.
pub fn recv(h: i32) -> Option<Vec<u8>> {
    match call("recv", json!([h])) {
        Ok(Value::String(s)) => B64.decode(s).ok(),
        _ => None,
    }
}
pub fn send(h: i32, data: &[u8]) {
    let _ = call("send", json!([h, B64.encode(data)]));
}
pub fn resize(h: i32, cols: usize, rows: usize) {
    let _ = call("ptyResize", json!([h, cols, rows]));
}
/// The exit code once the process has ended.
pub fn exit_code(h: i32) -> Option<i32> {
    call("status", json!([h])).ok().and_then(|v| v["exitCode"].as_f64()).map(|c| c as i32)
}
pub fn close(h: i32) {
    let _ = call("close", json!([h]));
}

// ---- open files ----

/// An open host file. Contents load on first use; changes are written back
/// when the last fd sharing it goes away (or on fsync).
pub struct HFile {
    pub path: String,
    data: Option<Vec<u8>>,
    pub pos: u64,
    pub read: bool,
    pub write: bool,
    pub append: bool,
    dirty: bool,
    pending: Vec<u8>, // appended bytes not yet written
}

impl HFile {
    pub fn new(path: String, read: bool, write: bool, append: bool, truncate: bool) -> HFile {
        HFile { path, data: if truncate { Some(vec![]) } else { None }, pos: 0, read, write, append, dirty: truncate, pending: vec![] }
    }
    fn load(&mut self) -> Result<&mut Vec<u8>, i32> {
        if self.data.is_none() {
            let mut d = read(&self.path, None)?;
            d.extend_from_slice(&self.pending);
            self.data = Some(d);
        }
        Ok(self.data.as_mut().unwrap())
    }
    pub fn size(&mut self) -> Result<u64, i32> {
        match &self.data {
            Some(d) => Ok(d.len() as u64),
            None => Ok(stat(&self.path)?.size + self.pending.len() as u64),
        }
    }
    pub fn read_at(&mut self, at: Option<u64>, max: usize) -> Result<Vec<u8>, i32> {
        if !self.read {
            return Err(vfs::EBADF);
        }
        let start = at.unwrap_or(self.pos) as usize;
        let d = self.load()?;
        let a = start.min(d.len());
        let b = (a + max).min(d.len());
        let out = d[a..b].to_vec();
        if at.is_none() {
            self.pos = b as u64;
        }
        Ok(out)
    }
    pub fn write_at(&mut self, at: Option<u64>, buf: &[u8]) -> Result<usize, i32> {
        if !self.write {
            return Err(vfs::EBADF);
        }
        if self.append && at.is_none() {
            if let Some(d) = &mut self.data {
                d.extend_from_slice(buf);
            }
            self.pending.extend_from_slice(buf);
            if self.pending.len() > 1 << 20 {
                self.flush()?;
            }
            return Ok(buf.len());
        }
        let start = at.unwrap_or(self.pos) as usize;
        let d = self.load()?;
        if d.len() < start + buf.len() {
            d.resize(start + buf.len(), 0);
        }
        d[start..start + buf.len()].copy_from_slice(buf);
        self.dirty = true;
        if at.is_none() {
            self.pos = (start + buf.len()) as u64;
        }
        Ok(buf.len())
    }
    pub fn seek(&mut self, whence: i32, off: i64) -> Result<u64, i32> {
        let base = match whence {
            0 => 0,
            1 => self.pos as i64,
            2 => self.size()? as i64,
            _ => return Err(EINVAL),
        };
        let np = base + off;
        if np < 0 {
            return Err(EINVAL);
        }
        self.pos = np as u64;
        Ok(self.pos)
    }
    pub fn truncate(&mut self, size: u64) -> Result<(), i32> {
        let d = self.load()?;
        d.resize(size as usize, 0);
        self.dirty = true;
        Ok(())
    }
    pub fn flush(&mut self) -> Result<(), i32> {
        if self.dirty {
            replace(&self.path, self.data.as_deref().unwrap_or(&[]))?;
            self.dirty = false;
            self.pending.clear();
        } else if !self.pending.is_empty() {
            append(&self.path, &self.pending)?;
            self.pending.clear();
        }
        Ok(())
    }
}

impl Drop for HFile {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// The host's environment, for flashbox's own (at startup).
pub fn environment() -> Vec<String> {
    match exec("env -0", 10_000) {
        Ok((0, out, _)) => out.split('\0').filter(|e| e.contains('=')).map(String::from).collect(),
        _ => vec![],
    }
}

/// Commands on the host's PATH (for Tab completion), cached.
pub fn path_commands() -> &'static [String] {
    static mut CMDS: Option<Vec<String>> = None;
    #[allow(static_mut_refs)]
    unsafe {
        if CMDS.is_none() {
            let mut v = vec![];
            let path = std::env::var("PATH").unwrap_or_default();
            for d in path.split(':').filter(|d| !d.is_empty()) {
                if let Ok(es) = list(d) {
                    v.extend(es.into_iter().filter(|(_, t)| *t == 4 || *t == 7).map(|(n, _)| n));
                }
            }
            v.sort();
            v.dedup();
            CMDS = Some(v);
        }
        CMDS.as_deref().unwrap()
    }
}

/// Whether `name` is a command on the host (`command -v`), cached.
pub fn has_command(name: &str) -> bool {
    use std::collections::HashMap;
    static mut SEEN: Option<HashMap<String, bool>> = None;
    #[allow(static_mut_refs)]
    unsafe {
        let m = SEEN.get_or_insert_with(HashMap::new);
        if let Some(&b) = m.get(name) {
            return b;
        }
        let ok = matches!(exec(&format!("command -v {} >/dev/null", shq(name)), 10_000), Ok((0, _, _)));
        m.insert(name.to_string(), ok);
        ok
    }
}
