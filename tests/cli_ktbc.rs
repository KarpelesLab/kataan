//! Compiled scripts on the command line: `kataan compile` (a hosted script
//! artifact by default, `--bare` for the bare-tier `KTBC`), `kataan run
//! X.ktbc` (either kind, loaded lazily), and the code cache (`--cache-dir` /
//! `KATAAN_CACHE_DIR`) behind `kataan run FILE`.
//!
//! The property every test checks: a script run from bytecode — an artifact
//! or a cache entry — prints exactly what the same script run from source
//! prints.
#![cfg(feature = "cli")]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Out {
    stdout: String,
    stderr: String,
    ok: bool,
}

fn kataan(args: &[&str], envs: &[(&str, &str)]) -> Out {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(args)
        .envs(envs.iter().copied())
        .env_remove("KATAAN_CACHE_DIR")
        .output()
        .expect("spawn kataan");
    Out {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        ok: out.status.success(),
    }
}

/// A fresh scratch directory for one test.
fn scratch(tag: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("cli-ktbc-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn s(p: &Path) -> &str {
    p.to_str().expect("utf-8 path")
}

fn decorator_fixture(name: &str) -> String {
    format!("{}/testdata/decorators/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// Compiles `src` to `out` (extra `flags` passed through), asserting success.
fn compile(src: &str, out: &Path, flags: &[&str]) {
    let mut args = vec!["compile", src, "-o", s(out)];
    args.extend_from_slice(flags);
    let r = kataan(&args, &[]);
    assert!(r.ok, "compile {src}: {}", r.stderr);
}

/// Decorated classes run from a compiled artifact exactly as from source:
/// the hosted artifact carries the whole language, decorators included
/// (their `Op::Decorator` steps run in the host, as for source).
#[test]
fn decorated_classes_run_from_an_artifact() {
    let dir = scratch("decorators");
    for name in ["semantics", "elements", "contexts"] {
        let js = decorator_fixture(&format!("{name}.js"));
        let want = std::fs::read_to_string(decorator_fixture(&format!("{name}.out"))).unwrap();
        let from_source = kataan(&["run", &js], &[]);
        assert_eq!(from_source.stdout, want, "{name} from source");
        let art = dir.join(format!("{name}.ktbc"));
        compile(&js, &art, &[]);
        for envs in [&[][..], &[("KATAAN_JIT", "eager")][..]] {
            let r = kataan(&["run", s(&art)], envs);
            assert_eq!(
                r.stdout, want,
                "{name} from its artifact {envs:?}: {}",
                r.stderr
            );
        }
        // Without the embedded source, only `toString` texts could differ.
        let bare_src = dir.join(format!("{name}-nosrc.ktbc"));
        compile(&js, &bare_src, &["--no-source"]);
        let r = kataan(&["run", s(&bare_src)], &[]);
        assert_eq!(r.stdout, want, "{name} --no-source: {}", r.stderr);
    }
}

/// The bare tier (no host interpreter) still refuses a decorated class at
/// compile time — it has no class lowering for the decorated form, nor the
/// host the steps run in — and still runs what it supports.
#[test]
fn bare_artifacts_keep_their_subset() {
    let dir = scratch("bare");
    let deco = dir.join("deco.js");
    std::fs::write(&deco, "function d(c) { return c; }\n@d class C {}\n").unwrap();
    let r = kataan(
        &[
            "compile",
            s(&deco),
            "-o",
            s(&dir.join("deco.ktbc")),
            "--bare",
        ],
        &[],
    );
    assert!(!r.ok);
    assert!(r.stderr.contains("decorated class"), "stderr: {}", r.stderr);

    let plain = dir.join("plain.js");
    std::fs::write(
        &plain,
        "function sq(x) { return x * x; }\nvar t = 0;\nfor (var i = 0; i < 5; i++) t += sq(i);\nconsole.log(t);\nt * 2\n",
    )
    .unwrap();
    let art = dir.join("plain.ktbc");
    compile(s(&plain), &art, &["--bare"]);
    let bare = kataan(&["run", s(&art)], &[]);
    assert!(bare.ok, "{}", bare.stderr);
    let hosted_art = dir.join("plain-hosted.ktbc");
    compile(s(&plain), &hosted_art, &[]);
    let hosted = kataan(&["run", s(&hosted_art)], &[]);
    let source = kataan(&["run", s(&plain)], &[]);
    assert_eq!(bare.stdout, "30\n60\n");
    assert_eq!(hosted.stdout, source.stdout);
    assert_eq!(source.stdout, "30\n60\n");
}

/// A hosted artifact is a full `kataan run` script: the host runtime and
/// event loop, `process.argv`, global declarations of every kind, Annex B
/// block functions, `Function.prototype.toString`, an uncaught throw's exit.
#[test]
fn hosted_artifacts_run_like_their_source() {
    let dir = scratch("hosted");
    let js = dir.join("app.js");
    std::fs::write(
        &js,
        "var v = 1; let l = 2; const c = 3; class K { static m() { return 'k'; } }\n\
         function f(a, b) { return a + b; }\n\
         { function annexB() { return 'b'; } }\n\
         setTimeout(() => console.log('timer', v + l + c, K.m(), annexB()), 0);\n\
         Promise.resolve().then(() => console.log('micro'));\n\
         console.log(typeof globalThis.v, typeof globalThis.l, f.toString());\n\
         console.log(process.argv.slice(2).join(','));\n",
    )
    .unwrap();
    let art = dir.join("app.ktbc");
    compile(s(&js), &art, &[]);
    let from_art = kataan(&["run", s(&art), "x", "y"], &[]);
    // (A source file given arguments runs as CommonJS, like Node; an
    // artifact is always a Script — compare against the argument-less run.)
    let from_src = kataan(&["run", s(&js)], &[]);
    assert!(from_art.ok, "{}", from_art.stderr);
    assert_eq!(from_art.stdout.replace("x,y\n", "\n"), from_src.stdout);
    assert_eq!(
        from_art.stdout,
        "number undefined function f(a, b) { return a + b; }\nx,y\nmicro\ntimer 6 k b\n"
    );

    let boom = dir.join("boom.js");
    std::fs::write(
        &boom,
        "console.log('before');\nthrow new RangeError('late');\n",
    )
    .unwrap();
    let art = dir.join("boom.ktbc");
    compile(s(&boom), &art, &[]);
    let r = kataan(&["run", s(&art)], &[]);
    assert!(!r.ok);
    assert_eq!(r.stdout, "before\n");
    assert!(r.stderr.contains("RangeError: late"), "{}", r.stderr);
}

/// A damaged artifact is refused before anything runs.
#[test]
fn damaged_artifacts_are_refused() {
    let dir = scratch("damaged");
    let js = dir.join("a.js");
    std::fs::write(&js, "console.log('hi');\n").unwrap();
    let art = dir.join("a.ktbc");
    compile(s(&js), &art, &[]);
    let mut bytes = std::fs::read(&art).unwrap();
    let n = bytes.len();
    bytes[n - 3] ^= 0x5a;
    std::fs::write(&art, &bytes).unwrap();
    let r = kataan(&["run", s(&art)], &[]);
    assert!(!r.ok);
    assert_eq!(r.stdout, "");
    assert!(
        r.stderr.contains("invalid bytecode artifact"),
        "{}",
        r.stderr
    );
    bytes.truncate(30);
    std::fs::write(&art, &bytes).unwrap();
    let r = kataan(&["run", s(&art)], &[]);
    assert!(!r.ok && r.stdout.is_empty());
}

/// The code cache: a first run compiles and caches, a second runs the cached
/// bytecode (no parse, no compile), both printing the same; an edited script
/// misses; a corrupt entry is replaced; the flag and the variable both work.
#[test]
fn code_cache_reuses_bytecode_across_runs() {
    let dir = scratch("cache");
    let cache = dir.join("cache");
    let js = dir.join("s.js");
    std::fs::write(
        &js,
        "function g(n) { return n < 2 ? n : g(n - 1) + g(n - 2); }\nconsole.log(g(15), g.toString().length);\n",
    )
    .unwrap();
    let trace = [("KATAAN_CACHE_TRACE", "1")];
    let want = kataan(&["run", s(&js)], &[]).stdout;
    assert_eq!(want, "610 57\n");

    let flag = format!("--cache-dir={}", s(&cache));
    let first = kataan(&["run", &flag, s(&js)], &trace);
    assert_eq!(first.stdout, want);
    assert!(first.stderr.contains("code cache miss"), "{}", first.stderr);
    let second = kataan(&["run", "--cache-dir", s(&cache), s(&js)], &trace);
    assert_eq!(second.stdout, want);
    assert!(
        second.stderr.contains("code cache hit"),
        "{}",
        second.stderr
    );
    let envs = [("KATAAN_CACHE_TRACE", "1"), ("KATAAN_CACHE_DIR", s(&cache))];
    let via_env = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", s(&js)])
        .envs(envs)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&via_env.stdout), want);
    assert!(String::from_utf8_lossy(&via_env.stderr).contains("code cache hit"));

    // An edited script is another entry.
    std::fs::write(&js, "console.log('edited');\n").unwrap();
    let edited = kataan(&["run", "--cache-dir", s(&cache), s(&js)], &trace);
    assert_eq!(edited.stdout, "edited\n");
    assert!(edited.stderr.contains("code cache miss"));

    // Corrupt every entry: the next run recompiles, then hits again.
    for e in std::fs::read_dir(&cache).unwrap() {
        let p = e.unwrap().path();
        let mut b = std::fs::read(&p).unwrap();
        let n = b.len();
        b[n / 2] ^= 0xff;
        std::fs::write(&p, b).unwrap();
    }
    let healed = kataan(&["run", "--cache-dir", s(&cache), s(&js)], &trace);
    assert_eq!(healed.stdout, "edited\n");
    assert!(
        healed.stderr.contains("code cache miss"),
        "{}",
        healed.stderr
    );
    let again = kataan(&["run", "--cache-dir", s(&cache), s(&js)], &trace);
    assert!(again.stderr.contains("code cache hit"));

    // A decorated class through the cache, both runs.
    let deco = decorator_fixture("semantics.js");
    let want = std::fs::read_to_string(decorator_fixture("semantics.out")).unwrap();
    for _ in 0..2 {
        let r = kataan(&["run", "--cache-dir", s(&cache), &deco], &[]);
        assert_eq!(r.stdout, want, "{}", r.stderr);
    }
}

/// A cache hit names the script that runs now in its stack frames: the entry
/// is keyed by content, so the same text under two paths shows each path.
#[test]
fn cached_scripts_name_their_path_in_stack_traces() {
    let dir = scratch("stack");
    let cache = dir.join("cache");
    let src = "function f() {\n  return new Error('x').stack;\n}\nconsole.log(f());\n";
    let a = dir.join("a.js");
    let b = dir.join("b.js");
    std::fs::write(&a, src).expect("write a");
    std::fs::write(&b, src).expect("write b");
    let trace = [("KATAAN_CACHE_TRACE", "1")];
    for (file, name, hit) in [
        (&a, "a.js", "miss"),
        (&a, "a.js", "hit"),
        (&b, "b.js", "hit"),
    ] {
        let r = kataan(&["run", "--cache-dir", s(&cache), s(file)], &trace);
        assert!(r.ok, "{}", r.stderr);
        assert!(
            r.stderr.contains(&format!("code cache {hit}")),
            "{}",
            r.stderr
        );
        assert!(
            r.stdout.contains(&format!("{name}:2:10)")),
            "{name}: {}",
            r.stdout
        );
        assert!(!r.stdout.contains("<anonymous>"), "{}", r.stdout);
    }
}
