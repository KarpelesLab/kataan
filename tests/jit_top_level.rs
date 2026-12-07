//! Hot loops at the top level of a CommonJS module (a `Function`-built
//! wrapper whose free names are environment operations), an ES module (its
//! own top-level bindings read and written through validated addresses)
//! and a worker script run in compiled code and behave exactly as
//! interpreted: each program prints what node prints, under the
//! interpreter (`KATAAN_JIT=0`), the default tiering and an eager JIT.

use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kataan-jit-top-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn run(path: &Path, envs: &[(&str, &str)]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .arg(path)
        .envs(envs.iter().copied())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The files `files` (name, text) written to a fresh directory, `main` run
/// in every tier, printing `want`.
fn same_everywhere(tag: &str, files: &[(&str, &str)], main: &str, want: &str) {
    let dir = scratch(tag);
    for (name, text) in files {
        std::fs::write(dir.join(name), text).expect("write fixture");
    }
    for envs in [
        &[("KATAAN_JIT", "0")][..],
        &[][..],
        &[("KATAAN_JIT", "eager")][..],
    ] {
        let (got, err) = run(&dir.join(main), envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A CommonJS module's top level: typed-array and plain loops over its own
/// `let`/`const`/`var`s, globals read, written, created (sloppy), tested
/// with `typeof` and deleted from inside hot loops, a closure capturing a
/// top-level binding, and a throw out of a compiled loop.
#[test]
fn commonjs_top_level_loops() {
    let main = r#"
const N = 3000;
const ta = new Int32Array(N);
for (let i = 0; i < ta.length; i++) ta[i] = i & 255;
let s = 0;
for (let r = 0; r < 3; r++) for (let i = 0; i < ta.length; i++) s += ta[i];
var v = 0;
for (let i = 0; i < N; i++) v += i % 7;
globalThis.g = 1;
for (let i = 0; i < N; i++) g = g + 1;
for (let i = 0; i < N; i++) { if (i === 1234) implicitGlobal = i; }
let t = '';
for (let i = 0; i < N; i++) t = typeof notDefinedAnywhere + typeof implicitGlobal;
let deleted = false;
for (let i = 0; i < N; i++) if (i === 2000) deleted = delete globalThis.implicitGlobal;
let k = 0;
const bump = () => k++;
for (let i = 0; i < N; i++) bump();
let caught = '';
try { for (let i = 0; i < N; i++) if (i === 2500) missingName.x; } catch (e) { caught = e.constructor.name; }
console.log(s, v, g, t, deleted, typeof implicitGlobal, k, caught, module.exports === exports);
"#;
    same_everywhere(
        "cjs",
        &[("main.cjs", main)],
        "main.cjs",
        "1127628 8994 3001 undefinednumber true undefined 3000 ReferenceError true\n",
    );
}

/// An ES module's top level: its own bindings read and written in hot
/// loops (an exported one seen live by an importer afterwards), an import
/// read in a loop, a `const` reassignment caught, and a binding in its
/// temporal dead zone read from a compiled loop through a function.
#[test]
fn module_top_level_loops() {
    let lib = r#"
export let counter = 0;
export function bump(n) { for (let i = 0; i < n; i++) counter++; }
export const base = 7;
"#;
    let main = r#"
import { counter, bump, base } from './lib.mjs';
export let total = 0;
const ta = new Float64Array(2000);
for (let i = 0; i < ta.length; i++) ta[i] = i / 2;
for (let r = 0; r < 4; r++) for (let i = 0; i < ta.length; i++) total += ta[i];
let fromImport = 0;
for (let i = 0; i < 3000; i++) fromImport += base;
bump(2500);
const k = 1;
let err = '';
try { for (let i = 0; i < 3000; i++) if (i === 2999) k = 2; } catch (e) { err = e.constructor.name; }
function early() { return later; }
let tdz = '';
try { for (let i = 0; i < 3000; i++) if (i === 2999) early(); } catch (e) { tdz = e.constructor.name; }
let later = 1;
let viaFn = 0;
for (let i = 0; i < 3000; i++) viaFn += early();
console.log(total, fromImport, counter, k, err, tdz, viaFn);
"#;
    same_everywhere(
        "esm",
        &[("lib.mjs", lib), ("main.mjs", main)],
        "main.mjs",
        "3998000 21000 2500 1 TypeError ReferenceError 3000\n",
    );
}

/// A worker script's top level (`eval: true` and a file), its loops
/// compiled, posting its result back.
#[test]
fn worker_top_level_loops() {
    let worker = r#"
const { parentPort } = require('worker_threads');
const ta = new Uint16Array(4000);
for (let i = 0; i < ta.length; i++) ta[i] = i * 3;
let s = 0;
for (let i = 0; i < ta.length; i++) s += ta[i];
parentPort.postMessage(s);
"#;
    let main = r#"
const { Worker } = require('worker_threads');
const fs = require('fs');
const path = require('path');
const file = path.join(__dirname, 'w.cjs');
const a = new Worker(fs.readFileSync(file, 'utf8'), { eval: true });
a.once('message', (x) => {
  const b = new Worker(file);
  b.once('message', (y) => console.log(x, y));
});
"#;
    same_everywhere(
        "worker",
        &[("w.cjs", worker), ("main.cjs", main)],
        "main.cjs",
        "23994000 23994000\n",
    );
}
