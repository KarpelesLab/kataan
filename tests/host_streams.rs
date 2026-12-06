//! WHATWG Streams / Compression / Encoding-streams conformance (ROADMAP §4.3)
//! against the vendored web-platform-tests in `testdata/wpt/` (see its
//! README for the upstream commit and license).
//!
//! Every `*.any.js` test file runs on a fresh `Interp` with the host web
//! globals, timers, streams and fetch (for `Blob`) installed, under a small
//! re-implementation of `testharness.js` (`tests/wpt/testharness.js`); the
//! event loop is driven to completion and each subtest's result is collected.
//!
//! Gate: every subtest passes unless it is listed in `tests/wpt-status.txt`
//! (known failures, one `file :: subtest` per line). A listed subtest that now
//! passes is reported so the list can shrink; regenerate the list with
//! `WPT_BLESS=1 cargo test --test host_streams`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use kataan::nanbox::NanBox;
use kataan::nbexec::Interp;
use kataan::parser::Parser;

/// One subtest's `(name, status, message)`.
type SubResult = (String, String, String);

const HARNESS: &str = include_str!("wpt/testharness.js");

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/wpt")
}

fn status_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wpt-status.txt")
}

/// All test files, as paths relative to `testdata/wpt`.
fn test_files() -> Vec<String> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                // `wasm/` is the WebAssembly JS API suite (tests/wasm_wpt.rs).
                if p.file_name()
                    .is_some_and(|n| n != "resources" && n != "wasm")
                {
                    walk(&p, base, out);
                }
            } else if p.to_string_lossy().ends_with(".any.js") {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(rel);
            }
        }
    }
    let base = root();
    let mut out = Vec::new();
    walk(&base, &base, &mut out);
    out.sort();
    out
}

/// The `// META: script=` dependencies of a test file, resolved to paths under
/// `testdata/wpt` (`/common/…` helpers and pako are provided by the harness).
fn meta_scripts(rel: &str, src: &str) -> Vec<String> {
    let dir = Path::new(rel).parent().unwrap_or(Path::new(""));
    let mut out = Vec::new();
    for line in src.lines() {
        let Some(rest) = line.strip_prefix("// META: script=") else {
            continue;
        };
        let s = rest.trim();
        if s.starts_with('/') || s.contains("third_party/") {
            continue;
        }
        let mut p = PathBuf::new();
        for part in dir.join(s).components() {
            match part {
                std::path::Component::ParentDir => {
                    p.pop();
                }
                std::path::Component::Normal(n) => p.push(n),
                _ => {}
            }
        }
        out.push(p.to_string_lossy().replace('\\', "/"));
    }
    out
}

/// A synchronous inflater standing in for upstream's pako:
/// `__wpt_inflate(raw, base64) → base64` (zlib, gzip or raw deflate).
fn inflate(raw: bool, data: &[u8]) -> Option<Vec<u8>> {
    use compcol::{Decoder, Status};
    let mut dec: Box<dyn Decoder> = if raw {
        Box::new(compcol::deflate::Decoder::new())
    } else if data.starts_with(&[0x1f, 0x8b]) {
        Box::new(compcol::gzip::Decoder::new())
    } else {
        Box::new(compcol::zlib::Decoder::new())
    };
    let mut out = Vec::new();
    let mut buf = vec![0u8; 65536];
    let mut input = data;
    loop {
        let (p, st) = dec.decode(input, &mut buf).ok()?;
        out.extend_from_slice(&buf[..p.written]);
        input = &input[p.consumed..];
        match st {
            Status::StreamEnd => return Some(out),
            Status::OutputFull => {}
            Status::InputEmpty if p.written == 0 && input.is_empty() => {
                let (p, st) = dec.finish(&mut buf).ok()?;
                out.extend_from_slice(&buf[..p.written]);
                return (st == Status::StreamEnd).then_some(out);
            }
            Status::InputEmpty => {}
        }
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn b64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let Some(v) = B64.iter().position(|&b| b == c) else {
            continue;
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

const PAKO_SHIM: &str = r"
self.pako = {
  inflate: function (u8) { return Uint8Array.fromBase64(__wpt_inflate(false, u8.toBase64())); },
  inflateRaw: function (u8) { return Uint8Array.fromBase64(__wpt_inflate(true, u8.toBase64())); }
};
";

fn run_source(interp: &mut Interp, keep: &mut Vec<kataan::ast::Program>, src: &str) -> bool {
    let Ok(program) = Parser::parse_program(src) else {
        return false;
    };
    keep.push(program);
    let program = keep.last().unwrap();
    interp.run(program).is_ok()
}

/// Runs one test file; `(subtest name, status, message)` per subtest.
fn run_file(rel: &str) -> Vec<SubResult> {
    let path = root().join(rel);
    let src = std::fs::read_to_string(&path).expect("read test file");
    let mut keep: Vec<kataan::ast::Program> = Vec::new();
    let mut interp = Interp::new();
    kataan::host::web::install(&mut interp);
    kataan::host::timers::install(&mut interp);
    #[cfg(feature = "crypto")]
    kataan::host::subtle::install(&mut interp);
    #[cfg(feature = "fetch")]
    kataan::host::fetch::install(&mut interp);
    #[cfg(not(feature = "fetch"))]
    let _ = kataan::host::streams::install(&mut interp);
    interp.register_global_fn("__wpt_inflate", 2, |cx, _this, args| {
        let raw = cx.to_boolean(args.first().copied().unwrap_or_else(NanBox::undefined));
        let data = cx.to_string(args.get(1).copied().unwrap_or_else(NanBox::undefined))?;
        match inflate(raw, &b64_decode(&data)) {
            Some(out) => Ok(cx.string(&b64_encode(&out))),
            None => Err(cx.type_error("pako shim: invalid compressed data")),
        }
    });
    let mut errors = Vec::new();
    assert!(
        run_source(&mut interp, &mut keep, HARNESS),
        "harness must run"
    );
    assert!(run_source(&mut interp, &mut keep, PAKO_SHIM));
    for dep in meta_scripts(rel, &src) {
        let dsrc = std::fs::read_to_string(root().join(&dep)).unwrap_or_default();
        if !run_source(&mut interp, &mut keep, &dsrc) {
            errors.push(format!("dependency {dep} failed to load"));
        }
    }
    match Parser::parse_program(&src) {
        Ok(p) => {
            keep.push(p);
            if let Err(e) = interp.run(keep.last().unwrap()) {
                errors.push(format!("file threw: {e:?}"));
            }
        }
        Err(e) => errors.push(format!("parse error: {e}")),
    }
    run_source(&mut interp, &mut keep, "__wpt_loaded();");
    for _ in 0..8 {
        if kataan::host::timers::run_event_loop(&mut interp).is_ok() {
            break;
        }
    }
    let mut out: Vec<SubResult> = interp
        .output()
        .lines()
        .filter_map(|l| l.strip_prefix('\u{1}'))
        .filter_map(|l| l.strip_prefix("WPT\t"))
        .map(|l| {
            let mut parts = l.splitn(3, '\t');
            let status = parts.next().unwrap_or("").to_string();
            let name = parts.next().unwrap_or("").to_string();
            let msg = parts.next().unwrap_or("").to_string();
            (name, status, msg)
        })
        .collect();
    if out.is_empty() && errors.is_empty() {
        errors.push("no results (harness did not finish)".into());
    }
    for e in errors {
        out.push(("(file)".into(), "FAIL".into(), e));
    }
    drop(interp);
    out
}

#[test]
fn wpt_streams_compression_encoding() {
    let files = test_files();
    assert!(
        !files.is_empty(),
        "no vendored WPT files under testdata/wpt"
    );
    let results: Mutex<BTreeMap<String, Vec<SubResult>>> = Mutex::new(BTreeMap::new());
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(rel) = files.get(i) else {
                        break;
                    };
                    let rel = rel.clone();
                    let r = std::thread::Builder::new()
                        .stack_size(256 << 20)
                        .spawn({
                            let rel = rel.clone();
                            move || run_file(&rel)
                        })
                        .unwrap()
                        .join()
                        .unwrap_or_else(|_| {
                            vec![("(file)".into(), "FAIL".into(), "panicked".into())]
                        });
                    results.lock().unwrap().insert(rel, r);
                }
            });
        }
    });
    let results = results.into_inner().unwrap();

    let expected: std::collections::BTreeSet<String> = std::fs::read_to_string(status_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect();
    let mut summary = String::new();
    let mut failing = Vec::new();
    let mut unexpected = Vec::new();
    let mut fixed = Vec::new();
    let mut by_area: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (file, subs) in &results {
        let area = file
            .rsplit_once('/')
            .map_or(file.as_str(), |x| x.0)
            .to_string();
        for (name, status, msg) in subs {
            let key = format!("{file} :: {name}");
            let e = by_area.entry(area.clone()).or_default();
            e.1 += 1;
            if status == "PASS" {
                e.0 += 1;
                if expected.contains(&key) {
                    fixed.push(key);
                }
            } else {
                if !expected.contains(&key) {
                    unexpected.push(format!("{key}\n    {status}: {msg}"));
                }
                failing.push(key);
            }
        }
    }
    let (mut pass, mut total) = (0, 0);
    for (area, (p, t)) in &by_area {
        let _ = writeln!(summary, "  {area}: {p}/{t}");
        pass += p;
        total += t;
    }
    println!("WPT streams/compression/encoding: {pass}/{total} subtests pass\n{summary}");
    if std::env::var_os("WPT_BLESS").is_some() {
        let mut s = String::from(
            "# Known-failing WPT subtests (tests/host_streams.rs). Regenerate with\n\
             # `WPT_BLESS=1 cargo test --test host_streams`.\n",
        );
        for k in &failing {
            s.push_str(k);
            s.push('\n');
        }
        std::fs::write(status_path(), s).expect("write status file");
        return;
    }
    for k in &fixed {
        println!("now passing (remove from tests/wpt-status.txt): {k}");
    }
    assert!(
        unexpected.is_empty(),
        "{} unexpected WPT failure(s):\n{}",
        unexpected.len(),
        unexpected.join("\n")
    );
}
