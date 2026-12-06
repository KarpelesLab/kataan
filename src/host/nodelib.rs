//! The I/O-facing `node:` core modules (ROADMAP §4.5): `events`,
//! `string_decoder`, `stream` (+ `stream/promises`), `fs` (+ `fs/promises`),
//! `assert` (+ `assert/strict`), `child_process`, `worker_threads`, `wasi`, `test` (the `node:test`
//! runner API, ROADMAP §4.6), and the EventEmitter /
//! stdio / `exit` side of `process`.
//!
//! Each module is an original JavaScript implementation (`src/host/js/*.js`)
//! run once at startup over the leaf host primitives of [`super::fs`]. They
//! register themselves in a registry object that the CommonJS loader
//! ([`super::cjs`]) exposes as `node:` builtins to both `require` and
//! `import`.
//!
//! **No sandbox**: `fs` and `child_process` are unrestricted, as in Node
//! without `--permission` (the CLI has no permission model yet).

use crate::nanbox::NanBox;
use crate::nbexec::Interp;

/// The module sources, in dependency order (each may use the ones before).
const LIBS: [(&str, &str); 10] = [
    ("events", include_str!("js/events.js")),
    ("string_decoder", include_str!("js/string_decoder.js")),
    ("stream", include_str!("js/stream.js")),
    ("process", include_str!("js/process.js")),
    ("fs", include_str!("js/fs.js")),
    ("assert", include_str!("js/assert.js")),
    ("child_process", include_str!("js/child_process.js")),
    ("test", include_str!("js/test.js")),
    ("worker_threads", include_str!("js/worker_threads.js")),
    // A no-op without the `wasi` feature (no native primitives).
    ("wasi", include_str!("js/wasi.js")),
];

/// Runs the module sources on `interp` and returns the registry object
/// (`{ events, stream, fs, … }`, keyed by builtin name).
///
/// # Panics
/// If a bundled module fails to run, which is a bug in this crate.
pub fn install(interp: &mut Interp) -> NanBox {
    let lib = interp.realm_mut().new_object();
    let lib = NanBox::handle(lib.to_raw());
    let host = super::fs::primitives(interp);
    if let Some(h) = host.as_handle() {
        super::worker::install(interp, crate::heap::Handle::from_raw(h));
        #[cfg(feature = "wasi")]
        super::wasi::install(interp, crate::heap::Handle::from_raw(h));
    }
    let g = interp.global_object().expect("global object");
    interp.realm_mut().set_property(g, "__kataan_lib", lib);
    interp
        .realm_mut()
        .set_property(g, "__kataan_lib_host", host);
    for (name, src) in LIBS {
        let script =
            alloc::format!("({src})(globalThis.__kataan_lib, globalThis.__kataan_lib_host);");
        if let Err(e) = super::cjs::run_source(interp, &script) {
            let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
            panic!(
                "the bundled node:{name} module failed: {}: {}",
                t.name, t.message
            );
        }
    }
    interp.realm_mut().delete_property(g, "__kataan_lib");
    interp.realm_mut().delete_property(g, "__kataan_lib_host");
    lib
}
