//! flashrun: a Flash movie or a Flash OS app as a Linux process.
//!
//!   flashrun MOVIE.swf          open the movie in a Flash OS window
//!   flashrun --attach T NAME    stand for the window fosd numbered T (NAME: its app)
//!
//! binfmt_misc runs flashrun for any executable file that starts with a SWF header
//! (FWS, CWS, ZWS), so `./game.swf` in a shell opens it too. flashrun tells fosd
//! (over /run/flashos.sock) and then waits: closing the window makes fosd hang
//! up, and flashrun exits 0. Killing flashrun (kill, Ctrl-C) closes the window.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

const SOCK: &str = "/run/flashos.sock";

fn name_process(name: &str) {
    // what ps and top show (15 bytes at most)
    let mut b: Vec<u8> = name.bytes().filter(|&c| c != 0).take(15).collect();
    b.push(0);
    unsafe { libc::prctl(libc::PR_SET_NAME, b.as_ptr() as libc::c_ulong, 0, 0, 0) };
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let line = match args.get(1).map(String::as_str) {
        Some("--attach") if args.len() >= 4 => {
            name_process(&args[3]);
            format!("attach\t{}\t{}\t{}\n", args[2], std::process::id(), args[3])
        }
        Some(path) if !path.starts_with("--") => {
            // absolute, but a link keeps its own name (the window and the process are called after it)
            if let Err(e) = std::fs::metadata(path) {
                eprintln!("flashrun: {path}: {e}");
                std::process::exit(2);
            }
            let p = std::path::Path::new(path);
            let joined = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
            let mut abs = std::path::PathBuf::new();
            for c in joined.components() {
                match c {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => { abs.pop(); }
                    other => abs.push(other),
                }
            }
            let stem = abs.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            name_process(&stem);
            format!("open\t{}\t{}\n", std::process::id(), abs.display())
        }
        _ => {
            eprintln!("usage: flashrun MOVIE.swf\n       (opens it in a Flash OS window; the process lasts as long as the window)");
            std::process::exit(2);
        }
    };
    let mut s = match UnixStream::connect(SOCK) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("flashrun: no Flash OS desktop to show it ({SOCK}: {e})");
            std::process::exit(1);
        }
    };
    if s.write_all(line.as_bytes()).is_err() {
        std::process::exit(1);
    }
    // until the window closes (fosd hangs up)
    let mut buf = [0u8; 64];
    loop {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}
