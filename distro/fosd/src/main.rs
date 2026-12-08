//! fosd: Flash OS's system calls (the `fos.*` calls of flash_os's Ruffle patch),
//! served from inside funkernel's Linux to Flash movies running beside the kernel.
//!
//! The Flash host gives the kernel a serial port (/dev/ttyACM0, unkernel's kwserial
//! driver); fosd owns it. Each message is one line of JSON, both ways:
//!
//!   host -> fosd   {"i": 7, "op": "list", "a": ["/root"]}
//!   fosd -> host   {"i": 7, "r": [...]}            or {"i": 7, "r": null, "e": "why"}
//!   fosd -> host   {"ev": "ready", "version": 1.1, "pid": N}       once, at start
//!                  {"ev": "data", "h": H, "d": base64}             a stream had output
//!                  {"ev": "closed", "h": H, "code": C|null}        a stream ended
//!                  {"ev": "acceptable", "h": L}                    a listener has a connection
//!                                                                  waiting (once until fos.accept)
//!
//! Besides Ruffle's calls: fos.tcpConnect(host, port) -> a connection handle (blocking
//! connect, then like any stream), for movies that speak TCP to the guest (its browser).
//!
//! Flash windows as processes: every window of the Flash desktop is a `flashrun`
//! process in this Linux, connected to /run/flashos.sock while the window is open.
//!   fos.procSpawn(name) -> {t, pid}   start `flashrun --attach t name` for a window
//!   fos.procClose(t)                  the window closed: hang up, flashrun exits
//!                  {"ev": "swfOpen", "t": T, "pid": P, "path": "/x.swf"}   flashrun MOVIE ran
//!                  {"ev": "procGone", "t": T}         its flashrun ended (killed): close it
//!
//! The calls and their results are the same as Ruffle's fos backend
//! (flash_os/patches/ruffle-fos-syscalls.patch, desktop/src/backends/fos.rs), so
//! flash_os's apps and flashbox run unchanged. The difference: ptys, sockets and TCP
//! connections push their output (the "data" events) instead of waiting for
//! fos.recv, because every call from Flash costs a trip through the kernel.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

const VERSION: f64 = 1.1;
const MAX_PREAD: usize = 16 * 1024 * 1024;
const MAX_READ: usize = 64 * 1024 * 1024;
/// Most bytes of one stream's output per "data" event.
const CHUNK: usize = 16 * 1024;
/// Stop reading streams while this much is still waiting to go out on the serial port.
const OUT_HIGH: usize = 256 * 1024;

enum Handle {
    Pty { master: fs::File, child: Child, exit: Option<i32> },
    Unix { stream: UnixStream },
    File { file: fs::File, append: bool },
    Listener { listener: TcpListener },
    Tcp { stream: TcpStream },
}

impl Handle {
    /// The descriptor fosd watches for output to push, if it is a stream.
    fn stream_fd(&self) -> Option<RawFd> {
        match self {
            Handle::Pty { master, .. } => Some(master.as_raw_fd()),
            Handle::Unix { stream } => Some(stream.as_raw_fd()),
            Handle::Tcp { stream } => Some(stream.as_raw_fd()),
            _ => None,
        }
    }
    fn listener_fd(&self) -> Option<RawFd> {
        match self {
            Handle::Listener { listener } => Some(listener.as_raw_fd()),
            _ => None,
        }
    }
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Handle::Pty { master, .. } => master.read(buf),
            Handle::Unix { stream } => stream.read(buf),
            Handle::Tcp { stream } => stream.read(buf),
            _ => Err(ErrorKind::Unsupported.into()),
        }
    }
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Handle::Pty { master, .. } => master.write(buf),
            Handle::Unix { stream } => stream.write(buf),
            Handle::Tcp { stream } => stream.write(buf),
            _ => Err(ErrorKind::Unsupported.into()),
        }
    }
}

type R = Result<Value, String>;

fn s(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}
fn n(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
}
fn b(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true))) || matches!(v, Some(Value::Number(x)) if x.as_f64() != Some(0.0))
}
fn need(v: Option<String>, what: &str) -> Result<String, String> {
    v.ok_or_else(|| format!("missing argument: {what}"))
}
fn err(e: std::io::Error, what: &str) -> String {
    format!("{what}: {e}")
}
fn num(x: impl Into<f64>) -> Value {
    json!(x.into())
}

fn meta_obj(m: &fs::Metadata, link: Option<&fs::Metadata>) -> Map<String, Value> {
    let t = match link {
        Some(l) if l.file_type().is_symlink() => {
            if m.is_dir() { "L" } else { "l" }
        }
        _ if m.is_dir() => "d",
        _ if m.is_file() => "f",
        _ => "o",
    };
    let mtime = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let secs = |s: i64, ns: i64| s as f64 + ns as f64 / 1e9;
    let mut o = Map::new();
    o.insert("type".into(), json!(t));
    o.insert("size".into(), num(m.len() as f64));
    o.insert("mtime".into(), num(mtime));
    o.insert("mode".into(), num(m.permissions().mode() & 0o7777));
    o.insert("uid".into(), num(m.uid()));
    o.insert("gid".into(), num(m.gid()));
    o.insert("ino".into(), num(m.ino() as f64));
    o.insert("dev".into(), num(m.dev() as f64));
    o.insert("nlink".into(), num(m.nlink() as f64));
    o.insert("atime".into(), num(secs(m.atime(), m.atime_nsec())));
    o.insert("ctime".into(), num(secs(m.ctime(), m.ctime_nsec())));
    o
}

fn set_nonblocking(fd: RawFd) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
}

fn home() -> String {
    std::env::var("HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "/root".into())
}

struct Fos {
    handles: HashMap<u32, Handle>,
    next: u32,
    /// Lines waiting for the serial port.
    out: VecDeque<u8>,
    last_error: String,
    /// fos.spawn's detached children, reaped as they end.
    spawned: Vec<Child>,
    /// Listeners already reported acceptable, until the host accepts.
    flagged: Vec<u32>,
    /// Flash windows' flashrun processes: token -> its connection (None until it attaches).
    procs: HashMap<u32, Option<UnixStream>>,
    /// Connections from flashrun that haven't said who they are yet.
    pending: Vec<(UnixStream, Vec<u8>)>,
    next_proc: u32,
}

impl Fos {
    fn send_line(&mut self, v: &Value) {
        let mut line = serde_json::to_vec(v).unwrap_or_default();
        line.push(b'\n');
        self.out.extend(line);
    }

    fn add(&mut self, h: Handle) -> Value {
        let id = self.next;
        self.next += 1;
        self.handles.insert(id, h);
        num(id)
    }

    fn call(&mut self, op: &str, a: &[Value]) -> R {
        match op {
            "hello" => Ok(json!({"version": VERSION, "pid": std::process::id()})),
            "error" => Ok(json!(self.last_error)),
            "getenv" => Ok(std::env::var(need(s(a.first()), "name")?).map(Value::String).unwrap_or(Value::Null)),
            "cwd" => std::env::current_dir().map(|p| json!(p.to_string_lossy())).map_err(|e| err(e, "cwd")),
            "home" => Ok(json!(home())),
            "readText" | "read" => {
                let path = need(s(a.first()), "path")?;
                let max = n(a.get(1)).map(|m| m as usize).unwrap_or(MAX_READ).min(MAX_READ);
                let mut f = fs::File::open(&path).map_err(|e| err(e, &path))?;
                let mut buf = Vec::new();
                Read::by_ref(&mut f).take(max as u64).read_to_end(&mut buf).map_err(|e| err(e, &path))?;
                Ok(json!(if op == "readText" { String::from_utf8_lossy(&buf).into_owned() } else { B64.encode(buf) }))
            }
            "writeText" | "write" => {
                let path = need(s(a.first()), "path")?;
                let data = need(s(a.get(1)), "data")?;
                let bytes = if op == "writeText" { data.into_bytes() } else { B64.decode(data).map_err(|e| e.to_string())? };
                if b(a.get(2)) {
                    let mut f = fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| err(e, &path))?;
                    f.write_all(&bytes).map_err(|e| err(e, &path))?;
                } else {
                    let tmp = format!("{path}.fos-tmp");
                    fs::write(&tmp, &bytes).map_err(|e| err(e, &path))?;
                    fs::rename(&tmp, &path).map_err(|e| err(e, &path))?;
                }
                Ok(json!(true))
            }
            "list" => {
                let dir = need(s(a.first()), "dir")?;
                let mut out = Vec::new();
                for e in fs::read_dir(&dir).map_err(|e| err(e, &dir))?.flatten() {
                    let link = e.metadata().ok();
                    let Some(m) = fs::metadata(e.path()).ok().or_else(|| link.clone()) else { continue };
                    let mut o = meta_obj(&m, link.as_ref());
                    o.insert("name".into(), json!(e.file_name().to_string_lossy()));
                    out.push(Value::Object(o));
                }
                Ok(Value::Array(out))
            }
            "stat" => {
                let path = need(s(a.first()), "path")?;
                let link = fs::symlink_metadata(&path).map_err(|e| err(e, &path))?;
                let m = fs::metadata(&path).unwrap_or_else(|_| link.clone());
                Ok(Value::Object(meta_obj(&m, Some(&link))))
            }
            "lstat" => {
                let path = need(s(a.first()), "path")?;
                let l = fs::symlink_metadata(&path).map_err(|e| err(e, &path))?;
                Ok(Value::Object(meta_obj(&l, Some(&l))))
            }
            "mkdir" => {
                let p = need(s(a.first()), "path")?;
                let r = if matches!(a.get(1), Some(Value::Bool(false))) { fs::create_dir(&p) } else { fs::create_dir_all(&p) };
                r.map(|_| json!(true)).map_err(|e| err(e, &p))
            }
            "open" => {
                let path = need(s(a.first()), "path")?;
                let flags = s(a.get(1)).unwrap_or_else(|| "r".into());
                let has = |c: char| flags.contains(c);
                let append = has('a');
                if !has('r') && !has('w') && !append {
                    return Err(format!("fos.open: flags {flags:?} need r, w or a"));
                }
                let mut o = fs::OpenOptions::new();
                o.read(has('r')).write(has('w') && !append).append(append).truncate(has('t'));
                if has('x') { o.create_new(true); } else if has('c') { o.create(true); }
                let file = o.open(&path).map_err(|e| err(e, &path))?;
                Ok(self.add(Handle::File { file, append }))
            }
            "pread" => {
                use std::os::unix::fs::FileExt;
                let off = n(a.get(1)).unwrap_or(0.0).max(0.0) as u64;
                let len = (n(a.get(2)).unwrap_or(0.0).max(0.0) as usize).min(MAX_PREAD);
                self.with_file(a, |f, _| {
                    let mut buf = vec![0u8; len];
                    let mut got = 0;
                    while got < len {
                        match f.read_at(&mut buf[got..], off + got as u64) {
                            Ok(0) => break,
                            Ok(k) => got += k,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                    }
                    buf.truncate(got);
                    Ok(json!(B64.encode(buf)))
                })
            }
            "pwrite" => {
                use std::os::unix::fs::FileExt;
                let off = n(a.get(1)).unwrap_or(0.0).max(0.0) as u64;
                let data = B64.decode(need(s(a.get(2)), "data")?).map_err(|e| e.to_string())?;
                self.with_file(a, |f, append| {
                    if append {
                        let mut f = f;
                        f.write_all(&data)?;
                    } else {
                        f.write_all_at(&data, off)?;
                    }
                    Ok(num(data.len() as f64))
                })
            }
            "fstat" => self.with_file(a, |f, _| f.metadata().map(|m| Value::Object(meta_obj(&m, None)))),
            "ftruncate" => {
                let size = n(a.get(1)).unwrap_or(0.0).max(0.0) as u64;
                self.with_file(a, |f, _| f.set_len(size).map(|_| json!(true)))
            }
            "fsync" => self.with_file(a, |f, _| f.sync_all().map(|_| json!(true))),
            "truncate" => {
                let p = need(s(a.first()), "path")?;
                let size = n(a.get(1)).unwrap_or(0.0).max(0.0) as u64;
                fs::OpenOptions::new().write(true).open(&p).and_then(|f| f.set_len(size)).map(|_| json!(true)).map_err(|e| err(e, &p))
            }
            "symlink" => {
                let (target, path) = (need(s(a.first()), "target")?, need(s(a.get(1)), "path")?);
                std::os::unix::fs::symlink(&target, &path).map(|_| json!(true)).map_err(|e| err(e, &path))
            }
            "link" => {
                let (from, to) = (need(s(a.first()), "from")?, need(s(a.get(1)), "to")?);
                fs::hard_link(&from, &to).map(|_| json!(true)).map_err(|e| err(e, &to))
            }
            "readlink" => {
                let p = need(s(a.first()), "path")?;
                fs::read_link(&p).map(|t| json!(t.to_string_lossy())).map_err(|e| err(e, &p))
            }
            "utimes" => {
                let path = need(s(a.first()), "path")?;
                let ts = |v: Option<&Value>| match v {
                    Some(Value::Number(t)) => {
                        let t = t.as_f64().unwrap_or(0.0);
                        libc::timespec { tv_sec: t.floor() as libc::time_t, tv_nsec: ((t - t.floor()) * 1e9) as libc::c_long }
                    }
                    Some(Value::String(s)) if s == "now" => libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW },
                    _ => libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
                };
                let times = [ts(a.get(1)), ts(a.get(2))];
                let flags = if b(a.get(3)) { libc::AT_SYMLINK_NOFOLLOW } else { 0 };
                let c = std::ffi::CString::new(path.clone()).map_err(|e| e.to_string())?;
                if unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), flags) } == 0 {
                    Ok(json!(true))
                } else {
                    Err(err(std::io::Error::last_os_error(), &path))
                }
            }
            "unlink" => {
                let p = need(s(a.first()), "path")?;
                fs::remove_file(&p).map(|_| json!(true)).map_err(|e| err(e, &p))
            }
            "rmdir" => {
                let p = need(s(a.first()), "path")?;
                fs::remove_dir(&p).map(|_| json!(true)).map_err(|e| err(e, &p))
            }
            "rename" => {
                let (from, to) = (need(s(a.first()), "from")?, need(s(a.get(1)), "to")?);
                fs::rename(&from, &to).map(|_| json!(true)).map_err(|e| err(e, &from))
            }
            "remove" => {
                let p = need(s(a.first()), "path")?;
                let r = match fs::symlink_metadata(&p) {
                    Ok(m) if m.is_dir() => fs::remove_dir_all(&p),
                    _ => fs::remove_file(&p),
                };
                r.map(|_| json!(true)).map_err(|e| err(e, &p))
            }
            "exec" => exec(a),
            "spawn" => {
                let cmd = need(s(a.first()), "command")?;
                let mut c = Command::new("/bin/sh");
                c.arg("-c").arg(&cmd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
                unsafe { c.pre_exec(|| { libc::setsid(); Ok(()) }); }
                let child = c.spawn().map_err(|e| err(e, "sh"))?;
                let pid = child.id();
                self.spawned.push(child);
                Ok(num(pid))
            }
            "ptyOpen" => self.pty_open(a),
            "ptyResize" => {
                let h = n(a.first()).unwrap_or(0.0) as u32;
                let cols = n(a.get(1)).unwrap_or(80.0).clamp(2.0, 1000.0) as u16;
                let rows = n(a.get(2)).unwrap_or(24.0).clamp(2.0, 1000.0) as u16;
                match self.handles.get(&h) {
                    Some(Handle::Pty { master, .. }) => {
                        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
                        Ok(json!(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws) } == 0))
                    }
                    _ => Err(format!("no pty {h}")),
                }
            }
            "unixConnect" => {
                let path = need(s(a.first()), "path")?;
                let stream = UnixStream::connect(&path).map_err(|e| err(e, &path))?;
                stream.set_nonblocking(true).map_err(|e| err(e, &path))?;
                Ok(self.add(Handle::Unix { stream }))
            }
            "tcpListen" => {
                let port = n(a.first()).unwrap_or(0.0).clamp(0.0, 65535.0) as u16;
                let host = s(a.get(1)).unwrap_or_else(|| "127.0.0.1".into());
                let listener = TcpListener::bind((host.as_str(), port)).map_err(|e| err(e, &format!("{host}:{port}")))?;
                listener.set_nonblocking(true).map_err(|e| err(e, "listen"))?;
                Ok(self.add(Handle::Listener { listener }))
            }
            "tcpConnect" => {
                let host = s(a.first()).unwrap_or_else(|| "127.0.0.1".into());
                let port = n(a.get(1)).unwrap_or(80.0).clamp(1.0, 65535.0) as u16;
                let stream = TcpStream::connect((host.as_str(), port)).map_err(|e| err(e, &format!("{host}:{port}")))?;
                stream.set_nonblocking(true).map_err(|e| err(e, "connect"))?;
                let _ = stream.set_nodelay(true);
                Ok(self.add(Handle::Tcp { stream }))
            }
            "accept" => {
                let h = n(a.first()).unwrap_or(0.0) as u32;
                self.flagged.retain(|&x| x != h);
                let stream = match self.handles.get(&h) {
                    Some(Handle::Listener { listener }) => match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(num(0)),
                        Err(e) => return Err(err(e, "accept")),
                    },
                    _ => return Err(format!("handle {h} is not a listener")),
                };
                stream.set_nonblocking(true).map_err(|e| err(e, "accept"))?;
                let _ = stream.set_nodelay(true);
                Ok(self.add(Handle::Tcp { stream }))
            }
            "localPort" => {
                let h = n(a.first()).unwrap_or(0.0) as u32;
                match self.handles.get(&h) {
                    Some(Handle::Listener { listener }) => listener.local_addr().map(|a| num(a.port())).map_err(|e| err(e, "localPort")),
                    _ => Err(format!("handle {h} is not a listener")),
                }
            }
            "send" => {
                let h = n(a.first()).unwrap_or(0.0) as u32;
                let data = B64.decode(need(s(a.get(1)), "data")?).map_err(|e| e.to_string())?;
                let Some(handle) = self.handles.get_mut(&h) else { return Err(format!("no handle {h}")) };
                let mut off = 0;
                let start = Instant::now();
                while off < data.len() {
                    match handle.write(&data[off..]) {
                        Ok(k) => off += k,
                        Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                            if start.elapsed() > Duration::from_millis(500) { return Err("write timed out".into()); }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => return Err(err(e, "write")),
                    }
                }
                Ok(json!(true))
            }
            "procSpawn" => {
                let name = s(a.first()).unwrap_or_else(|| "flash".into());
                let t = self.next_proc;
                self.next_proc += 1;
                let child = Command::new("/usr/bin/flashrun")
                    .arg("--attach").arg(t.to_string()).arg(&name)
                    .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
                    .spawn().map_err(|e| err(e, "flashrun"))?;
                let pid = child.id();
                self.spawned.push(child);
                self.procs.insert(t, None);
                Ok(json!({"t": t, "pid": pid}))
            }
            "procClose" => {
                let t = n(a.first()).unwrap_or(0.0) as u32;
                self.procs.remove(&t); // dropping the connection: flashrun reads EOF and exits
                Ok(json!(true))
            }
            // Streams push their output; recv is for anything that asks anyway
            "recv" => Ok(json!("")),
            "close" => {
                let h = n(a.first()).unwrap_or(0.0) as u32;
                self.drop_handle(h);
                Ok(json!(true))
            }
            "status" => {
                let h = n(a.first()).unwrap_or(0.0) as u32;
                match self.handles.get_mut(&h) {
                    None => Ok(json!({"open": false})),
                    Some(Handle::Pty { child, exit, .. }) => {
                        if exit.is_none() {
                            if let Ok(Some(st)) = child.try_wait() { *exit = Some(code_of(st)); }
                        }
                        Ok(json!({"open": true, "pid": child.id(), "exitCode": *exit}))
                    }
                    Some(_) => Ok(json!({"open": true})),
                }
            }
            _ => Err(format!("unknown call fos.{op}")),
        }
    }

    fn with_file(&self, a: &[Value], f: impl FnOnce(&fs::File, bool) -> std::io::Result<Value>) -> R {
        let h = n(a.first()).unwrap_or(0.0) as u32;
        match self.handles.get(&h) {
            Some(Handle::File { file, append }) => f(file, *append).map_err(|e| err(e, "file")),
            Some(_) => Err(format!("handle {h} is not a file")),
            None => Err(format!("no handle {h} (os error 9)")),
        }
    }

    fn pty_open(&mut self, a: &[Value]) -> R {
        let cols = n(a.first()).unwrap_or(80.0).clamp(2.0, 1000.0) as u16;
        let rows = n(a.get(1)).unwrap_or(24.0).clamp(2.0, 1000.0) as u16;
        let cwd = s(a.get(2)).filter(|c| !c.is_empty());
        let shell_cmd = s(a.get(3)).filter(|c| !c.is_empty());
        let (mut m, mut sl) = (0, 0);
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        if unsafe { libc::openpty(&mut m, &mut sl, std::ptr::null_mut(), std::ptr::null(), &ws) } != 0 {
            return Err(err(std::io::Error::last_os_error(), "openpty"));
        }
        let master = unsafe { OwnedFd::from_raw_fd(m) };
        let slave = unsafe { OwnedFd::from_raw_fd(sl) };
        unsafe { libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC); }
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let mut c = match &shell_cmd {
            Some(cmd) => { let mut c = Command::new("/bin/sh"); c.arg("-c").arg(cmd); c }
            None => { let mut c = Command::new(&shell); c.arg("-l"); c }
        };
        let dir = cwd.map(std::path::PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(|| home().into());
        c.current_dir(dir);
        c.env("TERM", "xterm-256color").env("COLORTERM", "truecolor");
        let fd = slave.as_raw_fd();
        let dup = || slave.try_clone().map(Stdio::from).map_err(|e| err(e, "pty"));
        c.stdin(dup()?).stdout(dup()?).stderr(dup()?);
        unsafe {
            c.pre_exec(move || {
                libc::setsid();
                libc::ioctl(fd, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = c.spawn().map_err(|e| err(e, &shell))?;
        drop(slave);
        set_nonblocking(m);
        eprintln!("fosd: pty {cols}x{rows} pid {}", child.id());
        Ok(self.add(Handle::Pty { master: fs::File::from(master), child, exit: None }))
    }

    fn drop_handle(&mut self, h: u32) {
        if let Some(Handle::Pty { mut child, exit, master }) = self.handles.remove(&h) {
            drop(master); // the shell gets SIGHUP
            if exit.is_none() {
                std::thread::sleep(Duration::from_millis(20));
                if let Ok(None) = child.try_wait() {
                    let _ = child.kill();
                }
                let _ = child.wait();
            }
        }
    }

    /// Pushes what a stream has to say; false once it has ended.
    fn pump(&mut self, h: u32) -> bool {
        let mut buf = vec![0u8; CHUNK];
        let Some(handle) = self.handles.get_mut(&h) else { return false };
        let (got, ended) = match handle.read(&mut buf) {
            Ok(0) => (0, true),
            Ok(k) => (k, false),
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => (0, false),
            Err(_) => (0, true), // a pty whose processes have all gone reads EIO
        };
        if got > 0 {
            let d = B64.encode(&buf[..got]);
            self.send_line(&json!({"ev": "data", "h": h, "d": d}));
        }
        if ended {
            let mut code = Value::Null;
            if let Some(Handle::Pty { child, exit, .. }) = self.handles.get_mut(&h) {
                if exit.is_none() {
                    // its shell exits at about the same time its pty hangs up
                    let t = Instant::now();
                    while t.elapsed() < Duration::from_millis(300) {
                        if let Ok(Some(st)) = child.try_wait() { *exit = Some(code_of(st)); break; }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                code = json!(*exit);
            }
            self.send_line(&json!({"ev": "closed", "h": h, "code": code}));
        }
        !ended
    }
}

fn code_of(st: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0))
}

fn exec(a: &[Value]) -> R {
    let cmd = need(s(a.first()), "command")?;
    let timeout = Duration::from_millis(n(a.get(1)).unwrap_or(10_000.0).max(1.0) as u64);
    let mut child = Command::new("/bin/sh")
        .arg("-c").arg(&cmd)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| err(e, "sh"))?;
    let mut out = child.stdout.take().unwrap();
    let mut errp = child.stderr.take().unwrap();
    set_nonblocking(out.as_raw_fd());
    set_nonblocking(errp.as_raw_fd());
    let (mut so, mut se) = (Vec::new(), Vec::new());
    let start = Instant::now();
    let mut chunk = [0u8; 8192];
    let mut drain = |p: &mut dyn Read, v: &mut Vec<u8>| loop {
        match p.read(&mut chunk) {
            Ok(0) => break,
            Ok(k) => v.extend_from_slice(&chunk[..k]),
            Err(_) => break,
        }
    };
    let code = loop {
        drain(&mut out, &mut so);
        drain(&mut errp, &mut se);
        match child.try_wait() {
            Ok(Some(st)) => break code_of(st),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break -9;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(e) => return Err(err(e, "wait")),
        }
    };
    drain(&mut out, &mut so);
    drain(&mut errp, &mut se);
    Ok(json!({
        "code": code,
        "stdout": String::from_utf8_lossy(&so),
        "stderr": String::from_utf8_lossy(&se),
        "timedOut": code == -9,
    }))
}

/// The serial port, raw: every byte through unchanged, no echo, no line editing.
fn open_port(path: &str) -> std::io::Result<fs::File> {
    let f = fs::OpenOptions::new().read(true).write(true).custom_flags_noctty().open(path)?;
    let fd = f.as_raw_fd();
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) == 0 {
            libc::cfmakeraw(&mut t);
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(fd, libc::TCSANOW, &t);
        }
    }
    set_nonblocking(fd);
    Ok(f)
}

trait NoCtty {
    fn custom_flags_noctty(&mut self) -> &mut Self;
}
impl NoCtty for fs::OpenOptions {
    fn custom_flags_noctty(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.custom_flags(libc::O_NOCTTY)
    }
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "/dev/ttyACM0".into());
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN); }
    let mut port = loop {
        match open_port(&path) {
            Ok(p) => break p,
            Err(e) => {
                eprintln!("fosd: {path}: {e}; retrying");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    };
    eprintln!("fosd: serving fos {VERSION} on {path}");
    let mut fos = Fos { handles: HashMap::new(), next: 1, out: VecDeque::new(), last_error: String::new(), spawned: Vec::new(), flagged: Vec::new(),
                       procs: HashMap::new(), pending: Vec::new(), next_proc: 1 };
    let _ = std::fs::remove_file("/run/flashos.sock");
    let proc_listener = match UnixListener::bind("/run/flashos.sock") {
        Ok(l) => { let _ = l.set_nonblocking(true); Some(l) }
        Err(e) => { eprintln!("fosd: /run/flashos.sock: {e}"); None }
    };
    fos.send_line(&json!({"ev": "ready", "version": VERSION, "pid": std::process::id()}));
    let mut inbuf: Vec<u8> = Vec::new();
    let mut ended: Vec<u32> = Vec::new();
    loop {
        // what to watch: the port, and every live stream while the port keeps up
        let mut fds = vec![libc::pollfd {
            fd: port.as_raw_fd(),
            events: libc::POLLIN | if fos.out.is_empty() { 0 } else { libc::POLLOUT },
            revents: 0,
        }];
        let mut ids = Vec::new();
        let mut lids = Vec::new();
        for (&id, h) in &fos.handles {
            if fos.flagged.contains(&id) { continue; }
            if let Some(fd) = h.listener_fd() {
                lids.push((id, fds.len()));
                fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
            }
        }
        // flashrun: new connections, their first lines, and their hanging up
        let proc_at = fds.len();
        if let Some(l) = &proc_listener {
            fds.push(libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        let pend_at = fds.len();
        for (st, _) in &fos.pending {
            fds.push(libc::pollfd { fd: st.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        let procs_at = fds.len();
        let mut pids_order = Vec::new();
        for (&t, st) in &fos.procs {
            if let Some(st) = st {
                fds.push(libc::pollfd { fd: st.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                pids_order.push(t);
            }
        }
        let first_stream = fds.len();
        if fos.out.len() < OUT_HIGH {
            for (&id, h) in &fos.handles {
                if ended.contains(&id) { continue; }
                if let Some(fd) = h.stream_fd() {
                    fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
                    ids.push(id);
                }
            }
        }
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1000) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != ErrorKind::Interrupted { eprintln!("fosd: poll: {e}"); }
            continue;
        }
        // requests
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let mut buf = [0u8; 65536];
            loop {
                match port.read(&mut buf) {
                    Ok(0) => break,
                    Ok(k) => inbuf.extend_from_slice(&buf[..k]),
                    Err(_) => break,
                }
            }
            while let Some(nl) = inbuf.iter().position(|&c| c == b'\n') {
                let line: Vec<u8> = inbuf.drain(..=nl).collect();
                let req: Value = match serde_json::from_slice(&line[..line.len() - 1]) {
                    Ok(v) => v,
                    Err(_) => continue, // noise on the line
                };
                let id = req.get("i").cloned().unwrap_or(Value::Null);
                let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let args = req.get("a").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                let reply = match fos.call(&op, &args) {
                    Ok(v) => json!({"i": id, "r": v}),
                    Err(e) => {
                        fos.last_error = e.clone();
                        json!({"i": id, "r": null, "e": e})
                    }
                };
                fos.send_line(&reply);
                if op == "close" {
                    let h = n(args.first()).unwrap_or(0.0) as u32;
                    ended.retain(|&x| x != h);
                }
            }
        }
        // stream output
        for (k, &id) in ids.iter().enumerate() {
            if fds[first_stream + k].revents != 0 && !fos.pump(id) {
                ended.push(id);
            }
        }
        for &(id, at) in &lids {
            if fds[at].revents != 0 && fos.handles.contains_key(&id) {
                fos.flagged.push(id);
                fos.send_line(&json!({"ev": "acceptable", "h": id}));
            }
        }
        // flashrun
        if proc_listener.is_some() && fds[proc_at].revents != 0 {
            if let Some(l) = &proc_listener {
                while let Ok((st, _)) = l.accept() {
                    let _ = st.set_nonblocking(true);
                    fos.pending.push((st, Vec::new()));
                }
            }
        }
        let mut still = Vec::new();
        for (k, (mut st, mut buf)) in std::mem::take(&mut fos.pending).into_iter().enumerate() {
            if pend_at + k < procs_at && fds[pend_at + k].revents != 0 {
                let mut b = [0u8; 4096];
                match st.read(&mut b) {
                    Ok(0) => continue,
                    Ok(k) => buf.extend_from_slice(&b[..k]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => continue,
                }
            }
            if let Some(nl) = buf.iter().position(|&c| c == b'\n') {
                let line = String::from_utf8_lossy(&buf[..nl]).into_owned();
                let f: Vec<&str> = line.split('\t').collect();
                match f.as_slice() {
                    ["open", pid, path] => {
                        let t = fos.next_proc;
                        fos.next_proc += 1;
                        fos.procs.insert(t, Some(st));
                        let pid: u32 = pid.parse().unwrap_or(0);
                        fos.send_line(&json!({"ev": "swfOpen", "t": t, "pid": pid, "path": path}));
                    }
                    ["attach", t, _pid, _name] => {
                        let t: u32 = t.parse().unwrap_or(0);
                        // a window already closed: drop it, and flashrun exits
                        if let Some(slot) = fos.procs.get_mut(&t) { *slot = Some(st); }
                    }
                    _ => {}
                }
            } else if buf.len() < 8192 {
                still.push((st, buf));
            }
        }
        fos.pending = still;
        for (k, &t) in pids_order.iter().enumerate() {
            if fds[procs_at + k].revents == 0 { continue; }
            let gone = match fos.procs.get_mut(&t) {
                Some(Some(st)) => {
                    let mut b = [0u8; 256];
                    match st.read(&mut b) {
                        Ok(0) => true,
                        Ok(_) => false,
                        Err(e) => e.kind() != ErrorKind::WouldBlock,
                    }
                }
                _ => false,
            };
            if gone {
                fos.procs.remove(&t);
                fos.send_line(&json!({"ev": "procGone", "t": t}));
            }
        }
        fos.spawned.retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_)) | Err(_)));
        // replies and events out
        if !fos.out.is_empty() {
            let (a, b) = fos.out.as_slices();
            let chunk = if a.is_empty() { b } else { a };
            match port.write(chunk) {
                Ok(k) => { fos.out.drain(..k); }
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {}
                Err(e) => eprintln!("fosd: write: {e}"),
            }
        }
    }
}
