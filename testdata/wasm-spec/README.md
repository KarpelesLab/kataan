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
  `8d4f6aa2b00a8e7c0174410028625c6a176db8a1`);
- `proposals/exception-handling/` — `tag.wast`, `throw.wast`, `throw_ref.wast`,
  `try_table.wast` from <https://github.com/WebAssembly/exception-handling>
  `test/core/`, and in `proposals/exception-handling/legacy/` the legacy
  instruction set's `throw.wast`, `rethrow.wast`, `try_catch.wast`,
  `try_delegate.wast` from that repository's `test/legacy/exceptions/core/`
  (commit `af287a73d8f3bf7ea216c10592f9e350b947c4f2`).
- `proposals/threads/` — the threads proposal (shared memories, atomic
  memory accesses, `memory.atomic.wait`/`notify`, `atomic.fence`) from
  <https://github.com/WebAssembly/threads> (commit
  `cc535ada1aa21cfaa3cabf3ac73b89acef78a0a0`): every `test/core/threads/*.wast`
  (`atomic.wast` and the multi-threaded `thread`/`wait` scripts) in
  `proposals/threads/threads/`, and that repository's `test/core/`
  `memory.wast`, `exports.wast` and `binary.wast` (their `shared` memory
  limits).
- `proposals/multi-memory/` — the multi-memory proposal's own tests
  (`test/core/multi-memory/*.wast`) from
  <https://github.com/WebAssembly/multi-memory> (commit
  `cf8b5aa27257311b8eac80ae83f4ba22ee308064`). Multi-memory changes 2.0 rules
  the other files check (a second memory is "multiple memories", memory
  instructions carry a zero byte), so the gate enables it
  (`WasmLimits::multi_memory`, on by default in the engine) for these files
  only.

- `proposals/relaxed-simd/` — the relaxed SIMD proposal's tests
  (`test/core/relaxed-simd/*.wast`) from the spec repository's `main`
  branch, where the proposal has been merged (commit
  `4be0857b2e017869ed4c1e7e834a08bdada5caf8`). Their `(either …)` results
  admit every allowed outcome; the engine always picks the same one.
- `proposals/function-references/` — the typed function references
  proposal's own tests (`br_on_null`, `br_on_non_null`, `call_ref`,
  `return_call_ref`, `ref_as_non_null`, `local_init`, `ref`,
  `type-equivalence`), and `proposals/gc/` — the GC proposal's
  (`test/core/gc/*.wast` plus `type-rec.wast` and `type-canon.wast`), all
  from the spec repository's `main` branch at the same commit, where both
  proposals are merged (WebAssembly 3.0). The gate runs them with the 3.0
  relaxations of 2.0 rules on (`WasmLimits::gc`, `multi_memory`).
- `proposals/memory64/` — the memory64 proposal's tests (every
  `test/core/memory64/*.wast`: 64-bit memories and tables, `address64`,
  `align64`, `load64`, `memory_grow64`, `table_copy_mixed`, …) from the spec
  repository's `main` branch at the same commit
  (`4be0857b2e017869ed4c1e7e834a08bdada5caf8`), where the proposal is merged
  (WebAssembly 3.0). The gate runs them with the 3.0 rules on, memory64
  included (`WasmLimits::memory64`: limits flag bit 2, 64-bit memory
  offsets).

The files are unmodified. They are licensed under the Apache License 2.0 (the
license of the spec and proposal repositories' `test/` trees); see `LICENSE` in this
directory.

The gate that runs them is `tests/wasm_spec_suite.rs`, with the known-failure
ledger in `tests/wasm-spec-status.txt`.
