//! Central, tunable resource limits for the engine.
//!
//! Every cap that bounds untrusted work — recursion depths, allocation sizes,
//! the regex step budget, WebAssembly fuel — lives here in one [`Limits`] struct
//! with safe defaults equal to the engine's historical hard-coded constants. An
//! embedder overrides them by constructing a [`Realm`](crate::realm::Realm) with
//! [`Realm::with_limits`](crate::realm::Realm::with_limits) (or via the
//! `*_with_limits` entry points in [`nbvm`](crate::nbvm) /
//! [`nbexec`](crate::nbexec)).
//!
//! ## What is live vs. default-sourced
//! Limits enforced on a path that has a `Realm` in scope — the call/handler/JSON
//! depths, string/array/BigInt sizes, the object→dictionary threshold, and the
//! WebAssembly limits — are read **live** from `realm.limits`, so overriding them
//! takes effect at runtime. A few caps are enforced in standalone, pre-`Realm`
//! code (the JS parser depth, the regex engine, the rope's hard length ceiling);
//! those read the `DEFAULT_*` constants below so the canonical value still lives
//! in one place, but they are fixed at build time rather than per-`Realm`.
//!
//! This module is `no_std`-friendly (plain `Copy` data, no allocation).

/// Default maximum JS-level call/recursion depth before a `RangeError`.
///
/// The count is not what keeps the process from crashing: every way an
/// activation is entered — the interpreter's call, a compiled body's native
/// call sequence, a built-in calling back — also checks the native stack
/// pointer against the thread's limit ([`crate::stack`]) and throws the same
/// catchable `RangeError` when the stack runs out first. The count is the
/// limit while the stack is large enough, which makes the depth reached the
/// same in every tier (an activation's native frame size differs between the
/// interpreter and compiled code): on the CLI's 512 MiB stack an activation
/// costs about 1.5 KiB (compiled) to 3 KiB (interpreted), and a level of
/// callback recursion through a built-in (`map`, a getter, `toString`, a
/// Proxy trap) 4 to 8 KiB, so 12 000 levels fit with room to spare. A thread
/// with a small stack (an embedder's 2 MiB default) gets the depth its stack
/// allows.
pub const DEFAULT_MAX_CALL_DEPTH: usize = 12_000;
/// Default maximum number of arguments held by the live activations together
/// (the interpreter's record of each activation's arguments) before a call
/// throws a `RangeError`: the part of a stack's size a depth count does not
/// bound (a recursion that passes ever more arguments, `f(...a, x)`, holds a
/// number quadratic in its depth). 4 Mi arguments (32 MiB of values) is far
/// more than any call chain a real stack would hold.
pub const DEFAULT_MAX_ARG_WORDS: usize = 1 << 22;
/// Default maximum nesting of `eval` (and `$262.evalScript`) bodies before a
/// `RangeError`.
///
/// The `nbexec` interpreter descends the native stack once per nested
/// expression/statement, and each level consumes far more native stack than a
/// bytecode call frame does. This cap is therefore set well below
/// [`DEFAULT_MAX_CALL_DEPTH`] so the guard fires (throwing a catchable
/// `RangeError`) before a small (~2 MB) host stack overflows and aborts.
///
/// The value is empirically chosen: on a 2 MB stack an optimized build of the
/// interpreter overflows on a left-deep `1+1+…+1` expression at roughly depth
/// 3700, so a cap of 1500 keeps a comfortable (~2.5×) safety margin while still
/// permitting genuinely deep nesting. It does not regress test262/conformance,
/// since deep *call* recursion resets the eval-depth counter at each function
/// frame (and is bounded separately by [`DEFAULT_MAX_CALL_DEPTH`]).
pub const DEFAULT_MAX_EVAL_DEPTH: usize = 1500;
/// Default maximum try/catch handler-stack depth.
pub const DEFAULT_MAX_HANDLER_DEPTH: usize = 100_000;
/// Default maximum `JSON.stringify` nesting depth (and that of the
/// `JSON.parse` reviver walk): no count at all. Those recursions check the
/// real native-stack headroom ([`crate::stack::exhausted`]) at every level and
/// throw a RangeError only when the stack is truly out, so the depth they
/// reach is what the thread's stack allows (hundreds of thousands of levels
/// on the CLI's stack). An embedder may still set a count. A reviver-less
/// `JSON.parse` is iterative and bounded by memory only.
pub const DEFAULT_MAX_JSON_DEPTH: usize = usize::MAX;
/// Default maximum recursion depth when stringifying a value for display.
pub const DEFAULT_MAX_DISPLAY_DEPTH: usize = 1000;
/// Default maximum string length (code units) before `RangeError`.
pub const DEFAULT_MAX_STRING_LEN: usize = 1 << 30;
/// Default maximum dense array / typed-array / `ArrayBuffer` length.
pub const DEFAULT_MAX_ARRAY_LEN: usize = 100_000_000;
/// Default maximum BigInt magnitude in bits before `RangeError`.
pub const DEFAULT_MAX_BIGINT_BITS: u64 = 1 << 30;
/// Default own-property count past which an object switches to dictionary mode.
pub const DEFAULT_OBJECT_DICTIONARY_THRESHOLD: usize = 128;
/// Default maximum parser recursion depth in hub levels (SyntaxError past
/// this). Native stack headroom ([`crate::stack`]) is the real bound; this is
/// a backstop.
pub const DEFAULT_MAX_PARSE_DEPTH: u32 = 100_000;
/// Default base of the regex backtracking step budget (per find operation;
/// scaled by the subject length at run time).
pub const DEFAULT_REGEX_STEP_BASE: u64 = 300_000;
/// Default maximum regex lookaround nesting depth during matching.
pub const DEFAULT_REGEX_MAX_DEPTH: u32 = 2_000;
/// Default maximum regex backtrack-stack length (choice points plus undo
/// records) of one match attempt.
pub const DEFAULT_REGEX_MAX_BACKTRACK_STACK: usize = 4_000_000;
/// Default maximum regex *pattern* parser nesting depth (groups/lookaround).
pub const DEFAULT_REGEX_MAX_PARSE_DEPTH: u32 = 300;
/// Default value a `{n,m}` quantifier bound saturates to.
///
/// *Quantifier* accepts arbitrarily long *DecimalDigits*, so a huge bound is not
/// a Syntax Error; the regex parser clamps it here instead. The value is kept
/// above [`DEFAULT_MAX_STRING_LEN`] so the compiler can recognize a clamped
/// bound as unsatisfiable by any subject rather than trying to expand it.
pub const DEFAULT_REGEX_MAX_QUANT: usize = 1 << 31;
/// Default maximum compiled regex program size (instructions).
pub const DEFAULT_REGEX_MAX_PROG_SIZE: usize = 100_000;

/// Default WebAssembly call-frame + block-nesting depth.
pub const DEFAULT_WASM_MAX_CALL_DEPTH: u32 = 1024;
/// Default WebAssembly fuel: instructions a single call may execute before it
/// traps with "out of fuel". `Some` by default so an infinite `loop`/`br 0`
/// terminates out of the box; set to `None` to disable (unbounded).
pub const DEFAULT_WASM_FUEL: Option<u64> = Some(1_000_000_000);
/// Default WebAssembly maximum linear-memory pages (4 GiB).
pub const DEFAULT_WASM_MAX_MEM_PAGES: u32 = 0x1_0000;
/// Default WebAssembly maximum declared table elements.
pub const DEFAULT_WASM_MAX_TABLE_ELEMS: u32 = 10_000_000;
/// Default WebAssembly maximum declared locals per function.
pub const DEFAULT_WASM_MAX_LOCALS: u32 = 50_000;

/// WebAssembly-specific resource limits (the subset threaded into the wasm
/// runtime, which has no `Realm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasmLimits {
    /// Maximum call-frame + structured-block nesting depth (native-stack guard).
    pub max_call_depth: u32,
    /// Instruction budget per call; `None` disables fuel metering (unbounded).
    pub fuel: Option<u64>,
    /// Maximum declared linear-memory pages.
    pub max_mem_pages: u32,
    /// Maximum declared table elements.
    pub max_table_elems: u32,
    /// Maximum declared locals per function.
    pub max_locals: u32,
    /// Whether the multi-memory proposal (WebAssembly 3.0) is enabled: more
    /// than one memory per module and memory indices on memory instructions.
    /// On by default; off, modules are held to the 2.0 rules (one memory,
    /// zero bytes where 3.0 has memory indices) — what the 2.0 spec suite
    /// checks.
    pub multi_memory: bool,
    /// Whether the GC proposal's (WebAssembly 3.0) relaxations of 2.0 rules
    /// apply: a constant expression may read any earlier immutable global,
    /// not only imported ones. On by default; off for the 2.0 spec suite.
    pub gc: bool,
    /// Whether memory64 (WebAssembly 3.0) is enabled: memories and tables
    /// with `i64` addresses (limits flag bit 2), and memory offsets read as
    /// 64-bit LEB128s (then validated against the memory's address type).
    /// On by default; off for the 2.0 spec suite, whose binary tests reject
    /// an offset past `u32` as malformed.
    pub memory64: bool,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            max_call_depth: DEFAULT_WASM_MAX_CALL_DEPTH,
            fuel: DEFAULT_WASM_FUEL,
            max_mem_pages: DEFAULT_WASM_MAX_MEM_PAGES,
            max_table_elems: DEFAULT_WASM_MAX_TABLE_ELEMS,
            max_locals: DEFAULT_WASM_MAX_LOCALS,
            multi_memory: true,
            gc: true,
            memory64: true,
        }
    }
}

/// Tunable resource limits for a [`Realm`](crate::realm::Realm). `Default`
/// reproduces the engine's historical behavior; see the module docs for which
/// fields are enforced live vs. at build time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum JS call/recursion depth before a `RangeError` (live).
    pub max_call_depth: usize,
    /// Maximum nesting of `eval` / `$262.evalScript` bodies before a
    /// `RangeError` (live). Each level parses, compiles and enters a nested VM
    /// run on the native stack, far more than a bytecode call frame, so it is
    /// kept separate from (and below) [`Self::max_call_depth`].
    pub max_eval_depth: usize,
    /// Maximum try/catch handler-stack depth (live).
    pub max_handler_depth: usize,
    /// Maximum `JSON.parse`/`stringify` nesting depth (live).
    pub max_json_depth: usize,
    /// Maximum display/`toString` recursion depth (live).
    pub max_display_depth: usize,
    /// Maximum string length in code units (live).
    pub max_string_len: usize,
    /// Maximum dense array / typed-array / `ArrayBuffer` length (live).
    pub max_array_len: usize,
    /// Maximum BigInt magnitude in bits (live).
    pub max_bigint_bits: u64,
    /// Own-property count past which an object converts to dictionary mode,
    /// bounding shape-transition-tree growth (live).
    pub object_dictionary_threshold: usize,
    /// WebAssembly limits (live: threaded into the wasm runtime).
    pub wasm: WasmLimits,
    /// Install the Test262 host hooks (`$262_createRealm`, `$262_evalScript`,
    /// `$262_detachArrayBuffer`, `$262_IsHTMLDDA`, `$262_agent_*`, …) as
    /// globals. **Off by default**: they are conformance-harness plumbing, not
    /// part of the language, and an ordinary embedder or the CLI must not
    /// expose them to user scripts (`$262_IsHTMLDDA` hands out an object that
    /// lies about `typeof`; `$262_agent_start` spawns threads). Only a Test262
    /// runner turns this on, through [`Limits::with_test262_host_hooks`]. Not a
    /// resource limit, but `Limits` is the configuration every entry point
    /// already threads into each `Interp` it builds — including the realms
    /// `$262.createRealm()` makes and the agents `$262.agent.start` spawns.
    pub test262_host_hooks: bool,
}

impl Limits {
    /// These limits with the Test262 host hooks enabled (see
    /// [`Limits::test262_host_hooks`]).
    #[must_use]
    pub const fn with_test262_host_hooks(mut self) -> Self {
        self.test262_host_hooks = true;
        self
    }
}

// The JS-parser, regex-engine, and rope caps run in standalone code that has no
// `Realm` in scope, so they are not per-`Realm` fields; their canonical values
// are the `DEFAULT_MAX_PARSE_DEPTH` / `DEFAULT_REGEX_*` / `DEFAULT_MAX_STRING_LEN`
// constants above, which those modules reference directly. Keeping every cap's
// default in this one file preserves a single source of truth.

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            max_eval_depth: DEFAULT_MAX_EVAL_DEPTH,
            max_handler_depth: DEFAULT_MAX_HANDLER_DEPTH,
            max_json_depth: DEFAULT_MAX_JSON_DEPTH,
            max_display_depth: DEFAULT_MAX_DISPLAY_DEPTH,
            max_string_len: DEFAULT_MAX_STRING_LEN,
            max_array_len: DEFAULT_MAX_ARRAY_LEN,
            max_bigint_bits: DEFAULT_MAX_BIGINT_BITS,
            object_dictionary_threshold: DEFAULT_OBJECT_DICTIONARY_THRESHOLD,
            wasm: WasmLimits {
                max_call_depth: DEFAULT_WASM_MAX_CALL_DEPTH,
                fuel: DEFAULT_WASM_FUEL,
                max_mem_pages: DEFAULT_WASM_MAX_MEM_PAGES,
                max_table_elems: DEFAULT_WASM_MAX_TABLE_ELEMS,
                max_locals: DEFAULT_WASM_MAX_LOCALS,
                multi_memory: true,
                gc: true,
                memory64: true,
            },
            test262_host_hooks: false,
        }
    }
}
