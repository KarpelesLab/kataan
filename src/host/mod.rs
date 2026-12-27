//! Host runtime — Node.js / Bun / Deno-parity globals (ROADMAP §4).
//!
//! Built on the §4.0 embedding API (`Interp::register_global_fn` / `register_fn`
//! / `Ctx`), so runtime builtins and third-party host code travel one path. Each
//! submodule installs one area's globals into a live [`Interp`] and is
//! independently testable; `install_all` wires them together for the CLI.
use crate::nbexec::Interp;

pub(crate) mod buffer;
#[cfg(feature = "module")]
mod child;
#[cfg(feature = "module")]
pub mod cjs;
pub mod cjs_lexer;
#[cfg(feature = "net")]
mod cluster;
#[cfg(feature = "module")]
mod coreprims;
#[cfg(all(feature = "crypto", feature = "module"))]
mod crypto;
#[cfg(feature = "net")]
mod dgram;
#[cfg(feature = "net")]
mod dns;
#[cfg(feature = "fetch")]
pub mod fetch;
#[cfg(feature = "module")]
pub mod fs;
#[cfg(all(test, feature = "module", feature = "crypto", feature = "fetch"))]
mod gc_tests;
#[cfg(feature = "net")]
mod http2;
pub mod inspect;
mod inspect_fast;
pub mod lazy;
pub mod messaging;
#[cfg(feature = "net")]
mod net;
pub mod node;
#[cfg(feature = "module")]
pub mod nodelib;
pub mod osconst;
pub(crate) mod pending;
#[cfg(feature = "module")]
pub mod permission;
#[cfg(feature = "module")]
mod repl;
pub mod resolve;
#[cfg(feature = "module")]
pub mod signals;
pub mod stdio;
pub mod streams;
#[cfg(feature = "crypto")]
pub mod subtle;
pub(crate) mod support;
pub mod timers;
#[cfg(feature = "net")]
mod tls;
pub mod uncaught;
#[cfg(feature = "module")]
mod vm;
#[cfg(all(feature = "module", feature = "wasi"))]
mod wasi;
pub mod web;
pub mod winpath;
#[cfg(feature = "module")]
mod worker;
#[cfg(all(feature = "module", feature = "compression"))]
mod zlib;

/// The environment variable through which `child_process.fork` hands a
/// child its IPC channel's address (the child's `process.send` /
/// `'message'`).
pub const IPC_ENV: &str = "KATAAN_IPC";

/// Install the full host-runtime surface into `interp` (web globals, timers /
/// event-loop scheduling primitives, and the `node:`-compat builtins).
pub fn install_all(interp: &mut Interp) {
    web::install(interp);
    node::install(interp);
    timers::install(interp);
    messaging::install_clone_hooks(interp);
    messaging::install(interp);
    #[cfg(feature = "crypto")]
    subtle::install(interp);
    let streams = streams::install(interp);
    #[cfg(feature = "fetch")]
    fetch::install_with_streams(interp, streams);
    #[cfg(not(feature = "fetch"))]
    let _ = streams;
}
