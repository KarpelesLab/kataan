# Vendored web-platform-tests (streams, compression, encoding streams)

Unmodified copies of test files from
[web-platform-tests/wpt](https://github.com/web-platform-tests/wpt) at commit
`b7e78febdba29583dea3d30202fe1e6c401898d2` (2026-12-06), under the 3-Clause
BSD License in `LICENSE.md` (copyright web-platform-tests contributors).

Copied: every `*.any.js` under `streams/` (except `idlharness` and
`transferable/`), `compression/` (except `idlharness`; not `third_party/`) and
`encoding/streams/`, plus the `resources/` helpers they load.

They run through `tests/host_streams.rs` under kataan's own minimal
`testharness.js` (`tests/wpt/testharness.js`); `/common/` helpers and pako are
replaced by small shims there. Known failures are listed in
`tests/wpt-status.txt`; at the time of vendoring they all come from outside the
streams implementation:

- `compression-stream` / `compression-output-length`: fetch `/media/*` files
  from a WPT server.
- `compression-bad-chunks` (shared views), `non-transferable-buffers`: need
  shared / non-transferable `WebAssembly.Memory` buffers.
- `decode-non-utf8`, `decode-attributes`: `TextDecoder` supports only UTF-8
  and UTF-16.
- `decode-utf8` (transferred chunks), `owning-type*` (tentative): need
  `MessageChannel`, `VideoFrame` and the proposed `type: 'owning'`.
- `decompression-brotli-large-window` (tentative): the brotli large-window
  extension is not supported by the codec.

To update: copy the same set from a newer wpt checkout, record its commit
here, and regenerate the list with `WPT_BLESS=1 cargo test --test host_streams`.

## WebAssembly JS API (`wasm/jsapi/`)

Unmodified copies from the same repository at commit
`f728144432fdfe36a80fe9b7534f5eeab9e65298` (2026-12-06), same license
(`LICENSE.md`): every `*.js` under `wasm/jsapi/` except `esm-integration/`
(needs `.wasm` ES module loading from a server), `functions/` (HTML window
tests) and `idlharness.any.js` (needs WebIDL parsing).

They run through `tests/wasm_wpt.rs` under the same `testharness.js`; each
file's `// META: script=` helpers (`wasm-module-builder.js`, `assertions.js`,
…) are loaded from this tree. Known failures are listed in
`tests/wasm-wpt-status.txt`; regenerate it with
`WPT_BLESS=1 cargo test --test wasm_wpt`.
