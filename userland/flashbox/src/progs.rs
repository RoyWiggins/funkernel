//! The programs: uutils coreutils plus a few small extras, all called in-process.

use std::ffi::OsString;
use std::io::{BufRead, Read, Write};

macro_rules! uutils {
    ($($name:literal => $krate:ident),* $(,)?) => {
        const UU: &[&str] = &[$($name),*];
        fn run_uu(name: &str, argv: &[String]) -> Option<i32> {
            let args = || argv.iter().map(OsString::from).collect::<Vec<_>>().into_iter();
            if !UU.contains(&name) {
                return None;
            }
            // what uutils' multicall binary does before each utility
            uucore::set_argv(args().collect());
            let _ = uucore::locale::setup_localization(if name == "[" { "test" } else { name });
            Some(match name {
                $($name => $krate::uumain(args()),)*
                _ => return None,
            })
        }
    };
}

uutils! {
    "base64" => uu_base64, "basename" => uu_basename, "cat" => uu_cat, "cksum" => uu_cksum,
    "comm" => uu_comm, "cp" => uu_cp, "cut" => uu_cut, "date" => uu_date, "dd" => uu_dd,
    "dirname" => uu_dirname, "echo" => uu_echo, "expand" => uu_expand, "expr" => uu_expr,
    "factor" => uu_factor, "false" => uu_false, "fmt" => uu_fmt, "fold" => uu_fold,
    "head" => uu_head, "join" => uu_join, "ln" => uu_ln, "ls" => uu_ls, "md5sum" => uu_md5sum,
    "mkdir" => uu_mkdir, "mktemp" => uu_mktemp, "mv" => uu_mv, "nl" => uu_nl,
    "numfmt" => uu_numfmt, "od" => uu_od, "paste" => uu_paste, "printenv" => uu_printenv,
    "printf" => uu_printf, "pwd" => uu_pwd, "readlink" => uu_readlink, "realpath" => uu_realpath,
    "rm" => uu_rm, "rmdir" => uu_rmdir, "seq" => uu_seq, "sha256sum" => uu_sha256sum,
    "shuf" => uu_shuf, "sleep" => uu_sleep, "sort" => uu_sort, "split" => uu_split,
    "sum" => uu_sum, "tac" => uu_tac, "tail" => uu_tail, "tee" => uu_tee, "test" => uu_test,
    "[" => uu_test, "touch" => uu_touch, "tr" => uu_tr, "true" => uu_true,
    "truncate" => uu_truncate, "tsort" => uu_tsort, "uname" => uu_uname,
    "unexpand" => uu_unexpand, "uniq" => uu_uniq, "wc" => uu_wc, "yes" => uu_yes,
}

const EXTRA: &[&str] = &["grep", "find", "xargs", "whoami", "hostname", "clear", "uptime", "sh"];

/// Every command that lives in /bin.
pub fn names() -> impl Iterator<Item = &'static str> {
    UU.iter().chain(EXTRA.iter()).copied().filter(|n| *n != "[")
}

pub fn exists(name: &str) -> bool {
    name == "[" || names().any(|n| n == name)
}

/// Runs a program by name in this fiber. argv[0] is the name.
pub fn run(argv: &[String]) -> i32 {
    let name = argv[0].rsplit('/').next().unwrap_or("").to_string();
    let code = match name.as_str() {
        "grep" => grep(argv),
        "find" => find(argv),
        "xargs" => xargs(argv),
        "whoami" => {
            println!("{}", std::env::var("USER").unwrap_or_else(|_| "user".into()));
            0
        }
        "hostname" => {
            print!("{}", std::fs::read_to_string("/etc/hostname").unwrap_or_else(|_| "flash\n".into()));
            0
        }
        "clear" => {
            print!("{}", if crate::vfs::st().ansi { "\x1b[H\x1b[2J\x1b[3J" } else { "\x0c" });
            0
        }
        "uptime" => {
            let s = (crate::vfs::now_ms() - crate::boot_ms()) / 1000.0;
            println!("up {}:{:02}:{:02}, 1 user", (s / 3600.0) as u64, (s / 60.0) as u64 % 60, s as u64 % 60);
            0
        }
        "sh" => crate::shell::sh_main(argv),
        n => match run_uu(n, argv) {
            Some(c) => c,
            None => {
                eprintln!("{n}: command not found");
                127
            }
        },
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    code
}

// ---- grep ----
fn grep(argv: &[String]) -> i32 {
    let (mut inv, mut icase, mut num, mut count, mut list, mut quiet, mut only, mut word, mut fixed, mut rec) =
        (false, false, false, false, false, false, false, false, false, false);
    let mut with_name: Option<bool> = None;
    let mut pattern: Option<String> = None;
    let mut files = vec![];
    let mut it = argv[1..].iter();
    let mut opts_done = false;
    while let Some(a) = it.next() {
        if !opts_done && a == "--" {
            opts_done = true;
        } else if !opts_done && a == "-e" {
            pattern = it.next().cloned();
        } else if !opts_done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'v' => inv = true,
                    'i' => icase = true,
                    'n' => num = true,
                    'c' => count = true,
                    'l' => list = true,
                    'q' => quiet = true,
                    'o' => only = true,
                    'w' => word = true,
                    'F' => fixed = true,
                    'E' | 'G' => {}
                    'r' | 'R' => rec = true,
                    'H' => with_name = Some(true),
                    'h' => with_name = Some(false),
                    _ => {
                        eprintln!("grep: unknown option -{c}\nusage: grep [-vinclqowFrHh] PATTERN [FILE...]");
                        return 2;
                    }
                }
            }
        } else if pattern.is_none() {
            pattern = Some(a.clone());
        } else {
            files.push(a.clone());
        }
    }
    let Some(pat) = pattern else {
        eprintln!("usage: grep [-vinclqowFrHh] PATTERN [FILE...]");
        return 2;
    };
    let mut src = if fixed { regex::escape(&pat) } else { pat.replace("\\<", "\\b").replace("\\>", "\\b") };
    if word {
        src = format!(r"\b(?:{src})\b");
    }
    let re = match regex::RegexBuilder::new(&src).case_insensitive(icase).build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("grep: bad pattern: {e}");
            return 2;
        }
    };
    if rec {
        if files.is_empty() {
            files.push(".".into());
        }
        let mut all = vec![];
        for f in &files {
            walk(std::path::Path::new(f), 0, usize::MAX, &mut |p, is_dir| {
                if !is_dir {
                    all.push(p.to_string());
                }
            });
        }
        files = all;
    }
    let show_name = with_name.unwrap_or(files.len() > 1);
    let mut found = false;
    let out = std::io::stdout();
    let mut out = out.lock();
    let mut search = |name: &str, r: &mut dyn BufRead| -> bool {
        let mut n = 0;
        let mut matched = 0;
        let mut buf = String::new();
        loop {
            buf.clear();
            match r.read_line(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            n += 1;
            let line = buf.trim_end_matches('\n');
            if re.is_match(line) != inv {
                matched += 1;
                if quiet || list || count {
                    if quiet || list {
                        break;
                    }
                    continue;
                }
                let prefix = format!("{}{}", if show_name { format!("{name}:") } else { String::new() }, if num { format!("{n}:") } else { String::new() });
                let res = if only && !inv {
                    re.find_iter(line).try_for_each(|m| writeln!(out, "{prefix}{}", m.as_str()))
                } else {
                    writeln!(out, "{prefix}{line}")
                };
                if res.is_err() {
                    break;
                }
            }
        }
        if count {
            let _ = if show_name { writeln!(out, "{name}:{matched}") } else { writeln!(out, "{matched}") };
        }
        if list && matched > 0 {
            let _ = writeln!(out, "{name}");
        }
        matched > 0
    };
    let mut status = 1;
    if files.is_empty() {
        found = search("(standard input)", &mut std::io::stdin().lock());
    } else {
        for f in &files {
            match std::fs::File::open(f) {
                Ok(fh) => {
                    if search(f, &mut std::io::BufReader::new(fh)) {
                        found = true;
                        if quiet {
                            break;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("grep: {f}: {e}");
                    status = 2;
                }
            }
        }
    }
    if found {
        0
    } else {
        status
    }
}

// ---- find ----
pub fn walk(p: &std::path::Path, depth: usize, max: usize, f: &mut dyn FnMut(&str, bool)) {
    let is_dir = std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false);
    f(&p.to_string_lossy(), is_dir);
    if is_dir && depth < max {
        if let Ok(rd) = std::fs::read_dir(p) {
            let mut names: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
            names.sort();
            for n in names {
                walk(&p.join(n), depth + 1, max, f);
            }
        }
    }
}

fn find(argv: &[String]) -> i32 {
    let mut roots = vec![];
    let mut name: Option<String> = None;
    let mut ty: Option<char> = None;
    let mut maxd = usize::MAX;
    let mut i = 1;
    while i < argv.len() {
        match argv[i].as_str() {
            "-name" | "-iname" => {
                i += 1;
                name = argv.get(i).map(|s| if argv[i - 1] == "-iname" { s.to_lowercase() } else { s.clone() });
            }
            "-type" => {
                i += 1;
                ty = argv.get(i).and_then(|s| s.chars().next());
            }
            "-maxdepth" => {
                i += 1;
                maxd = argv.get(i).and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
            }
            "-print" => {}
            a if a.starts_with('-') => {
                eprintln!("find: unknown predicate {a} (supported: -name -iname -type f|d -maxdepth N)");
                return 1;
            }
            a => roots.push(a.to_string()),
        }
        i += 1;
    }
    if roots.is_empty() {
        roots.push(".".into());
    }
    let icase = argv.iter().any(|a| a == "-iname");
    let mut status = 0;
    for r in roots {
        if std::fs::symlink_metadata(&r).is_err() {
            eprintln!("find: '{r}': No such file or directory");
            status = 1;
            continue;
        }
        walk(std::path::Path::new(&r), 0, maxd, &mut |p, is_dir| {
            if let Some(t) = ty {
                if (t == 'd') != is_dir {
                    return;
                }
            }
            if let Some(n) = &name {
                let base = p.rsplit('/').next().unwrap_or(p);
                let base = if icase { base.to_lowercase() } else { base.to_string() };
                if !crate::shell::glob_match(n, &base) {
                    return;
                }
            }
            println!("{p}");
        });
    }
    status
}

// ---- xargs ----
fn xargs(argv: &[String]) -> i32 {
    let mut cmd: Vec<String> = argv[1..].to_vec();
    let mut per = usize::MAX;
    if cmd.first().map(|s| s.as_str()) == Some("-n") && cmd.len() > 1 {
        per = cmd[1].parse().unwrap_or(usize::MAX).max(1);
        cmd.drain(..2);
    }
    if cmd.is_empty() {
        cmd.push("echo".into());
    }
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let words: Vec<String> = input.split_whitespace().map(String::from).collect();
    let mut status = 0;
    for chunk in words.chunks(per.min(words.len().max(1))) {
        let mut a = cmd.clone();
        a.extend(chunk.iter().cloned());
        if run(&a) != 0 {
            status = 123;
        }
    }
    status
}
