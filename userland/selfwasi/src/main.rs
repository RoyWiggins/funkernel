//! selfwasi IN.wasm OUT.wasm
//!
//! Turns every `wasi_snapshot_preview1.NAME` import into a function that calls
//! the module's own export `__vfs_NAME`, so the module implements WASI for
//! itself. The `__vfs_*` exports are then removed. Fails if an import has no
//! export or the signatures differ.
use std::collections::HashMap;
use walrus::{ExportItem, FunctionBuilder, FunctionId, GlobalKind, ImportKind, Module, ValType};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() != 3 {
        eprintln!("usage: selfwasi IN.wasm OUT.wasm");
        std::process::exit(2);
    }
    let mut m = Module::from_file(&a[1]).expect("read wasm");
    let mut vfs: HashMap<String, FunctionId> = HashMap::new();
    let mut vfs_exports = vec![];
    for e in m.exports.iter() {
        if let (Some(n), ExportItem::Function(f)) = (e.name.strip_prefix("__vfs_"), &e.item) {
            vfs.insert(n.to_string(), *f);
            vfs_exports.push(e.id());
        }
    }
    let imports: Vec<(String, FunctionId)> = m
        .imports
        .iter()
        .filter(|i| i.module == "wasi_snapshot_preview1")
        .filter_map(|i| match i.kind {
            ImportKind::Function(f) => Some((i.name.clone(), f)),
            _ => None,
        })
        .collect();
    let mut bad = false;
    for (name, f) in imports {
        let Some(&target) = vfs.get(&name) else {
            eprintln!("selfwasi: no export __vfs_{name}");
            bad = true;
            continue;
        };
        let (ti, tt) = (m.funcs.get(f).ty(), m.funcs.get(target).ty());
        if m.types.get(ti) != m.types.get(tt) {
            eprintln!("selfwasi: {name}: import is {:?}, __vfs_{name} is {:?}", m.types.get(ti), m.types.get(tt));
            bad = true;
            continue;
        }
        m.replace_imported_func(f, |(b, args)| {
            let mut body = b.func_body();
            for l in args {
                body.local_get(*l);
            }
            body.call(target);
        })
        .expect("replace import");
        eprintln!("selfwasi: {name} -> __vfs_{name}");
    }
    if bad {
        std::process::exit(1);
    }
    for e in vfs_exports {
        m.exports.delete(e);
    }
    // __get_sp / __set_sp: the host saves and restores the shadow stack
    // pointer around fibers it ends early.
    let sp = m
        .globals
        .iter()
        .find(|g| g.name.as_deref() == Some("__stack_pointer"))
        .or_else(|| m.globals.iter().find(|g| g.mutable && g.ty == ValType::I32 && matches!(g.kind, GlobalKind::Local(_))))
        .map(|g| g.id())
        .expect("no stack pointer global");
    let mut get = FunctionBuilder::new(&mut m.types, &[], &[ValType::I32]);
    get.func_body().global_get(sp);
    let get = get.finish(vec![], &mut m.funcs);
    m.exports.add("__get_sp", get);
    let v = m.locals.add(ValType::I32);
    let mut set = FunctionBuilder::new(&mut m.types, &[ValType::I32], &[]);
    set.func_body().local_get(v).global_set(sp);
    let set = set.finish(vec![v], &mut m.funcs);
    m.exports.add("__set_sp", set);
    m.emit_wasm_file(&a[2]).expect("write wasm");
}
