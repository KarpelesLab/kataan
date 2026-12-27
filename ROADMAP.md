# Kataan Roadmap — the road to a complete JS + WASM engine

Kataan is a JavaScript engine written in pure Rust, usable three ways — a
standalone binary, a Rust library, and a C library. This roadmap describes **the
work that remains** to reach a fully complete, conformant, high-performance
JS + WASM engine, and a runtime that stands beside Node.js / Bun / Deno. Finished
foundations are summarized once (§1) and not re-litigated; everything after is
forward-looking.

**Keeping it that way.** When an item lands, delete its bullet; when a section
has nothing left, fold it into one line of §1. Do not append dated "landed"
paragraphs, instruction tables or measurement logs: the commit message and the
code's rustdoc hold those. Section numbers are stable because code comments cite
them (`ROADMAP §4.5`); a closed section keeps its number in §1.

> **Status (2026-12-27).**
>
> - **Release:** v0.0.12 is out.
> - **Test262:** 53,374 / 53,377 ran (`staging/` included, no feature skipped;
>   the 2 skipped tests are the `CanBlockIsFalse` pair, since this host's main
>   thread can block). The 3 failures are ledgered in
>   `tests/test262-status.txt` and deliberate. One is
>   `TypedArray/prototype/slice/speciesctor-return-same-buffer-with-offset.js`,
>   an upstream harness bug: passing it would mean writing through an immutable
>   buffer and breaking 47 sibling tests. The other two are `staging/sm/`
>   Annex B tests expecting `{ function arguments(){} }` to override the
>   arguments object, which the normative
>   `annexB/language/function-code/block-decl-func-skip-arguments.js` forbids
>   (V8 fails them too).
> - **CI:** green on every job, the wasm32 Pages build included (it was broken
>   from 2026-12-09 until today).
> - **WASM:** the upstream spec suite passes 66,103 / 66,103 commands, the WPT
>   `wasm/jsapi` suite 1,082 / 1,082 subtests, and WASI preview1 71 / 72.
> - **JIT:** a generic tier with inline caches, inlining and a numeric tier, on
>   both x86-64 and aarch64. On `bench/js`, aarch64 runs about 14.5G guest
>   instructions against about 10.3G on x86-64.
>
> **Next:**
>
> 1. Decide the audit's borderline switches (§5.1, *Measurement*): kept
>    until then, each either gains under 0.3% on one program, helps only code
>    size, or serves a case no suite program reaches.
> 2. aarch64's gap (§5.1, *aarch64*): nbody_like takes 3.6× x86-64's
>    instructions (the numeric tier's field facts), and richards_like,
>    method_calls, fib and closures take 1.9–2.4×.
> 3. x86-64 against node on calls, method loops and derived construction (§5.1).
> 4. Node figures for `bench/js2` / `js3`, and fresh steady-state runs of
>    `js` / `js4` (§5).
> 5. §4.6: JSX / `.tsx` on load.

---

## 0. Non-negotiables

- **Pure Rust, no foreign code on the critical path.** Crypto/TLS via
  [`purecrypto`](https://github.com/KarpelesLab/purecrypto), HTTP via
  [`rsurl`](https://github.com/KarpelesLab/rsurl), Unicode / Intl via `intl`
  (§8); regex, GC, JIT and the WASM engine are in-house.
- **`unsafe` is quarantined.** `unsafe_code = "deny"`; only `ffi` and a small,
  audited set of VM/JIT/mmap primitives opt back in with a scoped
  `#[allow(unsafe_code)]` and a safety comment.
- **The `no_std` core stays buildable** (`--no-default-features --features
  alloc` in CI). Test262 runs on `std` and cannot see a `no_std` break.
- **Specification fidelity, measured** by Test262 and the upstream WebAssembly
  suites; correctness is never traded for speed without a flag. The ledgers only
  shrink: a change that fails a test not yet ledgered is fixed or reverted.
- **Complexity must pay.** An optimization stays only if it measurably helps a
  program in the four bench suites (`bench/js`, `js2`, `js3`, `js4`) and
  regresses none. A gain on a microbenchmark written for the feature does not
  count. A flat change is reverted, not committed, and existing flat code is
  removed (§5.1, *Measurement*).
- **Deployable, host-native bytecode and heap.** Compiled bytecode and an
  initialized heap are first-class serializable artifacts (§2.3, §6).

---

## 1. Where we are now (the finished base)

Treat this as done and build on it. The code's rustdoc and git history hold the
details.

- **Front end:** lexer, parser and AST with parse-time early errors; program
  text is WTF-8 end to end; TypeScript is type-stripped on load
  (`src/ts_strip.rs`).
- **One engine:** a register bytecode VM (`nbvm`) hosted by the runtime
  (`nbexec`). Every entry point compiles to bytecode; a compile refusal or VM
  fault is an error, never a re-run. A bare tier with no host backs
  `compile --bare`, `kt_compile` and the JIT tests.
- **Heap and GC:** NaN-boxed values, shapes, atoms, ropes, inline caches; a
  generational, compacting tracing GC that collects at the VM's safepoints,
  inside audited host calls, in created realms and in module bodies, with
  ephemeron weak collections and `FinalizationRegistry` cleanups from every loop.
- **Language:** everything Test262 covers, Temporal, decorators, resource
  management, `ShadowRealm` and multi-agent Atomics over parallel shared memory
  included. Generators and async functions are suspended VM frames.
- **Artifacts** (§2.3): KTBC bytecode with lazy, verified bodies, KSNP heap
  snapshots, a content-addressed store, a code cache. **JIT** (§2.1): generic
  and numeric tiers on x86-64 (Linux, macOS, Windows) and aarch64 (Linux,
  macOS). **WASM** (§2.2): 2.0 and the 3.0 proposals, the JS API, WASI preview1.
- **Host runtime and CLI:** the Node event loop, CommonJS + ESM with Node
  resolution, web globals, `fetch` / WebCrypto, the core `node:` modules,
  V8-format stack traces with source maps, Node-exact `util.inspect`; `kataan
  run`, `compile`, `test`, `strip`, `wasm` (§4). **Embedding:** a Rust API and
  an N-API-shaped C ABI (`include/kataan.h`, §4.0).

**Closed sections** (numbers kept for the code comments that cite them):

- **§2.0** One engine: the tree-walker is gone (bare-tier limits: §6).
- **§3.1** ES modules, `import()`, `import.meta`, `import defer` / `source`.
- **§3.2–§3.6, §3.8** class, Intl, `eval` / Annex B, iteration, builtins, Atomics.
- **§3.10** Non-ISO calendars (astronomical Chinese / Dangi, ICU's Persian).
- **§3.11** WTF-8 program text (two `&str` boundaries left: §3.13).
- **§3.12** `Array.fromAsync` as a suspendable continuation chain.
- **§3.14** `await using`: disposal suspends once per resource.
- **§4.1** Event loop: Node's phases (`src/host/timers.rs`), I/O on threads.
- **§4.4** `fetch` (HTTP/1.1, as Node's), WebCrypto, `node:crypto` (edges: §4.5).

---

## 2. The three headline engine deliverables

### 2.1 Complete the machine-code JIT

A function compiles whatever its body touches; only the bodies below are
refused. Ops without a native lowering run the interpreter's arm in place, and
a guard that fails leaves through a deopt exit (`src/jit/deopt.rs`).
Compiled frames live on the thread's register stack, which every collection
scans (`jit_tier::collection_roots`), so no stack maps are needed. Knobs:
`KATAAN_JIT=0|eager`, `KATAAN_JIT_LOG=1|2` and `KATAAN_JIT_DUMP=<dir>`. The
speed gaps, against node and between the backends, are in §5.1.

- **Bodies that stay interpreted:** a function containing a direct `eval`, and
  one with `Op::TailCallThis` (a callee that a `with` object supplied). Both
  backends refuse them.
- **aarch64 Windows has no JIT:** `build.rs` enables `jit_a64` on Linux and
  macOS only, and the `aarch64-pc-windows-msvc` release binary runs
  interpreted. This needs `VirtualAlloc` / `VirtualProtect` pages and an
  instruction-cache flush in `src/jit/exec_a64.rs`.
- **A shared native backend:** a backend in the style of Cranelift (register
  allocation, relocations, exec memory) that both the JS JIT and a WASM compiler
  (§2.2) lower into, and that can also emit WASM for a sandboxed fallback (§6).
  Today the two hand-written backends (`src/jit.rs` and `src/jit/` for x86-64,
  `src/jit/a64*.rs` for aarch64) port every fast path separately, which is why
  §5.1 has an aarch64 list at all.
- **An optimizing tier** on that backend: an SSA IR with escape analysis,
  range and redundancy elimination, and type-feedback speculation with
  guard-based deopt. This is where compute-bound code would meet V8.
- **Differential fuzzing:** generated programs under `KATAAN_JIT=0`, `eager`
  and the default, compared for output, throws and stacks, also under
  `KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256`. Only WASM and artifact
  fuzzers exist; the JIT has hand-written differential fixtures
  (`tests/jit_*.rs`, `testdata/inline_a64/`).

Exit: every hot function runs as native code on both backends. It is verified
against the interpreter and fuzzed, and the conformance corpus is green with
the JIT forced on.

### 2.2 A conformant WASM engine + the full upstream suite

A decoder, validator and non-recursive, re-entrant interpreter cover 2.0,
SIMD, relaxed SIMD, tail calls, extended-const, exception handling (and its
legacy form), threads, multi-memory, typed function references, GC and
memory64; the JS API has live store entities, JSPI, JS String Builtins, type
reflection and resizable buffers; the store is collected with the JS heap.
`tests/wasm-spec-status.txt` and `tests/wasm-wpt-status.txt` are empty,
`tests/wasi-testsuite-status.txt` holds one entry.

- **A compiling tier:** lower validated WASM through the shared backend (§2.1).
  WASM is interpreted only.
- **Post-MVP proposals:** stack switching (`cont.new` / `resume` / `suspend`;
  JSPI's suspendable activations are the mechanism it needs), custom page sizes,
  branch hinting.
- **Memory64:** a memory is capped at 4 GiB (65,536 pages) at run time, though
  the type admits 2^48 pages, and a table64 at the table-element cap. A shared
  memory64 that is broadcast to an agent or structured-cloned arrives as an `i32`
  memory, because the handoff carries a `u32` maximum and no address type.
- **JSPI:** while any activation is suspended the store is not collected at all,
  so a promise that never settles keeps the whole wasm world alive. A precise
  tracer over suspended stacks (typed slots) would lift that.
- **GC objects:** they are freed only by a store sweep (no generational or
  concurrent collection). Packed `i8` / `i16` elements take an 8-byte slot each,
  so an `array.new_data` of bytes is 8× its data, and an array is capped at the
  memory cap in slots (2^27 at most).
- **Threads:** a wait in a lone agent (no pool) times out at once. Without a
  pool, a wasm `notify` does not see JS `Atomics.waitAsync` waiters. A growable
  SAB from `toResizableBuffer` re-spans its length-tracking views only when this
  agent reads `memory.buffer` or grows the memory. A structured-cloned memory
  buffer arrives as an ordinary `SharedArrayBuffer`.
- **Store lifetime:** a minor collection frees only entities whose wrappers died
  young. Exceptions thrown inside one long wasm call accumulate until the next
  collection, and memory freed outside a collection (a detached `ArrayBuffer`)
  is noticed only at the next full recount.
- **A coverage-guided `cargo-fuzz` target** on top of the deterministic mutation
  test (`tests/wasm_fuzz.rs`).
- **WASI:** no sockets; `poll_oneoff` treats stdin and other descriptors as
  always ready; a symlink's own timestamps cannot be set (needs
  `utimensat(AT_SYMLINK_NOFOLLOW)`, which `std` lacks: the one ledgered test,
  `symlink_filestat`); no preview0 (`wasi_unstable`) or component-model
  preview2 / 3. `node:wasi` ignores stdio fd options other than 0 / 1 / 2, and
  a `WASI` object's state lives until it is collected. Path resolution checks
  each component, then uses the host path, so a host process swapping a checked
  directory for a symlink is not defended against. On Windows, device names
  (`NUL`, `CON`) are not filtered and `dev` / `ino` read as 0.
- **Deliberate JS API divergences from V8:** `WebAssembly.Function` follows the
  type-reflection proposal. A concrete `(ref $t)` reflects as `"(ref null N)"`,
  with the module's type index in `Module.exports` / `imports` but the store's
  canonical id on a live object. `WebAssembly.Module` extends
  `%AbstractModuleSource%`, and constructor `length`s follow WebIDL.

### 2.3 The mmap-able zero-copy D′ layout, fully complete

Every `Cell` kind round-trips in a KSNP snapshot or is refused. That includes
suspended frames, pending reactions, globals, remapped private brands,
`FinalizationRegistry` boxes and, opt-in, host timers. The verified loader
(`bytecode::deserialize_verified`) and the snapshot restore check every
reference and survive mutation fuzzing. Script, module and CommonJS units are
relocatable and cached by `--cache-dir` / `KATAAN_CACHE_DIR`.

- **Snapshot refusals:** `Env` (direct `eval` / `with` scopes), `HostFn`,
  `TemporalData` and objects carrying embedder native state are refused
  (`src/snapshot.rs`). So are queued microtasks and pending `setImmediate` /
  `nextTick` jobs, while event sources and in-flight I/O are left out. The exit
  criterion ("any initialized heap") needs these.
- **Module-local atom remap:** KTBC still carries names inline, so there is no
  atom table to remap (§6).
- **The mapped store tier is Linux x86-64 only** (`open_dir_mapped`, the
  `src/artifact.rs` cfgs; elsewhere entries are read). It stays opt-in, because
  another process truncating a store file would fault the reader.
- **Bare-tier KTBC** (`--bare`) keeps absolute ids and is not relocatable; the
  code cache is opt-in, with no default directory.
- **A cross-process realm image** (embedded by `build.rs` so the CLI boots from
  bytes): it needs a serialized form of the heap's objects and shapes and of
  about 200 `Realm` / 150 `Interp` fields. It could save at most ~2.7M
  instructions (~0.4 ms) of a ~2 ms run, and the in-process fork it would
  replace costs 0.8M, so it pays only if startup becomes the bottleneck.
- Startup costs are in §5.1, *Startup*.

Exit: an arbitrary initialized heap snapshots, reloads zero-copy (or through a
one-time conversion) and executes. The code cache passes load, run, evict and
reload churn with dedup across tenants, and the verifier rejects malformed blobs
under fuzzing.

---

## 3. Language conformance to 100 % Test262

`tests/test262_official.rs` runs the full upstream corpus, gated by
`tests/test262-status.txt`, which holds only the 3 deliberate failures. No
feature is skipped (`SKIP_FEATURES` is empty). Every former cluster is closed
(§1).

### 3.7 Cross-cutting object-model fixes

- **The receiver of a static method called through `.call`:** only the
  `Promise` statics are `this_aware` (`src/nbexec/call.rs`, the bound-static
  dispatch), plus `Array.from` / `Array.of` through `this_val`. Any other static
  whose spec reads its receiver needs the same treatment when one turns up.
  Test262 shows none failing.

### 3.9 Proposals tracked

- **Decorators** follow a draft. Where its text contradicts itself (the order
  of field initializers, accessors' extra initializers), Kataan follows
  TypeScript / Babel, so recheck it when the proposal changes. Decorated classes
  run only on the hosted tier (`nbexec/decorate.rs`), and the bare tier refuses
  them (§6).
- **The error-stack accessor proposal:** the bare engine keeps the proposal's
  shape for Test262 (`built-ins/Error/prototype/stack/`), while a Node host takes
  V8's own `stack` accessor (`Interp::set_v8_error_stack`). The two cannot both
  hold, so revisit this if the proposal or V8 moves.

### 3.13 The gate, and the edges outside it

- **Fuzzing** the parser, regex, JSON and the VM: none of these has a harness
  yet (§2.1 for the JIT). Keep the full Test262 job and the `no_std` matrix.
- **The regex engine parses `&str`,** so a lone surrogate in a pattern compiles
  and matches as U+FFFD (`.source` keeps the exact bytes).
- **`Program.source`,** which is kept for `Function.prototype.toString`, is a
  lossy rendering, so `fn.toString()` of a body holding a surrogate shows
  U+FFFD. The rendering preserves byte length, so spans stay aligned.

---

## 4. Host runtime — parity with Node.js / Bun / Deno (`host`)

### 4.0 Embedding & host-function registration API

The Rust API is `Interp::register_fn` / `register_constructor` and the scoped
forms over `HostScope`, with `Ctx` builders, persistent handles, deferred
promises, native state with finalizers and the byte API (`host_bytes.rs`). The
C ABI mirrors it (`src/ffi/ctx.rs`, `include/kataan.h`, `KT_ABI_VERSION` 1). A
collection may run inside a host call only through a crossing that was vouched
for (`HostLink::vouched`); the audit is in `src/nbexec/gc.rs`.

- **A zero-copy external `ArrayBuffer` from C** in a `kt_ctx`:
  `Interp::array_buffer_from_external` exists, but its free hook takes no user
  hint, so a C finalizer cannot ride on it (only `kt_eval_with_external_buffer`
  uses it, with no hook).
- **C callbacks run uncollectable,** though they hold only persistent slots and
  could run scoped (`kt_call` / `kt_construct` through the scoped call path).
  **`new` of a scoped host constructor** does not collect inside either: its
  call is numbered second after the crossing.
- **Move a sentinel builtin onto the registry** to prove the path end to end.
  The cost is a `Cell::HostFn` in every realm, held outside the heap (snapshots
  drop the closures) and called through the slower host-call path from the VM.
  Wait for a builtin whose spec surface (`name`, `length`, `toString`, realm
  checks) the host-function cell already matches.
- **Nested calls that still do not collect:** the `Wake::Io` completions of
  `fetch` / `crypto` (their promise jobs do collect), and structured-clone hooks
  while a message is deserialized.
- **Dead arguments in per-call frame copies** stay alive until the call
  returns. Clearing them soundly needs a set per call op and stores into the
  caller's file, in the compiled tier too: about +1–2% interpreted and
  +20–35% on compiled call-heavy code. It is not worth that without a workload
  that retains a lot through arguments.
- **Suspension clearing** skips bodies past 2^25 `ops × registers` bits.

### 4.2 Module system & package resolution

CommonJS (with `Module._load` and `require.extensions` hooks), Node resolution
(`exports` / `imports` / conditions / `type`, `NODE_PATH` and the global
folders), ESM↔CJS interop with Node 22's synchronous `require(esm)`, `.wasm`
ES-module imports (on by default), `--import-map=<file>` and `import.meta` are
in `src/host/{cjs,resolve,cjs_lexer}.rs` and `src/nbexec/module.rs`. Fixtures
live in `testdata/node/` and are driven by `tests/host_cjs.rs`.

- **`require(esm)` edges:** `process.features.require_module` is not set
  (`src/host/js/process.js`); the "Cannot import CommonJS Module" cycle check
  misses CommonJS loads started through `Module.prototype.load`; a graph with
  both a link error and top-level `await`, required twice, reports the async
  error where Node reports a cycle.
- **`.wasm` imports:** a module that fails to compile throws when it evaluates;
  Node throws at load.
- **Import maps:** only `file:` and `node:` targets; `integrity` is ignored;
  `-e` module source does not use the map.
- **`import()` from CommonJS** evaluates synchronously.
- **Source maps beyond stack traces:** only stack frames and an uncaught
  error's source line are mapped (`--enable-source-maps`).

### 4.3 Web platform globals

Kataan has `console` and `util.inspect` (byte-for-byte with Node 22 over the
`testdata/node/inspect/` fixtures), the encoders, `URL`, `structuredClone`,
WHATWG streams (WPT 1,578 / 1,626), compression streams, `Blob` / `File` /
`FormData`, `EventTarget` and `MessageChannel` / `BroadcastChannel`.

- **A `WebSocket` client:** only the interface exists
  (`src/host/js/messaging.js`); constructing one throws "not implemented".
- **`inspect`:** `showHidden` misses the prototype internals Node adds
  (`protoProps`), a non-strict function's `[arguments]` / `[caller]` and an
  async function's `[Symbol(Symbol.toStringTag)]`; WeakMap / WeakSet entries
  are never listed; `getStringWidth` approximates East Asian widths with ranges;
  `Headers` print lower-cased and sorted (undici keeps the first spelling and
  the insertion order). The native fast path still leaves to the JS formatter
  WeakMaps, iterators, RegExps, `ArrayBuffer` / `DataView`, a custom `stylize` or
  `sorted` comparator, getters the `getters` option calls, and under
  `showHidden` functions, errors, typed arrays and class instances.
- **Messaging:** `MessageEvent.ports` lists only ports near the top of the
  value. Transferable streams are missing. A port collected while open is never
  closed, so its peer gets no `close`.
- **Streams:** the 48 known WPT failures (`tests/wpt-status.txt`) need things
  outside streams: a `/media` server, `VideoFrame`, shared or non-transferable
  `WebAssembly.Memory` buffers, legacy `TextDecoder` encodings, the tentative
  `type: 'owning'` and brotli large windows. `TextDecoderStream` inherits
  `TextDecoder`'s UTF-8 / UTF-16-only label set.

### 4.5 Node-compat builtins

The modules are `Buffer`, `events`, `fs`, `stream`, `assert`, `child_process`,
`worker_threads`, `zlib`, `net` / `tls` / `http(s)` / `http2`, `dns`, `dgram`,
`readline`, `cluster` and `crypto`, mostly as JS preludes in `src/host/js/` over
Rust leaf primitives. Networking uses std sockets on threads, with
credit-paced readers. Fixtures recorded from Node 22 are under `testdata/node/`.
There is no permission model: `fs` and `child_process` reach the whole system,
as Node does without `--permission` (§4.6).

- **`process` and signals:** a target outside `build.rs`'s `sigaction_abi` list
  accepts listeners that never fire. Windows console resizes emit no
  `'resize'`. Node's startup reset of inherited ignored dispositions is not
  done, and buffered stdout is not flushed when an unhandled signal kills the
  process.
- **`child_process.fork`:** the IPC channel speaks only to a Kataan child (a
  `node` child looks for `NODE_CHANNEL_FD`). `serialization: 'advanced'` sends
  base64 lines with no shared memory and no handle passing. Node's
  `'close'`-after-parent-`disconnect()` quirk is not reproduced.
- **`fs`:** `fs.watch` polls every 50 ms instead of using inotify / kqueue;
  `access` is approximated from the permission bits; `fs.cp` fails on FIFOs,
  sockets and devices (`ERR_FS_CP_UNKNOWN`) and ignores `mode`; an unclosed
  `fs.Dir` is not closed on GC.
- **`worker_threads`:** there are no `stdout` / `stderr` / `stdin` options,
  `SHARE_ENV`, `getHeapSnapshot` or `performance`. `resourceLimits` is not
  enforced, because the engine has no heap cap to trip
  `ERR_WORKER_OUT_OF_MEMORY` with. Code may run briefly after a worker's
  `process.exit()`, until the next interrupt check. A worker's `'error'`
  event loses `code` and the other own fields, because the error crosses by
  structured clone.
- **`zlib`:** its work runs on the loop thread (the async forms deliver on a
  later turn, not from a pool). Brotli honours only `quality`, compresses
  qualities 9–11 as 8 (`compcol`'s optimal parser is pathologically slow on
  long runs), emits nothing on flush until the end, and gives decode errors a
  best-guess `ERR__ERROR_FORMAT_*` code.
- **Sockets:** Windows named pipes throw `ERR_NOT_SUPPORTED`. std exposes no
  `SO_KEEPALIVE`, backlog, `IPV6_V6ONLY` or `SO_REUSEPORT` control, so
  `setKeepAlive` is not applied, the backlog is the OS default, a hostless
  server binds `::` (`0.0.0.0` on Windows) and `TCP_NODELAY` is on. There is no
  `autoSelectFamily` racing. `dgram`'s `connect` is emulated (no ICMP errors);
  its `reuseAddr`, `ipv6Only`, `setMulticastInterface`, buffer sizes and IPv6
  hop limits are validated but not applied; source-specific multicast is
  missing.
- **TLS, waiting on upstream `purecrypto`:**
  - No optional client verification: with `requestCert: true,
    rejectUnauthorized: false`, an untrusted client certificate is refused in
    the handshake where Node admits it with `authorized === false`. It needs a
    client-auth policy that records the chain failure (e.g.
    `Connection::peer_verification_error()`), and a TLS 1.2 server needs
    `Connection::set_client_auth` to change client auth for a renegotiation.
  - `key_exchange_groups` has no effect on TLS 1.2 (so neither has
    `ecdhCurve`), and `x448` is missing.
  - No serialized session (`getSession()` tokens are valid in-process only, a
    server sends one ticket where OpenSSL sends two, `getTLSTicket()` is
    `undefined`), no Finished messages or peer `signature_algorithms`
    (`getFinished()` / `getPeerFinished()` are `undefined`, `getSharedSigalgs()`
    is `[]`).
  - No half-close (`end()` while the peer still sends omits `close_notify`
    until both directions are done), no RC2-encrypted PKCS#12, and OpenSSL
    cipher keywords (`HIGH`, …) mean the default set.
- **`dns`:** no EDNS0, DNSSEC, search domains or `resolv.conf` `options`;
  Windows uses `127.0.0.1` unless `setServers` says otherwise. **`readline`:**
  no in-line editing, history recall or completion on a TTY.
- **`http2`:** `maxSessionMemory` uses costs calibrated on Node 22, so other
  loads drift by a few percent. END_STREAM after a write issued from a write's
  completion rides that write's DATA frame, where nghttp2 sometimes sends an
  empty one. Input is parsed whole before its events fire, so a `stream.state`
  read in a handler may already reflect later frames. A session nghttp2 itself
  would fail emits `'error'` where Node only closes.
- **`fetch` (§4.4):** streamed uploads always use a direct connection (no
  proxy); rsurl buffers a compressed body that is chunked, `deflate` or
  multi-layer, so backpressure applies only after the socket is drained; no
  cookies, cache modes or CORS; rsurl's HTTP/1.1 mode sends no ALPN extension
  (undici sends `http/1.1`). The `undici:*` channels publish `sendHeaders` /
  `bodySent` only after the response head, never publish `beforeConnect` /
  `connected` / `connectError`, give a `socket` stand-in without addresses and
  lower-case response header names.
- **Crypto (§4.4):** `node:crypto` lacks AES-CCM / OCB / XTS / key wrap,
  `aes-*-cbc-hmac-*`, `cfb1`, DSA, DH and Ed448 / X448 `KeyObject`s, SPKAC,
  `generatePrime`'s `add` / `rem` and `keyObject.toCryptoKey`; its `Sign` /
  `Verify` buffer the whole message, and PKCS#1 v1.5 implicit rejection returns
  another message than OpenSSL's. WebCrypto lacks Ed448 / X448, AES-KWP and
  private RSA JWKs without CRT parameters.

### 4.6 CLI / runtime ergonomics

`kataan run` gives every file kind (`.js` / `.mjs` / `.cjs` / `.ts` / `.mts` /
`.cts` / `.ktbc` / `.wasm`) and `-e` the same full host, with lazily installed
groups (`src/host/lazy.rs`). The CLI also has a REPL, `compile`, a code cache,
`strip`, `node:test` with `kataan test`, V8-format stack traces with
`--enable-source-maps`, and Node's uncaught-error and syntax-error reports.

- **JSX / `.tsx`.**
- **The permission model** (`--permission`, `src/host/permission.rs`):
  - `require('x.node')` gives `ERR_DLOPEN_FAILED`, not `ERR_DLOPEN_DISABLED`.
  - `os` and `dns` read `/proc` and `/etc` through `fs`, so they fall back to
    placeholder values unless granted.
  - `process.execArgv` lists only the permission flags.
  - `kataan test` and `kataan wasm` do not take the flags.
  - Untested on Windows.
  - A worker stays restricted even with `execArgv: []`, by choice; Node lets
    it out.
- **TypeScript:** no legacy `experimentalDecorators` / `emitDecoratorMetadata`;
  a few `tsc` ASI edge cases where erasure lets the next line continue an
  expression; columns shift on lines rewritten for enums, namespaces and
  parameter properties; `import x = N.y`, `export import` and exported `let` /
  `var` or destructuring inside a namespace are rejected. No type checking, by
  design.
- **The test runner:** no JUnit or dot reporters, coverage, watch mode,
  snapshot tests, `mock.timers` / `mock.module` or parallel files; a test's
  uncaught asynchronous error (outside its promise) is not attributed to it.
- **Lazy groups:** until a group is installed, `Object.getOwnPropertyNames
  (globalThis)` lacks its names, and timer handles are numbers until
  `process`'s Node half is installed.
- **A stack-trace tie:** when two call sites of a compiled caller fit a natively
  entered callee equally (`rc.down(2, i - 1) || rc2.down(3, i)`), the
  register-stack walk takes the first and can name the wrong receiver and
  column. The sound fix is for the call sequence to store its site word on each
  native call (`src/jit/call_seq.rs` and the aarch64 generic body), a per-call
  cost to weigh against §5.1's call work.
- **Messages:** compiled as a script, `export { a }` is inferred to be a module
  (Node's `vm.Script` says `Unexpected token 'export'`), and its report shows
  the path, not a `file://` URL. Node's warning for ESM syntax in a `.cjs` file
  is not printed. `v`-mode class-set errors and a few parser reasons keep the
  engine's wording, with 238 of the 239 surveyed syntax errors matching
  (`testdata/stack/syntax/`).

---

## 5. Performance frontier

**Current state.** Node columns: `bench/run.sh` wall-clock ratios (kataan /
node, lower is better), short whole-process runs at f8cde115 (2026-12-06) and
steady state with the main loop scaled 4× at 890ae8b3 (2026-11-05). Instruction
columns: x86-64 by callgrind at ca9959b2, aarch64 by qemu at 5918d687
(2026-12-27); across ISAs only a rough guide.

| program | vs node, short | vs node, steady | x86-64 | aarch64 | a64 / x64 |
| --- | ---: | ---: | ---: | ---: | ---: |
| nbody_like | 1.1× | 1.75× | 0.93G | 3.37G | 3.6× |
| method_calls | 0.7× | 0.97× | 0.57G | 1.36G | 2.4× |
| richards_like | 1.0× | 2.2× | 0.38G | 0.77G | 2.0× |
| fib | 0.6× | — | 0.22G | 0.43G | 2.0× |
| closures | 0.9× | 1.3× | 0.42G | 0.80G | 1.9× |
| prop_access | 0.7× | 1.0× | 0.30G | 0.56G | 1.8× |
| string_build | 0.6× | 1.1× | 0.26G | 0.35G | 1.3× |
| loop_arith | 0.8× | 0.91× | 0.51G | 0.61G | 1.2× |
| map_set | 0.8× | 0.72× | | | |
| regex | 0.9× | 0.95× | | | |
| json | 0.7× | 0.95× | | | |
| sort | 0.9× | — | | | |
| (those four together) | | | 4.66G | 4.53G | 1.0× |
| array_ops | 0.9× | 1.0× | 1.89G | 1.65G | 0.9× |
| objects_alloc | 0.2× | 0.34× | 0.11G | 0.07G | 0.6× |
| **total** | | | **10.26G** | **14.49G** | **1.41×** |

objects_alloc no longer measures allocation (its objects are scalar-replaced).
`bench/js4` against node (2026-12-10/11): derived_class ~2–3×, dstr_swap 1.8×,
switch_dispatch 1.6×, forin 0.6×, accessors 0.4×. `bench/js2` (13 programs) and
`bench/js3` (14) have no node figures recorded. Startup: an empty program counts
~6.0M instructions (2026-12-27; ~2.5 ms when it was 4.9M) against node's
~14 ms; a CommonJS hello world ~15 ms (63.5M) against 14 ms.

### 5.0 Algorithmic complexity of the core data structures

Scaling probes (time at *n*, 2*n*, 4*n*) found and fixed every quadratic path in
strings, arrays, `Map` / `Set`, `delete`, iterators and `let` environments.
Strings flatten in place at the cell level (`Realm::flatten_string`); a per-node
cache was tried and reverted for its O(n²) memory.

- **`push` is still superlinear** (~×3.7 per doubling, last measured 2026-08),
  and so is the rest of `call_method`'s per-dispatch work. Re-measure this
  first: the array paths have changed a great deal since.

### 5.1 Long-standing performance work

**Measurement**

- **The switch audit** is a standing rule (§0): rerun it when the suites
  change. It last ran on 2026-12-27, over 257 switches × 46 programs on both
  ISAs; the removal commits' messages give the method and the numbers. The
  switches below await a decision, and are kept until then:
  - **0.1–0.3% on one program:** `JIT_CONCAT` (`template` +0.23%),
    `RX_TAILRUN` (`textpipe` +0.23%, aarch64 +0.16%), `LITINTERN` (`eventsim`
    +0.18%; on aarch64 `jsonround` is 0.62% faster without it),
    `DIRECT_DEFINE` (`template` +0.17%), `UNIT_CASE` (aarch64 `textpipe`
    +0.18%), `IDENTSUB` (`minilang` +0.19%), `POSTOOL` (`objchurn` +0.28%,
    inside that program's noise).
  - **Code size or layout only**, which instruction counts cannot see:
    `CALLCOLD`, `GUARDCOLD`, `EPOCHSUB`.
  - **Flat because no suite program reaches the case:** `FARADD` (~450 lines),
    `XREALM` (~670), `SHARED` (~320), `SWITCH_NUM` / `JIT_SWITCHNUM` /
    `SWITCH_TREE` (~520, guarded by a scaling test), `FNDECL_SHARE`,
    `REALM_TEMPLATE` / `REALM_BOOT` (~1,470; they pay from the second realm
    or interpreter on). `NUMNEST` is flat too, but removing it may leave ~100
    lines of nest-entry code dead.
- **Record node figures for `bench/js2` and `js3`** (`bench/run2.sh`; js3 has
  no script, but `BENCH_DIR=bench/js3 bench/run.sh` works), and re-run the
  `bench/js` steady state (last done 2026-11-05) and `bench/run4.sh`.
- **Missing benchmarks:** SunSpider / Kraken-style programs and realistic
  scripts; cold start against `node -e` / `bun`; code-cache load / evict /
  reload throughput; per-object memory against V8 / JSC.

**Calls, x86-64** (`fib(35)` ~1.3× node, 2026-12-11)

- A call costs ~45 instructions of call sequence plus ~30 to re-check the
  inlined guard after it (every call empties the guard's memo and limits slot).
  A global read costs 9; its empty-entry test could go if the cache filled every
  entry on an epoch change.
- The first call of each activation makes the full limit checks out of line,
  because the entry resets the shared proof (inheriting the caller's would need
  slack for the callee's depth and frame). Constant operands are still stored to
  the register file for the slow paths, and the prologue pins the arena and
  fills receiver-cache keys it rarely needs.

**Method-heavy loops, x86-64** (`acc.add(a.dot(b) + a.scale(i & 7))`: ~125
instructions an iteration, ~3.7× node, 2026-12-06)

- The `acc.add` method read is a memo compare with the int registers saved
  around it (~13); property reads store results to the register file that
  nothing reads (4 × 1); the inlined guards store arguments and reload promoted
  registers; `(this.s + v) | 0` converts between double and int on both sides.

**Objects and construction**

- **Derived construction** (`bench/js4/derived_class`; a three-level
  construction with a field is ~2× node): shape refcounts could be elided across
  a whole construction (sound only where no exit to Rust can intervene);
  preallocation at the most-derived `new` for a `super()` chain is off in
  promoted loops, whose copies emit separate guards, and a base constructor
  reached through `super(…)` is never pre-initialised; a derived class's
  `InitFields` with fields is a helper call on both backends; the polymorphic
  `s.area()` guard costs ~35 a call.
- **Past twelve properties:** a far-spill read is three dependent loads. Each
  add is its own fresh-chain step (~20 instructions with its shape-count moves)
  when the values are computed between the adds.
- **The fifth property spills** to the 80-byte out-of-line part, because an
  object is one fixed 64-byte cell (§6). Three ideas were measured and
  deferred: a right-sized spill per site, freeing a header word for a fifth
  inline slot, and interned shape keys (~1% of boot).

**Realms** (§4.0 has the mechanism: running-realm keyed fast paths, realms
copied from a template)

- **Calling a context's compiled function from main** costs ~1,160
  instructions, against ~75 within one realm: copying the intrinsics' 12 slots
  each way (~140), the global and prototype epochs (~70 each), the host's guard
  (~100 in, ~80 out), the realm tags (~80) and the trampoline's two helpers
  (~180). Swapping a pointer to the realm record instead was measured and
  rejected: every fixed-offset slot read would gain a load.
- **Creating a context** takes 0.46–0.48 ms and 361 KB (node 0.19 ms, 158 KB).
  Per copy: `Cell::try_clone` ~0.45M instructions, forwarding ~0.25M,
  `aux_props` inserts ~0.15M, realm tags ~0.13M, heap allocation ~0.07M; the
  rest is memory (64-byte cells plus spill and attribute storage, where V8
  deserializes compact pages). **Lazily built namespaces** (measured, not
  done): `Temporal` (242), `Intl` (82) and `WebAssembly` (64) are a third of a
  copy's ~1,100 built-in objects, ~0.5M instructions and ~120 KB a context, and
  need a materialize-on-read hook in every global read path.
- A mixed loop inside a context pays for minor collections of its young cells.

**Native and host calls** (callgrind, x86-64)

- **The match result's `aux_props` entry** (~120–140 a result: inserted, then
  pruned at the next minor collection). `aux_links` is only a cache emptied at
  every collection. Making it the record would need all ~140 `aux_props`
  readers and the ephemeron passes to consult it. An aux handle in `ArrayElems`
  is the clean form, but it changes the array layout that compiled code on both
  backends reads.
- **In a `matchAll` step** (~2,926 instructions): `regexp_pristine`'s recheck
  (~170), the host crossing (~115), and `jit_helper_iter_next` with
  `vm_iter_step` (~320).
- **In an `exec`** (~2,875 in the dense loop): the call path (~550: `try_call`,
  the crossing, the read memo, the host's dispatch) around ~350 for
  `regexp_exec_lean` itself.
- **A built-in the host runs** (`FastOp::HostDirect`): the crossing, then the
  `call_with_this_serial` / `call_with_this_dispatch` / `call_native` cascade
  and its root scope (~450). Two variants were tried for no suite gain: a
  direct host entry, and starting `String.prototype` methods at their own arm.
- **A by-entry dispatch inside `call_method`** for the families the host still
  matches by name (needs the interpreter's method bodies keyed by code). An op
  the VM serves (`indexOf`, `slice`, `Object.keys`, …) pays the helper (~80)
  and the site's proof of the method (~150–250).
- **Small-input `node:crypto`** (sha256 of 32 B: 1.10 µs against node's 0.71):
  the result `Buffer` costs ~5.8k instructions (as much as a bare
  `new Uint8Array(32)`), the `Hash` construction ~8.6k (two JS frames, a host
  call, a native-state insert, the `_options` shape add), and each native
  method call ~2k.
- **`Buffer`:** `utf16le` transcoding is scalar, ~20 instructions a unit
  (kataan keeps WTF-8 where V8 keeps UTF-16): per MB, `from(cjk, 'utf16le')`
  takes 0.32 ms against node's 0.12, the mixed form 0.51 against 0.15, `write`
  0.29 against 0.02. `allocUnsafe(16)` takes 0.35 µs against 0.04. A 50 MB
  `writeFileSync` takes ~42 ms against 25, because the pool job copies its data.
- **`util.inspect`** of a small value pays ~1.5 µs of option and prototype
  reads (a function 1.7 µs, node 0.22).

**Startup** (release x86-64; pages touched, not instructions, are the lever now)

- An empty run has ~765 minor faults (`--version` has 427), ~210 of them
  relocations: the `intl` crate's 27,918 (79 RELRO pages of LLVM switch
  tables), `timezone_data`'s 6,386 and kataan's own 10,869 (mostly panic
  `Location`s and string tables). The levers are upstream, or a non-PIE CLI
  (−0.4 ms, not adopted because of the fixed load address).
- **Realm boot:** each property costs a shape node and a key string, ~0.8M of
  `Interp::new`'s 2.9M (`Realm::set_property` → `Object::add_new` →
  `Shape::add`). A bulk-built layout in `object.rs` / `shape.rs` would save part
  of that. Builtins could also be installed lazily; `tests/global_graph.rs`
  pins the graph a lazy install must reproduce.
- **A hello world** (63.5M instructions): the `events` and `process` preludes
  cost ~20M and the CommonJS loader prelude ~9M. Of their compile,
  `srcpos::resolve` walks each source by `char_indices` (2.0M; an ASCII fast
  path would halve it), the `refs_*_w` capture analysis inserts into a
  `BTreeMap` per reference (1.8M, plus 0.7M to drop it), and regex literals
  compile at load (0.5M).
- **The front end** costs ~200 instructions a token: an identifier allocates
  its `Box<str>` name, a member or call chain walks the whole precedence ladder,
  and the early-error pass is a second walk of the tree.

**Interpreter and GC**

- Freeing costs ~3 ns an object (drop plus free-list push); closure allocation
  was ~8× the empty loop in the last sweep (2026-08), all of it the heap
  allocation itself. Suspension clearing costs the interpreter +2.5% on
  suspension-heavy loops (~87 instructions in `Clears::clear`).
- The interpreter's code layout moves `bench/js/fib.js` by ±9% between
  identical builds: measure interpreter changes in instructions.

**aarch64** (14.49G against x86-64's 10.26G on `bench/js`; per iteration, qemu)

- **method_calls** (1.36G against 0.57G): its arithmetic checks for Numbers in
  fields that only ever hold them (x86-64's numeric tier compiles in
  Number-only field facts); the inlined `new Vec` allocation and its field adds
  cost ~120 an iteration; it reads the class binding's cell.
- **richards_like** (0.77G against 0.38G): the polymorphic
  `this.tasks[i].run(this)` guard costs ~90 a call (x86-64 keeps a
  self-contained memo per way, proved until the next call); the `sched.route`
  method read costs ~65 (x86-64 ~5), and a proof for it needs frame words
  beyond the prologue's 496-byte reach. A direct-mapped memo by `[[Prototype]]`
  and a `GetMethod` result proof were tried and saved nothing.
- **Native calls** (fib 0.43G against 0.22G, ~163 a call): a call from an
  inlined body runs a 36-instruction stub to build its frame header (x86-64
  pushes it as part of the call); aarch64 bumps `ctx.call_depth` on every
  native call where x86-64 does not, which likely also skips GC safepoints
  inside native callees. x86-64's headerless calls and lazy hidden counts are
  not ported.
- **closures** (0.80G against 0.42G): the `fs[i](r)` guard decodes each new
  closure and walks its captured cell; box reads and writes and `MakeClosure`
  are slow.
- **Code layout:** unconditional branches around slow paths are 5–6% of
  aarch64 JIT instructions; the assembler has no cold sections.
- **Numeric tier:** carried fields and field facts are missing; Number checks
  stay on reads of Number-only slots (reading an invariant receiver's field once
  per entry would save ~3% of nbody_like's `step`); a region that keeps leaving
  is turned off instead of recompiled without speculation, which needs the
  aarch64 tier-up path to carry the veto; loop_arith's integer counter pays an
  overflow check and a materialized bound on each step.
- **Receiver cache** (`src/jit/a64_recv.rs` lists what x86-64 has on top):
  ways that survive a call while the arena did not move, a walk register's
  stride prediction, the speculative loops' `known` sites, and truthiness-test
  ways.
- **Inlining and objects:** lazily pending markers; inlining callees that make
  tail calls (`inline::untail`); the pre-initialised `new` (x86-64's `PreInit`;
  the fresh adds leave ~15 an add); a far array's growth past the pooled part's
  one value (a helper call).
- **Allocation sinking:** x86-64's pays on `js2/raytrace` (10.4% slower
  without it), so a port is worth measuring there.

### 5.2 Regex throughput

Candidate starts come from the units a match opens with (`regex/prefix.rs`),
tested 64 bits at a time. `split`, `replace`, `match` and `test` over long
subjects are at or ahead of node. What is behind is per call or per match, not
the matcher: an `exec` loop over `/w(or)d/g` summing `m[1].length` takes
22–25 ms (366M instructions) against node's 6–23 ms, a `for-of` over
`s.matchAll(/(\w)\w*/g)` 19–20 ms (356M) against 5–10 ms, and 120,000
`/ab[cg]/.test(t)` on a 15-unit subject ~10 ms against 2 ms.

- **Capture strings,** ~465 a match for two: each is a `Small` rope node and a
  heap cell. A `Slice` of the subject would save only captures longer than 37
  bytes and would keep the subject alive.
- **The collections the allocations bring,** ~440 a match.
- **The result's `aux_props` entry** and the call path: §5.1, *Native and host
  calls*.

---

## 6. Design invariants that still constrain remaining work

- **Own JS bytecode and VM; WASM is a peer engine sharing the backend, not a
  compile target** (routing JS through WASM would forfeit guard-based deopt).
  The one place that emits WASM *for JS* is the sandboxed fallback (§2.1).
- **Serializable, host-native artifacts:** position-independent (indices, never
  pointers), host-native integers with a byte swap on a mismatched host,
  versioned and checksummed (a mismatch recompiles; another byte order converts
  once). Atoms module-local and remapped on load (to do, §2.3); IC slots and
  shapes never serialized; bodies lazy; one store for JS bytecode and WASM.
- **One engine, one truth.** Every tier shares one implementation per op
  (`vm_*`). Compiled code leaves to the interpreter rather than computing
  something else. The bare tier refuses what it cannot run (a compile refusal or
  `VmError::Unsupported`) and never runs it wrongly in silence. It is kept on
  purpose, as the sandboxed, verified path for untrusted bytecode, and has no
  general class lowering. Without `std`, `$262.agent` workers run cooperatively
  and cannot block in `Atomics.wait`. A builtin may still have more than one
  implementation, such as a VM fast path and a host arm, or the built-in
  iterator `next` in both `gen_iter_next` and a `call_method` arm. A fix must
  reach each of them.
- **No raw handles across the host boundary.** The GC compacts, so a value that
  host code holds between engine calls is rooted through a handle scope or a
  persistent handle (§4.0). A host call may collect only from a crossing that
  was vouched for. A Rust panic or a C longjmp is trapped at the boundary and
  becomes a JS throw.
- **Internal machinery holds captured intrinsics, never live global bindings.**
  `globalThis.X = v` mirrors into the declarative binding, and identifier reads
  never consult the global object. Any internal read of a live global is a
  latent tampering bug.
- **Strings assembled from fragments go through `wtf8::append`,** which joins a
  trailing high surrogate to a leading low one. `extend_from_slice` does not.
- **The heap is a `Vec` of equal 72-byte slots** (a 64-byte `Cell` plus its
  header), and handles are slot indices. Variable-size objects would need
  multi-slot cells or a second arena behind every `heap.get`.
- **Compiled code runs only in its home realm.** A call site holds only
  callees of its own body's realm, and another realm is reached through the
  cross-realm trampoline.
- **An empty memo or proof slot is `u64::MAX`, never `0`.** `0` is the bit
  pattern of the Number `+0`, and three separate JIT bugs came from that.

---

## 7. Definition of done

Kataan is "complete" when:

1. **JS:** the Test262 ledger holds only deliberate entries, nothing skipped
   (**met**).
2. **Runtime:** real npm packages run, and the CLI and REPL stand beside `node` /
   `bun` for everyday use (open: §4.2, §4.3, §4.5, §4.6).
3. **JIT:** hot functions compile whatever they touch, with a baseline and an
   optimizing tier and sound deopt, proven against the interpreter and fuzzed
   (open: §2.1).
4. **WASM:** the upstream suite, JS↔WASM interop and WASI (**met**), plus a
   compiling tier on the shared backend (open: §2.2).
5. **D′ / code cache:** any initialized heap snapshots, reloads zero-copy and
   executes (open: §2.3).
6. **Always:** pure Rust, `unsafe` quarantined, CI green across the feature
   matrix with `no_std`, embeddable in under 30 lines from Rust or C.

---

## 8. Reused Karpelès Lab crates

- **`purecrypto`:** WebCrypto, `node:crypto`, `getRandomValues`, TLS. No
  foreign crypto. §4.5 lists the features Kataan waits on.
- **`rsurl`:** HTTP/HTTPS behind `fetch`.
- **`intl`:** Unicode and Intl primitives (normalization, case mapping,
  properties, collation, CLDR data) behind the Intl services.
- **`puremp`:** the `BigInt` backend (`src/bignum.rs` wraps `puremp::Int`,
  `no_std` + `alloc`).
- **`compcol`:** the gzip / deflate / brotli codecs behind compression streams
  and `zlib`.

Shared patterns: lib / CLI / C-FFI packaging, `unsafe` quarantine,
feature-gated layered modules, a sans-I/O core.
