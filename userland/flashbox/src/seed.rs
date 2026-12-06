//! The initial file system and environment.

use crate::vfs::{Dev, Node, State, ROOT};

pub const HOME: &str = "/home/user";
pub const COLUMNS: usize = 96;

const MOTD: &str = "\
Welcome to flashbox: a Unix userland running in Flash.

There is no kernel and no CPU emulator here. The shell, the file system and
the utilities (uutils coreutils) are Rust compiled to WebAssembly, then to
AVM2 bytecode by wasm2flash. Files live in memory and vanish on reload.

Try:  ls -l /bin   cat notes.txt | sort | uniq -c   seq 10 | tac | head -3
      echo $((6*7))   for f in *; do wc -l $f; done   help
";

const NOTES: &str = "\
apples
pears
apples
plums
pears
apples
";

const HELLO_SH: &str = "\
#!/bin/sh
# A shell script: run it with ./hello.sh or sh hello.sh
name=${1:-world}
echo \"hello, $name\"
for i in 1 2 3; do
  echo \"  line $i of $(seq 3 | wc -l)\"
done
";

pub fn populate(s: &mut State) {
    for d in ["bin", "dev", "etc", "home/user", "tmp", "usr/share/doc", "var/log"] {
        s.mkdir_p(d);
    }
    let dev = s.resolve(ROOT, "dev", true).unwrap();
    for (name, d) in [("null", Dev::Null), ("zero", Dev::Zero), ("urandom", Dev::Random), ("random", Dev::Random), ("tty", Dev::Tty)] {
        s.create_at(dev, name, Node::Dev(d)).unwrap();
    }
    let bin = s.resolve(ROOT, "bin", true).unwrap();
    for name in crate::progs::names() {
        let _ = s.create_at(bin, name, Node::File(format!("#!flashbox {name}\n").into_bytes()));
    }
    let files: &[(&str, &str)] = &[
        ("/etc/motd", MOTD),
        ("/etc/hostname", "flash\n"),
        ("/etc/os-release", "NAME=\"flashbox\"\nPRETTY_NAME=\"flashbox (Flash Player userland)\"\nID=flashbox\nVERSION_ID=0.1\n"),
        ("/etc/passwd", "root:x:0:0:root:/root:/bin/sh\nuser:x:1000:1000:user:/home/user:/bin/sh\n"),
        ("/etc/shells", "/bin/sh\n"),
        ("/home/user/notes.txt", NOTES),
        ("/home/user/hello.sh", HELLO_SH),
        ("/usr/share/doc/README", "flashbox: see `help` for the list of commands.\n"),
    ];
    for (p, c) in files {
        s.write_file(p, c.as_bytes()).unwrap();
    }
    s.env = vec![
        format!("HOME={HOME}"),
        "PATH=/bin".into(),
        "USER=user".into(),
        "LOGNAME=user".into(),
        "SHELL=/bin/sh".into(),
        "HOSTNAME=flash".into(),
        "TERM=dumb".into(),
        format!("COLUMNS={COLUMNS}"),
        "LINES=36".into(),
        "LANG=C.UTF-8".into(),
        "TZ=UTC".into(),
        format!("PWD={HOME}"),
    ];
}
