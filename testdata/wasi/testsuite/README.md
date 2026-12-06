# WASI test suite (vendored, preview1)

The `wasm32-wasip1` tests of the official WASI test suite,
<https://github.com/WebAssembly/wasi-testsuite> (Apache-2.0, see `LICENSE`),
from its prebuilt-binaries branch **`prod/testsuite-base`** at commit
`de056c60895ff589996da758c91200cda41feebe` (built from `main` at the time,
2026-11-20). Copied from that commit's directories:

- `assemblyscript/` — `tests/assemblyscript/testsuite/wasm32-wasip1/`
- `c/` — `tests/c/testsuite/wasm32-wasip1/` (wasi-libc programs)
- `rust/` — `tests/rust/testsuite/wasm32-wasip1/` (Rust `std` programs)

Each `NAME.wasm` is one test; `NAME.json`, when present, is its
specification (`args`, `env`, `root` — a directory, relative to the test's
own, preopened as the guest's `/` —, expected `exit_code` and `stdout`;
the format is the suite's `doc/specification.md`). `fs-tests.dir/` is the
fixture tree; the harness copies it to a fresh temporary directory for each
test, since the tests create and delete files in it. `manifest.json` names
each suite.

**One modification:** the DWARF debug-info custom sections (`.debug_*`)
were removed from the C and Rust binaries (they were ~94% of the bytes:
107 MB → 6 MB). Every other section — code, data, `name`, `producers`,
`target_features` — is byte-for-byte as published; custom sections have no
effect on execution. The AssemblyScript binaries are unmodified.

The harness is `tests/wasi_testsuite.rs`; expected failures are listed in
`tests/wasi-testsuite-status.txt`.
