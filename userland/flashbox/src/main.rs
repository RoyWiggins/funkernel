//! flashbox: a small Unix userland for Flash. See vfs.rs for how the
//! WASI layer works and shell.rs for the shell.

mod host;
mod progs;
mod seed;
mod shell;
mod vfs;

static mut BOOT_MS: f64 = 0.0;
pub fn boot_ms() -> f64 {
    unsafe { BOOT_MS }
}

fn main() {
    unsafe { BOOT_MS = vfs::now_ms() };
    // A panicking program ends its own fiber, like a crashed process.
    std::panic::set_hook(Box::new(|info| {
        eprintln!("panic: {info}");
        std::process::exit(101);
    }));
    if vfs::st().host {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        let _ = std::env::set_current_dir(&home);
        // the embedding terminal may ask for a starting folder ("Terminal Here")
        if let Ok(serde_json::Value::String(d)) = host::call("flashbox_cwd", serde_json::json!([])) {
            if !d.is_empty() {
                let _ = std::env::set_current_dir(d);
            }
        }
        let uname = host::exec("uname -sr", 5000).map(|r| r.1.trim().to_string()).unwrap_or_default();
        println!("flashbox on {uname}: the shell and {} utilities run in Flash; anything else", progs::names().count());
        println!("runs on the host. Your files are the host's. Type `help` for more.\n");
    } else {
        let _ = std::env::set_current_dir(seed::HOME);
        if let Ok(m) = std::fs::read_to_string("/etc/motd") {
            print!("{m}\n");
        }
    }
    shell::Shell::new(vec!["sh".into()], true).interactive_loop();
}

/// Entry point of a spawned fiber: runs the job the shell queued.
#[no_mangle]
pub extern "C" fn fiber_entry(_id: i32) -> i32 {
    let argv = shell::take_job();
    progs::run(&argv)
}

// Asyncify buffers for the host's fibers (one per live fiber).
const FIBERS: usize = 8;
const FIBER_BUF: usize = 256 * 1024;
static mut FIBER_BUFS: [u8; FIBERS * FIBER_BUF] = [0; FIBERS * FIBER_BUF];

#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn fiber_bufs() -> i32 {
    unsafe { FIBER_BUFS.as_mut_ptr() as i32 }
}
#[no_mangle]
pub extern "C" fn fiber_buf_size() -> i32 {
    FIBER_BUF as i32
}
#[no_mangle]
pub extern "C" fn fiber_count() -> i32 {
    FIBERS as i32
}
