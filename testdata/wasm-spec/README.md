# WebAssembly spec test suite (vendored)

`core/*.wast` are the core-language tests of the official WebAssembly
specification repository, <https://github.com/WebAssembly/spec>, directory
`test/core/`, at tag **`wg-2.0`** (commit
`fffc6e12fa454e475455a7b58d3b5dc343980c10`) — the WebAssembly 2.0 feature set
(MVP, sign-extension, non-trapping float-to-int, multi-value, bulk memory,
reference types). `core/simd/*.wast` are that tag's `test/core/simd/` tests
(fixed-width SIMD, same commit; the generator scripts under `simd/meta/` are
not vendored).

`proposals/` holds the new tests of post-2.0 proposals the engine implements,
copied from each proposal's repository (same layout, same license):

- `proposals/tail-call/` — `return_call.wast`, `return_call_indirect.wast` from
  <https://github.com/WebAssembly/tail-call> `test/core/` (commit
  `a6003d06aefef41e20a3e36fe2e500062555c895`);
- `proposals/extended-const/` — `global.wast`, `data.wast`, `elem.wast` from
  <https://github.com/WebAssembly/extended-const> `test/core/` (commit
  `8d4f6aa2b00a8e7c0174410028625c6a176db8a1`).

The files are unmodified. They are licensed under the Apache License 2.0 (the
license of the spec and proposal repositories' `test/` trees); see `LICENSE` in this
directory.

The gate that runs them is `tests/wasm_spec_suite.rs`, with the known-failure
ledger in `tests/wasm-spec-status.txt`.
