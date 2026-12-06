# WebAssembly spec test suite (vendored)

`core/*.wast` are the core-language tests of the official WebAssembly
specification repository, <https://github.com/WebAssembly/spec>, directory
`test/core/`, at tag **`wg-2.0`** (commit
`fffc6e12fa454e475455a7b58d3b5dc343980c10`) — the WebAssembly 2.0 feature set
(MVP, sign-extension, non-trapping float-to-int, multi-value, bulk memory,
reference types). The `simd/` subdirectory is not vendored yet.

The files are unmodified. They are licensed under the Apache License 2.0 (the
license of the spec repository's `test/` tree); see `LICENSE` in this
directory.

The gate that runs them is `tests/wasm_spec_suite.rs`, with the known-failure
ledger in `tests/wasm-spec-status.txt`.
