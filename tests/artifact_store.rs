//! The content-addressed artifact store end to end (`ROADMAP.md` §2.3): code
//! and heap snapshots persist through a directory-backed store and survive the
//! load → run → evict → reload churn, a fresh store over the same directory
//! (a new process), a corrupted file, and an artifact written by a host of the
//! other byte order.

use kataan::artifact::store::{ArtifactStore, DiskTrust, LoadOutcome, Stale, content_key};
use kataan::artifact::{ByteOrder, host_tag, host_tag_for};
use kataan::nbexec::Interp;
use kataan::parser::Parser;

fn compile(src: &str) -> Result<Vec<kataan::nbvm::FnProto>, kataan::nbvm::CompileError> {
    kataan::nbvm::compile_program(&Parser::parse_program(src).expect("parse"))
}

fn run(protos: &[kataan::nbvm::FnProto]) -> String {
    let mut realm = kataan::realm::Realm::new();
    let (v, out) = kataan::nbvm::run_program_capturing(&mut realm, protos, 0, &[]).expect("run");
    format!("{out}{}", realm.to_display_string(v))
}

fn scratch(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("kataan-store-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

const SRC: &str = "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } \
                   var acc = []; for (var i = 0; i < 8; i++) acc.push(fib(i)); acc.join()";

#[test]
fn bytecode_load_run_evict_reload() {
    let dir = scratch("code");
    let mut store = ArtifactStore::open_dir(&dir, DiskTrust::Verify).expect("dir");
    let (p, o) = store.load_bytecode(SRC, compile).unwrap();
    assert_eq!(o, LoadOutcome::Compiled);
    let expected = run(&p);
    assert_eq!(expected, "0,1,1,2,3,5,8,13");

    // Evict the memory tier: the reload reads the file back (verified).
    assert!(store.evict(content_key(SRC.as_bytes())));
    let (p, o) = store.load_bytecode(SRC, compile).unwrap();
    assert_eq!(o, LoadOutcome::Hit);
    assert_eq!(run(&p), expected);
    assert_eq!(store.stats().disk_reads, 1);
    // Memory hit now.
    let (p, o) = store.load_bytecode(SRC, compile).unwrap();
    assert_eq!(o, LoadOutcome::Hit);
    assert_eq!(run(&p), expected);
    assert_eq!(store.stats().compiles, 1);

    // A new process over the same directory: no compile.
    let mut again = ArtifactStore::open_dir(&dir, DiskTrust::Checksum).expect("dir");
    let (p, o) = again.load_bytecode(SRC, compile).unwrap();
    assert_eq!(o, LoadOutcome::Hit);
    assert_eq!(run(&p), expected);
    assert_eq!(again.stats().compiles, 0);

    // A torn / bit-rotted file: recompiled and rewritten.
    let file = dir.join(format!(
        "{:016x}-{:08x}.kta",
        content_key(SRC.as_bytes()),
        host_tag()
    ));
    let mut bytes = std::fs::read(&file).unwrap();
    bytes.truncate(bytes.len() - 3);
    std::fs::write(&file, &bytes).unwrap();
    let mut third = ArtifactStore::open_dir(&dir, DiskTrust::Verify).expect("dir");
    let (p, o) = third.load_bytecode(SRC, compile).unwrap();
    assert_eq!(o, LoadOutcome::Recompiled(Stale::Corrupt));
    assert_eq!(run(&p), expected);
    let mut fourth = ArtifactStore::open_dir(&dir, DiskTrust::Verify).expect("dir");
    assert_eq!(
        fourth.load_bytecode(SRC, compile).unwrap().1,
        LoadOutcome::Hit
    );

    // Purge removes the file: the next load compiles.
    fourth.purge(content_key(SRC.as_bytes()));
    assert_eq!(
        fourth.load_bytecode(SRC, compile).unwrap().1,
        LoadOutcome::Compiled
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn foreign_host_artifact_is_converted_and_recached() {
    let dir = scratch("foreign");
    let other = ByteOrder::native().swapped();
    // Another host (same family, other byte order) populated the directory.
    {
        let mut theirs = ArtifactStore::open_dir(&dir, DiskTrust::Verify).expect("dir");
        let protos = compile(SRC).unwrap();
        theirs.insert(
            content_key(SRC.as_bytes()),
            host_tag_for(other),
            &kataan::bytecode::serialize_in(&protos, other),
        );
    }
    let mut ours = ArtifactStore::open_dir(&dir, DiskTrust::Verify).expect("dir");
    let (p, o) = ours.load_bytecode(SRC, compile).unwrap();
    assert_eq!(o, LoadOutcome::Converted);
    assert_eq!(run(&p), "0,1,1,2,3,5,8,13");
    // Re-cached natively on disk: a fresh store hits without converting.
    let mut later = ArtifactStore::open_dir(&dir, DiskTrust::Verify).expect("dir");
    assert_eq!(
        later.load_bytecode(SRC, compile).unwrap().1,
        LoadOutcome::Hit
    );
    assert_eq!(later.stats().conversions, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `g.next().value`.
fn step(c: &mut kataan::nbexec::Ctx<'_>, g: kataan::nanbox::NanBox) -> kataan::nanbox::NanBox {
    let next = c.get(g, "next").unwrap();
    let r = c.call(next, g, &[]).unwrap();
    c.get(r, "value").unwrap()
}

#[test]
fn heap_snapshot_persists_through_the_store() {
    let program = Box::leak(Box::new(
        Parser::parse_program(
            "function* ids(p) { let n = 0; for (;;) yield p + (n++); } \
             var g = ids('id-'); g.next(); g.next(); g",
        )
        .expect("parse"),
    ));
    let dir = scratch("heap");
    let mut store = ArtifactStore::open_dir(&dir, DiskTrust::Verify).expect("dir");

    let mut a = Interp::new();
    let g = a.run(program).expect("run");
    let key = store
        .put_snapshot(&a.snapshot(&[g]).expect("snapshot"))
        .expect("put");
    let want = a.with_ctx(|c| step(c, g));
    let want = a.display(want);
    drop(a);

    store.evict(key);
    let (bytes, o) = store.load_snapshot(key).expect("reload");
    assert_eq!(o, LoadOutcome::Hit);
    let mut b = Interp::new();
    b.run(program).expect("run");
    let g2 = b.restore_snapshot(&bytes).expect("restore")[0];
    let got = b.with_ctx(|c| step(c, g2));
    assert_eq!(b.display(got), want);
    assert_eq!(want, "id-2");

    // The other byte order's copy is converted once on load.
    let snap = kataan::snapshot::deserialize(&bytes).unwrap();
    let other = ByteOrder::native().swapped();
    let foreign = kataan::snapshot::serialize_in(&snap, other);
    let fkey = store.put_snapshot(&foreign).expect("put foreign");
    let (native, o) = store.load_snapshot(fkey).expect("convert");
    assert_eq!(o, LoadOutcome::Converted);
    assert_eq!(&*native, &*bytes);
    assert_eq!(store.load_snapshot(fkey).unwrap().1, LoadOutcome::Hit);
    let _ = std::fs::remove_dir_all(&dir);
}
