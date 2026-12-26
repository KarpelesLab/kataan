# Kataan Roadmap — the road to a complete JS + WASM engine

Kataan is a JavaScript engine written in pure Rust, usable three ways — a
standalone binary, a Rust library, and a C library. This roadmap describes **the
work that remains** to reach a fully complete, conformant, high-performance
JS + WASM engine, and a runtime that stands beside Node.js / Bun / Deno. Finished
foundations are summarized once (§1) and not re-litigated; everything after is
forward-looking.

> **Status update (2026-12-06).** Test262 is unchanged at 53,374 / 53,377
> (the same 3 ledgered failures). Since the September headline the work has
> been performance: the bench suite (§5.1) is now at or ahead of node on 13 of
> 14 programs. **CI is red on macOS only** since 2026-11-27 (first bad push
> `88772a61`, last good `b6199b40`): `tests/deep_nesting.rs`
> `runaway_js_recursion_is_a_range_error_on_any_stack` gets a `TypeError`
> instead of a `RangeError` for runaway recursion through a growing spread
> (`function f(...a) { return f(...a, 1); }`). Prime suspect: `62ea19a2`
> (`Op::CallSpreadMid`'s direct call path), not yet bisected. This blocks the
> v0.0.12 release PR. **Next, in order:** (1) fix that regression; (2) §2.1 —
> a native call from machine code into a compiled callee, inline callee
> caching, generator/async bodies, aarch64; (3) the §5.1 pattern gaps
> (`switch` dispatch, derived-class construction, destructuring swap,
> accessor loops, `for…in`); (4) §2.2 WASM reference types + the upstream
> `.wast` suite in CI; (5) the §4.0 C ABI mirror; (6) §4.2 CommonJS /
> `node_modules` resolution.
>
> **Headline status (2026-09-08):** the official tc39/Test262 corpus (~53k
> tests, **`staging/` now included** in the gate) runs in CI gated by
> `tests/test262-status.txt`. Current pass-rate **≈ 99.99 %** — 53,374 of the
> 53,377 *ran* tests, **3 ledgered failures**, 2 skipped (the `CanBlockIsFalse`
> pair: this host's main thread can block). Nothing is feature-gated any more:
> `import-bytes` landed, and Temporal / Atomics / agents / cross-realm run
> (§3.9). The Atomics multi-agent scheduler is complete (§3.8).
>
> **What the last 3 are — all deliberate.** The two `intl`-crate gaps once
> filed as **KarpelesLab/intlrs#32** (region subtag dropped for number symbols;
> no `de` *search* collation) are closed: `intl` 0.6.2 vendors the region
> `numbers.json` files and bundles the CLDR `search` collations as
> `<locale>-u-co-search`, and `intl402/` is 3,341/3,341. One remaining failure
> is `TypedArray/prototype/slice/speciesctor-return-same-buffer-with-offset.js`,
> an upstream harness bug: passing it would mean writing through an immutable
> buffer and breaking 47 sibling tests. Two are
> `staging/sm/` Annex B tests expecting `{ function arguments(){} }` to
> override the arguments object, which the normative
> `annexB/language/function-code/block-decl-func-skip-arguments.js` forbids
> (V8 fails them too). Each is annotated inline in the ledger with its owner.
>
> **One engine (2026-10-05):** the bytecode VM, hosted by the interpreter
> runtime, runs every program — scripts, modules, eval code, `Function`
> bodies, `$262.agent` workers — and the tree-walker is gone as an executor
> (§2.0). Garbage is collected inside function bodies at the VM's published
> safepoints — see the `nbexec::gc` and `nbvm::vm_safepoint` docs.
>
> The Intl *structure* — subclassing, `formatToParts` incl. unit/compact,
> `resolvedOptions`, Segmenter `containing`, `localeCompare` / `toLocaleString` /
> `Date.toLocale*` option plumbing — is done, as are per-calendar eras and month
> names, `formatRange` via the crate's range support, and **ES modules + dynamic
> `import()`** (§3.1).
>
> Recently converted (ledger-verified): the **live-iteration** cluster (Set/Map +
> typed-array observe mutation mid-iteration), the **class element** cluster
> (private-method timing, static-privates-not-inherited, class-name `const`),
> **Annex B web-compat** (HTML comments + legacy octal in strings/regex),
> **String exotic** own-property surface, **BigInt** on the reused `puremp`
> backend, full **subclassing** across the builtins (incl. Promise / ArrayBuffer /
> WeakRef / AggregateError / Intl `NumberFormat`/`DateTimeFormat`), the **module**
> cluster (cross-module/circular import-closure, re-export-of-import, namespace
> `isSealed`), the **Intl.Segmenter** surface, the **`toLocaleString` family**
> (Number/Date route through the real formatters), **`Float16Array`** (ES2025), and
> a **feature-complete §4.0 Rust embedding API** (register_fn/constructor, handle
> scope, async continuation, native-state + finalizers) with the **C ABI value
> layer** begun. Systematic probing of every builtin/Intl/module area has been
> exhausted at the *structural* level — what remains is CLDR-data, threading
> (Atomics/agents), Temporal, the async-generator microtask rewrite, and the C ABI
> context/callback bridge.

---

## 0. Non-negotiables (unchanged)

- **Pure Rust, no foreign code on the critical path.** Crypto/TLS via
  [`purecrypto`](https://github.com/KarpelesLab/purecrypto), HTTP via
  [`rsurl`](https://github.com/KarpelesLab/rsurl); regex, Intl-lite, GC, and the
  WASM engine are all in-house.
- **`unsafe` is quarantined.** `unsafe_code = "deny"` (not `forbid`); only the
  `ffi` module and a small, audited set of VM/JIT/mmap hot-path primitives opt
  back in with a scoped `#[allow(unsafe_code)]` + safety comment.
- **`no_std` core stays buildable.** `--no-default-features --features alloc`
  must compile in CI; std-only APIs (`f64::fract`/`trunc`, clock, threads) never
  leak into the language core. The full Test262 run uses the `std` build, so a
  no_std break is invisible there — build the matrix.
- **Specification fidelity, measured.** Conformance is the official Test262 (JS)
  and the upstream WebAssembly spec suite (WASM); correctness is never knowingly
  traded for speed without a flag. **Zero-regression rule:** the ledger only ever
  shrinks; a change that fails any not-yet-ledgered test is reverted or fixed
  before commit.
- **Deployable, host-native bytecode + heap.** Compiled bytecode — and an
  initialized heap — are first-class serializable artifacts (§2.3 / §6).

---

## 1. Where we are now (the finished base)

Treat this as done; build on it.

- **Front end:** complete lexer + full ECMAScript parser + AST, with parse-time
  early-error validation (incl. regex literals).
- **One execution engine:** a **register bytecode VM** (`nbvm`) hosted by the
  interpreter runtime (`nbexec`: realm, built-ins, job queues, modules, realms,
  agents). Every entry point — `kataan run` / `eval`, the REPL, the C ABI, the
  web build, `Interp::run` and the Test262 runner — compiles to bytecode; a
  compile refusal or VM fault is an error, never a re-run (§2.0). `.ktbc`
  artifacts are hosted too (`kataan compile`, §2.3); the bare VM tier (no
  host) backs `compile --bare` artifacts, the C ABI's `kt_compile` and the JIT
  tests.
- **Object model in production:** NaN-boxed values, hidden classes/shapes +
  transition tree, interned atoms, rope strings, inline-cache slots, a
  generational handle table, and a moving/compacting tracing GC — all behind
  `Realm`.
- **Lazy suspendable coroutines:** generators and `async`/`await` run on a real
  explicit-stack suspension engine — `yield` truly suspends, `next(v)` injection
  and `throw()`-into-`try{yield}` work, and `await` resumes as a **microtask**
  with correct interleaving ordering. Async generators + `for await` + async
  `yield*` (async-iterator protocol) work; remaining async gaps are exact
  per-`await` step ordering in elaborate cases (§3.5).
- **Array model with real holes:** a `NanBox::hole()` sentinel threads through
  iteration, `in`/`hasOwnProperty`, `Object.keys`/`entries`, and the property
  descriptor layer; `Object.defineProperty` on array indices + `length`
  (ArraySetLength: non-writable length, configurable-stop shrink, freeze/seal)
  works via a sparse attribute side-table that leaves the dense fast path
  untouched.
- **ES modules + dynamic `import()`:** module record / link / evaluate with live
  bindings, re-exports, cycles, top-level `await`, namespace objects, and a
  file-resolution host hook (§3.1 for residual edges). **Explicit resource
  management:** `using` / `await using` dispose at scope exit (reverse order, all
  completion paths, SuppressedError aggregation).
- **First-class prototype methods (mostly):** `Array.prototype.map.call(arrayLike)`,
  extracting a method as a value (`const s = [].slice`), and `…prototype.X.call`
  idioms work. **Exception:** `Array`/`Object` are still object-cells, so
  `typeof Array === "object"` and `Array.apply`/`Array instanceof Function` are
  wrong (§3.7).
- **Bytecode codec (`KTBC`)** + **D′ snapshot tier** (`mmap`-reload over the
  moving GC across the reference cell kinds, incl. non-enumerable/internal slots,
  accessors, and `[[Prototype]]` links) + content-addressed, host-tagged artifact
  store. See §2.3 for what remains.
- **Machine-code JIT (x86-64 / Linux, `jit`):** W^X memory; optimizing integer
  path + float path over the SSE-expressible `Math` intrinsics; per-op `eval_*`
  differential oracle. See §2.1.
- **WASM engine (`no_std`):** decode + validate + stack interpreter for the MVP +
  sign-ext + sat-conversion + bulk-memory + multi-value + typed control; a
  `.wast`/WAT harness; the `WebAssembly` builtin with `Module`/`Instance`/
  `Global`/`Memory`/`Table`, host-function imports, and stateful instances. See
  §2.2.
- **Stdlib breadth:** Object/Array/String/Number/Math/JSON (incl. `rawJSON`/
  `isRawJSON`), Map/Set/WeakMap/WeakSet (+ `getOrInsert`/`getOrInsertComputed`),
  **WeakRef** + **FinalizationRegistry**, Symbol (+ real `Symbol.prototype`),
  BigInt, **Promise** (+ combinators, `withResolvers`, `try`), Proxy/Reflect,
  typed arrays (+ `Uint8Array` base64/hex, `from`/`subarray`), DataView, Date,
  in-house RegExp (named groups, lookbehind, `u`/`v` flags, inline modifiers,
  property escapes), `Error.isError`/`Error.prototype.stack`, `RegExp.escape`,
  `Array.fromAsync`, `Math.sumPrecise`, Iterator helpers. C ABI `kt_eval` runs
  scripts end-to-end.

The rest of this document is the gap between that base and "complete."

---

## 2.0 One engine: the bytecode VM as a tier of the interpreter — **done (2026-10-05)**

**Done (2026-10-05).** The tree-walker is retired as an execution engine.
`KATAAN_VM_PURE` reached the gate (53,374 / 53,377, the 3 ledgered failures),
then, in three commits: the whole-run and per-unit fallbacks were removed (a
compile refusal or VM fault is an `InternalError` / `ExecError::Unsupported`,
never a re-run; `KATAAN_VM_STRICT` / `KATAAN_VM_PURE` are gone and the runner
is always pure), script hoisting stopped minting interpreter closures, and the
AST executor was deleted — statements, expressions, interpreter closures
(`Cell::Function` / `Cell::Class`, `invoke`), AST classes, the step-machine
generators/async, module statement execution, the reference-engine API
(`nbexec::eval_source*`, `eval_scripts_typed`, `eval_module_typed*`,
`Interp::run_tree_walk`, `src/nbeval.rs`) and the tree-walker's GC audit
protocol: about 17.9k lines. `nbexec` is now the runtime the VM is hosted by
(realm, built-ins, natives, environments for `eval`/`with`, declaration
instantiation, job queues, modules, realms, agents), and `Interp` lost its AST
lifetime (`Interp::run(&Program)`). Gate unchanged at 53,374 at every step.

Left, none of it a tree-walk path:

- **Bare tier:** `compile --bare` artifacts / `compile_program` + `run_program` run the
  VM with no host, so constructs that need the interpreter are compile
  refusals or `VmError::Unsupported` faults there (see *Bare tier, kept
  deliberately* below).
- **Cross-realm corners** (reported by the realm work, `bd000a1`) are
  closed: a strict tail call into *another realm's* VM function is made as an
  ordinary call (so the callee runs with its realm current), and resuming a
  suspended generator / async function / async generator re-enters its
  function's realm.
- `$262.agent` without `std` (no threads): workers run cooperatively through
  `eval_source_in_realm`, i.e. on the VM like `$262.evalScript` — it cannot
  express a worker that blocks in `Atomics.wait`, as before.

> **Why this comes first (measured 2026-09-28).** Test262 is at 100 % of its
> non-deliberate ledger — but only on the tree-walker. The register VM (`nbvm`),
> which is the path for `kataan run`, the C ABI and the JIT, is a *second, separate
> engine*: it has no global object (names resolve at compile time; built-ins exist
> only as recognized call shapes like `Math.floor(x)` mapped to a 34-entry native
> table), function values are arrays tagged `\0vmfn` (not callable by the
> interpreter, not constructible), errors are plain objects (not `Error`
> instances), and it keeps its own promise/microtask queue, console buffer and
> name-dispatched built-in methods. Any program it cannot run is silently re-run
> from the start on the tree-walker — even after a plain uncaught exception.
>
> `KATAAN_VM_STRICT=1` turns that fallback into a `VmFallback` error so a corpus
> run measures the tier. **Baseline: 1,834 / 53,377** pass on the VM path (and
> those are the module/dynamic-import tests the tree-walker runs anyway); 42,193
> are refused on `new Test262Error(...)` in the harness, 5,265 on `eval`/`Function`.
> The JIT therefore never sees most real code.

**Design.** Do not grow a second built-in library in the VM. The VM runs *inside*
an `Interp`: the interpreter owns the one realm, global environment, intrinsics,
built-ins, promise machinery and console; the VM compiles what it can to registers
and delegates the rest. Borrow structure: the VM keeps its `realm: &mut Realm`
(so the VM and the JIT's layout-probed offsets are untouched) — the interpreter's
realm is *moved* into the VM run and swapped back only for the duration of a
delegated call. Globals are read through the interpreter's global scope, which
needs no swap.

**Stages** (each gated by the ordinary corpus ledger, and measured by a
`KATAAN_VM_STRICT` corpus run):

1. **Run inside an `Interp`** — the script entries build an `Interp`, move its
   realm into the VM, and route console output and errors through it; VM errors
   become real `Error` instances.
2. **Global environment** — unknown identifiers read/write the global scope at
   runtime (`LoadGlobal`/`StoreGlobal`, `typeof` on undeclared), top-level
   declarations become global bindings, so a later script sees an earlier one's
   functions (the harness is a separate script from the test).
3. **Cross-tier calls** — the VM calls and constructs any interpreter callable,
   and the interpreter calls VM closures (a VM callback handed to a built-in).
   VM function values become real function cells carrying their program.
4. **`new` on plain functions**, `prototype`, `new.target`; then the
   **`arguments`** object.
5. Retire the VM-private runtime pieces (`builtin_method`, the native table, the
   VM microtask queue) in favour of the interpreter's, keeping only fast paths
   proven equal by differential tests; then per-*function* fallback instead of
   whole-program re-runs.

Exit: the corpus runs on the VM with `KATAAN_VM_STRICT` and the same ledger.

**Progress (2026-09-29).** Stages 1–4 landed (`dc64202`, `7bce553`, `ed02c69`,
`94da4ef`): hosted runs, the global environment and a shared function table,
calls and construction across the tiers, the `arguments` object, `new` on
plain functions, and real `Cell::VmFunction` closures — **26,378 / 53,377** on
the VM with the fallback disabled.

**Progress (2026-09-30).** **51,404 / 53,377** on the VM (`KATAAN_VM_STRICT=1`),
~180 wrong results, gate unchanged. Since stage 4: lexical `this`/`new.target`,
TDZ cells, BigInt, spread, host `Function`/indirect `eval`, top-level direct
`eval`, mapped `arguments` (real parameter-cell aliasing when observable),
object literals that *define* members, **runtime classes** (incl. private
elements), block functions + Annex B.3.3, `finally` on every exit path, and
**suspended frames**: generators, `yield*`, async functions, async generators
and `for await` are VM frames whose registers/pc/handlers are saved on
`yield`/`await` and resumed by the host's own promise reactions (ordering
identical to the tree-walker); generator `return()`/`throw()` run finally
blocks and iterator closes. Harness files (`propertyHelper.js`,
`temporalHelpers.js`, `asyncHelpers.js`) gated thousands of tests each.
Remaining refusals, largest first:

- direct `eval` inside functions/blocks 832; `with` (~150);
- `using` declarations 126; `$262.agent` (agent baton handoff) 112;
- `switch`-case function declarations ~84; parameter-default TDZ 66;
- Then stage 5: per-function (not whole-program) fallback, and retiring the
  VM-private runtime pieces.

**Product entry points (2026-10-04).** Every way a user runs code now goes
through the hosted VM, so retiring the tree-walker as an *execution* engine
only has to shrink one fallback:

- **`Interp::run`** — the embedding API — compiles the script into the
  interpreter's **persistent** function table (each run appends to it, the way
  `execute_scripts_typed` shares one table across scripts) and runs it hosted.
  The table stays installed after the run, so closures a script leaves in
  globals, timers or promise reactions stay callable, and consecutive runs (a
  REPL, an embedder feeding scripts) share globals *and* closures. Only a
  program the compiler refuses — decided before any code runs — goes to
  `Interp::run_tree_walk`, counted by `Interp::tree_walked`. A VM throw is final
  (no re-run). Routed through it: the CLI's `run`/`eval`/`nbrun`, `hostrun`
  (+ the timers prelude) and `repl`; `kt_eval`, `kt_eval_capture` (the web
  build), `kt_eval_with_buffer`, `kt_eval_with_external_buffer`, `kt_snapshot`;
  and `nbvm::execute`/`execute_with_limits`/`execute_capturing`, which are now
  thin wrappers over it (the old standalone-realm VM with a whole-program
  tree-walk re-run is gone from these entries). `tests/vm_entry_points.rs`
  and the `host_*` suites assert `tree_walked() == 0` for them. Moving them
  surfaced VM gaps the corpus gate cannot see (it re-runs a program on the
  tree-walker after *any* VM throw): a script's completion value through
  `if`/loops/`switch`/`try` (UpdateEmpty, a completion register in script
  bodies), `Function.prototype.toString` source text for VM closures (kept per
  function-table entry), VM closures in D′ snapshots (`SnapCell::VmFunction`),
  hosted `.size` reads, `return` values fixed before a `finally` runs,
  `(a?.b)()` keeping `this`, host-function `name`/`length`, and cross-realm
  `newTarget` prototypes.
- **Reference tier, kept on the tree-walker** (until 2026-10-05, then
  deleted): `nbexec::eval_source*` / `eval_scripts_typed` /
  `eval_module_typed*`; `$262.agent` workers moved to the VM first.
- **Bare tier, kept deliberately:** `compile_program` + `run_program`/
  `run_program_capturing`, the `.ktbc` artifact format (`kataan compile`/`run
  x.ktbc`, `kt_compile`/`kt_load_bytecode`) and the JIT's tests run the VM over
  a bare `Realm` with no host interpreter. A hosted script needs its host's
  `GlobalDeclarationInstantiation` over the *AST* (`prepare_script_for_vm`),
  which an artifact does not carry, and the bare tier is the sandboxed,
  verified path for untrusted bytecode. **Hosted artifacts — done
  (2026-12):** `kataan compile` now writes a hosted script artifact
  (`artifact::script`, `KTSC`) that serializes the declaration lists
  (`nbexec::ScriptDecls`) alongside the table, so `.ktbc` runs the full
  language; `compile --bare` and `kt_compile` keep the bare tier.

**Retiring the tree-walker: inventory (2026-10-05)** — all of it removed, see
*Done* at the top of this section. `KATAAN_VM_PURE`
(53,372 / 53,377) is now the truth, so the tree-walker stops being an
*execution* engine. What `nbexec` keeps is the realm, built-ins, natives and
host services the VM calls through `VmHost`; what goes is every path that can
still execute AST statements or expressions:

- **Whole-run fallbacks** (a compile refusal or *any* VM error re-runs the
  program from scratch on the tree-walker): `nbvm::execute_typed_interruptible`
  and `execute_scripts_typed` (→ `nbexec::eval_source_typed_interruptible` /
  `eval_scripts_typed`, also taken for a Script that parses as a Module), the
  module entries in `nbvm/vm_module.rs` (`execute_module_entry` /
  `execute_script_with_import_base` → `nbexec::module::eval_module_typed*` /
  `eval_script_typed_with_import_base`; a VM *throw* re-runs too), and
  `Interp::run`'s compile-refusal fallback to `Interp::run_tree_walk`.
  `KATAAN_VM_STRICT`/`KATAAN_VM_PURE` exist only to switch these off.
- **Per-unit fallbacks inside a hosted run:** `vm_eval_program` /
  `vm_dynamic_function` returning `None` (no VM table, or eval code / a
  `Function` body the compiler refuses) → `run_eval_body` / an interpreter
  closure from `build_function_constructor_kw` — reached from direct/indirect
  `eval`, `Function`/`GeneratorFunction`/`AsyncFunction` constructors,
  `$262.evalScript`, `createRealm().evalScript`, ShadowRealm `evaluate`, and
  `$262.agent.start` (`eval_source_in_realm`); a module the VM refuses
  (`vm_compile_pending` → `modules.vm_note`) runs its body through
  `exec_module_stmts` with interpreter-closure functions
  (`instantiate_module_functions`).
- **Interpreter closures still minted on the VM path:** `prepare_script_for_vm`
  / `hoist_with` creates top-level `function` declarations as `Cell::Function`
  closures that the VM script body overwrites before user code runs (and the
  eval path skips via `hoist_skip_fns`).
- **The reference engine API:** `nbexec::eval_source*`,
  `eval_source_capturing*`, `eval_source_typed*`, `eval_scripts_typed`,
  `nbexec::module::eval_module_typed*` / `eval_script_typed_with_import_base`
  / `execute_module`, `Interp::run_tree_walk`, `examples/srun.rs`'s
  `KATAAN_SRUN_TIER=nbexec`, and the old AST expression evaluator
  `src/nbeval.rs`.
- **The executor itself** (dead once the above are gone): statements
  (`stmt.rs`, ~2.1k lines), expressions (`expr.rs`, ~6.6k), interpreter
  closure calls / `invoke` / `invoke_inner` / tail calls and argument binding
  (much of `call.rs`, ~4.9k), the step-machine generators, async functions and
  async generators over the AST (`generator.rs`: `make_lazy_generator`,
  `lazy_gen_resume`, `gen_step` … ~4.5k of 5.6k), AST class evaluation
  (`class.rs`: `make_class`, `instantiate`, `run_constructor`, field
  initializers), module statement execution (`exec_module_stmts`,
  `exec_export`, `run_module_body_inner`'s AST arm, the TLA coroutine over the
  AST), the `FnDef`/class tables and the `Cell::Function`/`Cell::Class` heap
  variants (and their snapshot encoding).
- **Naming:** the CLI's `nbrun` ("the new-representation engine") is an alias
  of `run`; `hostrun` is `run` plus the host event loop — kept (`nbrun` as an
  undocumented alias), help text reworded.

Kept: `Scope`/`env.rs` (the global environment and the `Cell::Env`
environments of VM direct `eval`/`with`), declaration instantiation
(`global_declaration_checks`, `eval_declaration_checks`, `hoist_with_kind`
without function creation), the module loader/linker and namespaces, and every
native / built-in.

## 2. The three headline engine deliverables

These make Kataan more than a fast interpreter. They are *engine* capabilities
(beyond what Node/Bun expose) and largely independent of the §3 conformance tail.

### 2.1 Complete the machine-code JIT (the *whole* VM, not just numbers) — **generic tier landed**

> **Status — generic value tier + inline fast paths LANDED (2026-07-09).** The JIT
> was integer/float-numeric-only (scalar `extern "C" fn(i64…)->i64` ABI, no `&mut Realm`).
> A **generic NanBox-value tier** now compiles non-numeric hot functions: generic
> `+`/`-`/`*`/`/`/`%`/`**`/bitwise/shifts, comparisons (`<`/`==`/`===`), `Not`, control
> flow (loops + branches), property access (`GetProp`/`SetProp`), calls (`Call`/
> `CallNative`), and computed element access (`arr[i]`/`.length`).
>
> *Architecture.* A `*mut Ctx` calling convention (`ctx` pinned in r15, NanBox register
> file in rbp spill slots) lets JIT code re-enter the interpreter through runtime helpers
> for anything non-numeric; number cases run inline. Every op shares ONE `vm_*`
> implementation with the interpreter (`vm_add`/`vm_get_prop`/`vm_call`/…) so the tiers
> cannot diverge. Exceptions propagate via a `TAG_JIT_THROW` sentinel + `Ctx::jit_pending`
> (+ `jit_pending_fault`) — no deopt-and-re-run, so side effects fire exactly once.
> Scouting established the key fact: **the compacting GC is never triggered mid-execution**,
> so a re-entering JIT is GC-safe by construction today (the roadmap's "stack maps for a
> moving GC" is forward-insurance, not a current blocker); a `jit_shadow` root hook is
> wired for a future allocation-triggered GC.
>
> *Inline machine-code fast paths.* Property GET/SET and array-element GET/SET and
> `ArrayLen` emit real inline reads/writes over `#[repr(C)]`/`#[repr(u8)]` heap types
> (Slot/Cell/ObjectData/Object/PropertyCache). **Safety bedrock:** a `compute_jit_layout()`
> probe derives every offset/discriminant by pointer arithmetic on real instances (NEVER
> hand-baked) + gate tests prove them against safe reads incl. post-arena-realloc — the
> harness caught a real trap (`Vec`'s data ptr is at +8, `cap` at +0 on this toolchain).
> Guard misses + frozen/readonly/handle-value (generational write barrier)/hole/OOB route
> to the correct helper; heap-churn differentials (loops while the arena reallocs) stay
> JIT === interpreter. Direct generic→generic calls go native via an ABI-tagged registry;
> `CallNative` stays helper-by-design (it re-enters native builtin dispatch).
>
> *Verified:* ~50 differential tests (JIT-forced === interpreter, exact-once side effects,
> identical throws) + layout gate + heap-churn stress; lib 866 / jit 968 green; no_std
> compiles; JIT-on corpus green.
>
> **Frame ABI + OSR, on by default (2026-10-28).** A generic body is now
> `fn(ctx, regs, entry_pc)` over the *interpreter's own register file*, op-for-op with the
> bytecode, so captures/`this`/rest need no modelling and any op without a native lowering is
> executed by the interpreter itself on those registers (`jit_helper_exec_op`) — only
> frame-structural ops (suspension, tail calls, direct eval/env) are refused. **Exception
> handlers compile** (`try`/`catch`/`finally`, `for-of`, destructuring): the activation's
> handler stack lives in `Ctx::jit_rt` (a segment per compiled activation, inherited
> on OSR inside a `try`), and the shared throw exit runs `jit_helper_unwind` — the
> interpreter's `handle_throw!` — then resumes at the catch pc. **Compiled-to-compiled
> calls:** a `CallValue`/`CallMethod` whose callee is a plain VM closure with a hot compiled
> body enters that body directly (`jit_tier::call_compiled`: the interpreter's call
> bookkeeping — depth limits, callee/argument stacks, GC publication — without
> `call_with_inner`); `CallMethod` sites keep a persistent method cache, and
> `LoadGlobal` runs its interpreter arm without a one-op frame. Hot
> interpreted loops continue natively from their header (**OSR**, 500 back-edges);
> back-edges poll interrupt/agents/GC. `jit` is a default feature (inert off x86-64 Linux).
> Knobs: `KATAAN_JIT_LOG=1|2` (what compiled and why not), `KATAAN_JIT=0|eager`.
>
> **Done since (verified 2026-12-06):** compiled code calls compiled callees
> natively (`call *entry` with a monomorphic/polymorphic callee check in
> `src/jit/call_seq.rs`, ~93 instructions per `fib` activation incl. its body, no
> Rust frame); an aarch64 backend (`src/jit/a64*.rs`) with native calls;
> generator, async and async-generator bodies compile, incl. async `yield*` and
> `await using` (20e8cb52).
>
> The aarch64 native-call entry makes rest arrays and `arguments` objects like
> the x86-64 one, and its compiled call / construct sequences now actually
> hit (a clobbered scratch register had sent every call to the helper).
>
> **Since (2026-12-06, f8cde115):** a body whose global accesses are all
> reads outside loops reads its persistent global array with an epoch check
> per read (no frame copies to empty at entry and refill per activation);
> the native-call entry skips storing an unread `this`; an inlined method
> guard keeps up to two more memos per way, so a method several classes
> inherit no longer refills its memo on every call. `fib` is now ~88
> instructions per activation (was ~93), `fib(35)` 100–103 ms (was 106–108).
>
> **Since (2026-12-06, 72c34b40):** the three call-sequence levers the
> last measurement named. (1) A call from an inlined body whose
> activations are all still pending is now headerless when its callee
> allows it: the pending activations stay pending (unrecorded like the
> callee, counted in the depth while it runs; a sloppy one only while no
> legacy read is reachable, `JitStack::legacy`). With that, a function's
> calls of itself are inlined into its own body (one level). (2) A
> headerless activation counts itself in the realm's hidden count
> lazily: its direct entry marks a byte of the `ACT_OK` slot, the first
> `call_rax` or header push in it counts it (out of line), its epilogue
> takes the count back — `fib`'s calls no longer read-modify-write it.
> (3) Call sequences and inline guards share the limit proofs that hold
> for an activation's whole life (`ACT_OK`, native stack room, the depth
> for the most inlined levels) through another byte of that slot; later
> calls re-check only `multi_realm`. `fib(35)` 100 → 81 ms (node 62 ms),
> `fib(27)` 61.7M → 59.2M instructions; knobs `KATAAN_JIT_HLINL`,
> `KATAAN_JIT_SELFINL`, `KATAAN_JIT_LAZYHID`, `KATAAN_JIT_LIMSHARE` (`=0`
> off). The wall-clock gain is larger than the instruction count's: the
> self-inlined body halves the native calls and drops the memory
> read-modify-write chain through the counts.
>
> **Since (2026-12-10):** (1) **`switch` jump tables**
> (`src/jit/switch_tree.rs`, `KATAAN_JIT_SWITCHTABLE=0` off): a
> dispatch on a Number — the compiler's compare chain, its decision tree
> past 20 keys, the case pick after an `Op::SwitchStr` — is evaluated at
> compile time for every integer in its keys' range (its ops have no
> effect; a `<` is only reached past the `PlainPrims` test) and becomes
> one indirect jump through a table, in promoted loops' fast, integer and
> double versions and in the generic tier (≥ 5 close keys on an int
> register, ≥ 8 when the subject needs an exactness conversion first).
> The table is data laid out as `lea rax, [rip + case]` entries so the
> assembler's `rel32` fixups relocate it (aarch64 too since, below).
> (2) A **swap loop's iteration check** moves to its fast version's
> entry checks when nothing there writes heap state
> (`KATAAN_JIT_ITERHOIST=0` off): `fibPair` 56 → 42 instructions per
> iteration, `rot3` 47 → 37 (the swap itself already allocated nothing:
> `Compiler::plain_swap_stmt`). (3) **Run-proved method guards**
> (`plan_run_proofs`) no longer refuse a loop with a method lookup or a
> `PlainPrims` type test in it: `acc.add(a.dot(b) + a.scale(i & 7))`
> 267 → 217 instructions per iteration (~17% faster; nested inlined
> guards are still checked every iteration). `KATAAN_JIT_DUMP=<dir>`
> writes each compiled body's machine code for `objdump` (with
> callgrind's `--dump-instr=yes` it gives per-instruction profiles of
> compiled code; `perf` is not installed here).
>
> **Since (2026-12-10, later):** (1) **Nested run-proved guards**: an
> inner level's inlined guard (`dot`'s own `this.getX()` inside
> `acc.add(a.dot(b) + …)`) is run-proved like an outermost one — it is
> lazily pending as well, and a leave or call inside its body already
> sets every enclosing level's marker and save slot and copies each
> level's callee from its proof (`lazy_pend_store`). (2) An inlined
> call's **primitives test** (`PlainPrims`) no longer pins its operands
> to memory (the loop counter it tests is promoted, an int register), and
> in a fast version, on Numbers, it emits nothing. (3) **Receivers tested
> on entry**: a `RequireObjectCoercible` on a register no op of the loop
> writes outside its fast versions' arms is made once, in the fast
> version's entry checks (`roc_entry_regs`, `KATAAN_JIT_ROCENTRY=0` off).
> The method loop went 237 → 125 instructions per iteration (cachegrind,
> 2M iterations: 478.7M → 255.8M), `run(3000000)` ×10 205 → 123 ms
> (node 33 ms). (4) **Swap loops in int registers**: a
> destructuring swap's iterator-protocol arm, run only by the plain copy,
> no longer pins the swap's temporaries, so `[a, b] = [b, (a + b) % m]`
> keeps `a`, `b` and its temporaries in int registers and its `%` takes
> the integer version's integer path (`imod` / `imod_const`, which bail
> on a zero divisor, `-2^31` and a `-0` remainder of a negative
> dividend); a register only the arms name is no int register, and the
> hoisted iteration check stores its boolean only if something reads it.
> `fibPair` 42 → 31 instructions per iteration, `rot3` 22 fewer (800k
> iterations: 45.96M → 38.87M, 42.96M → 25.54M); `swap.js`'s scalar part
> 280 → 122 ms (node 169 ms). (5) **aarch64 jump tables**: the same
> `switch_tree::dispatch` drives the aarch64 baseline body — the
> subject's bits, when exactly an integer Number (`fcvtzs` / `scvtf`
> round trip, `-0` as `0`), index a table of `b` instructions after a
> `br` (the encoder gained `adr`). Under qemu-aarch64 (best of 3, table
> vs `KATAAN_JIT_SWITCHTABLE=0`): a 33-case interpreter loop 40 vs 80 ms,
> a 12-case dense function 287 vs 328 ms, a 10-case interpreter 180 vs
> 213 ms.
>
> **Since (2026-12-10, round 3):** (1) **Compiled bodies outlive their
> callers' call sites** (a crash fix): a call site caches its callee's raw
> native entry, but a lazily loaded module extends the function table
> into a copy with its own tier slots, and the old table — with the
> bodies only it and a pooled context's compiled-callee memo owned — was
> dropped while sites of bodies compiled in the new table still entered
> them (`node:cluster`'s fixture crashed under `KATAAN_JIT=eager`, and by
> default with a `process.on('newListener')` listener). Each `CallSite`
> now holds the bodies its ways enter (`call_seq::KeepBodies`; not its own
> body, so a self-recursive function does not keep itself alive).
> (2) **Adds past the near spill stay compiled** (see §5.1, "Object layout
> (2026-12)"). (3) **Derived construction**: a polymorphic read's ways
> load their slot at its fixed offset (`KATAAN_JIT_POLYDIRECT=0` off); a
> `CheckTdz` an earlier one of the same register covers is dropped
> (`this` after `super(…)`, `KATAAN_JIT_TDZREPEAT=0`); a truthiness test
> that finds a VM function (a field initializer) decides it from the cell
> it decoded; a `new` in a loop inlines its constructor within the loop
> sites' limits. derived_class (`bench/js4`, 400K iterations) 264.5M →
> 252.9M instructions, `derived.js` (three levels, a field) 211.2M →
> 203.4M. (4) An inlined body's call sequence marks its pending
> activations through `r10` instead of saving `rax` around it: `fib(25)`
> 26.38M → 26.14M instructions. Profiled and left: per `fib` activation
> (~160 instructions over its self-inlined level) the two call sequences
> are ~48 each — the first of each activation makes the full limit checks
> out of line (the entry resets the shared proof; inheriting the caller's
> would need slack for the callee's depth and frame), the inline guard's
> frame proof is emptied at entry and after every call, the global reads
> (9 each) and the constant operands are still stored for the slow paths.
> In derived construction the remaining cost is spread: each fresh add
> moves one count from its old shape to its new (two read-modify-writes
> per add), a base constructor called by `super(…)` is never allocated
> pre-initialised (its run's values are computed between the adds), the
> class field's `InitProp` takes the general add (~48 instructions), and
> the polymorphic `s.area()` guard ~35 per call.
>
> **Fixed (2026-12-26): numeric tier, a `Math.f(x)` receiver or method
> changed mid-loop.** `let m = Math; for (…) { if (i === k) m = M;
> s += m.sqrt(i); }` kept computing `Math.sqrt` on x86-64 after the switch
> until the next back-edge poll entered a recompiled body (73 iterations
> eager, 573 by default; first activations, before the site's `MathMemo`
> holds). Not the entry proof (`plan_math_proofs` proves only a receiver
> read from a global the region never writes): the per-call cached path
> trusts its proof slot whenever its receiver key matches, and its walk to
> a new receiver stored the key but kept the old receiver's proof, so a
> fast version that then left for its copy (no call: nothing emptied the
> slots) paired `M` with `Math.sqrt`'s proof. The walk, and the entry
> check's, now empty the proof with the key they store. Same proof, second
> hole: a computed-key store in place (`B[k] = f` through `key_probe`, no
> call) could rewrite a site's method where no literal store names the key
> (`math_stores_key`), past the per-call proof and an entry-proved call
> alike; it now empties every proof holding the value it replaces, and in
> a fast version leaves for the copy first when it replaces an entry-proved
> call's method (`NumGen::math_proofs_at`). `tests/jit_numeric_receiver.rs`
> covers locals, parameters, captured bindings, properties, elements,
> `this`, inlined callees, `imul`/`clz32`/`max`/rounding and unguarded
> arguments, `globalThis.Math = M`, `Math.sqrt = f` and its computed-key,
> `defineProperty`, getter, `delete` and prototype forms, and sloppy
> aliasing (mapped `arguments`, `eval`, `this`); aarch64 (qemu) already
> printed node's output for all of them. `bench/js`–`js4` instructions
> unchanged (callgrind, every program within ±0.01%: nbody_like 930.64M,
> loop_arith 509.72M before and after); a loop storing `o[k] = i` beside
> `Math.sqrt(i)` pays 3 instructions per iteration.
>
> **Remaining:** direct `eval` / `Env` bodies keep a function interpreted
> (`TailCallThis` is only emitted in such bodies, after an `Env` callee
> lookup, so it gates nothing on its own); call-heavy code is ~1.6x node
> on an idle machine (`fib(35)` 75–83 ms vs 47–48 ms, unchanged by the
> above: ~41 instructions per activation, of which a global read of
> `fib` is 9, the native call sequence ~35 per native call, and every
> constant operand is still stored to the register file for the slow
> paths' interpreter fallback; not changed this round — profiled
> (callgrind, `fib(25)`), the cost is spread thin: the two reads of
> `fib` per activation, 9 each; the first inlined guard of each
> activation, whose frame proof the prologue empties, so it runs its
> limit check and memo identification out of line, ~20; the constant
> stores; the epilogue). Method-heavy
> OO loops are still ~4x node: of the method loop's ~125 instructions
> per iteration, the `acc.add` method read (a memo compare with the int
> GPRs saved around it, ~13), the property reads' stores of their
> results to the register file nothing reads (4 × 1), the inlined
> guards' argument stores and promoted-register reloads, and the
> double↔int conversions around `(this.s + v) | 0` are the largest
> parts left. In the self-inlined `fib`, an inline
> guard after a call re-identifies its callee and re-checks room (its
> receiver-cache memo and `ok` slot are emptied by every call), each
> call still costs its callee identification, the stack-room check and
> the depth/top bookkeeping, and the body's prologue now pins the arena
> and fills receiver-cache keys it rarely needs. Objects with a fifth
> property still spill: an `Object` is one fixed 64-byte heap cell (the
> arena is a `Vec` of equal slots), so inline capacity cannot follow a
> constructor's final shape; since 2026-12 the spill is a lean 80-byte
> part that compiled code's literal, constructor and fresh-add fast paths
> fill from a pool (§5.1, "Object layout (2026-12)"). And the **Cranelift-style shared backend** below.

Today the JIT compiles integer/float numeric functions and bails to the
interpreter for everything else. "Complete" means hot functions JIT regardless of
what they touch.

- **GC-safe native re-entry substrate (the hard core):** a calling convention +
  **stack maps** so the moving GC can find/relocate live references in JIT frames
  and registers across a safepoint; safepoints at allocation/call sites; a sound
  `&mut Realm` re-entry path (the current blocker that keeps object/string ops
  interpreter-only).
- **Non-numeric op lowering:** IC-slot property access (shape guard → slot load,
  deopt on miss), array element load/store with element-kind fast paths,
  string/rope ops, closure/upvalue/`this`/scope access.
- **Calls in JITed code:** direct + polymorphic call sites, native-builtin calls,
  argument/return marshaling, exception propagation across native frames.
- **Tiering & deopt:** a **baseline tier** (copy-and-patch template compile, OSR
  for hot loops) feeding a profiling layer; **deoptimization** back to bytecode
  on a failed speculative guard.
- **Shared native backend:** a Cranelift-style backend (regalloc, exec-memory,
  relocations) that both the JS JIT and the WASM compiler (2.2) lower into,
  targeting native **or WASM output** (the sandbox fallback).
- **Portability:** the backend abstraction makes aarch64 / other OSes additive
  (current path is x86-64/Linux only).

Exit: a hot object/array/string function runs as native code, differentially
verified against the interpreter, conformance corpus green with the JIT forced
on, deopt round-trips proven, no GC-safety holes under fuzz.

### 2.2 A conformant WASM engine + the full upstream suite

**Status (2026-12-06): the official spec suite — SIMD, relaxed SIMD,
exception handling, threads, multi-memory, typed function references, GC
and memory64 included — is wired in and fully passes (66,103 / 66,103
commands); the JS API boundary is live, with real interface objects and
shared memories that work across `$262.agent` workers, and is gated by the
web-platform-tests `wasm/jsapi` suite (1,082 / 1,082 subtests — JS String
Builtins, JS Promise Integration, resizable memory buffers and the exotic
GC objects and the type-reflection `WebAssembly.Function` included; the
ledger is empty); the shared store is garbage-collected (GC
structs and arrays with it), and linear memory counts as memory pressure. WASI preview1 runs real `.wasm` CLIs
(`kataan wasm`, `node:wasi`), capability-confined, passing 71/72 of the
official WASI test suite's preview1 tests.**
`tests/wasm_spec_suite.rs` runs the WebAssembly spec repository's core suite at
tag `wg-2.0` (vendored unmodified, Apache-2.0, in `testdata/wasm-spec/core/`,
now with its `simd/` directory) plus the tail-call, extended-const and
exception-handling proposal tests (`testdata/wasm-spec/proposals/`; EH: the
proposal's `tag`/`throw`/`throw_ref`/`try_table` core tests and its legacy
`throw`/`rethrow`/`try_catch`/`try_delegate` tests, commit `af287a73`), the
threads proposal's tests (commit `cc535ada`: `atomic.wast`, the
multi-threaded `thread`/`wait` scripts, and its `memory`/`exports`/`binary`
files), the multi-memory proposal's 37 test files (commit `cf8b5aa2`),
and from the spec repository's `main` (WebAssembly 3.0, commit `4be0857b`)
the relaxed-SIMD tests (7 files), the typed-function-references tests (8:
`call_ref`, `return_call_ref`, `br_on_null`, `br_on_non_null`,
`ref_as_non_null`, `local_init`, `ref`, `type-equivalence`), the GC tests
(19: every `gc/*.wast` plus `type-rec`, `type-canon`) and the memory64 tests
(25: every `memory64/*.wast` — `address64`, `align64`, `load64`,
`memory_grow64`, `memory_copy64`, `table_copy_mixed`, …).
Every command — each module, `register`, action and assertion, with trap
messages checked — is a gated test against the ledger
`tests/wasm-spec-status.txt`, which is **empty: 66,103 / 66,103 commands
pass** (148 core files incl. 58 SIMD + 125 proposal files). It runs in about
three seconds in debug, so it is part of the normal `cargo test`. Per
proposal (a command counts under every feature its module uses, `mvp` when
it uses none): SIMD 25,441 · bulk memory 18,067 · mvp 17,646 · reference
types 8,751 · memory64 2,284 · multi-value 890 · function references 866 ·
GC 859 · sign-ext 760 · multi-memory 745 · sat-conversion 595 · threads 465 ·
tail-call 216 · exceptions 170 · extended-const 79 · relaxed SIMD 79 — all
passing.

What it took (the engine was rebuilt; `src/wasm_rt/`):

- **Decoder:** strict binary format — section order/duplicates, LEB128 width and
  unused-bit checks, UTF-8 names, reserved bytes, data-count consistency, all
  eight element-segment forms.
- **Validator:** the full 2.0 type checker (MVP, sign-ext, sat-conversion,
  multi-value, bulk memory, reference types incl. `C.refs` for `ref.func` and
  the constant-expression rules, fixed-width SIMD incl. lane-index and
  alignment rules), lowering each body to a compact op array with resolved
  branch targets.
- **Store + interpreter:** a spec-shaped store shared by any number of instances
  (import subtyping, spec instantiation order, partial-init side effects), a
  non-recursive interpreter (wasm recursion is bounded by the configured depth,
  never the native stack), correctly rounded `no_std` float helpers. The
  interpreter is **re-entrant**: a host call suspends the activation (kept as
  indices) and hands the host the whole store (`Store::invoke_reentrant`,
  `StoreHost`), so a host function may call back into any instance.
- **SIMD (`v128`):** all 236 instructions in pure `no_std` Rust
  (`wasm_rt/simd.rs`); float lanes reuse the scalar float semantics. A `v128`
  occupies two 64-bit interpreter slots, so scalar code keeps its narrow stack
  (the validator tracks slot heights for branches and local offsets).
- **Post-2.0 proposals done:** tail calls (`return_call`,
  `return_call_indirect`) and extended-const.
- **Relaxed SIMD** (`wasm_rt/simd.rs` `relaxed`): all 20 instructions,
  each with one fixed, host-independent choice among its allowed results —
  `relaxed_swizzle` = `swizzle`, `relaxed_trunc*` = the saturating
  conversions, `relaxed_madd`/`nmadd` unfused (each step rounded),
  `relaxed_laneselect` = `bitselect`, `relaxed_min`/`max` = `min`/`max`,
  `relaxed_q15mulr_s` = `q15mulr_sat_s`, the `i8x16·i7x16` dot products
  signed × signed with 16-bit wrapping pair sums.
- **Typed function references** (`wasm_rt/types.rs`, `validate.rs`):
  `ValType::Ref(RefType)` — `(ref null? heaptype)` with abstract heap
  types (`func`/`extern`/`any`/`eq`/`i31`/`struct`/`array`/`exn` and their
  bottoms) and defined ones, whose variant records the definition's kind so
  a reference's hierarchy is known from its type alone; subtyping
  everywhere the validator compares types (branches, `br_table`, `if`
  without `else`, calls, tables, elements, imports); `call_ref`,
  `return_call_ref`, `ref.as_non_null`, `br_on_null`, `br_on_non_null`;
  precise `ref.func` types; non-defaultable locals (initialization tracked
  per block and reset at its end); table initializer expressions.
- **GC** (`wasm_rt/types.rs`, `exec.rs`, `gc.rs`): recursion groups,
  declared (non-)final subtypes checked structurally (function contra-/
  covariance, struct prefix and field variance, packed `i8`/`i16` fields),
  and iso-recursive type identity — validation compares module-local
  equivalence classes (a canonical key per recursion group, outer
  references by class), and each store keeps a `TypeRegistry` interning
  groups across modules into canonical type ids, so `call_indirect`,
  `call_ref` targets, casts and import matching compare ids and walk
  declared supertypes. Every `0xfb` instruction (`struct.new[_default]`,
  `struct.get[_s|_u]`/`set`, `array.new[_default|_fixed|_data|_elem]`,
  `array.get[_s|_u]`/`set`/`len`/`fill`/`copy`/`init_data`/`init_elem`,
  `ref.test`, `ref.cast`, `br_on_cast[_fail]`, `ref.i31`, `i31.get_s|u`,
  `any.convert_extern`, `extern.convert_any`), `ref.eq`, and the GC
  constant expressions. Structs and arrays live in the store (`GcObj`:
  canonical type + slots) and are traced by its collector through struct
  fields and array elements; internal references are tagged slots (`i31`,
  object address, internalized host value), so `extern.convert_any`/
  `any.convert_extern` round-trip without allocation. The 3.0 relaxation
  that lets constant expressions read any earlier immutable global is
  `WasmLimits::gc` (on; off for the 2.0 files of the gate). The WAT encoder
  covers the new text syntax (`rec`, `sub`, `struct`/`array` with field
  names, `(ref null? ht)`, the new instructions).
- **Memory64** (`wasm_rt/decode.rs`, `validate.rs`, `exec.rs`; tests
  `testdata/wasm-spec/proposals/memory64/`, `tests/wasm_js_api.rs`):
  memories and tables with `i64` addresses — limits flag bit 2 with 64-bit
  LEB128 sizes (memories up to 2^48 pages, tables up to 2^64 − 1 elements
  as types), 64-bit memory offsets (an offset past `u32` on an `i32` memory
  is invalid, "offset out of range"). Every memory and table instruction
  takes its memory's or table's address type — `memory.size`/`grow`,
  loads/stores (SIMD and atomic too), `memory.fill`/`init`, `table.get`/
  `set`/`size`/`grow`/`fill`/`init`, `call_indirect`, and for
  `memory.copy`/`table.copy` across address types the narrower count type —
  and so do active segment offsets; import matching compares address
  types. At run time the interpreter takes the full `i64` operand for a
  memory64/table64 (an `i32` one its low half); a static offset past 4 GiB
  lowers to a trap, since a memory never exceeds 4 GiB (65,536 pages) at
  run time — a memory64 included. It is `WasmLimits::memory64` (on; off for
  the 2.0 files of the gate, whose binary tests reject a 5-byte offset as
  malformed). JS API: `address: "i64"` on `Memory` and `Table` descriptors,
  whose sizes are then `BigInt`s (`AddressValueToU64`: a Number or a value
  outside `0..2^64` is a `TypeError`); `grow`, `length`, `get`/`set`
  indices and `type()` (which reports `address` for both) use `BigInt`s
  for an `i64` memory or table. The WAT encoder takes address types (also
  on inline `elem`/`data` abbreviations) and 64-bit offsets; the runner
  gained `(module definition …)` / `(module instance …)` and `spectest`'s
  `table64`.
- **JS Promise Integration** (`wasm_rt/exec.rs` `invoke_suspendable`/
  `resume`, `nbexec/wasm.rs`; tests WPT `jspi/` 21/21,
  `tests/wasm_js_api.rs`, `wasm_rt/tests.rs`): wasm frames already live on
  an explicit stack, so a suspension is the activation itself. A host
  function returning `SUSPEND` stops an activation started with
  `Store::invoke_suspendable`: its frame stack, position and operand slots
  (indices only) come back as a `Suspended` value, which waits outside the
  store while anything else runs; `Store::resume` continues it with the
  host call's results — or with an exception raised at the call (a tail
  call's frame is popped first, as on a normal return), and it may suspend
  again. `WebAssembly.promising(f)` (an Exported Function, else a
  `TypeError`) returns a plain built-in function — the JSPI spec's
  `CreateBuiltinFunction(…, 1, "")`, so `length` 1 and `name` "" whatever
  `f`'s arity, and not a `WebAssembly.Function` — that runs `f` that way and
  returns a promise settled by its results, exception or trap; `new WebAssembly.Suspending(fn)` is an import
  value whose call runs `fn` and suspends its caller on
  `PromiseResolve(fn's result)` (so a non-promise result suspends too),
  resuming in the promise's reaction job with the fulfilled value converted
  to the import's results, or the rejection thrown at the call (catchable in
  wasm). Only the innermost activation may suspend, and only a promising
  call's: an ordinary export call — or JS frames between the promising
  entry and the import — makes it a `WebAssembly.SuspendError` (a new
  error constructor), thrown at the import. Several promising calls may be
  suspended at once, nested ("sandwiches" of promising → `Suspending` JS →
  promising) or interleaved; nothing in the store is collected while any
  activation is suspended (its slots hold references the tracer cannot
  see), which the tests check with collection-forcing churn.
- **Resizable memory buffers** (`nbexec/wasm.rs`, hooks in the
  ArrayBuffer builtins; tests WPT `memory/` 72/72, `tests/wasm_js_api.rs`):
  `Memory.prototype.toFixedLengthBuffer()` / `toResizableBuffer()` return
  `buffer` when it already has that kind, else a new one over the same
  bytes (an unshared memory's old buffer is detached; a shared memory's
  growable `SharedArrayBuffer` is frozen like the fixed one, and the old
  buffer survives). A resizable buffer stays across growth — by wasm,
  `grow` or itself — taking the new length (its length-tracking views
  re-span it); `resize` / `SharedArrayBuffer.prototype.grow` on it go to
  the JS API's `HostResizeArrayBuffer` / `HostGrowSharedArrayBuffer`
  (whole pages only, never shrinking, else a `RangeError`) and grow the
  memory; its `maxByteLength` is the memory's maximum. Every memory buffer
  carries the `"WebAssembly.Memory"` detach key: `transfer`,
  `transferToFixedLength`, `transferToImmutable` throw a `TypeError` and a
  structured-clone transfer a `DataCloneError`. **Shared memories:** an old
  `SharedArrayBuffer` keeps its length after the memory grows (a
  fixed-length view of the growable Shared Data Block — `ByteStore::
  SharedFixed`; shared byte views carry the length they show).
- **Exotic GC objects:** a struct's or array's JS object is a proxy over
  a frozen, prototype-less target whose handler throws a `TypeError` on
  every `set`, `deleteProperty`, `defineProperty`, `preventExtensions`
  and `setPrototypeOf` — so writes and `delete` throw in sloppy code too,
  and `Object.preventExtensions`/`seal`/`freeze` fail (WPT `gc/` 36/36).
- **Harness:** `src/wasm_spec/` has a complete WAT text encoder (all fields and
  abbreviations, identifiers, type uses, folded/flat code, exact float
  literals, SIMD shapes/lanes/shuffles) and a `.wast` runner (`register`,
  `spectest`, every `assert_*`, lane-wise NaN patterns, module
  definitions/instances).
- **JS ↔ WASM boundary** (`src/nbexec/wasm.rs`, tests `tests/wasm_js_api.rs`):
  the interpreter owns **one store for every instance** (the spec's model).
  Exported functions, tables, globals and memories are store addresses with one
  JS object per address, so they are **live**: `WebAssembly.Global.value` and
  `WebAssembly.Table` `get`/`set`/`grow`/`length` read and write the store, and
  wasm's `global.set`/`table.set`/`table.grow` are visible to JS at once.
  Imported `Global`/`Table`/`Memory` objects are linked by address (shared with
  JS and other instances, limits and types checked → `LinkError`); an imported
  Exported Function links wasm-to-wasm directly. Arbitrary JS values cross as
  `externref` with identity: a token into a GC-rooted side table (rooted via
  the interpreter's root set; tokens the store no longer holds in any table,
  global or element segment are reclaimed while wasm is idle — tested with a
  collection-forcing churn). `funcref` ↔ Exported Function (or `null`; other
  values are a `TypeError`). **Re-entrant calls** work: while an import's JS
  runs the store is back in the interpreter, so it may call the same instance
  again (tested to depth 10 with memory/table growth inside the nested call),
  instantiate modules or throw through wasm; unbounded JS↔wasm recursion ends in
  a catchable error. `Memory.buffer` stays a live view (bytes swapped into the
  store when wasm touches the memory and back around each import; grows
  detach). `i64` ↔ BigInt (`ToBigInt64`), multi-value results ↔ arrays,
  `v128`/`exnref` never cross (`TypeError`, per the JS API). The collector no
  longer bails out once a wasm object exists, and the store is traced with
  the JS heap (see *Store lifetime* below).
- **Streaming:** `WebAssembly.compileStreaming` / `instantiateStreaming` accept
  a `Response` or a promise of one. There is no `fetch`/`Response` in the
  engine yet (`src/host/web.rs` has none), so a Response is recognized by
  shape — the members the JS API's algorithm reads: `status`/`ok` (must be
  ok), `bodyUsed`, `headers.get("Content-Type")` (must be `application/wasm`,
  when `headers` is present) and `arrayBuffer()`; anything else rejects with a
  `TypeError`, bad bytes with a `CompileError`. A future `fetch` plugs in as is.
- **Store lifetime** (`wasm_rt/gc.rs`, `nbexec/wasm.rs` `WasmGc`, tests
  `tests/wasm_store_gc.rs`): store entities are collected with their JS
  wrappers. The collector's ephemeron fixpoint marks the store from every live
  wrapper (Exported Function, `Memory`/`Table`/`Global`/`Tag`/`Exception`),
  following the spec's edges (instance → its entities, function → its
  instance, `funcref`/`exnref` → function/exception, exception → tag and
  payload); a reached entity keeps its wrapper (identity is stable while it
  lives), the JS function behind a host function and its `externref` values.
  The rest is freed and its slot reused (addresses never move, so nothing is
  rewritten). Creating and dropping 5,000 stateful instances (memory, table,
  global, data/elem segments) leaves 8 alive and 512 KiB of store memory;
  20,000 leave ≤ 45 instances and a slot high-water mark within ~1.1× that of
  2,000 runs; survivors (and state reachable only through other instances'
  imports and tables) stay intact. **Memories are lent lazily:** a JS-visible
  memory is *external* in the store and faulted in (`HOST_MEMORY_FAULT`) only
  when code of an instance using it runs, so a call costs the memories it
  touches — 20,000 calls with 5,000 unrelated live `Memory` objects run as
  fast as with none.
- **WPT `wasm/jsapi`** (`tests/wasm_wpt.rs`, vendored in
  `testdata/wpt/wasm/jsapi/` from web-platform-tests `f7281444`, BSD-3,
  every `*.js` but `esm-integration/`, `functions/` and `idlharness`): run
  under the streams suite's `testharness.js` (which gained `setup(fn)`,
  `assert_implements`, `assert_not_own_property`), each file's `META:
  script` helpers (`wasm-module-builder.js`, …) loaded from the tree, gated
  by the ledger `tests/wasm-wpt-status.txt` (empty): **1,082 / 1,082 subtests
  pass** — constructor 347/347, global 145/145, instance 142/142, table
  95/95, module 49/49, js-string 46/46, gc 36/36, exception 22/22, tag
  14/14, memory 72/72, jspi 21/21, top level 77/77, function 16/16. What
  the suite fixed:
  `validate`/`compile`/`Module`/`instantiate` take only a `BufferSource`
  (a `DataView` too; a plain array is a `TypeError` — the in-repo test262
  fixtures were updated); import objects are read through `[[Get]]` (getters,
  proxies) and a non-object module namespace is a `TypeError`;
  `instantiate(bytes, …)` reads the import object in a later job;
  `ToBigInt64` runs `ToPrimitive`; multi-value import results go through
  the iterator protocol (`next` read once); descriptor dictionaries are read
  in WebIDL (lexicographic) order, with memory64's `address` and the
  type-reflection `minimum` alternative to `initial`; `Table`'s
  `set`/`grow` tell a missing value from an explicit `undefined`; type
  reflection `type()` on `Global`, `Memory`, `Table`, `Tag`;
  `new WebAssembly.Function({parameters, results}, callable)` makes a host
  function in the store and returns its Exported Function (so it links as
  an import with no JS hop and `table.get` hands back the same object);
  every Exported Function inherits `WebAssembly.Function.prototype` (whose
  `type()` reflects `{parameters, results}`), which chains to
  `Function.prototype`, and `WebAssembly.Function` itself extends `Function`;
  `Module.exports`/`imports` descriptors carry the type-reflection `type`
  (`ExternType`: a function's `{parameters, results}`, a table's, memory's,
  global's or tag's descriptor); value types reflect as V8 spells them —
  the numeric names, a nullable abstract reference by its shorthand
  (`funcref`, `externref`, `anyref`, `eqref`, `i31ref`, `structref`,
  `arrayref`, `exnref`, `nullref`, `nullfuncref`, `nullexternref`,
  `nullexnref`), anything else in the text format (`"(ref func)"`,
  `"(ref null 3)"`) — and every abstract one is accepted back by
  `Global`/`Table`/`Tag`/`Function` descriptors (`"anyfunc"` too; a
  non-nullable type then needs an initial value); `WebAssembly.Function`
  objects have `name` "" (no defining module), `length` their arity;
  `Exception.getArg` range errors; `traceStack: true` captures the engine's
  real stack (the one an `Error` made there carries); `customSections`
  compares names as code units; `WebAssembly.Module` extends
  `%AbstractModuleSource%` (its `@@toStringTag` getter answers
  `"WebAssembly.Module"`); `SharedArrayBuffer.prototype` now inherits
  `Object.prototype`. **JS String Builtins:** compile options
  (`{builtins: ["js-string"], importedStringConstants}`) on every
  compile/instantiate entry point; the 13 `wasm:js-string` builtins are
  engine host functions (type-checked at compile time), string constants
  are `(ref extern)` globals, and both are hidden from `Module.imports()`.
  **GC at the boundary:** `anyref`/`eqref`/`i31ref`/`structref`/
  `arrayref`/concrete references marshal per the GC JS API — an integral
  Number in the 31-bit range is an `i31` (other values enter `anyref` as
  internalized host references), a struct/array is an opaque,
  prototype-less exotic object (one per object, kept alive with it, traced
  by `WasmGc`; see *Exotic GC objects*), bottom types admit only `null`.
- **JS API interface objects:** `Module`/`Instance`/`Memory`/`Table`/`Global`/
  `Tag`/`Exception` have real prototypes (`constructor`, `Symbol.toStringTag`
  `"WebAssembly.X"`, WebIDL attributes as accessors and operations as methods
  on the prototype, receiver-checked), construct with `new.target`'s
  prototype (subclassable), throw without `new`; `instanceof` is the ordinary
  prototype walk. `Instance.prototype.exports` is a frozen null-prototype
  object; Exported Functions have `name` (function index) and `length`
  (arity). A `Module` keeps its decoded module, so instantiation never
  re-decodes or re-validates; `Module.exports`/`imports`/`customSections`.
  `Memory` descriptors and `grow` follow WebIDL `[EnforceRange]`.
- **Exception handling:** tags, `exnref`, `throw`/`throw_ref`/`try_table` and
  the legacy `try`/`catch`/`catch_all`/`delegate`/`rethrow`. Each try body is
  a handler region (op range, clauses, next region: the enclosing one or a
  `delegate` target); throwing unwinds frames in the non-recursive interpreter
  across instances; a legacy `catch` keeps its exception in a hidden operand
  slot for `rethrow`. JS API: `WebAssembly.Tag`, `WebAssembly.Exception`
  (`getArg`, `is`, `traceStack`), `WebAssembly.JSTag`; wasm exceptions reach
  JS as `Exception` objects (one per exception), and a JS exception thrown by
  an import travels through wasm as a `JSTag` exception — catchable there, and
  itself again when uncaught (`tests/wasm_exceptions.rs`). Chosen over
  multi-memory as the larger user-facing gap (toolchains emit it for C++
  exceptions and `setjmp`/`longjmp`).
- **Threads** (`src/wasm_rt/exec.rs`, `nbexec/wasm.rs`, tests
  `tests/wasm_threads.rs`): shared memories (`(memory 1 2 shared)`, limits
  flag `0x03`, a maximum required, matched exactly on import), every `0xfe`
  instruction — atomic loads/stores and `rmw` add/sub/and/or/xor/xchg/cmpxchg
  at every width, `memory.atomic.notify`/`wait32`/`wait64`, `atomic.fence` —
  with natural-only alignment (`unaligned atomic` traps; `wait` on an unshared
  memory traps). A shared memory's bytes are a `cell::SharedBlock`, the same
  audited primitive as a `SharedArrayBuffer` (it gained `from_vec` and a
  fallible `try_resize`; growth is in place). The interpreter stays `no_std`:
  a wait that must block, a notify on a shared memory and a scheduling point
  every 1,024 shared atomic accesses leave through special host-call ids
  (`HOST_ATOMIC_WAIT`/`NOTIFY`/`YIELD`; a host without agents gets
  `lone_agent_atomic`'s answers). JS API: `new WebAssembly.Memory({initial,
  maximum, shared: true})` and exported shared memories have a frozen
  `SharedArrayBuffer` `buffer` over the same block (a new one after growth, the
  old one not detached). Wait/notify go through the `$262.agent` pool's waiter
  lists keyed by (block, byte index) — so `memory.atomic.wait` is woken by a
  worker's `Atomics.notify` and vice versa — and the scheduling point hands the
  baton over, so a wasm spin loop on an atomic load lets the worker it waits
  for run. The `.wast` runner runs the scripts' `thread`/`wait` commands
  cooperatively (one store; a thread runs when waited for or when a wait would
  block, until someone notifies), a deterministic sequentially consistent
  interleaving the scripts' checks admit.
- **A shared Memory across agents** (tests
  `tests/wasm_shared_memory_agents.rs`): `$262.agent.broadcast(memory)` of a
  shared `WebAssembly.Memory` itself (not its `buffer`) hands each worker a
  `WebAssembly.Memory` of its own over the same Shared Data Block (the
  broadcast carries the block and the maximum), so a worker instantiates the
  same module over it and wasm on two threads runs over one memory — atomic
  RMWs, `memory.atomic.wait` in the worker woken by the main agent's wasm
  `notify`, growth seen by both. `structuredClone(sharedMemory)` gives a new
  Memory over the same block (the JS API makes shared memories
  serializable); an unshared Memory is a `DataCloneError`.
- **Multi-memory:** any number of memories per module, memory indices on
  loads/stores (memarg flag bit 6), SIMD and atomic accesses, `memory.size`/
  `grow`/`fill`/`copy` (across two memories)/`init`, active data segments; the
  WAT encoder takes the index forms. It changes 2.0 rules the other suites
  check, so it is a switch (`WasmLimits::multi_memory`, on by default — the JS
  API has it), off for the 2.0 files in the gate.
- **External memory pressure** (`Realm::adjust_external_memory`,
  `src/realm.rs`; test `external_memory_pressure_schedules_collections`): the
  collector schedules by allocation count, which never saw linear memory or
  large `ArrayBuffer`s. Every byte-store constructor, the store's memory
  allocation/growth and `WebAssembly.Memory`/`grow` now report bytes; once the
  bytes allocated since the last full collection reach the live external
  bytes it left (at least 32 MiB) the next safepoint runs a full collection,
  which recounts them (heap byte stores + the store's own memories). Peak RSS
  over 20,000 iterations, before → after: 1-page instances 240 → 65 MB,
  `new ArrayBuffer(65536)` 473 → 82 MB, `new WebAssembly.Memory({initial: 1})`
  276 → 109 MB — flat at 100,000 iterations.
- **WASI preview1** (`src/wasi/`, feature `wasi`, on by default; tests
  `tests/wasi_testsuite.rs`, `tests/wasi_node.rs`, `tests/wasi_capability.rs`):
  real `.wasm` command-line programs run. `kataan::wasi::Wasi` is one
  program's system view and performs a `wasi_snapshot_preview1` call against
  a linear memory given as bytes, so the same code serves the engine's own
  store and the JS API. All 46 preview1 functions: args/environ, clocks
  (realtime, monotonic; CPU clocks approximated by elapsed time),
  `random_get` (OS CSPRNG via purecrypto), `poll_oneoff` (clock timeouts;
  descriptor subscriptions report ready), `sched_yield`, `proc_exit`, every
  `fd_*` (read/write/pread/pwrite/seek/tell/sync/advise/allocate/
  fdstat/filestat/set_size/set_times/readdir/renumber/prestat) and
  `path_*` call (open/create_directory/filestat/set_times/link/readlink/
  remove_directory/rename/symlink/unlink_file); the four `sock_*` calls
  answer `ENOTSOCK`/`EBADF`, `proc_raise` `ENOSYS`. **Capabilities:** a
  program sees only its given arguments and environment, stdio and the
  explicitly preopened directories. Paths are resolved by walking guest
  components beneath a directory descriptor — never handed to the OS as
  written: absolute paths and `..` past the descriptor are `ENOTCAPABLE`;
  every symlink on the way is read and spliced in *as guest text*, so an
  absolute target or one climbing out is refused (also for links the host
  planted), cycles are `ELOOP`; names with NUL (and `\`/`:` on Windows)
  are rejected; guests cannot create absolute links. Preview1 rights are
  tracked per descriptor and only shrink (`fd_fdstat_set_rights`), and
  checked on each call. **CLI:** `kataan wasm [--dir HOST[::GUEST]]...
  [--env K=V | --env K]... FILE.wasm [ARGS]` (also `kataan run FILE.wasm`
  and a bare `kataan FILE.wasm`; a `.wat` file is assembled first) — the
  exit code is `proc_exit`'s, a trap prints the message and exits 134,
  non-preview1 imports are a link error; WASI runs without a fuel budget and
  with a 100,000-frame call depth. **`node:wasi`:** `new WASI({version:
  'preview1', args, env, preopens, returnOnExit})`, `wasiImport`,
  `getImportObject()`, `start(instance)` (returns the exit code; a second
  start is `ERR_WASI_ALREADY_STARTED`), `initialize(instance)`, Node's
  argument errors; each import runs against the started instance's
  `WebAssembly.Memory` buffer (live during the import call), and guest
  output goes through the host's stdio, interleaved with `console.log`.
  **Conformance:** the official WASI test suite
  (WebAssembly/wasi-testsuite, `prod/testsuite-base` `de056c60`,
  Apache-2.0) is vendored in `testdata/wasi/testsuite/` — its prebuilt
  preview1 binaries (AssemblyScript, C over wasi-libc, Rust `std`; DWARF
  sections stripped, 107 → 6 MB) with their JSON specs — and **71 / 72 pass**
  both through the store (`kataan::wasi::run_module`) and through
  `node:wasi` + the WebAssembly JS API (assemblyscript 12/12, c 14/14, rust
  45/46). The one failure (ledger `tests/wasi-testsuite-status.txt`) is
  `symlink_filestat`: setting a link's own timestamps needs
  `utimensat(AT_SYMLINK_NOFOLLOW)`, which `std` lacks (reported `ENOTSUP`
  rather than adding `unsafe`). The fs tests gate on Linux; on macOS and
  Windows the fixture-free tests gate and the rest run and report.
  `tests/wasi_capability.rs` checks the confinement with WAT programs
  (escapes through `..`, absolute paths, subdirectory descriptors, absolute
  and relative symlinks, link chains, renames and creates through escaping
  links).
- **Robustness:** `tests/wasm_fuzz.rs` mutates every module of the vendored
  suite (~4,000, valid and invalid) with a seeded PRNG — bit flips, interesting
  bytes, LEB128 blow-ups, insertions, deletions, truncations, splices — and
  decodes, validates, instantiates and runs (under fuel) each mutant; none may
  panic. It runs ~12,000 inputs in under a second per `cargo test`
  (`KATAAN_WASM_FUZZ_ROUNDS`/`KATAAN_WASM_FUZZ_SEED` scale and vary it; checked
  with several seeds at 100 rounds, ~400,000 inputs each).

Remaining:

- **Post-MVP proposals (prioritized):** the core stack-switching proposal
  (`cont.new`/`resume`/`suspend` — JSPI's suspendable activations are the
  mechanism it needs), custom page sizes, branch hinting.
- **Memory64 edges:** a memory64 is still capped at 4 GiB (65,536 pages)
  at run time — the type admits 2^48 pages, but an instantiation or growth
  past the cap fails as any over-limit one does — and a table64 at the
  table-element cap; a shared memory64 broadcast to another agent or
  structured-cloned arrives as an `i32` memory (the cross-agent handoff
  carries a `u32` maximum and no address type).
- **JSPI edges:** while any activation is suspended the store is not
  collected at all (no wasm entity, wrapper or `externref` token is freed),
  so a promise that never settles keeps the whole wasm world alive; a
  precise tracer over suspended stacks (typed slots) would lift that.
  `Suspending` suspends only the innermost activation (JS frames in
  between are a `SuspendError`, as the spec requires).
- **GC edges:** objects are only freed by a store sweep (no generational
  or concurrent collection of wasm objects); packed `i8`/`i16` elements
  take a full 8-byte slot each (an `array.new_data` of bytes is 8× its
  data); an array is capped at the memory cap in slots (2^27 at most).
- **Threads edges:** (`node:worker_threads` `postMessage` carries a shared
  `WebAssembly.Memory` and its buffer now: the structured clone of §4.3
  routes them through `wasm_shared_memory_parts` / `wasm_memory_over_shared`.)
  A wait in a lone agent (no pool) times out at once instead of sleeping;
  without a pool, a wasm notify does not see JS `Atomics.waitAsync`
  waiters (those are then kept on the agent's own list). A growable
  `SharedArrayBuffer` from `toResizableBuffer` re-spans its length-tracking
  views when this agent reads `memory.buffer` or grows the memory, not
  when wasm or another agent grows it meanwhile (its `byteLength` is
  always current); a structured-cloned memory buffer arrives as an
  ordinary (non-memory) `SharedArrayBuffer`.
- **JS API edges:** `WebAssembly.Function` follows the type-reflection
  proposal (Exported Functions inherit `WebAssembly.Function.prototype`,
  where the JS API spec without it keeps `Function.prototype`). No spec
  (JS API, type reflection, GC JS API) defines a JS-side name for a
  concrete `(ref $t)`, so descriptors take only the abstract references; a
  concrete one reflects as `"(ref null N)"` with `N` the module's type index
  in `Module.exports`/`imports` but the store's canonical type id on a live
  function/table/global/tag (V8 shows the module index there too).
  `WebAssembly.Module`'s `[[Prototype]]` is `%AbstractModuleSource%` (source
  phase imports), not `Function.prototype` as in V8 without that proposal;
  the constructors' `length` follows WebIDL (`Function` and `Exception` 2,
  where V8 says 1), and they carry no V8-style own `arguments`/`caller`.
- **Store lifetime:** a minor collection frees only entities whose wrappers
  died young (external pressure always forces a full one). Exceptions thrown
  inside one long wasm call accumulate until the next collection; memory
  freed outside a collection (a detached `ArrayBuffer`) is only noticed at
  the next full collection's recount.
- **Compiling tier:** lower validated WASM through the shared backend (2.1) for a
  real baseline/optimizing WASM tier on the shared GC + heap.
- **Fuzzing:** a coverage-guided `cargo-fuzz` target on top of the
  deterministic mutation test.
- **WASI edges:** no sockets (preview1's `sock_accept` on a preopened
  listener — no runtime hands one in here either); `poll_oneoff` treats
  stdin and other descriptors as always ready (std has no portable
  readiness poll); a symlink's own timestamps cannot be set (above);
  `wasi_unstable` (preview0) modules and the component-model preview2/3
  are not supported; `node:wasi` ignores `stdin`/`stdout`/`stderr` fd
  options other than 0/1/2 and a `WASI` object's state lives until it is
  collected (it is native state on a JS object); path resolution checks
  each component then uses the host path, so a *host* process racing to
  swap a checked directory for a symlink is not defended against (guests
  cannot do this to each other); Windows device names (`NUL`, `CON`) are
  not filtered; on Windows `dev`/`ino` are reported as 0.

Exit: the upstream spec suite passes for MVP + reference-types + bulk-memory +
multi-value + sign-ext + sat-conversion (**met**, plus SIMD, relaxed SIMD, tail-call,
exception handling, threads, multi-memory, extended-const, typed function references,
GC and memory64); the WPT `wasm/jsapi` suite gates the JS API; JS↔WASM round-trips real modules (**met** for live
tables/globals/memories, externref and re-entrancy); validator rejects
malformed modules under fuzz (**met** — deterministic mutation, no panics).

### 2.3 The mmap-able zero-copy D′ layout, fully complete

Snapshot codec round-trips the reference cell kinds and `mmap`-reloads over the
moving GC. "Complete" means *any* live heap snapshots, reloads zero-copy, and
**executes**, with a production-grade shared code-cache.

- **Hidden-state cells — done (2026-12, KSNP v5).** Every `Cell` variant
  round-trips exactly or is refused with `SnapError::Unsupported` (never silently
  wrong; table in `src/snapshot.rs`). Suspended generator / async function /
  async generator **frames** (pc, register file, handler stack, request queue,
  resume reactions), **pending promise reactions** (incl. direct `await`
  resumptions), the `ArrayBuffer` identity shared by typed-array views,
  `subarray`s and `DataView`s, property attributes + prototype + integrity on
  every object-like cell, Symbol-keyed properties, holes/TDZ, weak collections
  (with tombstones and open-iterator epochs), `SharedArrayBuffer` blocks, revoked
  proxies, `Symbol.for` keys. Built-ins are referenced by **intrinsic path**
  (derived from a pristine interpreter) and resolved in the target, so a restored
  object's prototype *is* the target's `Object.prototype`. Refused: `Env`
  (direct `eval`/`with` scopes), `HostFn`, `TemporalData`, objects with embedder
  native state; `Interp::snapshot` also refuses while microtasks are queued.
  Tests: `tests/snapshot_resume.rs` (snapshot mid-iteration / mid-await, restore
  in a fresh runtime, continue with identical transcripts).
- **Host timers — done (2026-12, opt-in, KSNP v6 + flag 1).** A plain
  `Interp::snapshot` leaves the host's pending timers out (silently: they live
  in the event loop's store, not the heap) and writes the same bytes as before.
  `host::timers::snapshot_with_timers` captures every pending `setTimeout` /
  `setInterval` in firing order — callback and extra arguments as heap values
  of the snapshot, id, ref'd state, delay, interval period and the *remaining*
  delay — into an optional timers section behind envelope flag
  `snapshot::FLAG_TIMERS` (older builds reject the flag; timer-less snapshots
  stay flagless). `host::timers::restore_with_timers` restores the heap and
  re-arms them in the target's loop, due their remaining delay from the
  target's clock, in the captured order, **with the same ids** (the ids live
  in the restored heap as plain numbers or a Node `Timeout`'s `_id`, so
  `clearTimeout` from restored code still works; later ids start above them).
  A captured id already pending in the target refuses the restore before
  anything is restored (ids cannot be remapped inside the heap). Refused:
  pending `setImmediate` / `process.nextTick` jobs (`PendingJobs`, as for
  microtasks). Left out: event sources and in-flight I/O (threads and OS
  handles of the source process). Lower-level: `Interp::snapshot_with_timers`
  / `restore_parsed_snapshot_with_timers` take and return
  `snapshot::HostTimer`s for an embedder with its own loop. Tests:
  `tests/snapshot_resume.rs` (intervals, equal-deadline ties, args, unref,
  `clearTimeout` after restore, the no-opt-in paths, refusals),
  `snapshot::tests::timers_section_round_trips_behind_its_flag`.
- **Remaps — done (2026-12, KSNP v6).** *Globals:* `Interp::snapshot` captures
  the script's global environment — every `var` / function / `let` / `const` /
  `class` binding and global-object property a pristine interpreter does not
  hold (or holds something else under now) — in a globals section after the
  cells, and `restore_snapshot` writes them into the target (an existing
  binding is assigned, `const` included; a missing one is declared with its
  kind; a `var` also lands on the global object), so a restored closure reading
  a global sees the snapshot's value. A global whose value no snapshot can carry
  (a host object such as `console`) is left out and keeps the target's binding.
  *Private names:* every `#x` brand id a snapshot mentions (private-name strings
  and keys, accessor parts included) is remapped on restore to a fresh id from
  the process counter (`nbvm::fresh_private_name_id`), consistently across the
  snapshot, so a restored brand cannot collide with one this process minted or
  will mint. Tests: `tests/snapshot_resume.rs` (globals of every kind, a runtime
  holding other values, brands vs. classes made before and after the restore),
  `snapshot::tests::private_brands_are_remapped_on_restore` (a foreign brand
  id this process would mint later).
- **Restore-and-execute:** done, with public Rust (`Interp::snapshot` →
  `Result`, `Interp::restore_snapshot`) and C-ABI (`kt_snapshot`/`kt_restore`)
  bindings, and persisted through the store below.
- **Shared artifact store (code-cache, §6) — core done** (`src/artifact.rs`,
  `src/artifact/store.rs`): one envelope for `KTBC` and `KSNP` (magic, byte order,
  version, flags, payload length, FNV-1a checksum; integers in the writer's
  **native** order), a store keyed by **content hash + host tag** with a memory
  tier (`Rc<[u8]>`, shareable read-only) and an optional directory tier.
  Version/flags mismatch or bad checksum → recompile + replace; other-byte-order
  host's entry → **convert once and re-cache**; load → run → evict → reload and
  new-process reload tested (`tests/artifact_store.rs`). **Remaining:**
  module-local atom remap (KTBC carries names inline today, so there is no atom
  table to remap).
- **Lazy bodies, zero-copy, cross-tenant dedup — done (2026-12).** KTBC records
  carry a body index (envelope flag `FLAG_BODY_INDEX`, additive to v5: a `u32`
  body length after each op count; flagless artifacts still load eagerly).
  `FnProto::ops` is an `nbvm::Body` (derefs to `Vec<Op>`):
  `bytecode::deserialize_lazy` verifies the headers and leaves each body a byte
  range of the shared artifact, decoded **and verified** on first use (a body
  failing verification runs as a `TypeError` throw). Artifact bytes are an
  `artifact::SharedBytes` — an `Rc` heap buffer or, from
  `ArtifactStore::open_dir_mapped` (Linux x86-64), a read-only `MAP_PRIVATE`
  mapping of the store file (raw `mmap`/`munmap` syscalls issued like the JIT's
  page primitives; opt-in because a store file truncated by another process
  would fault the reader — the store itself only ever replaces files by
  rename). `load_bytecode` hands every tenant protos reading the *same* buffer,
  each decoding only the functions it runs; mapped pages are the kernel's page
  cache, shared across processes. Tests: `bytecode::tests` (only the called
  bodies fault in, decoded bodies equal the compiled ones, corrupt body →
  throw, flagless fallback), `tests/artifact_store.rs` (two tenants share one
  buffer, 40 rounds of load → run → evict churn while an evicted entry's tenant
  keeps running, dropped tenants release it; mapped tier incl. snapshots and a
  rename under a live mapping); `tests/artifact_fuzz.rs` drives the lazy loader
  and faults every body of each mutant in.
- **Hosted script artifacts + CLI code cache — done (2026-12).** A hosted
  script needs its `GlobalDeclarationInstantiation` lists, which came from the
  AST: `nbexec::ScriptDecls` captures them (`prepare_script_for_vm` now
  instantiates from the same `DeclLists` either way), and
  `artifact::script` (`KTSC`) writes a metadata envelope — table base, main,
  decls, each function's `legacy` flag and source span, optionally the program
  text — followed by the KTBC table, which loads with
  `bytecode::deserialize_lazy_at` in place (headers verified now, bodies on
  first call). Function ids are absolute, so the table carries `base`
  placeholders for the runtime's own functions and `Interp::run_compiled`
  refuses a table-length mismatch. The codec now keeps the TDZ / hole /
  empty-completion constants (value tags 5-7; they decoded as `undefined`).
  CLI: `kataan compile` writes KTSC (`--bare` the old KTBC, `--no-source`
  drops the text), `kataan run x.ktbc` loads either lazily, and `kataan run
  --cache-dir DIR x.js` / `KATAAN_CACHE_DIR` caches plain scripts in an
  `ArtifactStore` keyed by source hash ⊕ engine build (version, executable
  size + mtime) with a second fingerprint checked on hit; stale or corrupt
  entries are recompiled and replaced. `KATAAN_T262_VIA_ARTIFACT=1` runs all
  of Test262 through compile → serialize → lazy load → `run_compiled`:
  **53,374 pass, the same 3 ledgered failures** as the source path. Measured
  (release, x86-64, a generated 1.0 MB script of 2,700 functions + classes):
  `kataan run` cold 109 ms, first cached run (miss + write) 139 ms, cached
  35 ms (load 5-9 ms, the rest the top level running), from a `.ktbc` 34 ms;
  `kataan run -e 0` is 3 ms. Tests: `tests/cli_ktbc.rs` (decorator fixtures
  from source vs artifact vs cache, every JIT tier; bare refusal; argv, event
  loop, Annex B, `toString`; damaged artifacts; cache hit/miss/heal),
  `artifact::script::tests`. (The gaps this left — modules and CommonJS not
  cached, absolute ids, pointer-derived template sites — are closed by the
  next item.)
- **Code cache for modules, CommonJS and preludes; relocatable units — done
  (2026-12).** *Relocatable:* `nbvm::body::Reloc` moves a unit's code between
  table positions — function ids (`Call` / `LoadFunc` / `MakeClosure` /
  `CallCtor` / `TailCall`), template sites, and optionally a module index
  (module-environment names, `import.meta` / `import()` referrer);
  `Body::relocate` rewrites decoded ops at once and a lazy body as it is
  decoded (after its verification against the unit's own relative table).
  KTSC v2 stores a **unit** — `Script`, `Module` body or `Function` body (a
  CommonJS wrapper; its closure-creating code rides last) — relativized: ids
  from 0, sites in their in-unit form, module index 0, `import()` referrer
  unset, **no script origin** (the running path is stamped at install, so
  stack traces keep naming the file that runs). `CompiledUnit::relocate`
  joins it to any table: `Interp::run_compiled`'s table-length check is gone
  (v1 artifacts are refused → recompile). *Template sites* are content: the
  site's span + raw text mixed with the id of its unit's first function
  (`ProtoVec::begin_unit`), unique per unit in a runtime and swapped by the
  relocation. *Cache:* `artifact::cache::CodeCache` (get / put a unit by text
  and kind) and `DirCodeCache` over an `ArtifactStore` directory (key: text
  hash ⊕ kind ⊕ engine build; a second fingerprint checked on hit; stale /
  corrupt entries recompiled and replaced; temp-file + rename writes unique
  per process and write). `Interp::set_code_cache` routes three things
  through it: the module loader (a hit builds the record from the cached
  **static records** — `nbexec::module::cache`: requests in source order with
  specifiers resolved per load, local exports, `[[HasTLA]]`, binding names —
  and installs the relocated unit; neither parse nor compile), CommonJS
  wrappers (`compile_function_with_referrer`: a hit skips CreateDynamicFunction's
  three parses and the compile), and host preludes run by `cjs::run_source`
  (the bundled `node:` modules). TypeScript is keyed by its stripped text. The
  codec now keeps error-message names (`EXT_NAMED`, KTBC 6 + EXT 2), so cached
  code words a `TypeError` as source does. Measured (`bench/gen_project.sh` +
  `bench/cache.sh`, 300 modules each, release x86-64, callgrind instructions /
  best wall ms on a loaded machine): CommonJS cold 921M / 147 ms, first run
  (miss + write) 977M / 169 ms, **cached 329M / 76 ms**; ES modules cold 606M
  / 79 ms, first 685M / 93 ms, **cached 210M / 52 ms**; an empty `.cjs` /
  `.mjs` entry 149M → **30M** (the `node:` preludes); `kataan run empty.js`
  unchanged (5.69M). Syntax detection also stopped parsing every `.js` file
  that says `module.exports` (`resolve::looks_like_esm` prefilter: 1,038M →
  921M cold). Tests: `tests/cli_ktbc.rs` (modules, re-exports, live
  bindings, TLA, `import.meta`, `import()` from both kinds, tagged templates,
  `toString`, scripts with arguments, TypeScript — cached run = source run;
  relocation into a graph that loaded other code first, two same-text modules
  sharing one entry yet keeping their own template objects and bindings;
  module / CommonJS stack frames naming the running path; eight concurrent
  processes on one empty cache), `artifact::script::tests::units_relocate`
  (position-independent bytes, lazy relocation equals a compile in place, a
  unit run after other code), `bytecode::tests::error_message_names_round_trip`.
  JSON modules and `require`d JSON are parsed each run, deliberately: for a
  4.7 MB file (40k records, ~360k values) `JSON.parse` takes 12 ms of a
  15 ms `import ... with { type: 'json' }` (the rest is the read) and
  `require` 16 ms, and most of the parse is building those objects, which a
  cached form would have to do too (the same text as one string literal
  still parses in 7 ms), so a cache would trade a few ms per 5 MB for a
  graph image format and its staleness checks. Gaps: the
  bare-tier `KTBC` (`--bare`) keeps absolute ids; a code cache is opt-in
  (`--cache-dir` / `KATAAN_CACHE_DIR`; no default directory).
- **Untrusted-load verifier — done.** `bytecode::deserialize_verified`: envelope
  (length, checksum, no trailing bytes) + every register / function / jump and
  handler target / constant, proto headers (params + captures ≤ registers, rest
  register inside the frame, register file ≤ the `u16` operand space — the frame
  "stack depth"), suspension ops only in generator/async protos (KTBC v5 now
  persists the generator / class-ctor / derived flags the JIT relies on).
  `bytecode::deserialize` is the trusted fast path (version + checksum). The
  snapshot restore checks every reference, slot kinds, typed-array geometry,
  frames against the target's function table and prototype cycles. Deterministic
  mutation fuzz (`tests/artifact_fuzz.rs`, re-sealed mutants reach the decoder):
  no panics.
- **Heap-snapshot startup — application level.** `examples/snapshot_startup.rs`
  boots an app from a snapshot of its initialized heap (run the code, restore the
  heap, skip the init): a 60k-entry index app boots in 18.5 ms from a 1.3 MiB
  snapshot vs 70.7 ms cold (release, x86-64; `Interp::new` alone is 3.2 ms).
- **Realm boot from a template — in-process done (2026-12).**
  `Interp::new_with_limits` can copy a pristine initialized interpreter
  (`nbexec::realm_boot`, one template per thread and `Limits`) instead of
  running `install_globals`: `Realm::fork` copies the heap slot for slot
  (`Heap::try_clone_with` + `Cell::try_clone`: every handle names the same
  object), shares immutable shapes and ropes, copies mutable state and starts
  per-realm caches empty (every `Realm` / `Interp` field is listed, so a new
  field does not compile until its fork rule is chosen); the global scope gets
  its own storage and a fresh generation; anything a copy may not share
  refuses the fork, and the interpreter is built afresh. `KATAAN_REALM_BOOT`:
  `auto` (default — a thread's second interpreter on, so a one-runtime process
  pays nothing), `template`, `fresh`. Measured (release, x86-64,
  `examples/realm_boot.rs`, warm): `Interp::new` 0.314 ms afresh → 0.079 ms
  from the template (4.0×; drop 0.085 → 0.032 ms); `kataan run empty.js`
  unchanged (5.58M instructions before and after, ~2 ms). Full Test262
  (staging) passes 53,374 in all three modes (`fresh` 57.1 s, `template`
  53.1 s, `auto` 50.1 s wall). `tests/realm_boot.rs`: a template-booted global
  environment is identical to a fresh one (every global's keys, attributes and
  value kinds two levels deep), siblings are independent, real programs run,
  the auto policy. **Remaining:** a *cross-process* realm image (so the CLI's
  single runtime boots from bytes embedded by `build.rs`): it needs a
  serialized form of the heap's objects and shapes plus the realm and
  interpreter fields the fork copies — the fork is its in-memory half. Not
  worth embedding until that exists: an image restore must beat a 0.3 ms warm
  `install_globals` to pay. **Measured (2026-12, not built):** `kataan run
  empty.js` was 5.69M instructions, of which `Interp::new` (`install_globals`)
  was 3.54M (62%). (The 1.1M once charged here to dropping discarded shape
  chains was callgrind's inclusive count of the recursive `Rc<Shape>` drop;
  dropping shapes costs ~50k.) The real waste was the global object: ~150
  hidden keys grown as a shape chain, converted to a dictionary at the
  threshold, then indexed one tree insert per mark — it is now built
  directly as a dictionary with its attribute index
  (`Object::init_hidden_dictionary`), the attribute index bulk-loads from a
  sorted list, and a long layout's chain walk compares stored key hashes:
  `Interp::new` 3.56M → 2.94M, `kataan run empty.js` 5.71M → 5.07M
  instructions; `tests/global_graph.rs` pins the global object graph (every
  object four levels deep: own keys in order, attributes, values, prototype
  identities; fresh and template-booted) against `tests/global_graph.txt`.
  What is left is flat (property adds ~900 instructions each, a shape node
  and a key string allocated per add; ~13% of the process is the dynamic
  loader applying 50,621 relative relocations, of which RELR packing,
  `-z pack-relative-relocs`, saves ~0.1M instructions but needs glibc 2.36
  to run). Wall and CPU time did not move measurably (~2.3 ms of CPU per
  run on a loaded machine, base and new within 2% over 200 interleaved
  runs): the process is mostly kernel time — a run takes ~350 more minor
  page faults than `kataan --version` (~670 vs ~320), so pages touched, not
  instructions, are the next startup lever. **Pages touched — measured
  (2026-12, release, x86-64, `getrusage` minor faults and wall over 300
  interleaved runs, instructions by callgrind):** `kataan --version` 433
  faults / 1.16M instructions / 1.35 ms; `kataan run empty.js` (and `run
  -e 0`) 799 / 5.34M / 2.77 ms; a CommonJS or ESM hello world 3,910 /
  154M / ~25 ms (1,960 faults / ~10.7 ms with a code cache, of which 19%
  of the instructions are the JIT compiling prelude loops during startup).
  Of an empty run's faults: **~210 are relocations** — the loader writes
  every page of `.data.rel.ro` (196 private copies) and reads the 1.2 MB
  `.rela.dyn` (~20 fault-around windows); the same build linked non-PIE
  (`-C relocation-model=static` on the binary only) has no relative
  relocations and takes 221 / 591 faults and 0.80 / 2.28 ms for
  `--version` / `run empty.js` (0.69M fewer instructions, −0.4 ms, −15% to
  −30%), at the price of a fixed load address for the executable — not
  adopted. Who owns the relocations (from a link map): the `intl` crate
  27,918 (79 relro pages: LLVM switch tables of pointers for its generated
  `match` functions — `cldr::units::pattern`, `unicode::normalization`,
  `unicode::collation`), kataan 10,869 (55 pages, of which ~4,200 are
  one-pointer items, mostly panic `Location`s, and ~3,400 sit in string
  tables), `timezone_data` 6,386 (43 pages), the GOT 2,626, `purecrypto`
  1,667, `compcol` 1,282 — so the remaining relocation lever is upstream.
  ~220 anonymous pages are the realm being built (the cell vector ~68, two
  256 KiB pool arenas filled by shapes, key strings, function-name
  strings and side tables 128, the engine thread's malloc arena 38), ~117
  are 64 KiB text windows and ~24 rodata windows. Done: the timers
  installer no longer parses, compiles and runs a JS prelude to hand
  `process` its `nextTick` / `runTicks` / `loopHooks` primitives (the same
  property operations, natively: −0.36M instructions, ~30 fewer faults —
  an empty program no longer touches the compiler's pages); the largest
  string tables (IANA links, CLDR extension aliases, Intl currency / unit /
  numbering-system lists, WAT instruction names, hash names) are packed
  relocation-free (`src/strtab.rs`: one `&'static str` plus `u32` end
  offsets per table, built by `const fn`s from the literal list):
  relocations 52,279 → 50,785, `.data.rel.ro` 805 → 786 KB. Now:
  `--version` 427 / 1.14M / 1.35 ms; `run empty.js` 765 / 4.92M / 2.56 ms
  (−4% faults, −8% instructions, −8% wall); the hello worlds 3,900 /
  154M (their cost was the `node:` preludes' compile: see below). Left: the
  dependency crates' pointer tables (or a non-PIE CLI), the boot's
  per-property shape node + key string allocations, and lazily installed
  builtins (`tests/global_graph.rs` pins the graph a lazy install must
  reproduce). The in-process fork, the floor for any restore (it clones cells
  instead of decoding them), costs 0.8M (`KATAAN_REALM_BOOT=template`: 6.49M
  = fresh + fork), so an image could save at most ~2.7M instructions (~0.4
  ms) of a ~2 ms process, against serializing every `Cell` variant, the shape
  graph, ~200 `Realm` and ~150 `Interp` fields (an image format every new
  field must extend). The host's own startup — the part that is large — is
  covered differently: with a code cache the `node:` preludes load as cached
  bytecode (an empty `.cjs` / `.mjs` entry 149M → 30M, above).
  **Hello world — the `node:` preludes on use (2026-12-08).** A CommonJS or
  ES-module entry compiled ten bundled `node:` modules (188 KB of JS) before
  its first line: `nodelib::install` was 138M of a hello world's 154M
  instructions. Only `events` and `process` (what makes `process` an
  EventEmitter) run at install now; `fs`, `assert`, `child_process`, `test`,
  `worker_threads`, `wasi`, `stream` and `string_decoder` (and their
  subpaths) are registry getters like the networking modules, with static
  export lists checked against the modules (`tests/host_net.rs`). Two run
  at install when their load has an effect the process needs:
  `worker_threads` on a worker's thread (`parentPort`, the worker's
  `process.exit` / `env`) and `child_process` in a child with an IPC channel
  (`process.send`). `util.isDeepStrictEqual` (which `node:assert` used to
  define at its load) is a forwarder that loads it; `process.stdout` /
  `stdin` read `lib.stream` when first made. Measured (release, x86-64,
  callgrind; wall and CPU medians of 50 interleaved runs on a loaded
  machine): `kataan run hello.cjs` 154.3M → 35.1M instructions, 23.1 →
  9.3 ms, 3,910 → 1,548 minor faults; `hello.mjs` 153.8M → 34.6M, 22.8 →
  8.8 ms; node 22 on the same files 14.1 / 16.5 ms; `run empty.js`
  unchanged (4.92M). What a hello world spends now: `events` + `process`
  ~20M, the CommonJS loader prelude ~9M, `Interp::new` 2.9M. Their compile
  is the engine's own (`nbvm`): `srcpos::resolve` walks each source by
  `char_indices` (2.0M, an ASCII fast path would halve it), the
  `refs_*_w` capture analysis inserts into a `BTreeMap` per reference
  (1.8M + 0.7M dropping them), and regex literals compile at load (0.5M).
  Not taken: shipping prelude bytecode precompiled into the binary — the
  code cache keys entries by engine build because bytecode meaning can
  change without a format bump, so an embedded image could not be checked
  for staleness short of a build-time compile, which `build.rs` cannot run
  (the compiler is this crate). The realm boot (`Interp::new` 2.9M, ~8% of
  a hello world now): its per-property shape node + key string is ~0.8M
  (`Realm::set_property` → `Object::add_new` → `Shape::add`); a bulk-built
  layout would save a part of that, inside `object.rs` / `shape.rs` — left
  for when the rest is smaller.
  **Hello world — the lexer and parser (2026-12-10).** Measured inclusive,
  the front end was 24.1M of the hello world's 70.4M instructions (lexing
  9.1M for ~29k tokens, parsing 12.1M, the early-error pass 3.0M), not the
  ~10M of its self costs. Now: ASCII identifiers by byte-class table
  (keywords looked up only for 2–10 lowercase letters), whitespace runs,
  comments, string and template bodies scanned to the next interesting byte,
  a single dispatch per token for the lexer's regex/`await` bookkeeping, and
  the legacy `f.caller` hook asked only about tokens that can turn it on;
  `Expr` shrunk from 96 to 48 bytes (functions, arrows, classes and template
  literals boxed), so each descent level moves half as much; a lone operand
  before a closing token skips the nine-level precedence ladder; escape-free
  strings are copied rather than decoded and re-encoded; the early-error pass
  borrows names instead of copying them and checks small scopes pairwise;
  the arrow lookahead's paren table lists only parentheses. Measured
  (release, x86-64, callgrind; wall medians of 50 interleaved runs on a
  loaded machine): `kataan run hello.cjs` 70.4M → 63.5M instructions (front
  end 24.1M → 17.4M: lexing 9.1M → 6.0M, parsing 12.1M → 9.2M, validation
  3.0M → 2.3M), 16.8 → 15.2 ms; `examples/parse_bench.rs` on
  `src/host/js/streams.js` (126 KB) 21.6M → 14.8M instructions and 2.24 →
  1.69 ms per parse (lexing alone 8.7M → 5.2M), all 22 bundled modules
  (778 KB) 17.6 → 10–14 ms. Left: per-token overhead is now spread thin
  (~200 instructions a token, the token vector and `Result<Token>` traffic
  included); an identifier still allocates its `Box<str>` name (a
  small-string or interned name would touch every AST consumer); a member or
  call chain still walks the whole ladder; the early-error pass is a second
  walk of the tree.

Exit: an arbitrary initialized heap snapshots, reloads zero-copy (or via one-time
conversion) and executes; the code-cache passes the load → run → evict → reload +
cross-tenant dedup churn; the verifier rejects malformed blobs under fuzz.

---

## 3. Language conformance to 100 % Test262

The instrument is the **full upstream Test262** via `tests/test262_official.rs`,
gated by `tests/test262-status.txt`. Items are ordered roughly by ledger weight.
"Done" gaps from earlier roadmaps (sparse holes, lazy generators/async,
first-class prototypes, WeakRef/FinalizationRegistry, regex validation, the
ES2024/25 builtin tail) are intentionally not relisted — see §1.

### 3.1 ES Modules + dynamic `import()` — **largely landed** (residual edges)

The module record / link / evaluate pipeline, live import bindings + TDZ,
re-exports (`export {x} from`, `export *`, `export * as`, default), cycles,
top-level `await`, `import.meta.url`, module namespace exotic objects, and
**dynamic `import()`** (promise of the namespace) are implemented (the loader in
`src/nbexec/module.rs`, module code on the VM in `src/nbvm/vm_module.rs`), and the runner now executes `flags:[module]` +
dynamic-import tests with file-relative resolution. Most module early errors are
parse-phase. **Residual:**

- **`import.meta`** exposes only `url` (the full ordinary-object tests remain).
- **Namespace `[[DefineOwnProperty]]`** exotic behavior; a couple of
  ambiguous-binding-propagation edges.
- **Top-level-await ordering** + the strict-mode-loss-after-`await` bug (shared
  with the async/generator model — §3.5).
- **`import.source` / `import.defer`** (source-phase + deferred-import proposals)
  — unimplemented (rejected as SyntaxError). (Import attributes / assertions
  are implemented, with JSON and text modules: see below.)
- **CLI:** no first-class `kataan run x.mjs` module entry (§4.6).
- (Checked 2026-12-07, not a bug: `x = 1; export\n{ x }` is rejected by both
  goals — exporting an undeclared name is a module early error and `export`
  is reserved in a script — while `var x; export\n{ x }` is a module and
  `import\n(…)` a script; pinned in
  `parser::tests::export_after_a_line_break_is_still_an_export_declaration`.)

### 3.2 `class` edge cases (~550)

Classes work broadly, but a long tail fails: private field/method/accessor **brand
checks** in nested/shadowed/before-`super()` contexts, **static blocks** + static
field init order, computed-key evaluation order + abrupt completions,
`#x in obj` ergonomic-brand edges, `super` in field initializers / static
contexts, and `new.target` in edge positions.

Decorators (class and element, `accessor`, metadata) are implemented on the
class lowering — see §3.9; they run from `.ktbc` artifacts and the CLI code
cache too (hosted script artifacts, §2.3), not on the bare tier.

### 3.3 Intl services (~525)

`Intl.NumberFormat` (138) / `DateTimeFormat` (95) / `Locale` (77) /
`DurationFormat` (67) / `ListFormat` (52) / `RelativeTimeFormat` (48) /
`Segmenter` / `PluralRules` / `DisplayNames` / `Collator`. The constructors +
option bags + locale negotiation are partly there; the failures are
**formatting-correctness** edges (signDisplay, compact/notation, rounding modes,
currency/unit, range formatting, `formatToParts`) over the embedded trimmed CLDR
data. Regression-prone — fix per-service with the format tests as the gate.

### 3.4 Direct `eval` + Annex B legacy semantics (~360)

`language/eval-code/direct` (173) + `annexB/language` (186): Annex-B
**function-in-block** hoisting (a block `function f(){}` creating a `var`-scoped
binding), direct-eval variable/function declarations into the caller scope,
`with`-scope interactions, and the legacy HTML-comment / octal-escape corners.

### 3.5 Iteration, control, and assignment constructs (~350)

- **`with` statement** (72): scope-object semantics + `@@unscopables`. Touches
  identifier resolution (core) — handle carefully.
- **`for-of` / `for-await-of`** (112): iterator-close on abrupt completion,
  async-from-sync wrapping edges, destructuring-in-head corners.
- **assignment / compound / logical-assignment** (110): destructuring assignment
  targets, getter/setter ordering, `&&=`/`||=`/`??=` short-circuit edges.
- **`super`** (34), **async-generator / generators / yield** (~135): the residual
  exact-ordering and abrupt-completion cases the lazy engine doesn't yet mirror.

### 3.6 Builtin edges (the long per-object tail)

*Landed this cycle (ledger-verified):* the **Array** precise mutators
(sort/reverse/copyWithin run `[[Get]]`/`[[Set]]`/`Delete` on hole/accessor
arrays) + the index-arg **coercion** cluster (`ToIntegerOrInfinity` on
splice/fill/flat/slice/toSpliced) + `C.from`/`C.fromAsync` dense storage;
**String** exotic own-property surface (hasOwnProperty / `in` /
propertyIsEnumerable / descriptors / for-in over index keys); **BigInt** primitive
`[[Prototype]]`; **live** Set/Map/typed-array iteration; and much of **Proxy** §3.7.

Each remaining is "works, but fails spec edges": **Array** (array-like generic
algorithms, species, sort comparator/stability, copyWithin/splice on exotic
receivers), **Object** (185 — descriptor/`defineProperty` corners, property
enumeration order, `__proto__`), **RegExp** (204 — match/replace/split/`Symbol.*`
protocol, sticky/global lastIndex, `d`-indices), **TypedArray** (~165 — full
method set on exotic/resizable buffers, constructor coercion order), **Promise**
(145 — combinator resolve-element identity, thenable adoption order, subclass
species), **Proxy** (66 — per-trap invariant checks; see §3.7), **Iterator** (83 —
helper edges, `Iterator.zip`/`zipKeyed`), **String** (54), **Function** (59 —
`.length`/`.name`/`bind`/`toString`), **ArrayBuffer** (58 — transfer/resize),
**JSON** (46 — `formatToParts`-style edges, source access).

### 3.7 Cross-cutting object-model fixes (high leverage)

- **`Array` / `Object` as functions.** They are object-cells with a `null`
  `[[Prototype]]`, so `typeof Array === "object"`, `Array instanceof Function` is
  false, and `Array.apply`/`.call`/`.bind` are missing. *Naively* setting their
  `[[Prototype]]` to `%Function.prototype%` **broke array method resolution**
  (the ctor object is entangled with `array_proto_intrinsic`) — needs careful
  untangling, not a one-line `set_object_proto`.
- **Trap-less Proxy forwarding through iteration — largely landed.**
  `[...new Proxy([1,2,3],{})]`, `Array.from(proxy)`, generic
  `Array.prototype.*.call(proxy)`, object spread/rest (`{...proxy}` / `{...r} =`),
  `JSON.stringify`, `Object.getOwnPropertyDescriptors`, `Reflect.ownKeys`, and
  `with (proxy)` now route through the proxy protocol (a shared
  `copy_data_properties` for CopyDataProperties; `has_property` delegates to the
  proxy-aware `has_property_proxied`). Proxy as a **write target**
  (`Object.assign`) and `Reflect.set` with a **proxy receiver** run the proper
  `[[Set]]`/`[[DefineOwnProperty]]`. **Remaining:** OrdinarySet must run
  `parent.[[Set]]`, so an array/object index write whose own slot is absent and
  whose **prototype is a proxy/accessor** does not yet fire that trap
  (`Proxy/set/call-parameters-prototype-*`); the per-trap invariant edges in
  `Proxy/set`/`has`/`getOwnPropertyDescriptor`.
- **Static-method `.call` receiver.** `setup_static_methods` binds the
  constructor as `this`; only the `this_aware` list (Promise combinators/`resolve`/
  `reject`/`try`) honors a dynamic `.call` receiver. Generalize for other statics
  whose receiver matters. (`Array.of` now honors a constructor receiver via
  `this_val`, like `Array.from`.)

- **Global-object tampering — the write-side design landed.** Reflecting the
  global object into identifier *reads* was tried and dropped: it leaked a
  tampered global into the engine's own intrinsic use and broke dynamic import.
  The direction that works is the **write** side — `globalThis.X = v` mirrors
  into the declarative global binding, so identifier reads stay on the plain
  binding path and never consult the global object. The paired guard is that
  internal machinery must hold captured intrinsics rather than live global
  bindings: `fresh_promise` now links `%Promise.prototype%` from the intrinsics
  snapshot instead of reading global `Promise`, which is exactly the coupling
  that sank the read-side attempt. `Object/{entries,values,
  getOwnPropertyDescriptors}/tamper-with-global-object` pass (1509e251). Any
  further internal use of a live global binding is the same latent bug.

### 3.8 Resizable / shared memory & atomics (skip-gated today)

- **Resizable/growable `ArrayBuffer`:** length-tracking is partly in; the
  TypedArray methods' out-of-bounds-on-shrink behavior remains.
- **`SharedArrayBuffer` + `Atomics`**: the **single-agent deterministic core is
  done** — `Atomics.add/sub/and/or/xor/exchange/compareExchange/load/store/
  isLockFree` over integer typed arrays, and `SharedArrayBuffer` (constructor,
  `byteLength`/`growable`/`maxByteLength`, `grow`, `slice`, and full typed-array/
  `DataView`/`Atomics` backing). What remains is the genuinely concurrent part:
  `waitAsync`/`notify` + the **`$262.agent`** harness are now IMPLEMENTED via a
  single-threaded COOPERATIVE scheduler (workers run eagerly to completion in a fresh
  realm, shared FIFO report queue, async waiters settle on the microtask queue):
  Atomics 320/388 (82%), un-skipped. True-interleaving (main blocks in `wait` while a
  worker notifies) + real-elapsed-timeout cases are ledgered (need whole-script suspension).
- **Parallel shared memory (2026-12-06).** A Shared Data Block
  (`src/cell/shared.rs`, `SharedBlock`) is now sound to read and write from
  any number of threads **at once**, so the host's `worker_threads` agents no
  longer take turns. Rust makes a non-atomic write racing any other access UB,
  and racing atomics of *different sizes* too, while the JS memory model lets
  plain accesses race (some value, possibly torn, never UB): so every access
  to a block goes through one atomic type, `AtomicU64` words. A plain read is
  a `Relaxed` word load (one `mov`); a whole-word write a `Relaxed` store; a
  partial-word write a `Relaxed` CAS loop that replaces only its bytes (a
  neighbour's concurrent write survives); `Atomics.*` (and the wasm
  `memory.atomic.*` instructions) are `SeqCst` RMWs of the word holding the
  element (`atomic_rmw` / `atomic_load`). The words never move: a growable
  SAB reserves `maxByteLength` and a shared wasm memory its declared maximum
  up front (`alloc_zeroed`, lazily committed; a smaller reservation is
  tried when that much address space is not available, `memory.grow` past
  it then fails) and growing only raises the published length. The one
  `unsafe` is that zeroed allocation; the old `UnsafeCell` + `unsafe impl
  Sync` + slice-lending accessors are gone. Byte stores are reached through
  `BytesRef` / `BytesMut` views (a slice, or the block's copying accessors):
  unshared `ArrayBuffer`s keep their slice fast paths (`plain_bytes_at`, the
  JIT's in-place typed/`DataView` access, which only ever serves an `Owned`
  store — a shared buffer takes the helper path), and the host byte API
  lends a shared window as a snapshot, writing back only changed bytes.
  `Atomics.add/…/compareExchange/load/store` coerce every operand first and
  then do one indivisible RMW (they used to read and write separately);
  `Atomics.wait` / `waitAsync` / `memory.atomic.wait` re-check the value
  under the waiter-list mutex before parking, so a store + `notify` from
  another thread can never fall between check and enqueue. The `$262.agent`
  pool keeps its deterministic baton (the Test262 agent tests rely on its
  interleaving); the host pool (`AgentPool::parallel`) has none, and joining
  it leaves the VM's back-edges free of scheduling points.
  Measured (`tests/shared_memory_parallel.rs`, 32-core x86-64): summing a
  4M-element shared `Int32Array` 8 times, split over 1 / 2 / 4 / 8 workers,
  takes 1081 / 543 / 273 / 217 ms (3.96x at 4; memory-bound past that);
  with the old turn-taking it took 1198 / 1737 / 1795 ms at 1 / 2 / 4.
  Verified by racing plain writes beside `Atomics` counters and a
  `compareExchange` lock (exact totals, no torn elements), a 1000-round
  cross-thread `wait`/`notify` ping-pong, and hot typed-array / `DataView` /
  shared-wasm-memory loops from four workers under `KATAAN_JIT=0|eager|`
  default. Compiled code (x86-64 and aarch64) reads and writes shared
  typed-array elements inline (2026-12-07): one plain aligned load / store
  of the element's width, the relaxed access an unordered one is (single-
  copy atomic, coherent with the block's word CAS), found through a small
  `jit` mirror in the `SharedBlock` that reads as an owned store's `Vec`.
  A hot `Int32Array` / `Float64Array` loop over a SAB went from ~28 ns to
  ~0.5–0.8 ns an element (the same as unshared); the four-worker
  read-modify-write sum from ~43 to ~2 ns per element per worker. The
  aarch64 generic tier gained inline typed-array element access for owned
  stores too (it had none). A length-tracking view over a growable SAB
  sees another agent's growth at once (`Realm::typed_view` reads the
  block's length; its cell keeps the last-seen one, a sound bound for the
  inline element paths, whose misses refresh it), and a snapshot-restored
  growable SAB reserves its maximum again. (2026-12-08) `.length` is
  inline for every view over shared memory again: a length-tracking view
  over a growable SAB carries a `shared_tracking` flag in its cell
  (`Realm::mark_length_tracking`), and compiled code computes its length
  from the block's `jit` mirror (`(byteLength - byteOffset) >> size`, a
  load-acquire on aarch64), so a loop waiting on `.length` sees another
  agent's growth; every other view reads its cell's length as before. In
  a realm with such a view, an `i < ta.length` loop over a fixed-length
  shared view went from ~22 to ~0.85 ns an element, over the
  length-tracking view itself from ~26 to ~3 ns. Top-level loops: see
  §5.1 (a CJS / worker / ESM top-level typed-array loop now runs at
  ~1–1.5 ns an element).


### 3.9 Whole subsystems currently skipped (each a project)

These are removed from the *ran* denominator via `SKIP_FEATURES`; implementing any
one both adds coverage and moves its tests from skipped → ran:

- **Temporal** — IMPLEMENTED (~90%, 4134/4603): all 9 types + Now, un-skipped. Remaining: i128 Duration precision, DST edges, per-type parser polish.
- **Decorators** — IMPLEMENTED, semantics included (2026-12): class / method /
  getter / setter / field / `accessor` decorators per the proposal's
  ClassDefinitionEvaluation (evaluation interleaved with computed keys,
  application order static non-fields → instance non-fields → static fields →
  instance fields → class), `addInitializer` timing per kind, `context.access`
  (`get`/`set`/`has`, private names too), class replacement (the binding and
  static elements see the decorated class), and decorator metadata
  (`Symbol.metadata`, inherited through `extends`). Hosted runs only (the
  `Op::Decorator` EXT op's steps live in the host, `nbexec/decorate.rs`) —
  which since 2026-12 includes `.ktbc` artifacts (hosted script artifacts,
  §2.3; tested from source vs artifact vs code cache). The bare tier
  (`compile --bare`, `kt_compile`, the JIT tests) still refuses a decorated
  class: it has no general class lowering at all (`scan_class` takes only
  plain classes — no fields, statics, accessors, class expressions or
  computed `extends`, which `class_value` provides on the hosted tier only),
  and the steps need native closures (`addInitializer`, access objects) a
  bare realm cannot make; with artifacts hosted, porting both buys nothing. Test262 has only syntax tests + 3
  `staging/decorators` (27, all run and pass); the runtime semantics are
  covered by `tests/decorators.rs` (every JIT tier). Gaps: the proposal is
  still a draft — where its text is self-contradictory (field initializers'
  order, accessor extra initializers) kataan follows TypeScript/Babel.
- **Tail-call optimization** (proper tail calls).
- **Import attributes / assertions** — IMPLEMENTED (with/assert grammar + JSON/text modules, 94/100, un-skipped).
- **IsHTMLDDA** (`document.all`) — IMPLEMENTED (34/34, un-skipped).
- **cross-realm** (`$262.createRealm`) — IMPLEMENTED (identity bulk 77/204; deep proto-from-ctor-realm ledgered).
- **Tail-call optimization** — IMPLEMENTED (PTC on both tiers, 34/35, un-skipped).

### 3.10 Non-ISO calendar arithmetic — **landed**

Was the largest ledger cluster (~61). The calendar *identifiers* had always
resolved; what failed was arithmetic. Fixed: Persian now uses ICU's 33-year rule
rather than the 2820-year Birashk cycle; the Islamic leap term floors instead of
truncating (it lost a day for pre-epoch years); a leap `M<NN>L` constrains onto
its base month for every `NN`; `PlainDate`'s `toPlain*` conversions keep the
calendar; and the Chinese/Dangi calendars are now **computed astronomically**
(`src/nbexec/temporal_astro.rs` — solar longitude, new moons, ΔT, the
observation meridian) instead of read from a 1900-2100 table, which both
unbounds the range and matches the reference implementations across the range
the suite pins exactly.

Residual (2 tests): a Chinese leap month at 1718 comes out a day long — a
sub-day ephemeris difference ~200 years outside the pinned range, in a test
whose own comment notes ICU4X and ICU4C disagree there.

### 3.11 WTF-8 program text (lone surrogates through the parser) — **landed**

`Parser::parse_program` took `&'src str`, so a lone surrogate in program text —
`eval("/" + String.fromCharCode(0xD800) + "/")` — was folded to U+FFFD *before*
any AST node existed. That, not `Cell::RegExp` storage, is why
`RegExp.prototype.source` could not round-trip one.

The input path is now WTF-8 bytes end to end. `Lexer`/`Parser` hold
`&'src [u8]`; the scan was already byte-wise (all ECMAScript punctuation is
ASCII), so only `peek_char` (which decodes a stored surrogate to U+FFFD — same
length, and a surrogate is neither whitespace nor an `IdentifierPart`, so every
predicate answers identically) and the identifier slice needed touching. The
`&str` constructors remain as wrappers over `*_bytes` entry points, so the ~200
existing `parse_program` call sites are unchanged.

The literal payloads that can hold a surrogate carry bytes: `Expr::Regex.pattern`
is `Box<[u8]>`, `cook::string`/`decode_escapes` decode WTF-8 (so a *raw*
surrogate in a string literal or template is preserved, not just a `\uD800`
escape), and `Cell::RegExp.source` is `Box<[u8]>` — with the bytecode and
snapshot encoders carrying it as a length-prefixed blob. `eval`, direct eval and
the `Function` constructor all hand the parser the JS string's bytes.

Two `&str` boundaries remain, neither ledgered:

- The regex engine parses `&str`, so a lone surrogate in a *pattern* compiles
  (and therefore matches) as U+FFFD. `.source` still reports the exact bytes;
  only what such a pattern matches is affected.
- `Program.source` — retained only for `Function.prototype.toString` reslicing —
  is the lossy rendering, so `fn.toString()` of a surrogate-bearing body shows
  U+FFFD. It is byte-length preserving, so every span stays aligned.
`RegExp.prototype[@@replace]` was the third and is now fixed (`f3e001eb`): the
matched text, the captures, the replacer's result and all of `get_substitution`
carry WTF-8. It needed one thing the others did not — canonical *concatenation*.
Reassembling a result from per-match fragments can join a trailing high surrogate
to a leading low one, and the two halves must recombine into the 4-byte astral
form or the result is a different byte sequence for the same UTF-16 units:
unequal on comparison, two code points instead of one, not well-formed.
`Rope::concat` already did this; it is now `wtf8::append`, and **any** code that
assembles a string from fragments should use it rather than `extend_from_slice`.

### 3.12 `Array.fromAsync` as a suspendable frame — **landed**

`array_from_async_core` drove the whole iteration in a Rust loop, so the promise
`Array.fromAsync(items)` returned was already settled by the time the caller got
it, where the spec has read exactly one element. It is now the continuation chain
described below: `array_from_async_start` runs the prefix the spec's
`AsyncFunctionStart` runs synchronously — the `mapfn` check, the
`@@asyncIterator`/`@@iterator` lookups, `Construct(C)`, and the first
`IteratorStep` — and then suspends. Each `Await` resolves a promise whose
reaction is a pair of `BoundNative` continuations over the loop state, which
lives in an ordinary array so the GC traces it. `built-ins/Array` is now clear.

The alternative considered and rejected was self-hosting `fromAsync` in
JavaScript so each `await` suspends for free. It is the smaller change and it
generalises to any other builtin defined in terms of `Await`, but it needs the
intrinsics captured at realm boot to be safe against later tampering, and it
would have moved 95 passing tests onto a new code path all at once.

### 3.13 The gate

Keep the full Test262 nightly job; drive the ledger to empty. Fuzz parser, regex,
JSON, and both VMs. Maintain the zero-regression rule and the no_std build matrix.

---

## 4. Host runtime — parity with Node.js / Bun / Deno (`host`)

The language engine is necessary but not sufficient to *replace* `node`/`bun`.
This is the surface a real runtime exposes to scripts.

### 4.0 Embedding & host-function registration API (the foundation)

The bidirectional surface an embedder uses to extend the engine from Rust or C —
and the layer §4.1–4.5's own globals should be (re)built on, so runtime builtins
and third-party host code travel one path. Today this is the biggest embedding
gap: natives are dispatched by a fixed `u16` sentinel id in `call_native` (no
dynamic registration, no per-instance state), and the C ABI is eval-only
(`kt_eval`/`kt_compile`). This makes host code first-class. It is a prerequisite
for §4.1–4.5 and for the `<30 lines` embeddability claim in §7.

- **Dynamic native registry.** A host-function id range above the built-in
  sentinels, each id mapping to a boxed
  `dyn FnMut(&mut Ctx, this, &[Value]) -> Result<Value, Value>` held in a new
  `Cell::HostFn`, routed through `call_native` / `construct` (and faulted to from
  `nbvm` like any native, per §6 "two engines, one truth"). Created from a
  closure, attachable to any object or the global with spec-shaped own
  `name`/`length`.
- **Rust API.** `interp.register_fn(name, |cx, args| …)` plus a `Ctx` handle
  exposing `cx.global()`, object/array/typed-array/error builders, primitive
  marshaling (a `TryFrom<Value>` / `Into<Value>` trait family for the common Rust
  scalars, `String`, `Vec`, `Option`, and byte buffers), `cx.get`/`cx.set`,
  `cx.throw(value)`, and `cx.call(fn, this, args)` / `cx.construct(...)` to
  re-enter JS. Returning `Err(value)` raises it as a JS exception; a Rust
  `panic!` is caught at the boundary and converted to a JS `Error` — it never
  unwinds across an FFI or engine frame.
- **Handle scopes & the moving GC.** Host-held values must survive collection: a
  rooted **handle scope** (an N-API `napi_handle_scope` analog) pins every
  `Value` the host borrows and unpins on drop, with escapable + persistent/global
  handles for values kept across calls. This is the one hard constraint (§6): the
  compacting collector may relocate any un-rooted handle, so the raw `Handle` is
  never exposed to host code directly.
- **C ABI (N-API-shaped, ABI-stable).** Opaque `kt_ctx` / `kt_value`;
  `kt_register_function(ctx, name, cb, userdata)` with a fixed callback signature
  `kt_value (*)(kt_ctx*, kt_value this_, int argc, const kt_value* argv, void* userdata)`;
  value constructors/accessors (`kt_new_number`/`kt_new_string_utf8`/
  `kt_new_object`/`kt_new_array`/`kt_get_property`/`kt_set_property`/
  `kt_to_number`/`kt_get_utf8`/…), `kt_throw`, `kt_call`, and handle-scope
  open/close — a versioned mirror of the Rust API, so a C host reaches parity
  without linking Rust types.
- **Host-backed exotic objects & constructors.** Register host constructors
  (`[[Construct]]`) and objects carrying opaque native state (`Box<dyn Any>` per
  instance, à la N-API `napi_wrap`) with a **finalizer** callback run when the
  instance is collected — the hook native resource cleanup (file handles,
  sockets) needs.
- **Async interop.** A host function may return a promise: `cx.promise()` hands
  back a `(Value, Resolver)` the host settles later from a timer/IO completion,
  integrated with §4.1's loop; plus an adapter so an `async` Rust closure becomes
  a promise-returning JS function.
- **Reentrancy & limits.** Host callbacks run under the same call-depth and
  resource limits (`Limits`); nested `cx.call` shares the microtask/job queue;
  errors from re-entered JS surface back to the host as `Err(Value)`.

Milestone order: (1) dynamic native registry + `Cell::HostFn` + Rust
`register_fn` + value marshaling + handle scope; (2) builders + reentrant
`call`/`construct` + `throw`; (3) the C ABI mirror; (4) promises/async +
host constructors/finalizers. Once (1)–(2) land, migrate a couple of existing
sentinel builtins onto the registry to prove the path end-to-end.

**Status:** the Rust core of (1) + most of (2) has **landed**. A
`Cell::HostFn(u32)` names an entry in an `Interp` host-function registry;
`Interp::register_fn(name, length, closure)` / `register_global_fn` create a
first-class callable (spec-shaped own `name`/`length`, `typeof === "function"`,
`Function.prototype.toString` shape, `new` → `TypeError`). The closure receives
a `Ctx` with value builders (`number`/`string`/`new_object`/`new_array`/…),
property access (`get`/`set`/`has`/`has_own`/`delete`/`own_keys`), value
inspection (`type_of`/`is_callable`/`is_object`/`is_array`), array reads
(`array_len`/`array_get`), argument coercion (`to_number`/`to_string`/
`to_boolean`), error builders (`type_error`/`range_error`/`error`), promise
creation (`resolved_promise`/`rejected_promise`/`is_promise`), reentrant `call`
and `construct` to re-enter JS; `Err(value)` raises a catchable JS exception.
Self-reentrancy onto the same host function is a clean `TypeError` (the `FnMut` is
taken out of its slot for the call). **Host constructors have landed:**
`register_constructor` / `register_global_constructor` make a host function
constructable — `new HostCtor(...)` binds a fresh `this` (its `[[Prototype]]` is
the auto-created `HostCtor.prototype`), runs the closure, and applies the
constructor return rule, so `instanceof` and prototype methods work. A **panic in
host code is trapped** at the boundary (`catch_unwind`, std) and surfaces as a
catchable JS `Error` rather than unwinding across engine frames. The rooted
**handle scope has landed** (§6's one hard constraint): `Ctx::persist(value)`
returns a stable slot index the host holds across calls, `persistent(idx)` reads
it back (reflecting relocation), `release_persistent(idx)` frees it — backed by a
`host_persistent` table that is both a GC root and forwarded on compaction, so a
pinned value survives collection and stays valid when the moving collector relocates
it (never exposing a raw `Handle`). **Async continuation has landed** on top of
it: `Ctx::deferred()` returns a promise plus a token, and
`Interp::resolve_deferred`/`reject_deferred(token, value)` settle it later from a
host timer/IO completion and drain the microtask queue — the capability's
resolve/reject are pinned (persistent) until settled. **Host-backed native state
+ finalizers have landed:** `Ctx::set_native_state(obj, T)` / `native_state::<T>`
wrap opaque Rust state onto a JS object (à la `napi_wrap`) via a weak
`host_native_state` table — pruned in `ephemeron_prune` when the object is
collected (running the state's Rust `Drop` as its finalizer) and forwarded on
compaction. See `examples/embed_host_fn.rs`. **The C ABI mirror has landed**
(`src/ffi/ctx.rs`, `include/kataan.h`, `KT_ABI_VERSION` 1): an opaque `kt_ctx`
owning an engine (the same pointer reaches every callback) and opaque `kt_value`s
that index a handle table of persistent handles — GC-rooted and forwarded on
relocation, released by LIFO handle scopes (`kt_open/close_handle_scope`, with
escape) and by an implicit scope per callback; `kt_ref` for long-lived values.
`kt_register_function`/`kt_register_constructor`/`kt_new_function` with the fixed
`kt_value (*)(kt_ctx*, kt_value this_, int argc, const kt_value* argv, void*
userdata)` callback, value constructors/accessors, property/element access,
`kt_call`/`kt_construct`/`kt_eval_in`, `kt_throw*` with an N-API pending-exception
model (JS throws never unwind; every entry point catches Rust panics),
`kt_wrap`/`kt_unwrap` native state with C finalizers, and deferred promises
(`kt_new_deferred`/`kt_resolve_deferred`). Built on `Interp::with_ctx` +
`Ctx`, no duplicated engine logic; `tests/ffi_smoke.c` (CI, valgrind-clean
locally) and `examples/embed_host_fn.c` exercise it, and CI checks the header
declares every exported symbol. **Collection runs with host functions
registered:** `gc_world_is_simple` no longer declines while any host function
exists, so Rust and C embedders that register functions reclaim memory, and
`set_native_state` / `kt_wrap` finalizers run when a collection frees their
object rather than only at teardown. The root audit (`src/nbexec/gc.rs`, "Host
functions"): closures reach engine values across calls only through persistent
handles (roots of every collection, forwarded by compaction), as do the C ABI's
handle table, pending exception, `kt_ref`s and `kt_deferred` tokens; native
state is weak; and the values an in-flight host call holds (`this`, the
arguments, Rust locals) need no rooting because nothing collects while a host
closure is on the stack. A host closure now runs under a call number of its
own, so no root scope can become active (and arm a collecting re-entry)
between it and the JS it calls back into. Tested by `nbexec::gc_tests`
(persisted values intact after minor and full collections, values a host call
holds across heavy re-entry, finalizers before teardown; also under
`KATAAN_GC_THRESHOLD=256 KATAAN_GC_VERIFY=panic` and `KATAAN_GC_MINOR=0`) and by
`tests/ffi_smoke.c` (`kt_wrap` finalizers run by a collection). **The Rust
handle scope has landed — collection inside a long host call:**
`Interp::register_scoped_fn` / `register_scoped_constructor` (and the
`register_global_*` forms, `HostScope::register_fn`, `Interp::with_scope`) take a
closure over a `HostScope` (`src/nbexec/host_scope.rs`, the
`napi_handle_scope` analog) that never holds a bare value: `this`, the arguments
and everything it obtains are `Local`s — indices into the realm's handle stack
(`HostRoots::handles`), a root of every collection and forwarded by the
compacting one; immediates live in the `Local` itself. Locals are branded with
their scope's lifetime (`for<'s>` closures, invariant brand), so one cannot
outlive its scope (compile-fail doctests); nested scopes (`scope`,
`scope_escape`, `adopt` for slices that mix scopes) release a loop iteration's
slots; `with_ctx` bridges to the bare `Ctx` API with collection off. The
existing `register_fn` / `Ctx` API is unchanged (its closures still run
uncollectable). A scoped call that is the first host call since a linked VM
crossing (or a built-in relayed to it) runs under an active root scope over that
crossing: its `call` / `construct` of a VM function enters it with collection
on, and the host frame is itself a safepoint before each such call (the linked
contexts' frames + root/handle stacks + interpreter roots), so a host loop
calling a loop-free JS allocator collects. Tested by `nbexec::gc_tests`: a
scoped host function calling a JS allocator 1,000,000 times peaks at ~17k live
objects (1.8M before) with every held value (an object graph, a string, kept
results, its arguments) intact, also from a `forEach` callback and nested inside
another scoped call; construct/throw/panic paths leave no handle or root-scope
state; under `KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256`, `KATAAN_GC_MINOR=0`
and `KATAAN_JIT=eager|0`. `examples/embed_host_fn.rs` shows it. **Scripts run
from inside a host call collect (2026-12-08):** a script a host function runs
from inside its call (`Interp::run` there is a *nested* run: a lazy global's
prelude, a bundled `node:` module) never collected — since the fix that
stopped such a run from freeing an awaiting async function's frame cell — so
a long nested run grew without bound. `Interp::run_rooted(program, keep)`
(crate-internal) and the public `HostScope::run_script(program)` now let it
collect when the call vouches for its own frame (it holds nothing but `keep`,
persistent handles and scoped locals) and is in an active root-scope position:
its call (raw closures included: `call_host_fn` notes the activation it got,
`Interp::run_gc`) was the first host call since a linked relay crossing, or
one an active scope or the collecting event loop relayed to, and that
crossing is still the innermost (`HostRoots::current`). Everything below is
then rooted as for an armed nested entry — linked contexts' published frames,
lent register files and microtasks, the root and handle stacks, the host's
pending jobs and timers (`enable_host_gc`), the thread's JIT register stack —
and the run's entry takes the one-shot `HostRoots::run_collect` set right
before it. A plain `Interp::run` from inside a call, a run whose crossing is
not linked (an async function resumed by a non-collecting loop: the original
reproducer), a `HostScope::with_ctx` closure, and a call from the embedder at
the top level still never collect. Tests (`nbexec::gc_tests`): a 400k-object
nested run from a function peaks at ~22k live objects through `run_rooted` and
`run_script` (403k through plain `run`) with the caller's registers, a
suspended generator, a pending reaction and the scoped function's locals
intact; the same under an async function resumed by the outermost run's loop
(directly, and through a constructor, a getter and a promise executor), the
awaiting frame surviving into its next `await`; the original reproducer for
all three; also under `KATAAN_GC_THRESHOLD=256 KATAAN_GC_VERIFY=panic`. **The
host runtime's own nested runs collect too (2026-12-08):**
`host::cjs::run_source` and `host::support::run_prelude` go through
`Interp::with_rooted_run` (`run_rooted`'s gate around one run, the code-cache
path included: `run_compiled_with`), each caller passing what it holds as
`keep` (`subtle::install` its `random` function, the streams / fetch /
messaging installers their primitives, `nodelib::install` its registry and
host objects) or rooting it with `Ctx::holding` (the deferred-group triggers
of `host::lazy`: a setter's value, `process`'s proxy-trap arguments — the
target the proxy's invariant check reads after the trap, though the trap has
taken the proxy off `process`'s chain — and the rejection hook's arguments);
the Abort prelude runs rooted as well. A lazy `node:` module's getter is a
rooted host call (`Ctx::register_rooted_fn`): its module script runs rooted
and its factory is called through `Ctx::call_rooted` (the factory held across
the call's safepoint), `lib` / `host` read back from their persistent slots
after each, so the factory body collects. `inspect`'s prelude, loaded on
first use from wherever a value is printed (callers holding their arguments),
stays unrooted (`run_prelude_unrooted`). Whether a given install collects is
the gate's call: a member access, a call or a bare global read reaching
the trigger qualifies (`globalThis.crypto`, `crypto`, `require('node:x')`,
`process.on`); and a run collects at its loops' back-edges and at its
end. Tests (`host::gc_tests`, also under the stress settings):
each of the 21 lazy `node:` modules, loaded from a function under a pinned
threshold of 64, collects while loading (0 before) with the caller's locals
and the registry intact; each deferred group installed from a function (via
getter, setter and proxy traps) keeps what its callers hold, those with a
looping prelude collecting inside; a 400k-object script run through
`run_source` / `run_prelude` from a function peaks under 200k objects (over
400k unrooted). **Host calls the engine makes on its own behalf
(2026-12-08):** a crossing's first host call qualified as active whatever
host entry the VM crossed into, so a host trap reached from `for-in`
(`for_in_enumerate`, no audited segment) collected while the enumeration
held its key list — fresh index-key strings — unrooted: a scoped or
`run_rooted` host function as the `ownKeys` / `getOwnPropertyDescriptor` /
`getPrototypeOf` trap of a proxy on the chain had 40-56 swept objects used
after it returned. The rule is now default-deny: a linked relay's first call
is active only when the host entry **vouched** for the crossing
(`HostLink::vouched`, `HostRoots::vouch`) — the call, construct,
method-call and iterator-step entries (the callee is that first call; not a
built-in array iterator's `next`, stepped without one) and every audited VM
operation (`audited_op`: member get / set / delete with and without a
receiver, spread / rest, key and string coercions, operators). `for-in` and
a `RegExp` method dispatched without a numbered call of its own
(`call_regexp_method`'s fast path) no longer vouch, so what they run never
collects; an intrinsic `then` reached from a method call is numbered as its
built-in call. Tests (`nbexec::gc_reentry_tests`, in GC-verification mode
under a pinned trigger of 64, many minor and full collections per call): a
scoped host function and a raw one running a script through `run_rooted`,
each as a getter, setter, proxy trap (get / set / has / deleteProperty /
ownKeys / getOwnPropertyDescriptor / getPrototypeOf / defineProperty /
apply / construct, a handler that is itself a proxy, a trap revoking its
proxy, a trap emptying the key list it returned), `valueOf` / `toString` /
`@@toPrimitive`, `Symbol.hasInstance`, an iterator's `next`, a `toJSON` /
replacer / callback, reached through member access, computed keys,
compound assignment, `in`, `delete`, `super`, spread, rest and nested
destructuring, `for-in` / `for-of`, template literals, operators,
`instanceof`, `Reflect` / `Object` / `Array` / `JSON` / `RegExp` built-ins,
`call` / `apply` / `bind`: 46 scenarios each, every result checked, no
swept object used, under `KATAAN_JIT=0|eager` and `KATAAN_GC_MINOR=0`.
**The rest of the audit's gaps (2026-12-10):** a bare global read's lazy
trigger collects: `LoadGlobal`'s host resolution (`vm_load_global`, the
interpreter's and the generic JIT tier's dispatch alike) lends the frame's
registers, and `read_global`, run at the global scope, is an audited
operation (it holds nothing but the global object across the accessor or
the global object's proxy trap it runs). A run's body ending is a safepoint
(`vm_run_end_safepoint`: its completion value and its own pending promise
jobs rooted, the rest as at a back-edge), so a straight-line prelude, run
rooted, collects once it returns — every deferred group install now
collects, the `AbortController` and `process` ones included. `for-in`
through proxy traps is audited: the walk roots each object of the chain
(a trap may unlink it) and each key a trap returned (a later trap may
empty the list), the strings it makes itself pinned; the per-key liveness
check (`for_in_key_live`, a bound native the loop's `in` reaches) is an
audited entry holding the same. A handler that is itself a proxy revoking
the outer proxy during the trap lookup was already handled as the spec
says for every trap (the target read before `GetMethod`; matches V8): the
scenario that suggested otherwise read the revoked receiver, its `get`
trap's third argument. Tests: `nbexec::gc_reentry_tests`, now 51 scenarios
(bare global reads of a lazy trigger, of an accessor in a loop and as a
callee, through a proxy on the global object's chain; `for-in` over a
proxy's descriptor and prototype traps, and over traps that delete keys
and swap the chain), and `a_rooted_straight_line_run_collects_at_its_end`.
**Created realms collect, and are freed (2026-12-10):** once any second
realm existed (`ShadowRealm`, `$262.createRealm`, a `node:vm` context),
`gc_world_is_simple` declined for good and no realm was ever freed, so a
program that called `vm.createContext` once never collected again and a
loop making contexts leaked without bound. Each created realm's out-of-heap
state (global scope, global object, global `this` / a context's proxy,
intrinsic slots, `%RegExp.prototype%`, `Intl` prototypes, owner object) is
now traced (`nbexec::gc`, "Realms"): a minor collection roots every realm;
a full one roots the realms in use (pinned, running, or named by a Rust
frame that will return to it) and finds the others live in the ephemeron
fixpoint through their keys — the owner object, the global object (a
context's sandbox), the global `this`, any function of the realm
(`fn_realm`) or environment over its global scope (`env_realm`). A dead
realm's slot is emptied and reused. What Rust frames swapping realms save
moved off the stack: `enter_realm`'s guards live on the interpreter
(`realm_guards`), and the hand-made swaps (`vm_run_script`, `evalScript`,
`ShadowRealm` evaluation / `importValue`, realm creation, agent broadcasts)
hold theirs (`HeldEnv`), so a collection inside them — a `vm.runInContext`
script is a rooted run — sees them. Two strong roots that pinned every
realm became weak: the `[[Prototype]]` override table (`native_protos`, now
expanded as an ephemeron by full collections) and the per-realm
`%Array.prototype.values%` list; and `node:vm` no longer keeps contexts and
Scripts in `WeakMap`s (the engine's `WeakMap` holds its keys strongly:
still open, see below) — a context's `microtaskMode` lives in its realm, a
Script's state in a private field. A loop making 2,000 contexts peaked at
1.17 GB RSS and now at 55 MB; 10,000 ran out of memory at ~5 GB and now
peak at 76 MB; a loop allocating garbage after one `createContext` peaked
at 3.5 GB and now at 0.3 GB (as without a context). **Modules collect outside
`Evaluate()`:** the module graph (every record's environment, import
aliases, namespaces, `import.meta`, evaluation error, synthetic value,
module source, top-level capability; the VM module environments) is
traced, and only an `Evaluate()` in progress, or a frame with a module's
import aliases swapped in, still declines — so an ESM program's event loop
(and a script after a dynamic `import()`) collects; a module body itself,
on `Evaluate()`'s stack, does not yet (its graph walk holds module state in
Rust frames: unaudited). Tests: `nbexec::gc_tests`
(`collection_goes_on_while_a_shadow_realm_lives`,
`unreachable_shadow_realms_are_freed`, the module ones) and
`host::gc_tests` (`collection_goes_on_after_vm_create_context`,
`a_loop_making_vm_contexts_stays_bounded`), also under
`KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256` and `KATAAN_JIT=0|eager`.
**Weak collections are weak, and module bodies collect (2026-12-10):**
`WeakMap` / `WeakSet` traced their keys and values strongly, so an
object-keyed cache never shrank and a `WeakMap` keyed by a sandbox or a
`ShadowRealm` kept its realm alive. A weak `Cell::Collection` now traces no
entry (`Trace::trace_weak` reports them to the markers without an ephemeron
hook: plain `gc::collect`, compaction's re-mark, the incremental marker);
the realm lists every weak collection (`realm::weak_coll`) and runs them
through the collection's ephemeron fixpoint (a value lives while its key
does, to a fixpoint, so chains across tables resolve and value-to-key
cycles die), then drops the dead keys' entries before the sweep. A minor
collection scans only the weak collections made since the last one and
the remembered old ones — of one only appended to, the appended entries —
every old key presumed alive; `KATAAN_GC_VERIFY` reports an old weak
collection outside the remembered set holding a young entry. `WeakRef`
holds its target in a one-entry weak box, kept until the job ends
(`AddToKeptObjects`; the collecting event loop clears the list before each
job); a `FinalizationRegistry`'s cells are a `Map` from a weak target box to
`[held value, token box]`, and a collection that empties a target box
queues the cleanup, which the event loop runs as a job of its own (before
it never ran). A loop filing 200k objects in a `WeakMap`, a `WeakSet` and a
registry runs ~196k of the cleanups by its end (none before) at 92 MB RSS
(163 MB before, every entry kept).
**Module bodies collect while `Evaluate()` runs:** the graph walk's frames
hold module keys only (the capability lives in its record, rooted with the
graph), so `gc_world_is_simple` no longer declines during an evaluation;
the outermost `evaluate_entry` runs `Evaluate()` under a root scope of the
event loop's level (`Interp::with_module_body_gc`), and so does the loop's
own job running an async module's continuation
(`AsyncModuleExecutionFulfilled` / `Rejected`): a body called while that
scope is the live one (`ModuleRegistry::body_gc`) is entered as a
collecting callback. An ESM graph whose two modules each churn 10M objects
around a top-level `await` peaks at 22 MB RSS (2.77 GB before). Tests:
`nbexec::gc_weak_tests` (entries dying with their keys, observed through
cleanups and the heap's size; chains and cycles across tables; an old table
keyed by young objects; a `ShadowRealm` key; `WeakRef` within and after a
job; unregistering; a module's top-level loop; a top-level-await graph)
and `host::gc_tests::a_weakmap_keyed_by_vm_sandboxes_does_not_keep_their_realms`,
also under `KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256`, `KATAAN_GC_MINOR=0`
and `KATAAN_JIT=0|eager`. (The two gaps this left — module bodies
evaluated from anywhere else, cleanups only from the collecting event
loop — are closed below, "Every module body collects".)
**Realm-aware fast paths (2026-12-10):** the
single-realm fast paths no longer switch off for good once a second realm
exists. They are keyed by the *running* realm instead: `Realm::running_realm`
/ `in_created_realm` follow every swap of the intrinsic slots
(`restore_intrinsics`; a realm being built counts as a created one), and the
fast paths that lean on main-realm-only state (the default `[[Prototype]]`s
unlinked cells report, recorded symbol keys, compiled code's memos —
compiled code's guard byte, `CallLayout::multi_realm`, now reads
`in_created_realm`) run whenever the main realm runs. What the running
realm cannot vouch for is the callee: a created realm's function reached
from main code. `Realm::created_fns`, a bitmap by heap slot of
`Interp::fn_realm`'s keys (rebuilt when a collection prunes that table),
answers "not a created realm's" in one load, so the method fast paths'
classification (`native_call::classify`, `array_hof::try_call`, the
iterator-helper and generator paths) and the native-id checks
(`realm_fast_for`) leave such a built-in to the general path, which enters
its realm; the same bitmap skips `enter_fn_realm`'s and
`tag_new_fn_realm`'s table lookups on main-realm calls. VM functions carry
a **home realm** (`TierSlot::home`, stamped when their table is
registered, in the realm their code runs in; eval code is now cached per
realm, and a dynamic function is compiled inside its realm), and compiled
code only fills a call site with, directly calls, or inlines a function of
its own home realm (`fill_call_site`, `call_compiled_with`, `call_hosted`,
`DirectCallee`, `inline_candidate_key`; generator and async resumptions
check the frame's function). Host calls may collect again while realms
exist (`host_roots` and the scoped-callback paths: `in_main_realm`). Building
a realm no longer leaves the main realm's `regexp_ctor` and captured
`Promise` intrinsics pointing at the child's (which had kept the lean
RegExp split / species and `Promise` combinator paths off), and a
generator object names its function (`FRAME_CALLEE`) only when it is a
created realm's (a main one resumes in the main realm).
Measured: see §5.1 "Realm-aware fast paths" (e.g. an allocation loop over
built-ins with one idle context, 62.9 G instructions before, 5.6 G now,
as without the context). **Dead realms:** a
created realm weighs `REALM_EXTERNAL_BYTES` (512 KB) on the external-memory
trigger, so making realms brings a full collection about (at least every
~64, or as many as live), and once several realms exist compiled loops poll
every 32 back-edges instead of 1,024 (`REALM_POLL_INTERVAL`): a loop making
3,000 `ShadowRealm`s peaked at 654 MB RSS (some 1,100 dead realms waiting)
and now at 52 MB, in 2.1 s instead of 4.6 s; 3,000 contexts 55 MB, 2.2 s
instead of 8.6 s. **Code inside a realm, calls across realms, making
realms (2026-12-10):** `Realm::created_fns` holds, per heap slot, the realm
number of a created realm's function (a byte; 255 for one numbered past
it, looked up in `Interp::fn_realm`), rebuilt whenever a collection prunes
`fn_realm`, so "is this the *running* realm's own function"
(`Realm::is_running_realm_fn`) is one load in any realm, and
GetFunctionRealm of a function cell too. Built-ins are classified by it
rather than by "no created realm's": the VM's call no longer enters the
host to switch realms for a callee of the running realm; compiled call
sequences test `Realm::jit_calls_off` (`CallLayout::calls_off`: only while
a realm is built), since a call site only ever holds a callee of its own
body's realm; so do the inline string calls, whose proof is made on the
running realm's `%String.prototype%`; the method fast paths
(`native_call`) run, in a created realm, its own built-ins' ops that lean
on no main-realm record (`FastOp::realm_neutral`: array, string, `Map` /
`Set`, `Object.keys` and kin, `Math`, the array higher-order built-ins —
what they make is made through the running realm's intrinsics); the
conversion calls (`String(x)`) and `instanceof`'s default-`@@hasInstance`
test and memo run in any realm. **Calls across realms** keep their
validations: the prototype epoch and the global binding epoch are
`object::SwitchEpoch`s whose low 20 bits name the running realm, so a
switch replaces that part only and a realm's value comes back when it runs
again with nothing changed meanwhile (a stamp made in one realm never
validates in another); only one interpreter per process switches so (the
first to; another switching too disables it), a realm entered with other
intrinsics or another global scope / `this` than it last ran with counts a
change, and every intrinsic-slot setter does. **Making a realm** no longer
walks its global object to tag its functions: the build takes the heap's
allocation mark (`Heap::for_each_live_since`, the audited segments'
bookkeeping) and tags every function cell allocated since, which also
tags the ones only a prototype reaches (`%TypedArray%` and its statics,
the `Error` stack accessors), whose errors are now their realm's, as in
Node. Measured: see §5.1 "Realm-aware fast paths". Test:
`host_vm::vm_realms_fast_paths`. **A created realm's default-prototype
records (2026-12-10):** each created realm numbered below 254 has its own
(`Realm::realm_defaults`: its `%Function.prototype%`, `%Array.prototype%`,
default `Map` / `Set` constructor and prototype, and `keep`, its global
object), the counterparts of the main realm's `vm_fn_default_proto`,
`root_array_proto` and `coll_default`. What it makes carries the realm's
*tag* (its number plus one) instead of an explicit `[[Prototype]]` link: an
array in its `proto_set` byte (`0` the first realm's default, `1` an
explicit link, a tag a created realm's default), a `Map`/`Set` in its
`default_proto` byte (`1` the main realm's), a closure (and a built-in) in
the per-slot realm table (`Realm::created_fns`), which `object_proto` reads
— so making one inserts no side-table entry. Compiled code compares an
array's or a collection's byte with the running realm's tag
(`Realm::jit_array_tag` / `jit_coll_tag`, read through the realm pointer:
`X64Assembler::p_cmp_realm_tag`; inline array allocation writes it) where
it compared with the main realm's constant, the array and collection
method guards test `Realm::jit_tagless` (no records: a realm being built,
or one numbered past the tags) instead of "a created realm runs", and the
proofs (`prove_array_push` / `pop` / `shift` / hof, `prove_coll`) are made
on the running realm's records: compiled code runs only in its home realm,
so a proof and the tag compared always describe the same realm. A live
tagged cell keeps its realm alive (every collection's marking adds an edge
from it to the realm's `keep`, `Realm::scan_edges`), so a realm's number —
its tag — is never reused while one lives (as in V8, where an object keeps
its native context). The per-slot table is now *the* record of a created
realm's functions below 255: `Interp::fn_realm` holds only the realms past
it, every collection clears the entries of the slots it frees (a full one
against its marks, a minor one through the slots noted since), and a full
collection's ephemeron step reads which realms have a function marked
(`gc::LiveSet::created_fns`). A context's built-ins now report its own
`%Function.prototype%` from any realm (they reported the running realm's).
(The array-iteration and spread memos, the RegExp, Promise and generator
records followed: "A created realm's own fast-path records" below, and
compiled code's inline closure allocation: "A closure's realm in its
cell".) Test:
`host_vm::vm_realm_default_protos`. **Calls across realms (2026-12-10):** a
compiled call of another realm's compiled function no longer takes the
general call (`call_with`): `call_compiled_with` finds its body in the
host's newest table when the caller's is older, and
`call_compiled_across` enters the callee's realm around the direct call
(declining before entering when the body is not compiled;
`KATAAN_JIT_XREALM=0` turns it off); entering and leaving got cheaper too
(the intrinsics' epoch record compares the snapshot itself instead of
building words, a guard pops instead of draining, the array-default
refresh runs once). Measured: see §5.1. **Contexts copied from a
template (2026-12-10):** every created realm (`vm.createContext`,
`ShadowRealm`, `$262.createRealm`, a cooperative agent) is a copy of a
pristine realm the interpreter builds on its first one
(`nbexec::realm_template`), not a fresh run of `install_globals`; see
§5.1. **A created realm's own fast-path records (2026-12-11):** what
ran only while the main realm did now runs in a created realm on that
realm's own records. *Closures* owe their `prototype` there too
(`Realm::defer_vm_fn_prototype`; `RealmDefaults::object_proto` names the
realm's `%Object.prototype%`, which the owed object gets whichever realm
runs when it is made), are noted in the per-slot table once and without a
host round trip, and the interpreter's `BindThis` binds a sloppy call's
`undefined` to the running realm's global `this` value without the host.
*RegExps and promises:* each created realm records its
`%RegExp.prototype%` and `%Promise.prototype%`
(`RealmDefaults::regexp_proto` / `promise_proto`); its RegExp is noted in
the per-slot table (a `Cell::RegExp` has no byte to spare; `GetFunctionRealm`
skips RegExps), its promise carries `PromiseState::realm_tag`, so neither
inserts a side-table link and a live one keeps its realm alive; the VM
makes its regex literals, the host's RegExp protocol proof
(`regexp_pristine`) and the VM's mirror of it serve the running realm (the
mirror names the realm it was proved in), `%RegExp%` and the `Promise`
intrinsics are recorded per realm (`CreatedRealm::regexp_ctor`,
`promise_intrinsics`), and the string RegExp ops, `Promise.resolve`,
`await` of a settled promise and the batch resumptions run there.
*Generators:* the lazily built `%GeneratorPrototype%` (and async
generator / `%AsyncIteratorPrototype%`) methods are noted as the realm's
that built them (`Interp::note_lazy_builtin`): they were the main
realm's, so a context's every `next()` entered the main realm and back,
threw the main realm's `TypeError`, and reported the main realm's
`%Function.prototype%` (Node: the context's); the direct resumptions run
for a generator and a `next` of the running realm. *Array iteration and
spreads:* the open published to compiled code (`Realm::array_iter_jit`)
describes the running realm's arrays — each realm keeps its own across
switches (`array_iter_jits`) — and compiled code compares an array's
record byte with the running realm's tag (`p_cmp_realm_tag`, a read of
`Realm::jit_array_tag`) at `for-of`, spread-call and destructuring sites
where it compared with the main realm's constant (the only codegen
change, x86-64; the aarch64 backend leaves these ops to helpers). Measured
and still open: §5.1. Test: `host_vm::vm_realm_records`. (A user CommonJS
module `require`d
from a function is no nested run — its wrapper is an ordinary VM call — and
already collected: a module allocating 4M objects required from an async
function peaks at ~19 MB RSS, as when run directly.)
**Every module body collects; cleanups reach every loop (2026-12-10):**
a module graph evaluated from inside a host operation now collects as the
outermost `evaluate_entry` does. `Interp::with_entered_module_body_gc`
wraps such an `Evaluate()`: when the host call it runs in is in an active
root-scope position (`realm::host_roots`: the first host call since a
vouched crossing from a fully published VM frame, or one the collecting
loop's job relayed to; numbered on the spot when it was dispatched without
a number and nothing was numbered since), it opens a root scope over what
the caller holds and makes it the module bodies' (`ModuleRegistry::body_gc`).
A dynamic `import()` lends its frame's registers (`Op::DynImport` crosses
with `with_host_regs`; the host entry vouches and numbers itself), so a
script's `import()` evaluating the graph in place collects; one from a
module body, deferred to a job, collects from the loop's scope
(`N_DYNAMIC_IMPORT_JOB` runs under it); `ShadowRealm.prototype.importValue`
collects with its promise rooted and its realm swap held (`HeldEnv`); a
deferred namespace's first access collects inside the audited segment of
the member access, the namespace held for the segment, as a getter would.
A program that made a second realm first collects too (the realm-aware
paths). A module body is entered as a VM callback directly
(`vm_call_proto`), in the running realm: a graph loaded into a
`ShadowRealm` now runs *in* it (its body function is the realm's), where
it used to run with the main realm's intrinsics (`Object.getPrototypeOf([])
=== Array.prototype` was `false` inside an imported module). Measured
(peak RSS, a module churning 10M objects at its top level): a script's
`import()` 1.46 GB → 21 MB, a top-level `await import()` 1.47 GB → 25 MB,
`importValue` 2.93 GB → 32 MB, a deferred namespace 1.47 GB → 25 MB,
`import()` after `vm.createContext` 1.47 GB → 26 MB.
**Finalization cleanups:** the spec leaves *when* a cleanup runs to the
host (`HostEnqueueFinalizationRegistryCleanupJob`: a job of its own, never
inside running JS); V8 posts it as a task to the embedder's platform, so
d8 and Node run it from their loops, and `cleanupSome` was dropped from the
proposal (V8 had it behind a flag; Kataan does not implement it). So a long
synchronous program sees none until it returns, by design. The engine's own
loop (`run`'s end, `Interp::run_jobs`) ran them; the host runtime's loop
(`host::timers`) never did, and never collected either: a timer, an
immediate, a `nextTick` and the promise jobs after them ran as nested,
non-collecting calls, so the CLI held everything a callback made until the
process ended (a timer churning 6M objects peaked at 427 MB; an async
function resumed from a timer, 427 MB). Now the host loop's callbacks are
jobs of a collecting loop (`Interp::call_job`: the last job over, a
collection first when due, a VM callback collecting inside; its
checkpoint drains the promise jobs as the collecting loop does,
`drain_microtasks_job`), and after each checkpoint the loop runs the owed
cleanups as tasks of their own (`Interp::run_finalization_cleanup`): those
two programs peak at 20 and 21 MB, and 100k registered objects dropped in
a timer get their 100k cleanups (0 before). The embedding API, for a
program with no loop of its own: `Interp::run_jobs` runs every queue to
quiescence (promise jobs, engine timers, cleanups — collecting when called
from the top level), `has_pending_jobs` / `finalization_cleanups_pending`
say whether to; an embedder with its own loop calls its callbacks with
`call_job` and takes cleanups one at a time with `run_finalization_cleanup`.
**Snapshots:** a `FinalizationRegistry` survives a heap snapshot: its cells
were always heap objects the snapshot carries, but the realm's list of
target boxes (`WeakState::fin_boxes`) is not, so after a restore no target
ever queued a cleanup; the restore now relists each registry's boxes
(`Realm::relist_finalization_cells`), queueing at once a cleanup whose
target had already died before the capture. Cleanups the source had owed
but not run when it captured stay the source's (they are jobs, which a
snapshot leaves out). Tests: `nbexec::gc_weak_tests` (a script's `import()`,
a module's `await import()`, `importValue` and the realm its body runs in,
a deferred namespace, a second realm alive; a registry across a snapshot;
an embedder driving `call_job` / `run_jobs`) and `host::gc_tests`
(`a_dynamic_import_after_vm_create_context_collects`,
`host_loop_callbacks_collect_and_run_cleanups`), also under
`KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256` and `KATAAN_JIT=0|eager`.
**I/O callbacks collect (2026-12-10):** an event source's handler (a
socket's, a file's, a lookup's, a child's, a zlib write's) was a Rust
closure calling its JS callback itself, a nested non-collecting call (a
callback churning 6M objects peaked at 460 MB). The dispatch layer now
makes that call: a handler opened with `timers::open_source_job_as` (and
every `spawn_blocking*` completion) returns the callback and its
arguments as a `JobCall`, and the loop calls it with `Interp::call_job`
after the handler has returned — so nothing of the handler's frame is
live across the call, and the callee and arguments are rooted (the
collection `call_job` makes first now keeps them too: an embedder's
fresh argument used to be unrooted there). The audit of what crosses the
call is the type's, not each site's: what a handler keeps between events
was already persistent handles. Converted: `fs`'s asynchronous jobs and
`watchFile`, `net` connections, servers and `dns.lookup`, `dns`'s
queries, `child_process` events and its IPC pipe, `zlib`'s asynchronous
writes. Measured (peak RSS, a callback churning 6M objects): `fs.readFile`
460 → 30 MB, zlib 460 → 29 MB, `dns.lookup` 461 → 30 MB, a child's
`'exit'` 459 → 28 MB, a socket's `'data'` 460 → 29 MB (`fs.promises`
was already bounded, 29 MB: its continuation is a promise job). Tests:
`host::gc_tests` (`an_fs_read_file_callback_collects` and its siblings).
Since converted the same way (2026-12-11): `fs.watch` and signals (one
call carrying the event's listener batch, which the JS side emits in
order), a TLS `'handshakestart'` (its held reply flushed by the call's
`JobCall::then`, after the handlers and only if the socket survives),
`worker_threads` parent events, `MessagePort` / `BroadcastChannel`,
`dgram` and `cluster` (`host::gc_tests`: peak live objects ~75k with a
callback making 2M, 2–6M before). Still nested: the `Wake::Io`
completions of `fetch` / `crypto` (they settle promises, whose jobs do
collect) and the structured-clone hooks run while a message is
deserialized.
**A method call through a deferred namespace evaluates the module:**
`import defer * as ns …; ns.get()` called the hoisted function the
namespace was built with, the module never run (its bindings in their
TDZ): the VM's method lookup (`vm_method_of`) read a host-exotic
object's slot directly. A module namespace's method is now its `[[Get]]`
then the call (the deferred evaluation collecting, as a read's does),
which also makes `ns.f()` see a reassigned `export let f` / function.
**A suspended frame keeps no dead register (2026-12-10):**
`async function f() { fr.register({}, 'x'); await …; }` sees its cleanup
before `f` returns (it never did: the object sat in the argument temporary
of the `register` call, and a suspended frame saved its whole register
file), a generator suspended after `use(makeBig())` no longer holds the
array, and a long-lived async loop holds one iteration's live values only.
The ROADMAP's earlier sketch — an `Await` / `Yield` carrying the
allocator's register watermark — does not work: the compiler hands out a
fresh register per temporary and almost never releases one, so every dead
temporary sits below any watermark. Instead each suspension op (`Await`,
`Yield`, `YieldResume`, `YieldDelegate`) carries `nbvm::DeadRegs`, ranges
computed once per body by `nbvm::suspend_live`: a backward liveness
(uses: every register an op names, through the verifier's own
enumeration, but the destination of the ops that surely write it; the
live-in of every handler's catch entry live at every op and never killed,
so no handler stack shape is needed; a resumption writing the landed value
and a captured kind) gives what no resumption reads before writing, and a
forward pass keeps the set to what may hold a heap reference written since
entry or the last suspension (a constant, a boolean or a `typeof` name
holds none; straight-line code clears a temporary once, a loop the
temporaries of one iteration). The `this` register is kept (an async stack
trace reads it). The sets are worked out the first time a body suspends,
for all its suspension ops at once, each keeping its own in a cell (the
compiler only records the register count and inputs: compiling 3000
large async functions costs what it did, where working them out eagerly
added ~25%); a compiled body asks for them before it copies the bytecode
(`suspend_live::ensure`). The interpreter's arm, `jit_helper_suspend`
(both backends) and the x86-64 body's in-line suspension (up to 64
stores, else the helper) clear them after taking the yielded or awaited
value; artifacts are unchanged (an op loaded from one is annotated
again). Bodies past 2^25 `ops × registers` bits clear nothing;
`KATAAN_SUSPEND_CLEAR=0` turns it off. Cost (min of 7-9 runs, loaded
machine): compiled tiers within 1-2 ms of before on 1M awaits (19 → 20
ms, a loop with temporaries 26 → 27 ms), 3M generator `next()` (84 →
86 ms), 3M `for-of` yields (128 → 130), 300k async-generator yields
(67 → 67), and the `bench/js` set unchanged; in the interpreter
(`KATAAN_JIT=0`) a suspension runs ~80 more instructions (callgrind:
+3% on a loop of plain yields), while its wall-clock times on the same
generator loops moved 5-20% with the clearing turned off as well (the
dispatch loop's code layout, not the work). Checked by
`tests/suspend_registers.rs` (fixtures recorded from Node: collection
while suspended, and expressions spanning `await` / `yield` — operands,
call arguments, destructuring, templates, class bodies, `try` /
`finally`, `for await`, async generators, `return()` / `throw()` — in
every tier, plain and under `KATAAN_GC_VERIFY=panic
KATAAN_GC_THRESHOLD=256`), and by test262 in the default and eager tiers
with `KATAAN_SUSPEND_POISON=1`, which clears to the TDZ sentinel so a
wrongly cleared register shows (53374 pass, as without). **Second pass
(2026-12-10):** `GeneratorStart` carries a set too (a default
parameter's or a destructured parameter's temporaries, a parameter the body
never reads; the creation fast path `gen_fast::create` clears it as the
arm does). A compiled body's copy of a generator or async body also clears
the sub-window its inlined calls run in (`suspend_live::widen`): no async or
generator callee is inlined, so every suspension of the copy is the
function's own, outside any inlined activation, and an inlined activation
writes each of its registers before reading it — the whole sub-window is
dead at every suspension; of it, the registers some op of the copy may
write a heap reference to (flow-insensitively) join every set. It mattered
for sync generators resumed natively, whose register file stays at the
compiled body's size between resumptions (`gen_fast::keep_regs`) and kept
the last inlined call's values alive; an async function's window is
discarded with its activation. A set is now stored as its registers in
short runs (a store each) and its runs of 16 or more (a fill each), with
the value it clears to (`suspend_live::Clears`): a fill costs ~30
instructions to set up and most sets are a few scattered registers; a set
is worked out only from the body that holds its op. Interpreter cost,
callgrind on 300k generator yields (11 registers cleared each) plus 100k
awaits (7 each), `KATAAN_JIT=0`: 1,555M instructions at a11d3570 (before
any clearing), 1,629M after 285fb01d (+4.7%), 1,594M now (+2.5%: ~87
instructions a suspension in `Clears::clear`, ~10 in the arms). The
earlier "+3%, ~80 instructions" was measured against a base older than
a11d3570: the dispatch block's extra instruction per op (a spill of the op
index) came with the module-namespace method path (7df96068), not the
clearing — it is in a11d3570 too. Moving the clearing out of the dispatch
function (a wrapper clearing on a `Yield` exit) cost more (1,632M: the
wrapper is inlined into every caller) and left the dispatch block as it
was. Wall clock (min of 11): 67.2 ms at a11d3570, 72.6 after 285fb01d,
71.0 now and 72.2 now with the clearing off — the remaining gap is the
interpreter's code layout, which moves `bench/js/fib.js` (no suspension at
all) by ±9% between the same binaries (213.5 / 194.8 / 209.7 ms).
**Per-call frame copies keep dead arguments (not changed, and why):**
`vm_args_buf` is the legacy `f.arguments` record: for a sloppy ordinary
function any code holding `f` may read it during the whole activation, so
it cannot be dropped early; for any other function it is unobservable, but
it is not what keeps the arguments alive — the same values are published
as the activation's inputs (`frame_shadow` for a nested activation,
`top_frame_roots` for the outermost) and usually sit in the caller's
argument registers, which the caller's published copy holds for the call.
Leaving a dead register out of a published copy is unsound on its own: the
caller's real file keeps the handle, which the next publish copies again
and the outermost frame's safepoint roots directly, so the collector would
mark a freed cell (`KATAAN_GC_VERIFY=panic` stops on that). Doing it
soundly is this clearing at every call site — a set per call op and stores
into the caller's file before the call — and in the compiled tier too,
whose callers' windows on the register stack are rooted whole (no
`frame_shadow`). Measured parts: a clear costs ~22 + ~6.5 instructions a
register (above); a JS-to-JS call costs ~1,100 instructions in the
interpreter (`call_with`; fib.js 2,890 per activation) but a whole fib
activation ~127 in the compiled tier: ~+1-2% interpreted, ~+20-35% on
compiled call-heavy code (fib.js, method_calls.js), for retention that ends
when the call returns. Not done.
**The GC stress run is fast again:** `cargo test --release --lib gc` under
`KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256` took 868 s with
`KATAAN_JIT=0` (the interpreter polls every back-edge, so a churn collects
every 256 allocations; the compiled tiers poll less), dominated by
`host_persisted_values_survive_collections` (723 s alone) and
`unreachable_shadow_realms_are_freed`. The verification keeps every swept
object, and its record of them was a set ordered by handle that every heap
access searched, as did each minor collection's whole-heap invariant walk
for every old slot — a search over millions of entries per access. It is
now one indexed load (`heap::FreedSet`, the generation recorded per slot),
and the walk passes over runs of 64 recorded slots at once: the same
checks, 723 s → 94 s for that test with the per-slot record alone, and the whole run 125 s (`KATAAN_JIT=0`),
48 s (`eager`), 53 s (default), 97 tests.
**Byte-level
access has landed** (`src/nbexec/host_bytes.rs`, 2026-12-06):
`Ctx::new_array_buffer` / `new_uint8_array` take `impl Into<Vec<u8>>` — a `Vec`
*becomes* the buffer's store (no copy), a slice is copied once;
`Ctx::with_bytes` / `with_bytes_mut` lend the bytes a `BufferSource` exposes
(the whole `ArrayBuffer` / `SharedArrayBuffer`, or a typed array's /
`DataView`'s `[byteOffset, +byteLength)` window, read from the internal slots so
patched getters do not matter) to a closure, so the slice can neither outlive it
nor span a safepoint (the closure cannot re-enter the engine); detached buffers
and out-of-bounds views lend nothing, length-tracking views their current
extent, and immutable buffers refuse `with_bytes_mut`; plus `copy_bytes`,
`byte_length`, `buffer_kind`, mirrored on `HostScope`. The C ABI mirrors it:
`kt_new_arraybuffer` / `kt_new_uint8array` (copying), `kt_get_buffer_info`
(pointer + length + kind + writability, valid until the next `kt_*` call) and
`kt_copy_buffer_data` (in/out length convention), exercised by
`tests/ffi_smoke.c`. The host runtime moves all its bytes this way (the base64
bridge is gone). **Remaining for
§4.0:** a zero-copy *external* `ArrayBuffer` from C (`Interp::
array_buffer_from_external` exists in Rust; its free hook takes no hint, so
`kt_finalize` cannot ride on it yet); `nbvm` host-native fault-through (only reachable once the VM is the
primary path); the C ABI's callbacks hold only persistent slots and could run
scoped the same way (their `kt_call`/`kt_construct` through the scoped call
path) but still run uncollectable; `new` of a scoped host constructor does not
collect inside (its call is numbered second after the crossing); and
migrating a sentinel builtin onto the registry. GC no longer blocks that, but
it is not free: a registry builtin would be a `Cell::HostFn` in every realm
`install_globals` builds, held outside the heap (snapshots drop the closures),
and called through the interpreter's slower host-call path from the VM. It
waits for a builtin whose spec surface (`name`/`length`/`toString`/realm
checks) the host-function cell already matches.

### 4.1 Event loop & scheduling — **landed** (real time, I/O on threads)

A complete in-house loop (readiness-based I/O or std threads): `setTimeout`/
`setInterval`/`setImmediate` + `clear*`, `queueMicrotask`, `process.nextTick`,
the microtask/macrotask checkpoint integrated with the Promise job queue,
`AbortController`/`AbortSignal`, unref/ref semantics, and a clean exit when the
loop drains.

**Status (2026-12-06).** `src/host/timers.rs` runs Node's phases on a
monotonic clock: **timers** due by the cached loop time (cached as libuv
caches it, so timer starts count from the loop's time), **poll** (wait for
an event — no longer than the next timer, not at all with immediates
pending — then run what arrived), **check** (the immediates queued before
the phase). After every callback the nextTick queue, then microtasks, run to
a joint fixpoint; after a CommonJS main module its nextTicks run before its
promise reactions, and in an ES module (a promise job) the reverse, as in
Node. The loop ends when no *ref'd* timer, immediate, source or pending
operation is left; `process` gets `beforeExit` (which may schedule more
work). On the Node path timers return `Timeout` / `Immediate` objects
(`ref`/`unref`/`hasRef`/`refresh`/`close`, the id as primitive value),
`util.promisify(setTimeout)` and `timers/promises` (`ref: false`) work.

Off-thread work completes into the loop through a small, stable interface
(`timers::open_source` → a `Send` `LoopSender` any thread feeds, handler on
the loop thread, `close_source` / `set_source_ref`; `spawn_blocking` on a
4-thread I/O pool; and `host::pending` completions, which `fetch` uses).
Verified by `tests/host_timers.rs` and by ordering fixtures recorded from
Node 22 (`testdata/node/loop/order.cjs`, `order.mjs`; only orders Node
makes deterministic). `hostrun` and embedders get the same loop.

### 4.2 Module system & package resolution (with §3.1)

ESM (static + dynamic `import`, `import.meta`, top-level await) **and** CommonJS
interop (`require`, `module.exports`, the wrapper, cycle handling); Node-style
resolution (`node_modules`, `package.json` `exports`/`imports`/`type`, conditional
exports, `.mjs`/`.cjs`), the `node:` builtin prefix, JSON/`.wasm` imports, import
maps. This is the gateway to running **real npm packages** — the practical bar for
Node/Bun parity.

**Status (2026-12-06): CommonJS + Node resolution + ESM↔CJS interop landed**
(`src/host/{cjs,resolve,cjs_lexer}.rs`; fixtures in `testdata/node/`, driven
through `kataan run` by `tests/host_cjs.rs`).

- **CommonJS**: `require`, `module`, `exports`, `__filename`, `__dirname`
  (`Function`-compiled wrapper, `this === module.exports`, top-level `return`,
  hashbang), `require.cache` (deletable → reload), `require.resolve` /
  `.paths`, `require.main`, `module.children`/`paths`, cycles see partial
  exports, a throwing module is evicted, `.json` require. The loader is a JS
  prelude over leaf host primitives, because a host function may not re-enter
  itself and `require` nests.
- **Resolution** (shared by `require` and `import`): relative/absolute/`file:`
  paths with `.js`/`.json`/`.node` + directory `main`/`index` probing,
  `node_modules` walk-up, scoped packages, self-reference, `exports` (string /
  subpath map / nested conditions `require`|`import`, `node`, `default`, `*`
  patterns, `null` exclusions → `ERR_PACKAGE_PATH_NOT_EXPORTED`), `imports`
  (`#x`, patterns, package targets), format by `.mjs`/`.cjs`/`.json`, the
  package `type`, else syntax detection.
- **`node:` builtins**: `path`, `os`, `util`, `querystring`, `process`,
  `buffer`, `url` (+ `fileURLToPath`/`pathToFileURL`), `timers`
  (+ `timers/promises`), `module` (`createRequire`, `builtinModules`,
  `isBuiltin`), and the §4.5 I/O modules (`fs`, `fs/promises`, `events`,
  `stream`, `stream/promises`, `string_decoder`, `assert`, `assert/strict`,
  `child_process`) — `node:x` and bare `x`, from both `require` and `import`
  (default + named exports). Other core modules (`http`, `net`, `crypto`, …)
  fail as `MODULE_NOT_FOUND`.
- **`import.meta`** (Node-resolved graphs): `url`, `filename`, `dirname`,
  `resolve(spec)` (→ `file:` URL or `node:x`; a missing relative file still
  resolves to its URL, a missing package throws `ERR_MODULE_NOT_FOUND`),
  through the `ModuleHost::import_meta_paths` / `resolve_url` hooks.
- **Per-module `import()` referrer**: each CommonJS wrapper is compiled with
  `Ctx::compile_function_with_referrer`, so a relative `import()` in a nested
  CommonJS module resolves against that module's file (even when called
  later, from a callback).
- **Positions**: a syntax error in a CommonJS file reports
  `file:line:col` of the file's own text (the wrapper sits on line 1, so
  positions are not shifted).
- **ESM → CJS**: `import x from "./lib.cjs"` gives `default` = `module.exports`
  plus best-effort named exports from a static scan (`exports.a =`,
  `module.exports = { … }`, `defineProperty`, `require` re-exports incl.
  `...require()` and `__exportStar`) — one shared instance with `require`.
- **CJS → ESM: `require()` of an ES module throws `ERR_REQUIRE_ESM`** (the
  pre-22 Node behaviour; use `import()`, which works from CommonJS). Chosen
  deliberately: synchronous require(esm) needs the module loader re-entered
  from a host call.
- **`kataan run`/`hostrun` routing**: `.cjs`, a `"type": "commonjs"` package,
  or a file using `require`/`module`/`exports`/`__filename`/`__dirname` →
  CommonJS main; `.mjs`, `"type": "module"`, or module syntax → Node-resolved
  ESM graph; both with the full host runtime + event loop. Any other file stays
  a plain script (global scope, printed completion) — with the same full host
  runtime, event loop and streaming stdio since 2026-12-06 (`src/host/lazy.rs`
  defers the costly parts, so a plain script starts as fast as before).
- **Leniencies beyond Node**: ESM imports may omit the extension / name a
  directory, and may import `.json` without `with { type: "json" }`.
- **Left**: synchronous `require(esm)`; `.wasm` imports; import maps;
  `NODE_PATH`/global folders; `require.extensions`/`Module._load` hooks;
  source maps beyond stack traces (`--enable-source-maps` maps stack frames
  since 2026-12-07: §4.6).

### 4.3 Web platform globals — **largely landed**

`console` (full formatting), `TextEncoder`/`TextDecoder`, `atob`/`btoa`,
`URL`/`URLSearchParams`, `structuredClone`, `performance.now`/marks/measures,
`queueMicrotask`, WHATWG **streams** (Readable/Writable/Transform), `Blob`/`File`/
`FormData`, `EventTarget`/`Event`, `MessageChannel`/`MessagePort`, `WebSocket`,
`btoa` + base64 helpers, timers as globals.

**`console` / `util.inspect` — Node-exact (2026-12-07).** `console.log`
and friends print through `util.formatWithOptions`, and `util.inspect` /
`util.format` / `util.formatWithOptions` / `util.stripVTControlCharacters`
are one original JS prelude (`src/host/js/inspect.js`, glue in
`src/host/inspect.rs`) evaluated on first use — the first `console.log` of
anything but strings / numbers / booleans / `null` / `undefined` (those keep
a native fast path: a 100k-line `console.log` loop costs what it did) or the
first read of `util.inspect`. It reproduces Node 22's layout rules:
`breakLength` 80, `compact: 3` (objects stay on one line when they hold at
most three nested levels and fit), short array items grouped into aligned
columns (numbers right-aligned, up to 16 per row by the √(2.5·n) square
heuristic), `depth` 2 → `[Object]` / `[Array]` / `[ClassName]`,
`maxArrayLength` 100 → `... N more items`, `maxStringLength`, long strings
split on newlines with `+`, quotes chosen by content, escapes, `-0`;
`Map(n) {}` / `Set(n) {}` / `WeakMap { <items unknown> }` / `[Map Entries]`
/ `[Set Iterator]`, `Promise { <pending> | value | <rejected> v }`, boxed
primitives (`[Number: 3]`, `[String: 'x']`), `Date` (ISO) / `RegExp`,
class instances (`Foo {}`, `Foo [Tag] {}`, `[Object: null prototype]`,
`Object <Complex prototype>`), functions and classes (`[class A extends
B]`, `[AsyncFunction: f]`, `[Function (anonymous)]`), getters
(`[Getter]` / `[Getter/Setter]`, `getters` option), symbol keys, hidden
keys with `showHidden`, `<ref *1>` / `[Circular *1]`, errors (the stack
with Node's name / class fix-ups, own extra keys, `[cause]` and
`[errors]`, frames shared with the cause folded into `... N lines matching
cause stack trace ...`, `[Error: msg]` without frames), typed arrays,
`ArrayBuffer { [Uint8Contents]: <01 02>, byteLength: 2 }`, `DataView`,
`<Buffer 68 69>`, `util.inspect.custom` (depth / options / inspect
arguments), `colors` (with `inspect.colors` / `inspect.styles`), `sorted`,
`numericSeparator`, `defaultOptions`, and Node's own inspectors for `URL`,
`URLSearchParams`, `AbortController` / `AbortSignal`, `Blob` / `File` and
`Headers`. `util.format` has `%s %d %i %f %j %o %O %c %%` with Node's
argument rules (`%s` inspects objects whose `toString` is built in). Native
probes (`src/nbexec/inspect_probe.rs`) read internal slots — an object's
builtin kind, a proxy's target, a promise's state, a wrapper's primitive, a
live Map / Set iterator's remaining items — and back `util.types.*` too.
`console.dir` (options, no custom inspectors), `console.table` (Node's
box-drawn tables for arrays, objects, Maps and Sets, `properties` filter),
`console.group` (every line indented), `console.assert` and colors on a
terminal (`NO_COLOR` / `NODE_DISABLE_COLORS` / `FORCE_COLOR` / `TERM=dumb`)
follow Node. **Verified** by `tests/host_inspect.rs`: 17 fixtures in
`testdata/node/inspect/` (~1000 cases, ~3900 output lines) recorded from Node 22 and
matched byte for byte. **Left**: `showProxy` prints `Proxy [ target,
handler ]` but not the hidden internals Node lists for `showHidden` on
prototypes (`protoProps`); WeakMap / WeakSet entries are never listed (Node
shows them with `showHidden`); `getStringWidth` approximates East Asian
widths with ranges (no ICU table); `Headers` print lower-cased and sorted (undici keeps the first spelling and insertion order); WeakMaps,
iterators, RegExps, `ArrayBuffer` / `DataView`, a custom `stylize` or
`sorted` comparator, an object whose getter the `getters` option calls,
and under `showHidden` functions, errors, typed arrays and class
instances (Node adds `protoProps`) still go through the JS formatter
(calling back into the native one for their children). With
`showHidden`, Node 22 lists a non-strict function's `[arguments]` /
`[caller]` and an async function's `[Symbol(Symbol.toStringTag)]`, which
the JS formatter does not.
**Performance (2026-12-07):** plain objects (intrinsic `Object.prototype`,
own properties exactly their layout's enumerable data keys), arrays with
no hole or named property, and primitives are formatted natively
(`src/host/inspect_fast.rs`, `nat.fast`, called from `formatValue` with
the same layout rules, giving up before any output for anything else), and
`inspect` no longer builds an `arguments` object. `util.inspect({ a: 1, b:
'x', c: [1, 2] })`: 8.0 µs → 1.2 µs (Node 22: 1.1 µs); `console.log` of it
to a pipe: 8.4 µs → 1.5 µs (Node: 1.8 µs); a 200-record array at depth 4:
3.2 ms → 0.1 ms (Node: 0.38 ms). `testdata/node/inspect/native.js` (400
generated values under 19 option sets, plus the cases the native path must
leave alone) is matched byte for byte against Node.
**Part 2 (2026-12-07):** the native path also takes class instances
(`Point { x: 1 }`, `Foo [Tag] {}`), null-prototype objects, Maps and Sets,
typed arrays, `Buffer`s (`<Buffer 01 02>`), Dates, `Number` / `String` /
`Boolean` / `BigInt` wrappers, symbol keys, accessors (`[Getter]`,
`[Setter]`, `[Getter/Setter]`), arrays with holes (`<1 empty item>`) and
cycles inside the value (`<ref *1>` / `[Circular *1]`). It walks each
prototype chain for what the JS formatter reads — `getConstructorName`
with its `instanceof` check, `Symbol.toStringTag`, the custom inspector,
`Symbol.iterator`, `Error.prototype`, Node's web-class inspectors — and
gives up (before printing anything) on any step that could run code: a
proxy, an accessor `constructor` / `name` / tag, a custom
`Symbol.hasInstance`, the `getters` option. `util.inspect` per call
(µs, before → after, Node 22 in brackets): Map of 2 4.8 → 1.6 [1.2], Set
of 3 4.6 → 1.5 [1.0], class instance 5.4 → 1.5 [1.4], null-prototype
3.8 → 1.2 [1.7], `Buffer` of 4 5.0 → 1.8 [1.4], `Uint8Array` 6.1 → 1.7
[1.2], Date 3.4 → 1.5 [1.2], `[Number: 3]` 3.6 → 1.5 [0.4], symbol key
4.9 → 1.6 [1.9], getter 5.8 → 1.8 [2.5], holes 5.8 → 1.1 [1.5], cycle
5.3 → 1.2 [1.3], a nested object of class instances, a Map and arrays
22.7 → 3.2 [6.3]; plain `{ a, b, c: [..] }` 1.1 → 1.2 [1.9].
`testdata/node/inspect/native_kinds.js` (400 generated values of these
kinds under 24 option sets — depth, compact, breakLength, sorted,
showHidden, colors, maxArrayLength, maxStringLength, getters,
customInspect — plus hand-picked layouts and the values the native path
must leave alone) matches Node byte for byte, as did 40 000 more
generated cases (10 seeds) compared against Node 22.13 directly.
**Part 3 (2026-12-08):** the native path also takes functions
(`[Function: f]`, `[AsyncGeneratorFunction: g]`, bound ones, `[class A
extends B]` with Node's class-source test, `[Function: f] Object` over
another prototype, own enumerable properties), promises (`Promise {
<pending> }`, `<rejected>`), proxies (the innermost target, `Proxy [
target, handler ]` under `showProxy`, `<Revoked Proxy>`), symbols as
values, and every option but a custom `stylize` / `sorted` comparator:
`colors` (the palette `js/inspect.js` resolves from `inspect.styles` /
`inspect.colors`, rebuilt only when they change; widths measured without
the escapes; a raw name holding an escape character is left to the JS
formatter), `sorted: true`, `compact: true` (Node's one-line-or-broken
layout, the 3-space property indent and the break after a long value's
key), `numericSeparator` (Node's `addNumericSeparator` quirks included),
`showHidden` (plain and null-prototype objects, arrays with `[length]`,
Maps, Sets, promises, dates, wrappers), `getters` (`'get'` / `'set'`
modes; a getter it calls leaves that object to the JS formatter), and
`breakLength` / `maxStringLength`. Error frames under `colors` follow
Node 22 (its own frames — `node:` ids of builtin modules — dimmed, each
package after `node_modules` in the `module` style), in both formatters;
the JS formatter's class test and function-before-`Object` order now
match Node's too. `util.inspect` per call (µs, before → after [Node
22]): 200 records of mixed values (class instances, functions, a
promise, a proxy, a Map, bigints, dates) at depth 4 5020 → 612 [671],
with `colors` 7966 → 921 [1210], `sorted` 6495 → 638 [736], `compact:
true` 6232 → 607 [603], `numericSeparator` 6804 → 631 [671], `showProxy`
5062 → 628 [732]; one such record 45 → 7.2 [5.5], colored 70 → 11.9
[8.3]; a function 3.6 → 1.7 [0.22], a class 4.4 → 1.8 [0.26], a promise
4.5 → 1.6 [0.45], a proxy 4.1 → 1.2 [0.37], `{ a, b, c }` with
`showHidden` 10.4 → 2.9 [1.4]. (A single small value still pays ~1.5 µs
of option and prototype reads per call.) `testdata/node/inspect/
native_more.js` (600 generated values under 27 option sets plus
hand-picked layouts) matches Node byte for byte, as did 40 000 more
generated cases (20 seeds) but one, a `showHidden` async function (above).

**Structured clone and message passing — landed (2026-12-06).**
`src/nbexec/structured_clone.rs` is HTML `StructuredSerializeWithTransfer`
into a `Serialized` value that holds no heap reference (so it is `Send`) and
`StructuredDeserializeWithTransfer` back into any interpreter's heap;
`structuredClone(value, { transfer })` is the two back to back, and every
host `postMessage` uses the same pair. Covered: primitives (incl. `-0`,
BigInt), wrappers, `Date`, `RegExp`, own enumerable properties (getters run;
arrays keep holes and length), `Map`/`Set`, shared and cyclic references,
`ArrayBuffer` (resizable kept) and every view kind (length-tracking kept;
views over one buffer stay on one buffer), transfer lists (sources
detached; duplicates, detached and non-transferables rejected;
`markAsUntransferable`), errors (standard constructor, message, `stack`,
`cause`, cause cycles), **`SharedArrayBuffer` and shared
`WebAssembly.Memory` shared, not copied** (a new object over the same data
block, in whichever thread deserializes it), and host platform objects by
tag (`Blob`; `File` clones to a `Blob`, as in Node; `MessagePort`, only by
transfer). `DataCloneError` is a `DOMException` (code 25) with V8's
messages (`#<WeakMap> could not be cloned.`, a function's source, ...).
`Serialized::to_bytes` gives a byte form for values that stay in-process
free (no shared memory, no transferred ports). **Performance
(2026-12-07):** an ordinary object whose own properties are exactly its
layout's enumerable data keys is serialized from its slots through a
per-layout plan (keys, slots and one key list shared by every object of
the layout), a dense array from its element store (the general steps take
over for a key once a getter reshaped the value); deserialization adds a
shared key list through per-key transition caches and appends array
elements in one go; ids live in a handle-keyed hash table. `structuredClone`
of 50k small records (~6 MB as JSON, ~400k values): 1044 ms → ~64 ms (Node
22: ~74 ms). A key listed as enumerable is now read when the object still
has it even if a getter made it non-enumerable meanwhile
(`HasOwnProperty`, as the spec and V8 do). `EventTarget` / `Event` /
`MessageEvent`, `MessageChannel` / `MessagePort` / `BroadcastChannel`
(`src/host/messaging.rs` + `js/messaging.js`, a deferred group of the CLI):
a process-wide registry of entangled ports and their queues; each thread's
event loop has one hub source that delivers its ports' messages one per loop
event; a transferred port takes its queue to the adopting thread;
`start` / `close` (both ends get `close`, after what was sent) / `onmessage`
/ Node's `on` / `once` / `ref` / `unref` / `hasRef` (a `message` listener
starts and refs a port); `BroadcastChannel` clones to every other channel of
the name in any thread. Verified by `tests/host_threads.rs` (fixtures in
`testdata/node/threads/` recorded from Node 22). Left: `MessageEvent.ports`
lists only ports near the top of the value; transferable streams; a port
that is garbage-collected while open is never closed (its peer gets no
`close`).

**Streams — landed (2026-12-06).** `src/host/streams.rs` + `js/streams.js`
implement the WHATWG Streams Living Standard step by step (abstract
operations by their spec names over internal records; intrinsics captured so
patched globals do not leak in): `ReadableStream` with default **and byte**
controllers, default and **BYOB** readers (`read(view, { min })`,
`byobRequest.respond`/`respondWithNewView`, `autoAllocateChunkSize`), `tee`
(incl. the byte-stream tee), `pipeTo` with `preventClose`/`preventAbort`/
`preventCancel`/`signal`, `pipeThrough`, async iteration (`values`,
`preventCancel`), `ReadableStream.from` (async and sync iterables);
`WritableStream` + writer (backpressure, `ready`, abort with
`controller.signal`); `TransformStream` (incl. `cancel`); `ByteLength`/
`CountQueuingStrategy`; `TextEncoderStream`/`TextDecoderStream` (UTF-8/UTF-16,
split code points and BOMs across chunks, `fatal`); and, with the new
`compression` feature (default on), `CompressionStream`/`DecompressionStream`
for `gzip`, `deflate`, `deflate-raw` and `brotli` over the pure-Rust `compcol`
streaming codecs (already in the tree via `rsurl`; one native encoder/decoder
per stream, so memory is bounded by the chunk, not the stream). `fetch`
bodies are byte streams from this module. **Conformance:** the WPT
`streams/`, `compression/` and `encoding/streams/` `*.any.js` files are
vendored in `testdata/wpt/` (upstream commit + BSD-3 license recorded) and run
by `tests/host_streams.rs` under an original minimal `testharness.js`:
**1578/1626 subtests pass** (piping, transform and writable streams 100 %);
the 48 known failures (`tests/wpt-status.txt`) need things outside streams —
a WPT `/media` server, `MessageChannel`/`VideoFrame`, shared or
non-transferable `WebAssembly.Memory` buffers, legacy `TextDecoder`
encodings, the tentative `type: 'owning'`, brotli large windows. Left:
transferable streams (`postMessage`), and `TextDecoderStream` inherits
`TextDecoder`'s UTF-8/UTF-16-only label set.

### 4.4 `fetch` + crypto (own crates) — **landed**

`fetch` (+ `Headers`/`Request`/`Response`/`Blob`/`FormData`, redirects, abort,
streaming bodies) over `rsurl` with `purecrypto` TLS; **`crypto`**
(`getRandomValues`/`randomUUID`; `subtle` digest/HMAC/AES/RSA/ECDSA/keys)
over `purecrypto`.

**Status (2026-12-06).** Features `fetch` (`dep:rsurl`, HTTP-only build on its
`purecrypto-tls` backend; now in the default set) and `crypto`.

- **`fetch`** (`src/host/fetch.rs` + `js/fetch.js`): `Headers` (validation,
  sorted/combined iteration, `getSetCookie`, immutable guard on fetched
  responses), `Request` (method normalization/forbidden methods, enums,
  `signal` following, body moved from an input request, `clone`), `Response`
  (`error`/`redirect`/`json`, null-body statuses, `clone` via `tee`), the body
  mixin (`text`/`json`/`arrayBuffer`/`bytes`/`blob`/`formData` — URL-encoded
  and multipart — `body`, `bodyUsed`). Each HTTP exchange runs on a worker
  thread posting head → chunks → outcome as completions into the event loop
  (`src/host/pending.rs`); the loop sleeps on them, bounded by the next timer,
  and while I/O is in flight the virtual timer clock follows real time (so
  `AbortSignal.timeout` races the transfer). `response.body` is a
  byte `ReadableStream` (§4.3; BYOB readers work) fed while the download
  runs, with **backpressure**: a worker runs at most 64 KiB ahead of the
  consumer, then stops reading the socket (TCP flow control) until the stream
  pulls again; a parked transfer does not keep the event loop alive, so an
  unread body does not hang the process. **Streamed uploads:** a
  `ReadableStream` request body (`duplex: 'half'`) is sent as
  `Transfer-Encoding: chunked`, pulled chunk by chunk from JS over fetch's own
  small HTTP/1.1 client (TCP, TLS via `rsurl::tls`, `Content-Encoding` decoded
  with `compcol`) — never buffered whole; only a 303 redirect is followed with
  a stream body (as the Fetch spec requires), and stream errors or aborts
  reject the fetch. **Full duplex** (2026-12-08): the upload runs on a thread
  of its own while the response is read, so the response head and body
  arrive while the body is still being sent (a client can stream each chunk
  in answer to the server's last one) — what Node 22's fetch does over
  HTTP/1.1, where `duplex: 'half'` is the only accepted value (`'full'` is
  refused with Node's message). Every socket write (TLS records included,
  through rsurl's concurrent TLS connection over a queueing transport) goes
  through one writer thread per connection, so neither side blocks on the
  network holding a lock. An upload failing after the head ends the response
  body (`TypeError: terminated`, cause the stream's error); chunks are
  written as Node writes them (strings as UTF-8, any view's bytes,
  `ERR_INVALID_ARG_TYPE` for an `ArrayBuffer` or anything else).
  `RequestInit` is converted first, in Node's member order and words (`Request
  constructor: x is not an accepted type. Expected one of half.`, symbols in
  string members, `invalid request mode navigate.`), so a bad `duplex` is
  refused without a body too. Redirects follow the Fetch
  spec (`follow`/`error`/`manual`, 20 hops, 301/302 POST and 303 → GET with
  body headers dropped, credentials dropped cross-origin, non-HTTP(S) targets
  rejected); `redirected`/`url` reflect the chain. `AbortSignal` rejects with
  its reason and tears down the socket (`rsurl::CancelToken`), also mid-body.
  `data:` URLs decode in-process; `file:` and other schemes reject like Node
  (`TypeError: fetch failed` + `cause`). HTTPS + gzip/br decoding via rsurl.
  Also defined where absent: `Blob`, `File`, `FormData`, `DOMException`
  (`AbortSignal` reasons are now `DOMException`s).
- **`crypto`** (`src/host/subtle/`): `getRandomValues` (integer typed arrays,
  65536-byte quota), `randomUUID`, and `crypto.subtle` — `digest` (SHA-1/256/
  384/512), HMAC, AES-GCM/CBC/CTR/KW, PBKDF2, HKDF, ECDSA + ECDH (P-256/384/
  521), RSASSA-PKCS1-v1_5, RSA-PSS, RSA-OAEP; `generateKey`, `importKey`/
  `exportKey` (raw, jwk, spki, pkcs8 as applicable), `deriveBits`/`deriveKey`,
  `wrapKey`/`unwrapKey`; Secure Curves **Ed25519** (sign/verify) and
  **X25519** (`deriveBits`/`deriveKey`, all-zero secrets rejected) with
  `generateKey` and raw/spki/pkcs8/jwk (OKP) import/export. `CryptoKey` (not
  script-constructible) keeps key material in Rust native state; errors are
  spec-named `DOMException`s. Expensive operations run **off the loop
  thread** — RSA key generation, RSA private-key operations (sign, OAEP
  decrypt), PBKDF2, and digests of 64 KiB or more run on a worker and settle
  their promise through a pending-I/O completion, so other JS keeps running.
- **`node:crypto`** (2026-12-07; `src/host/crypto.rs` + `src/host/crypto/*.rs`
  native primitives over `purecrypto`, `src/host/js/crypto.js` for Node's API
  shape; a lazy module — `require('crypto')` / `import 'node:crypto'` install
  the primitives on first use, so startup is unchanged). Hashing:
  `createHash` / `hash()` for every digest in Node's `getHashes()` that
  purecrypto has (MD5, SHA-1, SHA-2 incl. 512/224 and 512/256, SHA-3,
  SHAKE128/256 with `outputLength`, RIPEMD-160, BLAKE2b512/2s256, SM3, the
  `RSA-*` / `*WithRSAEncryption` aliases), `.copy()`, encodings, the
  Transform-stream face (lazily built, as in Node); `createHmac`. KDFs:
  `pbkdf2`, `scrypt` (Node's `N`/`r`/`p`/`maxmem` checks), `hkdf`, sync and
  async (worker thread). Ciphers: `createCipheriv` / `createDecipheriv` for
  AES / ARIA / Camellia / SM4 in ECB, CBC, CTR, CFB, CFB8, OFB, AES / ARIA
  GCM (any IV length, `setAAD`, tags 4–16 bytes; GHASH computed here in
  constant time so messages stream unbuffered), 3DES (EDE2/EDE3) ECB / CBC /
  CFB / OFB, ChaCha20 and ChaCha20-Poly1305 — OpenSSL's `update()` output
  sizes and padding errors, `setAutoPadding`, string decoding across chunks,
  `getCiphers` / `getCipherInfo`. Keys: `KeyObject` (secret / public /
  private; `KeyObject.from(cryptoKey)` shares WebCrypto's key material),
  `createSecretKey` / `createPublicKey` (also from a private key or a
  certificate) / `createPrivateKey` from PEM, DER (PKCS#8 — plain or PBES2
  encrypted —, PKCS#1, SEC1, SPKI, traditional `Proc-Type: ENCRYPTED` PEM)
  and JWK, with `export` to all of those (OpenSSL's byte layouts, so exports
  equal Node's), `asymmetricKeyDetails`, `equals`; RSA, RSA-PSS (with its
  parameter restrictions), EC (P-256/384/521, secp256k1, brainpool r1),
  Ed25519, X25519. `generateKeyPair(Sync)` / `generateKey(Sync)` (keygen on
  a worker for the async forms). Signatures: `sign` / `verify` and
  `createSign` / `createVerify` — RSA PKCS#1 v1.5 and PSS (any digest, salt
  length constants, MGF1 digest) encoded here over purecrypto's raw RSA,
  ECDSA (DER or IEEE P1363), Ed25519. `publicEncrypt` / `privateDecrypt` /
  `privateEncrypt` / `publicDecrypt` (OAEP with any digest and label,
  PKCS#1 v1.5 with implicit rejection, raw). Agreement: `createECDH` (point
  formats, `convertKey`), `diffieHellman()` (EC, X25519), finite-field
  `createDiffieHellman` / `getDiffieHellman` (RFC 3526 MODP 14–18).
  `checkPrime` / `generatePrime` (Miller–Rabin, safe primes).
  `X509Certificate` (names, SANs, `infoAccess`, dates, serial, fingerprints,
  `keyUsage`, `ca`, `publicKey`, `checkHost` / `checkIP` / `checkEmail`,
  `checkIssued`, `checkPrivateKey`, `verify`, `toLegacyObject`). `random*`,
  `randomUUID`, `getRandomValues`, `timingSafeEqual`, `constants`,
  `webcrypto` / `subtle` (the global object), FIPS / engine stubs. Errors
  carry Node's codes and, where Node passes OpenSSL's through, its
  `error:…:library::reason` text with `library` / `reason`.
  `tests/host_node_crypto.rs` runs eleven fixtures (`testdata/node/crypto/`) —
  FIPS 180-4 / 202, RFC 1321 / 2202 / 4231 / 6070 / 7914 / 5869 / 5903 /
  7748 / 8032 / 8439, SP 800-38A and GCM-spec vectors, plus Node's
  deterministic outputs over fixed keys (`keys.json`); Node's randomized
  signatures and ciphertexts are verified / decrypted — against `.expected`
  files recorded from Node 22. **Left:** AES-CCM / OCB / XTS / key wrap,
  `aes-*-cbc-hmac-*`, `cfb1`, ChaCha20-Poly1305 nonces other than 12 bytes
  are left-padded (as OpenSSL); DSA, DH and Ed448 / X448 `KeyObject`s;
  SPKAC (`Certificate`); `generatePrime` `add` / `rem`; PKCS#1 v1.5
  implicit rejection returns a different pseudo-random message than
  OpenSSL's for a bad ciphertext; `keyObject.toCryptoKey`; `Sign` / `Verify`
  buffer the message (one-shot signing under the hood).
  **Small-input speed** (2026-12-07): a `Hash` / `Hmac` keeps its digest
  state as native state of the object itself (no handle object, no symbol
  property); `update()` hashes a UTF-8 string or a view in place (no copy,
  input encodings applied natively, Node's odd-hex error), `digest(enc)` and
  `hash()` return the encoded string or a `Buffer` straight from the host
  (no Buffer + `toString` round trip); `new.target` instead of
  `instanceof` in the constructors; `randomUUID` / `randomBytes` /
  `randomFill` ≤ 256 bytes draw from a per-thread 4 KiB batch of OS
  randomness (wiped as served) instead of a system call each. The VM's
  prototype-chain cache for property adds now records chains up to 16
  objects (was 8): an instance of a stream class (`Hash` → `LazyTransform`
  → `Transform` → `Duplex` → `Readable` → `Stream` → `EventEmitter`) is 9
  deep, and every `this.x = …` on one took the uncached chain walk.
  Fidelity fixes on the way: an unknown `update()` encoding is UTF-8 and an
  unknown / non-string `digest()` encoding gives a `Buffer` (as in Node),
  `hash()` rejects an unknown output encoding with `ERR_INVALID_ARG_VALUE`
  (`testdata/node/crypto/hash_args.js`). µs per call, 100k iterations
  (before → after; Node 22.13 in brackets):
  `createHash('sha256').update(64 B).digest('hex')` 5.32 → 1.42 [0.49],
  the same over 200 B 5.30 → 1.47 [0.51],
  `createHash('md5')…digest('base64')` 4.71 → 1.43 [0.49],
  `createHash('sha1')…digest()` 4.38 → 1.63 [0.77],
  `createHmac('sha256', key)…digest('hex')` 6.67 → 1.70 [1.05],
  `hash('sha1', 64 B)` 1.61 → 0.64 [0.22],
  `hash('sha256', 200 B)` 1.83 → 0.75 [0.28],
  `randomUUID()` 3.02 → 0.39 [0.12], `randomBytes(16)` 1.86 → 0.65 [0.88].
  **Native methods** (2026-12-08): `Hash` / `Hmac` `update` and `digest`
  are the host functions themselves (named and sized as Node's, reading
  `this`), so a call runs no JS wrapper frame; the native constructor half
  sets the own `_options` directly instead of a property add through the
  9-deep prototype chain; digest names resolve from the string's bytes
  without a copy; `hash()` takes `'buffer'` and a string algorithm without
  the general checks; a foreign `this` throws Node's TypeError. Profiled
  with callgrind (no `perf` on the machine; valgrind hides SHA-NI, so its
  SHA-256 rounds are the portable ones and are left out of these counts),
  instructions per call over a 32 B string: `createHash().update()
  .digest()` 30.3k → 22.7k, `update()` alone 5.4k → 2.1k, `hash()` 24.2k →
  17.4k. µs per call (before → after; Node 22.13 in brackets):
  `createHash('sha256').update(32 B).digest()` 1.56 → 1.10 [0.71] (string
  or Buffer input alike), `…digest('hex')` 1.25 → 0.87 [0.41],
  `hash('sha256', 32 B, 'buffer')` 1.14 → 0.70 [0.47]; 1 MB: 380 [379]
  from a Buffer, 565 [581] from a string — at parity, purecrypto's SHA-NI
  path is as fast as OpenSSL's. (The ROADMAP's earlier "~15k instructions
  per block" was valgrind's view; natively the compression is hardware.)
  What is left is engine cost outside `node:crypto`: of the remaining
  ~20k instructions, the result `Buffer` alone is ~5.8k (a bare `new
  Uint8Array(32)` costs the same: `ArrayBuffer` + view creation, the
  native-state map insert), the `Hash` construction ~8.6k (two JS frames —
  `createHash` and the constructor — a host call, a native-state insert,
  and the `_options` shape add), and each native method call ~2k (the
  host-call path: argument buffer, dispatch, `this` checks).
- **Tests:** `tests/host_fetch.rs` (local `127.0.0.1:0` server: methods,
  bodies, redirects, streaming while timers run, abort before/mid-head/
  mid-body/timeout, schemes, download backpressure measured at the server,
  chunked streamed uploads reaching the server before the body ends, upload
  errors/aborts/redirects, byte-stream bodies, a full-duplex ping-pong where
  each chunk waits for the echo of the last, `RequestInit` errors recorded
  from Node 22) and `tests/host_crypto.rs`
  (FIPS 180 / RFC 4231 / RFC 5869 / PBKDF2 / GCM / RFC 3394 / RFC 8032 /
  RFC 7748 vectors and Node-generated fixtures for RSA, EC, AES and the
  25519 key formats, embedded — no node at runtime; a test proves timers and
  microtasks run while RSA keygen and PBKDF2 are in flight).
- **HTTP/1.1 only — matches Node** (2026-12-08). Node 22's fetch (undici,
  `allowH2` off, and Node exposes no option to turn it on) offers ALPN
  `http/1.1` alone and never negotiates h2 — checked against Node 22.13
  with a TLS server's `ALPNCallback` (offered `["http/1.1"]`, served
  HTTP/1.1 by a server that prefers h2; an h2-only server fails the fetch,
  `ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL`). Only undici's own
  `dispatcher` extension — an `Agent({ allowH2: true })` taken from the
  npm `undici` package or from Node's internal global-dispatcher symbol —
  reaches h2, and Kataan's fetch has no dispatchers, so HTTP/2 fetch is
  deliberately not implemented. Kataan used to take rsurl's default
  (offer `h2`, switch to HTTP/2 when picked); now buffered requests use
  rsurl's HTTP/1.1 mode and streamed uploads, over fetch's own client,
  offer `http/1.1` as undici does (`host_fetch`'s
  `https_fetch_never_offers_h2` reads each ClientHello). Upstream gap:
  rsurl's HTTP/1.1 mode sends no ALPN extension at all (it has no setting
  for the offered list), where undici sends `http/1.1` — invisible to a
  server unless it insists on ALPN (an h2-only server then fails after the
  handshake instead of in it, a `fetch failed` either way).
- **`undici:*` diagnostics channels** (2026-12-10): fetch publishes
  `undici:request:create` (`request.origin` / `method` / `path` /
  `headers` as a flat name / value array, `completed`, `aborted`,
  `idempotent`, and `addHeader(name, value)`, which still reaches the
  server), `undici:client:sendHeaders` (the request head as text),
  `undici:request:bodySent`, `undici:request:headers` (`response.statusCode`
  / `statusText` / `headers` as name / value Buffers),
  `undici:request:trailers` and `undici:request:error` (the underlying
  error, not the `fetch failed` TypeError), one request per redirect hop,
  as undici does (`net/fetch-channels.js`, recorded from Node). Plain
  objects, not undici's classes. Differences: `sendHeaders` / `bodySent`
  come once the response head is in (the native client reports no earlier
  step), so a request failing before a response — a reset connection —
  publishes neither where undici publishes both; `socket` is a stand-in
  without addresses; the connection-level `undici:client:beforeConnect` /
  `connected` / `connectError` are not published. Response header names
  are lower-cased (undici keeps the server's spelling).
- **Left:** streamed uploads always use a direct HTTP/1.1 connection (no
  proxy); rsurl
  itself buffers a
  compressed body that is chunked, `deflate`-coded or multi-layer, so for
  those the socket is drained before backpressure applies; no cookies, cache
  modes or CORS. (Every `kataan run` entry, plain scripts included, has
  `fetch` / `crypto`; the CLI installs them on first use — `src/host/lazy.rs`.)
  Bodies, chunks, uploads and stream codecs cross the host boundary through
  the byte API (§4.0) with one copy or none (a fetched chunk's `Vec` becomes
  its `Uint8Array`'s store). No Ed448/X448, AES-KWP
  (RFC 5649, not a WebCrypto algorithm), or private RSA JWKs without CRT
  parameters.
- **TLS sockets** (2026-12-06, feature `net`, in the default set): `node:tls`
  / `node:https` drive `purecrypto`'s sans-IO TLS engine directly (not
  rsurl's client), for clients *and* servers — TLS 1.2 / 1.3, ALPN, peer
  verification against purecrypto's embedded CA roots (the same curated
  Mozilla set rsurl uses; no OS trust store, so verification is identical on
  every platform) or the `ca` given, `rejectUnauthorized`, and a server
  identity from `key` / `cert` PEMs (RSA PKCS#1/#8, ECDSA SEC1/PKCS#8,
  Ed25519). Verification failures carry OpenSSL's codes
  (`UNABLE_TO_VERIFY_LEAF_SIGNATURE`, `DEPTH_ZERO_SELF_SIGNED_CERT`,
  `SELF_SIGNED_CERT_IN_CHAIN`, `UNABLE_TO_GET_ISSUER_CERT_LOCALLY`,
  `CERT_HAS_EXPIRED`, `ERR_TLS_CERT_ALTNAME_INVALID` with Node's message).
  Details under §4.5.

### 4.5 Node-compat builtins — **core I/O and networking modules landed** (fs, events, stream, assert, child_process, worker_threads, net, http(s), tls, dns, readline, crypto)

(`node:crypto` — lazy, over `purecrypto` — is described with the WebCrypto
global under §4.4.)

A useful, documented subset, `node:`-prefixed: `fs` (sync + promises),
`path`, `os`, `url`, `util` (`inspect`/`promisify`/`TextEncoder`), `events`
(`EventEmitter`), `stream`, `buffer` (`Buffer`), `process` (`argv`/`env`/`cwd`/
`exit`/`platform`/`hrtime`/`stdout`/`stderr`), `net`/`tls`/`http(s)`,
`crypto`, `zlib`, `child_process`, `worker_threads` (shared with §3.8 agents),
`assert`, `timers`. Gaps documented per module.

**Status (2026-12-06).** Pure subset (Rust, `src/host/node.rs`, `src/host/buffer.rs`): `Buffer`,
`path`, `os`, `util`, `querystring`, `process` basics. I/O modules
(`src/host/nodelib.rs`: original JavaScript in `src/host/js/*.js` over the
synchronous leaf primitives of `src/host/fs.rs`), reachable through
`require` and `import`, bare and `node:`-prefixed, on the `kataan run`
Node path. Verified by `tests/host_cjs.rs` against fixtures in
`testdata/node/core/` whose `.expected` outputs were recorded from Node 22
(the tests do not need `node`).

- **`Buffer` / `node:buffer`** (2026-12-07; `src/host/buffer.rs`): a
  `Buffer` is a real `Uint8Array` with `Buffer.prototype` as its
  `[[Prototype]]` (made natively — no per-instance own methods any more).
  Every Node 22 encoding (`utf8`, `utf16le`/`ucs2`, `latin1`/`binary`,
  `ascii`, `base64`, `base64url`, `hex`, any letter case), read from the
  engine's WTF-8 strings so `utf16le` / `latin1` see real UTF-16 units and
  `utf8` turns a lone surrogate into U+FFFD; Node's forgiving base64 and
  stop-at-the-first-bad-pair hex; `toString(enc, start, end)`,
  `byteLength`, `write` (whole characters only), `fill`, `compare` (static
  and ranged), `equals`, `indexOf` / `lastIndexOf` / `includes` (with
  Node's offset rules), `copy` (overlap-safe), `slice` / `subarray` (both
  `Buffer`s), `swap16/32/64`, every numeric accessor (`[U]Int8/16/32`,
  `[U]IntLE/BE` 1–6 bytes, `Float`/`Double`, `BigInt64` / `BigUInt64`,
  the `Uint` aliases), the `<enc>Slice` / `<enc>Write` methods,
  `Buffer.of` / `copyBytesFrom` / `poolSize`, and `transcode`, `isUtf8`,
  `isAscii`, `kMaxLength`, `kStringMaxLength`, `constants`, `SlowBuffer`
  from `node:buffer`; Node's argument checks and error codes / messages
  (`ERR_OUT_OF_RANGE`, `ERR_BUFFER_OUT_OF_BOUNDS`, `ERR_UNKNOWN_ENCODING`,
  `ERR_INVALID_BUFFER_SIZE`, ICU's `U_*` for `transcode`). Fixture
  `core/buffer.js` (≈ 280 cases, recorded with Node 22.13). 1 MB timings
  (ms per call, before → after; Node 22 in brackets): `toString('hex')`
  17.5 → 1.5 [0.8], `toString('base64')` 1.8 → 0.7 [0.3],
  `from(b64, 'base64')` 2.1 → 0.8 [0.2], `toString('utf16le')` (was
  unsupported) 1.4 [0.4], `byteLength` (utf8) 0.8 → 0.2 [0.3].
  **Pool (2026-12-07):** `allocUnsafe`, `concat`, `from(string)`,
  `from(arrayLike / typedArray / buffer)` and `copyBytesFrom` slice a
  shared `Buffer.poolSize` (8 KiB) `ArrayBuffer` as Node does — requests
  below `poolSize >>> 1`, 8-byte aligned, a fresh pool when the next one
  does not fit (`from(string)` sizing it by Node's 4-bytes-a-unit bound),
  so `buf.buffer` is the pool and `byteOffset` nonzero; `alloc`,
  `allocUnsafeSlow`, `of` and empty results get their own memory. The pool
  is zeroed when made and never hands a byte out twice (no stale data).
  `Buffer.from(obj)` follows Node's order: `valueOf()` (a string or object
  result is converted instead; the intrinsic `Object.prototype.valueOf` is
  not called), array-likes (`length`, or a `buffer` that is an
  `ArrayBuffer`), `{ type: 'Buffer', data }`, then
  `obj[Symbol.toPrimitive]('string')` (`new String('abc')`, objects with
  `Symbol.toPrimitive`). `utf16le` decoding writes WTF-8 in one pass
  (ASCII four units a step, 3-byte runs in a tight loop) straight from the
  store with the UTF-16 length recorded: 1 KB ASCII 0.94 → 0.60 µs [0.58],
  1 MB ASCII 0.57 → 0.31 ms [0.28], 1 MB CJK 1.46 → 0.99 ms [0.32];
  `allocUnsafe(16)` 0.40 → 0.35 µs [0.04] (the call itself dominates).
  Cases added to `core/buffer.js` (pool offsets relative to a fresh pool,
  `from` of objects, `utf16le` pairs / lone surrogates / odd lengths).
  **`utf16le` bulk paths (2026-12-08):** encoding reserves the exact
  output (the string's memoized UTF-16 length) without zeroing it and
  fills it run by run — an all-ASCII 32-byte window starts a bulk ASCII
  run, a long run of 3-byte sequences (CJK) converts with one exact-length
  extend — and decoding no longer zeroes its worst-case buffer; a large
  rope is flattened once instead of copied out per call; a decoded string
  of 16 KB or more counts as external memory, so a decode loop collects
  instead of growing (400 × 1 MB CJK decodes: RSS 648 → 68 MB, minor
  faults 158k → 22k). ms per 1 MB, before → after [Node 22]:
  `from(cjk, 'utf16le')` 0.52 → 0.32 [0.12], ASCII (2 MB out) 0.46 →
  0.24 [0.20], mixed Latin/CJK 0.47 → 0.51 [0.15]; `toString('utf16le')`
  CJK 0.63 → 0.37 [0.22], mixed 0.87 → 0.66 [0.27], ASCII 0.49 → 0.40
  [0.34]; `write(cjk, 'utf16le')` 0.50 → 0.29 [0.02]. What is left is
  the transcoding itself (V8 keeps such text as UTF-16, kataan as WTF-8):
  about 20 instructions a unit, scalar. `core/buffer_utf16.js` (300
  generated strings and byte runs, digests) matches Node, as did 8 000
  more cases over 8 seeds.
- **`events`**: `EventEmitter` (`on`/`addListener`, `once`, `prepend*`,
  `off`/`removeListener`, `removeAllListeners`, `emit`, `listeners`,
  `rawListeners`, `listenerCount`, `eventNames`, `set`/`getMaxListeners` with
  the `MaxListenersExceededWarning` on stderr, `newListener` /
  `removeListener` events, `error` semantics incl. `ERR_UNHANDLED_ERROR`,
  `errorMonitor`, `captureRejections`), `events.once` (promise, `signal`),
  `events.on` (async iterator), `defaultMaxListeners`. Works with `class
  extends` and `util.inherits`.
- **`fs`**: sync, callback and `fs/promises` forms (the latter two run on
  the event loop's I/O thread pool and complete into the loop) of `readFile`,
  `writeFile`, `appendFile`, `readdir` (`withFileTypes`, `recursive`),
  `stat`/`lstat`/`fstat` (`Stats` with `isFile`/`isDirectory`/…, `Date`s,
  `throwIfNoEntry`), `mkdir` (`recursive`, returns the first created dir),
  `rm` (`recursive`/`force`), `rmdir`, `unlink`, `rename`, `copyFile`
  (`COPYFILE_EXCL`), `cp` (recursive), `realpath`, `access`, `exists`,
  `readlink`/`symlink`/`link`, `chmod`, `truncate`, `utimes`, `mkdtemp`;
  file descriptors (`open`/`close`/`read`/`write`/`fsync`/`ftruncate`, flags
  as strings or `O_*` numbers — all of Node's per platform: `O_DIRECTORY`,
  `O_NOFOLLOW`, `O_SYNC`, `O_DSYNC`, `O_NONBLOCK`, `O_NOCTTY`, and on Linux
  `O_NOATIME` / `O_DIRECT`, on macOS `O_SYMLINK`, go to `open(2)` as raw
  flags; Windows has only the basic seven, numbered as its C runtime does,
  as in Node), `FileHandle` (`fs.promises.open`),
  `createReadStream` / `createWriteStream` (async open / read / write),
  `opendir` / `fs.Dir` (+ async iteration), `{ bigint: true }` stats
  (`BigIntStats` with `*Ns`), `fs.watch` (`rename` / `change`, `recursive`,
  `persistent`, `signal`) and `watchFile` / `unwatchFile` — both by polling
  on a thread, no inotify / kqueue — encodings, paths as string / Buffer /
  `file:` URL (by the platform's rules). `readdir` is byte-sorted as libuv
  sorts it. Errors are Node-shaped: `ENOENT: no such file or
  directory, open '/x'` with `code`, negative `errno`, `syscall`, `path`,
  `dest`; `ERR_FS_EISDIR`, `ERR_INVALID_ARG_TYPE`.
- **`stream`**: standalone classic streams — `Readable` (flowing / paused /
  `readable` event, `read(n)`, `setEncoding`, `pipe`/`unpipe`, async
  iteration, `toArray`, `Readable.from`), `Writable` (buffering,
  high-water mark + `drain`, `cork`, `final`, `end` callback, write after end),
  `Duplex` (`instanceof Writable` holds), `Transform`, `PassThrough`,
  `destroy` with `error`/`close`, `pipeline` (streams, iterables,
  async-generator stages, callback) and `finished`; `stream/promises`;
  `string_decoder`. A `Transform` holds its write callback while its
  readable side is full, so backpressure reaches the writer. **Timing
  follows Node** (2026-12-07): a chunk pushed outside `_read` into an empty,
  flowing stream with `data` listeners is emitted inside the `push()` —
  so a write through a `Transform` / `PassThrough` (or a pipe chain, or a
  `Duplex` pushing from `_write`) delivers `data` before `write()`
  returns, as in Node, while pushes from `_read` and before the first read
  stay buffered; `end(cb)` callbacks run just before `finish` (fixture
  `testdata/node/core/stream_timing.js`, 14 scenarios recorded from Node).
  **`_writev` batching** (2026-12-08): writes made while one is in flight
  or while corked wait as `{ chunk, encoding, callback }` entries and go
  out together through `_writev` (the array carrying `allBuffers`) when
  the stream has one, else one by one through `_write`; `cork()` nests,
  `uncork()` / `end()` flush; the next batch starts before the completed
  write's callback runs, `drain` precedes the callbacks, callbacks of
  synchronous writes run on the next tick (consecutive ones sharing a
  callback function in one batch), `write()` measures the buffer after
  `_write` ran; a write error or `destroy()` fails the buffered writes and
  the `end()` callbacks with the error (or `ERR_STREAM_DESTROYED`) once
  nothing is in flight; `_final` runs inside `end()`; `end()` after
  `finish` gives `ERR_STREAM_ALREADY_FINISHED`; `writableBuffer`;
  `Writable.prototype._writev === null`; encodings checked as Node does
  (`ERR_UNKNOWN_ENCODING`; objectMode passes them through). Fixture
  `testdata/node/core/stream_writev.js` (36 scenarios of event and
  callback order, recorded from Node 22.13).
- **`assert`** / **`assert/strict`**: `ok`, `equal`/`notEqual`,
  `strictEqual`/`notStrictEqual`, `deepEqual`/`deepStrictEqual` (+ `not`
  forms; Map/Set/Date/RegExp/Error/typed arrays/boxed primitives/cycles),
  `throws`/`doesNotThrow` (class / RegExp / validator / object matchers),
  `rejects`/`doesNotReject`, `match`/`doesNotMatch`, `ifError`, `fail`,
  `AssertionError` — with Node's generated messages, including the `+ actual
  - expected` line diff. `util.isDeepStrictEqual`.
- **`child_process`**: `spawnSync`, `execSync`, `execFileSync` (`cwd`,
  `env`, `input`, `encoding`, `stdio` pipe/inherit/ignore, `shell`);
  `spawn` runs alongside the program (`src/host/child.rs`: reader / writer
  / waiter threads feeding a loop source) — `stdout`/`stderr` as streams as
  data arrives, writable `stdin`, `spawn` / `exit` / `close` / `error`
  events, `kill(signal)` (`kill(2)`; `taskkill` on Windows; a killed
  child's `'exit'` / `'close'` report the signal's name),
  `ref`/`unref`, `timeout`, `signal`; `exec` / `execFile` on top of it
  (`encoding`, `maxBuffer`, `timeout` / `killSignal`, Node's error shape,
  `util.promisify` → `{ stdout, stderr }`). **Backpressure**: a pipe's
  reader thread waits for a credit after every chunk, granted while the
  child's stream is under its high-water mark — a paused child stdout stops
  the reads, the pipe fills and the child blocks; `resume()` restarts it (a
  destroyed stream drains unpaced). **`fork`** runs `process.execPath run
  <module> args…` (`kataan file.js args…` also works now, as `node` takes
  it) with an IPC channel: a local socket (Unix-domain socket in the temp
  dir on Unix, loopback TCP on Windows) whose address and a random token
  travel in `KATAAN_IPC` — std cannot map an extra fd into a child without
  `unsafe`. Newline-delimited JSON (Node's `'json'` serialization):
  `child.send` / `process.send` (+ callbacks), `'message'` on both sides,
  `disconnect()` from either side with `'disconnect'` events,
  `connected`, `channel.ref/unref`, `ERR_IPC_CHANNEL_CLOSED` after the
  channel closed; `silent`, `stdio`, `execPath`, `execArgv`, `cwd`, `env`.
  The child's channel keeps it alive only while `process` has `'message'`
  listeners, as in Node.
- **`process`**: an `EventEmitter`; `stdout`/`stderr` streams (`write`
  without a newline, ordered with `console.log`; `isTTY` on a terminal),
  `stdin` (chunks as they arrive, read on the I/O pool), `exit()` (runs
  `exit` listeners, flushes output), `exitCode`, `beforeExit`,
  the `exit` event on a natural finish, `emitWarning`, `hrtime`
  (+ `.bigint`), `uptime`, real `pid`, `execPath` (the running binary).
  **Signals** (`src/host/signals.rs`): `process.on('SIGINT' | 'SIGTERM' |
  'SIGHUP' | 'SIGUSR2' | …)` installs the OS handler while listeners exist
  and restores the previous disposition when the last goes (so, as in
  Node, an unhandled SIGINT kills the process by that signal); listeners
  get `(name, signum)`; the handle is unref'd; SIGKILL / SIGSTOP throw
  `uv_signal_start EINVAL`; only the main thread's `process` gets
  signals. Unix (Linux, Apple): `sigaction` with an async-signal-safe
  handler (an atomic counter + one byte to a self-pipe) and a reader
  thread feeding the loop. Windows: `SetConsoleCtrlHandler` (Ctrl+C →
  SIGINT, Ctrl+Break → SIGBREAK, console close → SIGHUP). `process.kill`
  (`kill(2)`; on Windows SIGINT / SIGTERM / SIGKILL / SIGQUIT terminate,
  0 probes, others `ENOSYS`). TTY `process.stdout` / `stderr` refresh
  `columns` / `rows` and emit `'resize'` on SIGWINCH. Not done: Windows
  console resizes (no `'resize'` there), other Unixes' `sigaction`
  layouts (listeners accepted, never fire), Node's startup reset of
  inherited ignored dispositions, and flushing buffered stdout when an
  unhandled signal kills the process.
  **Uncaught errors**: the engine now implements HostPromiseRejectionTracker
  (`[[PromiseIsHandled]]`, opt-in via `Interp::track_promise_rejections`),
  and the event loop hands every throw nothing caught — from the main module
  (CommonJS or ESM), timers, immediates, I/O callbacks, nextTicks,
  `queueMicrotask` — to `process`: `uncaughtExceptionMonitor`, then
  `uncaughtException` listeners (the program carries on), else the error is
  printed (`Name: message` with its own properties such as `code`, and
  `file:line` + the source line when the error's stack names a frame) and
  the process exits 1 after its `exit` listeners (7, without them, when an
  `uncaughtException` listener throws). After each nextTick / microtask
  checkpoint, rejections still unhandled emit `unhandledRejection` (a late
  handler: `rejectionHandled`); `--unhandled-rejections=throw|strict|warn|
  none|warn-with-error-code` (from `NODE_OPTIONS`) as Node defines the
  modes, `throw` by default (a non-Error reason becomes Node's
  `ERR_UNHANDLED_REJECTION` error). An ES module's top-level throw has
  origin `unhandledRejection`, as in Node. Verified against Node-recorded
  fixtures in `testdata/node/uncaught/`. `console.log` / `util.inspect` print a
  Buffer as `<Buffer 68 69>`.
- **Streaming stdio** (`src/host/stdio.rs`): `kataan run` writes
  `console.log` / `process.stdout` as the program runs — through at once on
  a terminal, and on a pipe or file batched by a flusher thread within ~2ms
  (a 100k-line `console.log` loop costs about the same as before, ~2x faster
  than `node`); `console.error` / `warn` / `trace` / `assert` and
  `process.stderr` go to stderr after flushing stdout, so the two stay in
  program order. Embedders keep the captured `Interp::output`.
- **Windows**: `path` is `path.win32` there (both flavours always exist),
  `file:` URLs convert by Windows rules (`file:///C:/x`, UNC hosts), and
  `canonicalize`'s verbatim `\\?\` prefix is dropped
  (`src/host/winpath.rs`, unit-tested with Windows inputs on every host).
- **`fs` trees**: recursive `readdir` and `fs.cp` (callback / promise forms)
  run as single jobs on the I/O pool — `cp` with `recursive`, `force`,
  `errorOnExist`, `dereference`, `preserveTimestamps`, `verbatimSymlinks`,
  Node's up-front checks and both of Node 22's error wordings (native
  `cpSync` messages; `SystemError`s from the async forms). A `filter` runs
  on the loop thread over a pooled listing (async filters awaited), and the
  rejected entries go to the copy job as a skip list. `fs.opendir` /
  `fs.Dir` stream entries from an OS directory handle `bufferSize` at a
  time.
- **`worker_threads`** (`src/host/worker.rs`, `js/worker_threads.js`):
  `Worker` runs a CommonJS or ES module file (path or `file:` URL), or with
  `eval: true` a source string (a CommonJS `[worker eval]` main), in a
  fresh interpreter with the full host runtime on its own OS thread. The
  `Worker` and `parentPort` are the two ends of a `MessagePort` pair (§4.3),
  so `postMessage(value, transferList)` is the full structured clone both
  ways: transfer lists detach buffers, ports transfer to and from workers
  (and between workers), `BroadcastChannel` reaches every thread.
  `workerData` (+ `transferList`), `setEnvironmentData` /
  `getEnvironmentData` (copied at `new Worker`), `receiveMessageOnPort`,
  `markAsUntransferable` / `isMarkedAsUntransferable`, `MessageChannel` /
  `MessagePort` / `BroadcastChannel` exports, `resourceLimits` (reported on
  both sides, not enforced), `isMainThread`, `threadId`, `online` /
  `message` / `messageerror` / `error` / `exit` events, `ref` / `unref`.
  **Shared memory**: a `SharedArrayBuffer` (or shared `WebAssembly.Memory`)
  in a message makes its sender and receiver agents of the host's parallel
  agent pool (`Interp::join_host_agents`): they keep running **in
  parallel** — the shared block is race-safe by construction (§3.8,
  parallel shared memory; a disjoint-slice sum scales 3.96x on 4 workers)
  — and `Atomics.wait` in one thread is woken by `Atomics.notify` in
  another (`waitAsync` too: the host loop polls the pool), the value
  re-checked under the waiter-list lock. `terminate()` trips the
  worker's interrupt (a busy loop stops) and wakes it from `Atomics.wait`.
  `process.exit()` ends only the worker (what it posts afterwards is
  dropped); an uncaught error goes to the worker's own `uncaughtException`
  listeners first, else ends the worker (`error` with the structured clone
  of the thrown value, then `exit` 1). The ports a worker still owns close
  when it ends.
- **No sandbox**: the CLI has no permission model yet (§4.6), so `fs` and
  `child_process` reach the whole filesystem and may run programs — exactly
  like Node without `--permission`. An embedder that wants a sandbox installs
  `host::install_all` without `host::cjs` / `host::nodelib`.
- **Gaps**: the engine records no stack frames, so an uncaught error
  prints without Node's `file:line` / source line / `at …` trace (only a
  `SyntaxError` names its position); `fork`'s channel speaks only to a
  kataan child (a `node` child looks for `NODE_CHANNEL_FD`), carries JSON
  or, with `serialization: 'advanced'`, the structured clone in its byte
  form (base64 lines; no shared memory, handle passing not supported),
  and Node's `'close'`-after-parent-`disconnect()` quirk is not
  reproduced; `fs.watch` polls (50ms) rather than using OS notifications;
  `access` is approximated from the permission bits; inside `fs.cp`,
  FIFOs, sockets and devices fail as `ERR_FS_CP_UNKNOWN`, `mode` is
  ignored; an unclosed `fs.Dir` is not closed on GC; `worker_threads` has
  no worker `stdout` / `stderr` / `stdin` options, `SHARE_ENV`,
  `getHeapSnapshot` / `performance`, and enforced `resourceLimits` (the
  engine has no heap-size cap to trip `ERR_WORKER_OUT_OF_MEMORY` with yet);

  code may run briefly after a worker's `process.exit()` until the next
  interrupt check;
  networking and `zlib`: see below.
- **`zlib`** (2026-12-10, feature `compression`, in the default set; lazy;
  `src/host/zlib.rs` + `js/zlib.js` over the pure-Rust `compcol` codecs):
  the nine `Gzip` / `Gunzip` / `Deflate` / `Inflate` / `DeflateRaw` /
  `InflateRaw` / `Unzip` / `BrotliCompress` / `BrotliDecompress` Transform
  classes and `create*` factories, the callback / `*Sync` convenience
  functions (`util.promisify`-able, `info`, `maxOutputLength`), `crc32`,
  `constants` / `codes` / the legacy top-level names, Node's option
  validation (`level`, `windowBits`, `memLevel`, `strategy`, `chunkSize`,
  `dictionary`, `flush` / `finishFlush`, brotli `params`), `flush(kind)`
  (`Z_PARTIAL` / `SYNC` / `FULL_FLUSH`, `Z_BLOCK`), `params()`, `reset()`,
  `close()`, `bytesWritten`, and zlib's error messages / codes / errnos
  (`incorrect header check`, `unexpected end of file`, `incorrect data
  check`, `Missing` / `Bad dictionary`, …; concatenated gzip members and
  zero padding as Node handles them). Output bytes differ from real zlib's
  but each side reads the other's: `tests/host_node_zlib.rs` decompresses
  Node-recorded vectors (`testdata/node/zlib/`) and, when `node` is
  installed, has Node decompress kataan's output. gzip of 10 MB: ~250 ms at
  level 6 (Node 22 ~235 ms), ~46 ms at level 1 (Node ~78 ms); gunzip ~15 ms
  (Node ~24 ms). Gaps: work runs on the loop thread (the async forms
  deliver on a later turn, not from a pool); brotli honours only `quality`
  (`mode`, `lgwin`, `lgblock`, size hint and the rest are validated and
  ignored), qualities 9-11 compress as 8 (compcol's optimal parser is
  pathologically slow on long runs; 8 gives about the same ratio), and its
  flush emits nothing until the end; brotli decode errors carry a
  best-guess `ERR__ERROR_FORMAT_*` code.
- **Bytes** (2026-12-06): Buffers and file / child-process data cross the host
  boundary through the byte API (§4.0) with one copy or none: a 50 MB
  `readFileSync` takes ~16 ms (Node 22 ~17 ms; 1.1–1.9 s before),
  `writeFileSync` ~42 ms (Node ~25 ms; 3.3 s before — what remains is the
  copy a pool job needs to own its data).
- **Networking** (2026-12-06, feature `net`, in the default set;
  `src/host/net.rs` + `js/net.js`, `http.js`, `https.js`, `tls.js`,
  `dns.js`, `readline.js`). These modules are **lazy**: the registry holds
  a getter per module that evaluates its JavaScript (and registers the
  native primitives) on first `require` / `import`, so a program that never
  touches them pays nothing (startup unchanged); ES-module imports see
  static export lists that a test checks against the modules.
  - **`net`**: `createServer` / `Server` (`listen(port, host, backlog, cb)`
    or `{ port, host }`, `listening`, `address()`, `close(cb)` — `close`
    once the connections are gone, `ERR_SERVER_NOT_RUNNING` —
    `getConnections`, `maxConnections`, `pauseOnConnect`, `allowHalfOpen`,
    `ref` / `unref`), `connect` / `createConnection` / `Socket` (a `Duplex`:
    `connect` / `ready` / `data` / `end` / `close(hadError)` / `error` /
    `timeout`, `write` / `end` with backpressure, `setTimeout` (an idle
    timer refreshed by traffic), `setNoDelay`, `remoteAddress` / `Port` /
    `Family`, `localAddress` / `Port`, `bytesRead` / `bytesWritten`,
    `readyState`, `pending`, `connecting`, `destroy`, `destroySoon`,
    `ref` / `unref`, `signal`), `isIP` / `isIPv4` / `isIPv6`,
    `SocketAddress`, a basic `BlockList`. Errors are Node-shaped by syscall
    (`connect ECONNREFUSED 127.0.0.1:1`, `listen EADDRINUSE: address already
    in use …`, `read ECONNRESET`) with libuv's per-platform `errno`.
    **Design**: std sockets on threads completing into the event loop (no
    `unsafe`, no libc, so no epoll/kqueue/IOCP): each connection has a
    reader thread (which also resolves, connects and runs the TLS handshake)
    paced by **credits** — it reads a chunk, posts it, and waits until the
    socket's readable buffer is under its high-water mark, so a paused
    socket stops reading and TCP flow control pushes back on the peer — and
    a writer thread draining a queue; a write is accepted at once below
    64 KiB queued, else its callback waits for the writer to drain to
    16 KiB (`write()` returns `false`, then `drain`). A server has one
    thread blocked in `accept`; accepted connections wait natively until a
    `Socket` adopts them (no byte read before), and `close` wakes the
    thread with a connection to itself. Threads have 128 KiB stacks (1 MiB
    with TLS), reserved lazily, so thousands of connections are practical
    (50 concurrent echo connections are in the tests); a readiness reactor
    would need OS bindings std does not expose.
  - **`http`**: an original incremental HTTP/1.1 parser (request and
    response heads, `Content-Length`, chunked with extensions and trailers,
    bodies delimited by the connection's end, obs-fold, 16 KiB header cap,
    `HPE_*` error codes) and serializer. `createServer` / `Server`
    (`request`, `checkContinue` / automatic `100 Continue`,
    `checkExpectation` / 417, `upgrade` and `connect` with the head bytes,
    `clientError` (default: `400 Bad Request`), keep-alive with
    `keepAliveTimeout` (`Keep-Alive: timeout=5`), pipelining (responses
    queue in order), `maxRequestsPerSocket` (`Keep-Alive: …, max=N`, the
    last request closing, pipelined ones past it a 503 and
    `'dropRequest'`), `headersTimeout` / `requestTimeout` (Node's defaults
    and validation; every `connectionsCheckingInterval` a request still in
    its head or body past them gets `408 Request Timeout`, or
    `clientError` with `ERR_HTTP_REQUEST_TIMEOUT`; idle keep-alive
    connections are not counted), `close()` dropping idle
    connections, `closeAllConnections` / `closeIdleConnections`,
    `setTimeout`); `IncomingMessage` (a `Readable` whose full buffer pauses
    the socket: request-body backpressure; `headers` with Node's
    duplicate rules, `headersDistinct`, `rawHeaders`, `trailers`,
    `method` / `url` / `httpVersion*` / `statusCode` / `statusMessage`,
    `complete`, `aborted`); `ServerResponse` (`writeHead` with object or
    raw-array headers, `setHeader` / `getHeader(s)` / `getHeaderNames` /
    `hasHeader` / `removeHeader` / `appendHeader`, `write` / `end` with
    backpressure and `drain`, automatic `Content-Length` /
    `Transfer-Encoding: chunked` / `Date` / `Connection`, `addTrailers`,
    `flushHeaders`, `writeContinue` / `writeProcessing` /
    `writeEarlyHints`, HEAD / 204 / 304 without bodies, HTTP/1.0 clients);
    the client: `request` / `get` (URL string / `URL` / options, `auth`,
    `headers`, `setHost`, `timeout`, `signal`, `createConnection`),
    `ClientRequest` (`response` / `socket` / `continue` / `information` /
    `upgrade` / `connect` / `timeout` / `error` / `close`, chunked uploads,
    `Expect: 100-continue` sending the head first, `abort` / `destroy`,
    `reusedSocket`), `Agent` (keep-alive pool per host with `maxSockets`,
    `maxFreeSockets`, `maxTotalSockets`, lifo/fifo, a request queue, idle
    sockets unref'd; `agent: false`), `globalAgent` (keep-alive, as in Node
    19+), `STATUS_CODES`, `METHODS`, `validateHeaderName` /
    `validateHeaderValue`, `maxHeaderSize`. The bytes on the wire match
    Node's header order.
  - **`https` / `tls`**: `tls.connect` / `TLSSocket` (`secureConnect`,
    `authorized` / `authorizationError`, `alpnProtocol`, `encrypted`,
    `getProtocol`, `getCipher`, `getPeerCertificate` with `subject` /
    `issuer` / `subjectaltname` / `valid_from` / `valid_to` /
    `fingerprint256` / `raw`, `servername`, `ca`, `rejectUnauthorized`,
    `ALPNProtocols`), `tls.createServer` / `Server` (`secureConnection`,
    `tlsClientError`, `setSecureContext`), `createSecureContext`; https
    `createServer`, `request` / `get`, `Agent` / `globalAgent` — http's
    server and client over TLS sockets (§4.4 for the engine).
    (2026-12-07, `src/host/tls.rs`) Client certificates: `requestCert` /
    `rejectUnauthorized` / `ca` on a server (purecrypto's `ClientAuth`;
    `authorized`, `authorizationError` — `UNABLE_TO_GET_ISSUER_CERT`
    without one — and the client's `getPeerCertificate()`; a missing
    certificate fails as `ERR_SSL_PEER_DID_NOT_RETURN_A_CERTIFICATE` / the
    client's `ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED`, an untrusted one
    closes the connection without an alert, as Node does), `key` / `cert`
    (or a secure context) on a client and through https. **TLS over an
    existing stream** — `tls.connect({ socket })`, `new TLSSocket(socket, {
    isServer, secureContext })` — runs the engine on the loop thread over
    any `Duplex` (a STARTTLS-upgraded socket, one still connecting, a
    tunnel). **PKCS#12** `pfx` / `passphrase` (also `[{ buf, passphrase
    }]`) through purecrypto's parser (`mac verify failure` on a wrong
    passphrase; the file's CA certificates are trusted, replacing the
    embedded roots when no `ca` is given). **Session resumption**: servers
    issue TLS 1.3 tickets (`ticketKeys`, `getTicketKeys` /
    `setTicketKeys`), clients get `'session'`, `getSession()`, `session`,
    `isSessionReused()`, and the https agent keeps the last session per
    pool key (`maxCachedSessions`). `tls.rootCertificates` is the embedded
    `cacrt` bundle as PEM. **Session details** (2026-12-07):
    `getPeerCertificate(detailed)` is Node's object field for field
    (`bits` / `pubkey` / `modulus` / `exponent` / `asn1Curve` /
    `nistCurve`, `fingerprint` / `256` / `512`, `ext_key_usage`,
    `infoAccess`, `serialNumber`, `ca`, null-prototype names) built over
    `node:crypto`'s `X509Certificate`, with the `issuerCertificate` chain
    from the peer's certificates and this side's trust list up to a
    self-signed root that points at itself; `getCertificate`,
    `getX509Certificate` / `getPeerX509Certificate`; `getCipher` with
    OpenSSL's `name` and the IANA `standardName`; `getEphemeralKeyInfo`;
    `exportKeyingMaterial` (purecrypto's RFC 5705 / 8446 exporter, on
    socket and wrapped-stream engines alike; matches Node's bytes both
    ways); `renegotiate` failing under TLS 1.3 with OpenSSL's `wrong ssl
    version`; `minVersion` / `maxVersion`, `ecdhCurve`, `ciphers` (with
    Node's default suite order, servers following the client unless
    `honorCipherOrder`); encrypted PEM `key`s (PKCS#8 PBES2 and
    `Proc-Type: 4,ENCRYPTED`, per-key or top-level `passphrase`, decrypted
    by `node:crypto`'s key code, `bad decrypt` as in Node); a server's
    `getSession()`. **TLS 1.2 renegotiation** (2026-12-07, purecrypto's
    RFC 5746 engine, which also insists on the Extended Master Secret):
    `renegotiate()` on a client (a new hello) or a server (a
    `HelloRequest`), over sockets and wrapped streams, its callback on the
    next `'secure'` (now emitted on both ends after every handshake, a
    client's after `secureConnect`), data held back across it; a server
    socket counts the handshakes its client starts against Node's
    `tls.CLIENT_RENEG_LIMIT` within `CLIENT_RENEG_WINDOW` (read when they
    happen) and emits `ERR_TLS_SESSION_ATTACK` past it, and
    `ERR_TLS_RENEGOTIATION_DISABLED` after `disableRenegotiation()` (on
    sockets a `tls.Server` handed out, as in Node; the handshake goes on
    unless the socket is destroyed). Interoperates with Node 22 both ways.
    `renegotiate({ requestCert, rejectUnauthorized })` (2026-12-08) replaces
    the socket's own settings as Node does: a server judges the client
    certificate the renegotiation leaves it with by them
    (`UNABLE_TO_GET_ISSUER_CERT` without one, destroyed when it must reject;
    `authorized` never taken back), a client keeps the checks it connected
    with (Node's do too), and a client emits `secureConnect` again after
    each renegotiation. A peer may present another certificate on a
    renegotiation, as OpenSSL allows (purecrypto ≥ 0.10.7's
    `allow_peer_certificate_change`; the new chain is verified in full).
    **Key exchange** (2026-12-07): without `ecdhCurve` (or with `auto`)
    both ends use OpenSSL 3's default list as Node 22 sends it —
    `x25519:secp256r1:secp521r1:secp384r1:ffdhe2048…8192`, less `x448`
    (not in purecrypto) — with a key share for the first group only (a
    server preferring another asks for it with a HelloRetryRequest), so
    two Kataan ends agree on X25519 as Node does. `X25519MLKEM768` (and
    the other hybrids) are used only when `ecdhCurve` names them, and
    `getEphemeralKeyInfo()` reports them as Node 24 / OpenSSL 3.5 does:
    `{ type: 'TLSGroup', name: 'X25519MLKEM768' }` (no `size`). The `net`
    feature implies `crypto` (no new dependency), so `getPeerCertificate()`
    is always the full object and encrypted keys always load.
  - **Unix-domain sockets** (2026-12-07, Unix only): `server.listen(path)` /
    `listen({ path })`, `net.connect(path)` / `connect({ path })`, over
    std's `UnixListener` / `UnixStream` — a `NetStream` enum lets them share
    the TCP connections' reader / writer threads, credits and
    backpressure; `server.address()` is the path, `close()` removes the
    socket file (as libuv does), no addresses on the sockets, Node's errors
    (`connect ENOENT <path>`, `listen EADDRINUSE: address already in use
    <path>`). `http.createServer().listen(path)` and `http.request({
    socketPath })` / `http.get` work through the agent (the socket path is
    part of the pool key), and so do `tls.createServer().listen(path)` /
    `tls.connect({ path })`. Windows named pipes need OS bindings std does
    not expose: there `listen(path)` / `connect({ path })` keep throwing
    `ERR_NOT_SUPPORTED`.
  - **`dns`**: `lookup` (family, `all`, `order` / `verbatim`, IP literals
    without a query) through the system resolver on the I/O pool, its
    promise form (`dns/promises`), `setDefaultResultOrder` /
    `getDefaultResultOrder`, the hint constants; errors as
    `getaddrinfo ENOTFOUND host`. **Queries** (2026-12-07): `resolve` /
    `resolve4` / `resolve6` (`{ ttl }`) / `resolveAny` / `resolveCaa` /
    `resolveCname` / `resolveMx` / `resolveNaptr` / `resolveNs` /
    `resolvePtr` / `resolveSoa` / `resolveSrv` / `resolveTxt`, `reverse`,
    `lookupService` (the hosts / services databases, then a PTR query),
    `getServers` / `setServers` (`ip`, `ip:port`, `[v6]:port`),
    `Resolver` (`timeout`, `tries`, `cancel` → `ECANCELLED`,
    `setLocalAddress` accepted), the error-code constants, and all of it
    under `dns.promises` (+ `promises.Resolver`). Node runs these through
    c-ares; here `src/host/dns.rs` is a small stub resolver: RFC 1035
    queries (random ids, recursion desired) sent over UDP from a thread per
    query (never the loop or the I/O pool), servers tried in order with the
    resolver's timeout and tries, a truncated answer asked again over TCP,
    replies matched by id and question and parsed with name decompression
    (A, AAAA, CNAME, NS, PTR, MX, TXT, SRV, SOA, CAA, NAPTR). Record shapes,
    CNAME-chain filtering, `ENODATA` / `ENOTFOUND` / `ESERVFAIL` /
    `EREFUSED` / `ETIMEOUT` and the error shape (`queryA ENOTFOUND host`,
    `errno` undefined, `syscall`, `hostname`) are Node's. The system
    servers come from `/etc/resolv.conf`; on Windows (registry-held
    configuration std cannot read) and wherever none is configured, the
    default is `127.0.0.1`, c-ares' own fallback — `setServers` picks
    others. Verified against a local UDP + TCP responder in
    `tests/host_net.rs` (no external network), the expected output recorded
    from Node against the same responder (`KATAAN_RECORD_DNS=1`).
  - **`readline`** / **`readline/promises`**: `createInterface` over any
    `Readable` (options object or positional), `line` (`\n`, `\r\n`, `\r`,
    split chunks, `crlfDelay`, multi-byte characters), `close` at the
    input's end (the last unterminated line first), `question` (callback /
    promise, `signal`), `prompt` / `setPrompt` / `getPrompt`, `write`,
    `pause` / `resume`, async iteration (buffered from the iterator's
    creation, pausing the input when it backs up), `history`, the cursor
    helpers (`cursorTo`, `moveCursor`, `clearLine`, `clearScreenDown`),
    `readline/promises`' `Readline` (queued actions, `commit` /
    `rollback`), a basic `emitKeypressEvents`.
  - **`dgram`** (lazy; `src/host/dgram.rs` + `js/dgram.js`): UDP over
    `std::net::UdpSocket` with one receiver thread per bound socket;
    `bind` (implicit on `send` / `connect`), every `send` overload,
    `connect` / `disconnect` / `remoteAddress`, broadcast / TTL /
    multicast TTL and loopback / `add`/`dropMembership`, `ref` / `unref`,
    `AbortSignal`, Node's error codes. `close()` frees the port before it
    returns. std limits: `connect` is emulated (sends go to the peer,
    other senders' datagrams are dropped; no ICMP errors),
    `reuseAddr` / `ipv6Only` / `setMulticastInterface` / buffer sizes /
    IPv6 hop limits are validated but not applied, no source-specific
    multicast. Fixtures in `testdata/node/dgram/` (`tests/host_dgram.rs`).
  - **`cluster`** (lazy; `js/cluster.js` + `src/host/cluster.rs`):
    `fork` over `child_process.fork` + IPC (`NODE_*` messages go to
    `'internalMessage'`), `Worker` on both sides, `settings` /
    `setupPrimary`, the `fork` / `online` / `listening` / `message` /
    `disconnect` / `exit` / `setup` events, `cluster.disconnect`. Shared
    servers: a worker's TCP `listen` (any `net` / `http` / `https`
    server, not `exclusive`) asks the primary, which binds each address
    once and hands connections round-robin to the workers — by
    **proxying** each to a private loopback listener of the worker (a
    token-checked preamble carries the client's real addresses), since
    std has neither descriptor passing nor `SO_REUSEPORT`. Works the same
    on every OS; costs one extra hop through the primary. UDP and
    Unix-socket servers bind in the worker. `tests/host_cluster.rs`.
  - **`http2`** (lazy, like the other networking modules): the protocol in
    Rust (`src/host/http2/`) — HPACK (RFC 7541: static and dynamic tables,
    size updates, Huffman both ways; Appendix C as unit tests) and an
    I/O-free RFC 9113 connection (HEADERS + CONTINUATION, padding both
    ways, PRIORITY length-checked and ignored as Node 22's nghttp2 does
    (RFC 9113 deprecates the RFC 7540 scheme; a stream depending on itself
    fails the session), the stream state machine, connection
    and stream flow control both ways, SETTINGS with acknowledgements and
    custom parameters, PING, GOAWAY, RST_STREAM, PUSH_PROMISE both ways,
    ALTSVC and ORIGIN frames, the peer's `maxConcurrentStreams` queuing
    requests and pushed responses (promises go out, the HEADERS wait), DATA
    framed on a scheduled write so END_STREAM rides the last DATA frame
    where nghttp2 puts it, writes queued behind one in flight or corked
    handed over through the stream's `_writev` and framed together as
    Node's are (a stream is corked until it has an id, as Node's, so a
    request's early writes go out in one DATA frame), the §8 header checks
    on what it receives) —
    under Node's API
    in `js/http2.js` over node:net / node:tls sockets: `createServer` (h2c,
    prior knowledge), `createSecureServer` (ALPN `h2`; `allowHTTP1` hands
    HTTP/1.1 clients to node:http; `unknownProtocol` /
    `unknownProtocolTimeout`; `origins`), `'session'` / `'stream'` /
    `'request'` with `Http2ServerRequest` / `Http2ServerResponse`,
    `respond` / `write` / `end` / `additionalHeaders` / `waitForTrailers` +
    `sendTrailers`, `respondWithFile` / `respondWithFD`, `close(code)`,
    server push (`pushStream`, `pushAllowed`, `createPushResponse`; the
    client's `'stream'` / `'push'` events, `enablePush`), `altsvc()` /
    `origin()` and the client's `'altsvc'` / `'origin'` events and
    `originSet`; `connect` (`http:` / `https:`, TLS options such as `ca` /
    `rejectUnauthorized` passed through), `request` with `'response'` /
    `'headers'` / `'trailers'`, `priority()` and the `weight` / `parent` /
    `exclusive` / `silent` options (validated with Node's errors, then
    ignored: Node 22 sends no PRIORITY, keeps no dependency tree, emits no
    `'priority'` event and reports weight 16), `ping`, `settings`, `goaway`, `close` /
    `destroy` (a last GOAWAY and no RST_STREAMs, as Node, so both sides
    closing at once end their streams as Node's do), `state`,
    `localSettings` / `remoteSettings` (with `customSettings` /
    `remoteCustomSettings`), `session.socket` and the compatibility
    `req.socket` as Node's guarding proxies
    (`ERR_HTTP2_NO_SOCKET_MANIPULATION`, `ERR_HTTP2_SOCKET_UNBOUND`);
    receive-side flow control as Node does it (the connection window given
    back on arrival, a stream's as its reader takes the data, so a paused
    or unread stream stalls its sender at the window); the limits
    `maxHeaderListSize` / `maxHeaderListPairs` (ENHANCE_YOUR_CALM),
    `maxSendHeaderBlockLength` (`'frameError'`, nghttp2's size estimate),
    `maxSessionMemory` (megabytes of 10^6 octets; new peer streams and
    promises refused with ENHANCE_YOUR_CALM past it or past our
    `maxConcurrentStreams` counting streams both ways, as Node's
    CanAddStream; `maxSessionRejectedStreams` plus Node's two failing the
    session), `peerMaxConcurrentStreams`,
    `paddingStrategy` (`selectPadding` accepted and never called, as in
    Node 22, whose CALLBACK strategy is ALIGNED); `constants`, `getDefaultSettings`,
    `getPackedSettings` / `getUnpackedSettings`, `sensitiveHeaders` (sent
    never-indexed), Node's `ERR_HTTP2_*` errors. Checked against Node 22
    both ways (kataan client ↔ node server, node client ↔ kataan server,
    h2c and TLS, push and a paused download). Gaps: `maxSessionMemory`
    counts the session and its streams at costs calibrated on Node 22 (a
    1 MB and a 2 MB session refuse the same stream Node's do), queued
    output and the HPACK tables, not nghttp2's actual allocations, so other
    limits or loads drift from Node's by a few percent; END_STREAM after a
    write issued from a write's completion (in a later send round) still
    rides that write's DATA frame where nghttp2 sometimes sends it on an
    empty frame of its own (its send rounds are not modelled exactly; the
    payload sizes match); the input is parsed whole before
    its events reach the script, so a `stream.state` read from a handler
    may already reflect frames later in the same read, where Node's
    callbacks run mid-parse; a session failed by nghttp2 itself (a
    malformed frame) also emits `'error'` where Node's only closes.
  - **Tests**: `tests/host_net.rs` over `testdata/node/net/` — every fixture
    serves itself on `127.0.0.1:0` and prints only port- and
    timing-independent lines; `.expected` recorded from Node 22 (round
    trips and event order, half-open sockets, idle timeouts, refused /
    in-use errors, 50 concurrent connections, an 8 MiB transfer stalled by
    a paused reader, HTTP framing on the wire incl. pipelining and
    trailers, keep-alive reuse, 100-continue, upgrade, response
    backpressure, HTTP 408s on `headersTimeout` / `requestTimeout` and
    `maxRequestsPerSocket` drops, TLS 1.3 with a test CA and its failure
    codes, client certificates (a second test CA, `certs/gen-client-certs.sh`),
    PKCS#12, session resumption, STARTTLS and TLS over a Duplex or a socket
    path, certificate / cipher / keying-material details and encrypted keys
    (an RSA test CA, `certs/gen-rsa-certs.sh`), TLS 1.2 renegotiation,
    its limits and its certificate options, key-exchange groups (`tls-kex-pq.js`, the post-quantum
    hybrid, recorded from Node 24), https through the agent,
    readline over streams and a stdin
    pipe, dns lookups and queries, Unix-domain sockets, ESM imports);
    `tests/host_http2.rs` over its `http2*.js` fixtures (h2c and TLS;
    flow control, padding, write batching and END_STREAM placement
    observed by a raw-socket peer, push and push past the client's limit both ways, priorities,
    ALTSVC / ORIGIN, the socket proxies, limits, shutdown ordering).
  - **Gaps**: no Windows named pipes (`ERR_NOT_SUPPORTED`); std offers no `SO_KEEPALIVE` / backlog / `IPV6_V6ONLY` / `SO_REUSEPORT`
    control, so `setKeepAlive` is accepted but not applied, `backlog` is
    the OS default (128), and a server without a host binds `::` (dual
    stack where the OS defaults to it) or, on Windows, `0.0.0.0`; sockets
    get `TCP_NODELAY` by default; no `autoSelectFamily` racing (addresses
    are tried in order). TLS: purecrypto's server always
    verifies a client certificate it receives (no equivalent of OpenSSL's
    accept-anything verify callback), so `requestCert: true,
    rejectUnauthorized: false` admits clients without a certificate
    (`authorizationError` `UNABLE_TO_GET_ISSUER_CERT`) but refuses an
    untrusted one in the handshake (`tlsClientError`) where Node lets it
    in with `authorized === false` — purecrypto's `ClientAuth` is only
    `roots` + `required`, and its `CertificateVerifier` runs after the
    built-in chain validation succeeded and can only reject; it lacks an
    optional-verification mode (a client-auth policy that records the
    chain-validation failure instead of aborting, and exposes it — e.g. as
    `Connection::peer_verification_error()` — for `authorizationError`).
    purecrypto's resumable sessions have no serialized form, so a
    `getSession()` / `'session'` buffer is a token valid in this process
    only (another process's falls back to a full handshake), a server's
    `getSession()` is a token that resumes nothing, a server sends one TLS
    1.3 ticket (OpenSSL two; purecrypto has no ticket-count setting), and
    `getTLSTicket()` is `undefined`. purecrypto exposes neither the
    Finished messages nor the peer's `signature_algorithms`, so
    `getFinished()` / `getPeerFinished()` are `undefined` and
    `getSharedSigalgs()` is `[]`. Renegotiation: what a purecrypto server
    asks of the client is fixed when the connection starts, so a
    renegotiation started by `renegotiate({ requestCert: true })` sends no
    `CertificateRequest` (the client presents nothing: `authorized` false,
    `UNABLE_TO_GET_ISSUER_CERT`), and one with `requestCert: false` on a
    server created with `requestCert` still asks. Node 22 shows the same by
    default — its server-initiated renegotiation resumes the client's
    session, which carries no new certificate exchange (`tls-reneg.js`
    records it) — but differs where OpenSSL runs a full handshake
    (`SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION`, or a client that
    offers no session, such as a Kataan one: purecrypto never resumes on a
    renegotiation), where certificate-on-demand works. Missing upstream: a
    per-connection client-auth setting for the next TLS 1.2 handshake — e.g.
    `Connection::set_client_auth(&mut self, auth: Option<ClientAuth>) ->
    Result<(), Error>` on a TLS 1.2 server, taking effect for the next
    renegotiation it starts or accepts (whether a `CertificateRequest` is
    sent, its CA list from `auth.roots`, and `auth.required`), refused with
    `InappropriateState` mid-handshake — together with the
    optional-verification mode above, so `rejectUnauthorized: false` admits
    an untrusted certificate there too.
    `ecdhCurve` on a TLS 1.2 *server* has no effect, nor on a client capped
    at TLS 1.2 (purecrypto 0.10.8: `Config::key_exchange_groups` is inert
    on TLS 1.2 — the 1.2 server picks from its fixed `GROUPS_12` order,
    x25519, P-256, P-384, P-521, and a 1.2-only client offers that list;
    a client that also offers TLS 1.3 sends the configured list and is
    held to it). What is missing is a TLS 1.2 group setting: the 1.2
    engines honouring `key_exchange_groups` (server preference order and
    the 1.2-only client's `supported_groups`). `x448` is not implemented
    by purecrypto (dropped from the default list, refused in `ecdhCurve`).
    `ciphers` knows purecrypto's nine AEAD suites; a list of OpenSSL
    keywords (`HIGH`, …) means the default set. No RC2-encrypted (legacy) PKCS#12 files, and `authorized` is
    `false` whenever
    verification is off (the chain is then not checked at all); purecrypto
    has no TLS half-close, so `end()` on a TLS socket whose peer is still
    sending closes TCP's write side without a `close_notify` (sent once
    both directions are done); `dns` queries do no EDNS0, DNSSEC, search
    domains or `resolv.conf` `options` (timeout / attempts / ndots), and
    Windows uses `127.0.0.1` unless `setServers` says otherwise; readline
    does no
    in-line editing, history recall or completion on a TTY (input is
    processed as a plain stream).

### 4.6 CLI / runtime ergonomics (the Bun/Deno bar)

`kataan run file.{js,mjs,cjs,ts,mts,cts}`, a REPL, `--eval`/`-e`, reading from
stdin, source-map-aware stack traces, a permissions/sandbox story, a
**built-in test runner** and TS/JSX transpile-on-load (Bun/Deno's
differentiators).

**Compiled scripts + code cache (2026-12-06).** `kataan compile x.js -o
x.ktbc` writes a hosted script artifact (`--bare`: the old bare-tier one) that
`kataan run x.ktbc [ARGS]` runs with the full host, loading bodies lazily;
`kataan run --cache-dir DIR x.js` (or `KATAAN_CACHE_DIR`) reuses a plain
script's bytecode across runs — a 1 MB script starts in 35 ms instead of
109 ms (§2.3 has the details, `KATAAN_CACHE_TRACE=1` reports hits).
**Modules too (2026-12):** the same cache holds every ES module, CommonJS
module (TypeScript by its stripped text) and bundled `node:` prelude a run
loads, as relocatable units naming no path: 300 CommonJS modules 147 → 76 ms,
300 ES modules 79 → 52 ms, an empty `.cjs` / `.mjs` entry 149M → 30M
instructions (`bench/cache.sh`; §2.3).

**Status (2026-12-06) — one host for every entry.** `kataan run` (and its
`eval` / `nbrun` / `hostrun` aliases, files and `-e`) gives a plain script the
same host as a module entry: web globals, `process` / `Buffer` / `path` / ...,
timers, `fetch` + web streams, `crypto`, the Node half of `process`, the event
loop with `beforeExit` / `exit`, `process.exitCode`, and streaming stdout /
stderr (`src/host/stdio.rs`) — output appears as it is written, not at exit.
Startup is unchanged (`kataan run empty.js` ~2.2 ms before and after, best of
40; 5.5M instructions vs 4.7M with no host at all, 6.8M with the whole host
eager; `bench/run.sh` rows unchanged) because `src/host/lazy.rs` defers the
groups that evaluate JS preludes: `crypto`, `fetch` + streams, `DOMException`
and `AbortController` / `AbortSignal` start as accessors on an object spliced
into the global object's prototype chain that install their group on first
read or write, and `process`'s Node half sits behind a `Proxy` in `process`'s
prototype chain that installs the core modules on the first lookup missing
`process`'s own eager properties. An installer never replaces a global the
script defined first. CommonJS / ESM entries defer the same groups except
`process` (startup ~24 → ~18 ms). Divergences until a group is installed:
reflection (`Object.getOwnPropertyNames(globalThis)` lacks its names) and timer
handles, which are numbers until `process`'s Node half is installed.

**Landed — TypeScript type stripping on load** (`src/ts_strip.rs`, alloc-only,
so the `no_std` core has it too). Node's "erasable syntax" model: type syntax
is replaced by whitespace, so every kept token keeps its line and column and
no source map is needed; an erased statement leaves a `;` so ASI cannot fuse
the lines around it. It is a self-contained walker over JS + TS syntax with
its own parser-driven scanner (so `/` and `}`-in-templates are decided by the
grammar, not a heuristic); the JavaScript lexer/parser are untouched.
TypeScript's look-ahead ambiguities are resolved the way `tsc` does, by
speculative parsing with rollback (memoised for arrow heads): `f<T>(x)` vs
`a < b > (c)`, typed arrows vs parenthesised expressions, `a ? (b) : c => d`,
`infer X extends C ?`. Erased: annotations (incl. `this` parameters,
definite `!:`, optional `?`), interfaces, type aliases, `declare` (incl.
`declare global` / `declare module`), generics on declarations / calls /
`new` / tagged templates / instantiation expressions, `as` / `satisfies` /
non-null `!`, `<T>expr` assertions (`.ts` has no JSX), `import type` /
`export type` / type-only specifiers, `implements`, access modifiers,
`readonly`, `abstract`, `override`, `declare` fields, index signatures,
overload signatures (bodiless functions and methods), type-only namespaces.
- **Runtime-meaning constructs are supported, not rejected** (like Node's
  `--experimental-transform-types`, unlike its default strip-only mode),
  rewritten in place without adding lines: `enum` / `const enum` (an IIFE
  with numeric reverse mappings; members may name earlier members),
  **parameter properties** (field declarations first, `this.x = x` after the
  top-level `super(…)` in a derived class), and `namespace` / `module` with
  values (exported `function` / `class` / `const` / `enum` / nested
  namespaces become properties; merging with a function, class or enum of
  the same name). `import x = require("m")` → `const`, `export = v` →
  `module.exports =`.
- **Rejected with a clear error**: `import x = N.y` aliases, `export import`,
  exported `let`/`var` or destructuring inside a namespace (`tsc` rewrites
  their later writes; erasure cannot), `.tsx` (JSX). Decorators are passed
  through to the JS engine, which applies them with the standard (TC39)
  semantics (no legacy `experimentalDecorators` semantics).
- **Loading**: `.mts` is ESM, `.cts` CommonJS, `.ts` follows `package.json`
  `type` and then syntax detection on the stripped text (a `.ts` file with no
  module syntax runs as CommonJS, as in Node, not as a classic script). The
  resolver also probes `.ts` / `.mts` / `.cts` and `index.ts`, and a missing
  `./x.js` falls back to `./x.ts` (the `tsc` convention — a Bun-style
  leniency Node lacks). `kataan strip FILE` prints what runs.
- **Verified** against Node 22's `module.stripTypeScriptTypes` on ~25 000
  real-world `.ts` files (effect, zod, viem/ox, puppeteer, xterm, …):
  identical output modulo whitespace/`;` on every file Node accepts; of the
  files Node's strip mode rejects, the ones kataan strips all pass
  `node --check` except decorator users (Node has no decorators) and
  isolated-modules violations (`export { SomeType }` without `type`).
  Fixtures in `testdata/ts/` (`tests/cli_ts.rs`) were recorded from
  `node --experimental-strip-types` / `--experimental-transform-types`.
- **Gaps**: no type checking (by design); no JSX/`.tsx`; legacy
  `experimentalDecorators` / `emitDecoratorMetadata`; a few `tsc`
  ASI-sensitive edge cases where erasure would let the next line continue an
  expression (the common ones — a statement ending in an erased type — get an
  explicit `;`; a multi-line arrow return type moves the `=>` up); columns
  shift on the lines rewritten for enums / namespaces / parameter
  properties.

**Landed — built-in test runner.** `node:test` (`src/host/js/test.js`):
`test` / `it`, `describe` / `suite`, `before` / `after` / `beforeEach` /
`afterEach` (module, suite and `t.*` level), `skip` / `todo` (options,
`.skip` / `.todo`, `t.skip()` / `t.todo()`), subtests (`t.test`), async and
`done`-callback tests, `timeout`, `t.plan` + `t.assert`, `t.diagnostic`,
`t.signal`, `mock.fn` / `mock.method`; Node's `spec`-reporter layout and
`process.exitCode = 1` on failure, so `kataan run x.test.js` behaves like
`node x.test.js`. `kataan test [paths]` discovers files like `node --test`
(`*.test.*`, `*-test.*`, `*_test.*`, `test-*.*`, `test.*`, anything under
`test/`; `.js/.mjs/.cjs/.ts/.mts/.cts`; skipping `node_modules` and
dot-directories), runs each in its own process, sums the per-file summaries,
and exits 1 on any failure; `--filter` / `--test-name-pattern` /
`--test-skip-pattern` select tests by name. `--test-only` follows Node:
`test.only` / `it.only` / `describe.only` / `suite.only` / `{ only: true }`
(without the flag they run like any test); with it, top-level tests and
suites without `only` are skipped (`# 'only' option not set`), an `only`
suite runs all its tests unless some set `only`, a suite holding an `only`
test runs just those, and an `only` test runs all its subtests unless it
calls `t.runOnly(true)`. `--test-reporter=tap` (or `tap` after a space;
`spec` is the default) prints Node's TAP version 13 layout — `# Subtest:`,
indented subtests with their plans, `ok N - name # SKIP/TODO`, YAML blocks
(`duration_ms`, `type: 'suite'`, `failureType`, `error`, `code`), the
top-level points of every file renumbered into one stream, and the `# tests`
… `# duration_ms` totals (`KATAAN_TEST_REPORTER=tap` for a file run
directly). Tests: `tests/cli_test_runner.rs` over `testdata/testrunner/`.
Gaps: no JUnit / dot reporters, coverage, watch mode, snapshot testing,
`mock.timers` / `mock.module`, or parallel files; a test's uncaught
asynchronous error (outside its promise) is not attributed to it.

**Stack traces (2026-12-06).** `Error.prototype.stack` carries V8-format
frames — `Name: message` then `    at f (file:line:col)`, `at new C`,
`at Type.method`, `at Object.<anonymous>` for a CommonJS body, `at
file:///…mjs:l:c` for module top level, eval / `Function` code at
`<anonymous>:l:c` — with `Error.captureStackTrace(obj, fn)`,
`Error.stackTraceLimit` (default 10) and `Error.prepareStackTrace` with
`CallSite` objects. The compiler marks each run of ops with the position
V8 reports for it (`src/nbvm/srcpos.rs`; KTBC v6 carries the tables);
every VM activation keeps a frame record in the realm, and an error copies
up to `stackTraceLimit` of them (function id, pc, receiver) — nothing is
formatted until the first `stack` read, which renders and keeps the text
(`src/nbvm/stack_trace.rs`, `src/nbexec/error_stack.rs`). Compiled code's
frames are recovered from the ops it hands back (a registry of compiled
bodies maps an op to its function, pc and inlined callees), so default
tiering and `KATAAN_JIT=eager` give the interpreter's stacks. CommonJS
positions are the module file's own (the wrapper's two lines subtracted);
TS stripping keeps columns. Uncaught errors print the source line, a caret
and the stack. Cost: `new Error()` in a hot loop ~1.3–1.45× and
`try { throw new Error } catch {}` ~1.35× of before; `bench/run.sh`
unchanged. Tests: `tests/stack_traces.rs` over `testdata/stack/` (frames
line-for-line against Node 22, interpreted / default / eager).

**Stack traces, the V8 gaps closed (2026-12-07).**
- *Async frames*: a promise job that resumes an async function notes its
  frame cell (`Realm::vm_resumed`); a capture follows the cell's result
  promise to the one `await` registered on it (`at async f`, at that
  `await`, with the method's receiver: `at async K.n`), on through
  `Promise.all` / `allSettled` / `any` element reactions (`at async
  Promise.all (index i)`) and promises resolved with another (an async
  function returning a promise). Reads only reactions: nothing runs.
- *Built-in frames*: a built-in called while VM code runs gets a `NATIVE`
  frame record — the host's call / construct dispatch, the VM's own loops
  (array higher-order methods, Map/Set `forEach`, `replace`, `Array.from`,
  `new Set`, `JSON.*`, `Object.keys/values/entries`, `String`) and every
  generator resumption (`at g.next`) — rendered as V8's (`at Array.map
  (<anonymous>)`, `at new Promise`, `at JSON.parse`, `Function.from`,
  `String.replace`); none for `call` / `apply`, `Reflect.apply/construct`,
  the `Error` constructors, `new Array` or operators (`+x`, a template).
- *Eval origin*: eval and `Function(…)` code records where it was compiled
  (`at eval (eval at f (file:l:c), <anonymous>:l:c)`, nested evals naming
  the outer origin; `CallSite.getEvalOrigin`), cached per call site.
- *Columns*: a binary operator / `in` / `instanceof` and an assignment at
  the operator token (`srcpos::SEEK_OP`), a template substitution at the
  substitution, a unary operator at itself, `GetIterator` at the iterable
  and a for-of step at its binding, an object pattern's check at its first
  property, a class heritage at the heritage, a reserved-word method call
  at its paren; ops that may run user code without being calls note their
  site, so a callee's caller no longer shows a stale position.
- *Compiled call chains*: a compiled property site's get / set helper notes
  its inline cache (site word tagged `0b11`), so a getter / setter it runs
  — and a caller compiled code entered natively — keep their positions;
  a run of activations compiled code entered natively with no record of
  their own (a chain several levels deep, where no op is handed back) is
  read off the register stack's native-call headers at capture, each
  checked to call the one inside it; the aarch64 baseline body's own site
  tables now answer `call_pcs_to` / `cache_site_pc` (macOS arm64 lost
  those frames). Bench instruction counts unchanged.
- *Uncaught errors*: a plain script's (the CLI fast path) print Node's
  report too; the caret goes under the throw (`Realm::vm_throw_at`, a
  rethrow's included; a module's, as Node, under the error's first frame);
  a namespace receiver is `Module` (`@@toStringTag` naming).
- *Source maps*: `kataan run --enable-source-maps` (also from
  `NODE_OPTIONS`) maps frames through a script's `//# sourceMappingURL=`
  map (beside it or an inline `data:` URL; revision 3, Base64 VLQ,
  `nbvm::source_map`), and an uncaught error's source line too.
Cost: `new Error()` / throw–catch loops +2.6% instructions; `bench/run.sh`
unchanged. Fixtures: `async`, `builtins`, `eval`, `columns`, `compiled`,
`uncaught/`, `sourcemap/` under `testdata/stack/`.
**Stack traces, more V8 gaps closed (2026-12-07).**
- *Inlined frames*: a compiled activation's helpers note its register
  window with the op site (`Realm::vm_site_regs`, per record
  `FrameRec::regs`); a capture reads each inlined activation's receiver
  and callee from the call op its `InlineGuard` inlined (bounds-checked
  against the live register stack), keeping a callee only when it is a
  closure of the inlined function; a method's name is the receiver's
  data property holding such a closure, looked up when the trace is
  formatted (none: no receiver shown): `at P.b`, `at Q.b` for a
  subclass's instance, `at Object.m`, `at new V`, `at get g`
  (`inlined.cjs`).
- *Plain scripts*: the CLI's classic-script fast path names its origin
  `OriginKind::NodeScript`, whose top level shows as Node's CommonJS
  wrapper, `at Object.<anonymous> (file:l:c)` (`plain.js`).
- *Source maps*: an index map's `sections` flatten into one map; an
  uncaught error's original line comes from `sourcesContent` when the map
  carries it (`sourcemap/index.cjs`, `sourcemap/content.cjs`; Node 22's
  `--enable-source-maps` reads no index map, so `index.cjs.expected`
  follows its `module.SourceMap#findEntry`).
- *Fix*: the compiled-body registry kept freed bodies' entries; one that
  started inside a live body's later-allocated bytecode hid that body's
  later ops, whose frames lost their position (seen on Windows CI:
  `esm.mjs`'s top-level method calls under `KATAAN_JIT=eager`). A
  registration drops the entries it overlaps and a lookup passes dead ones.
Cost (instructions, cachegrind): interpreted `new Error()` / throw–catch
loops and call-heavy code +0.2–0.6% (one more word per frame record);
with the erroring callee inlined into a hot compiled caller, `new Error()`
+5% and throw–catch +3.6% (the register reads at capture). Fixtures:
`plain.js`, `inlined.cjs`, `sourcemap/index.cjs`, `sourcemap/content.cjs`.

**Stack traces and error messages, the last gaps closed (2026-12-07).**
- *Natively entered methods*: a method compiled code enters by a native
  call (not inlined, no record) shows as V8's, `at P.far` (`at new W` for
  a construct): at capture, its receiver is read off its caller's register
  window at the call site that entered it — a natively entered caller's
  window from its header, the record's from where the callee's header or
  window begins (less the caller body's window size) — and kept, when the
  trace is formatted, only if it holds the method (`GUESSED_RECEIVER`). A
  call made from a callee the record's body inlined gives that inlined
  activation's frame too (`at R.mid`). A capture looks each call site up
  once (`stack_trace::CallerSite`). Nothing is added to the call sequence.
- *Destructuring columns*: an object pattern's check at its first
  property's target, each property read at its property, an array
  pattern's step (and what it binds) at its element — declarations,
  assignments, parameters, `for-of` heads; `super(…)` at `super`.
- *Spreads*: a method a spread call entered names its receiver (the call's
  `this` register). The pc-map case the last round noted did not
  reproduce: `spread.cjs` (spread calls of methods, constructors, `super`,
  tail calls; iterators; non-iterables; frames below spread callees) gives
  Node's stacks in all three tiers.
- *Source maps*: an index map's sections in the `url` form are read beside
  it (or from a `data:` URL), their sources relative to them.
- *Error messages*: engine-thrown errors name the expression at fault, as
  V8's do — the compiler notes per op range the source text a failure
  names (`nbvm::msg_hint`: callee, iterable, destructured value, TDZ
  binding; kept with the positions, in the KTBC debug section), and the
  unwinding through the failing op rewrites the plain message (only when
  it is exactly the form that op makes): `o.a.nope is not a function`,
  `fn(...) is not a function`, `(0 , o.nope) is not a function`, `x is not
  a constructor`, `o.a is not iterable`, `f is not a function or its
  return value is not iterable`, `Spread syntax requires
  ...iterable[Symbol.iterator] to be a function`, `Cannot destructure
  property 'a' of 'u' as it is undefined.`, `Cannot access 'x' before
  initialization`. Built-ins: V8's value descriptions (`number 1 is not a
  function`, `object is not iterable (cannot read property
  Symbol(Symbol.iterator))`, `Iterator result 1 is not an object`),
  incompatible receivers, read-only / non-extensible / getter-only writes
  and deletes with `#<Object>`, prototype values, `Cyclic __proto__ value`,
  revoked proxies naming the trap, weak keys, `Constructor Map requires
  'new'`, RangeErrors naming the value, BigInt mixing, private members,
  class heritage, `JSON.parse` (the position with line and column, or the
  token in context: `nbexec::json_msg`), `JSON.stringify`'s cycle path,
  RegExp flags and reasons, and `eval` / `Function` / module syntax errors
  (`Unexpected token '}'`, `Identifier 'a' has already been declared`, …:
  `Error::js_message`). Fix: a destructuring declaration without an
  initializer (`let [a];`) is the early SyntaxError it should be.
Cost (instructions, cachegrind, against 631fc1a3): `bench/js` call-heavy
programs ±0.01%, `json` +0.13%; `new Error()` loop +1.25%, throw–catch
+0.7%, `new Error()` in a natively entered hot method +0.75%; a hot loop
of engine-thrown errors +10% (`x.a.b` on `{}`) to +30% (`o.nope()`, whose
message is rewritten). Fixtures: `native.cjs`, `dstr.cjs`, `spread.cjs`,
`messages.cjs` (recorded from Node 22), `sourcemap/url.cjs`.
Gaps (left after the rounds below): a few parser reasons with no V8
counterpart (kept as the parser words them, see *Messages, the rest*). *Natively entered methods, re-checked
(2026-12-08):* the gap noted here — a method whose caller's compiled bodies
differ in window size, or which it entered from several sites, showed no
receiver — is closed by the register-stack walk (`jit_tier::native_path`,
under "Stack traces of compiled code" in §5): the `CallerSite` fallback no
longer runs in any fixture, and probes (one method from two sites of a
caller, receivers of two classes, callers of different window sizes,
constructs from two sites, three-level chains entered from two sites each,
spreads, getters, `.call`, recursion, a caller recompiled after a type
change, `map` callbacks; CommonJS and ESM) print Node 22's stacks in all
three tiers. What is left is a *tie*: the walk ranks a caller body's call
sites that cached the callee by how well its registers fit (callee
register, arguments against the callee's parameters), and when two sites
fit equally with the same callee window (a caller's headerless calls all lay
the callee's window at its top) it takes the first, which can be wrong —
`rc.down(2, i - 1) || rc2.down(3, i)` with `down` recursing shows `at
Rec.down` and the first call's column under default tiering where Node shows
`at Rec2.down` and the second's. There is no sound fix from what the
register stack holds: a native call records no site (no return address
there; a headerless call no header), argument temporaries are reused
between sites, and a callee's `this` register is filled only when its body
reads `this`. Reporting ties as unknown instead would drop positions that
are right today (`messages.cjs` alone has 39 ties, each resolved as Node
does). The sound fix is for the call sequence to record its site — one store
per native call, headerless ones included, of the call op's site word where
a capture finds it — a change to the JIT's call paths (`src/jit/call_seq.rs`,
the aarch64 generic body) with a per-call cost, not made here.

**Errors' own `stack`, native `inspect` of errors, syntax-error reports
(2026-12-08).**
- *Own `stack` (V8's shape)*: under a Node host
  (`Interp::set_v8_error_stack`, turned on by `host::node::install`) every
  error — native errors, `AggregateError`, engine- and host-thrown ones,
  `DOMException`, WebAssembly errors, `structuredClone` copies — has an own
  `stack` accessor as its first own key (`['stack', 'message', ...]`),
  the getter / setter pair `Error.captureStackTrace` installs (anonymous,
  shared), and `Error.prototype` has none. The trace is still captured raw
  and rendered on the first read (`Error.prepareStackTrace` runs then, as
  in V8); the setter takes any value, frozen errors included; `delete
  e.stack` leaves `undefined`; an error made while `Error.stackTraceLimit`
  is no Number reads `undefined`. **Test262 conflict:** the
  error-stack-accessor proposal's tests (`built-ins/Error/prototype/stack/`:
  no own `stack`, an inherited accessor whose setter takes only strings and
  makes an enumerable data property) contradict V8, so the bare engine
  (Test262's runs) keeps the proposal's shape and only a Node host takes
  V8's. Node 22 shows an accessor, not the data property newer V8s make.
  `DOMException`'s `name` / `message` / `code` are prototype getters over
  private state, as Node's (own keys: `stack`, a `cause`).
  Cost (cachegrind instructions): making an error now looks its
  constructor up once per realm (`Interp::error_ctor_cached`), so `new
  Error()` and throw–catch loops cost less than before: −4.9% / −9.1%.
- *`util.inspect` of errors natively* (`inspect_fast.rs`): `formatError`,
  `improveStack`, the frames shared with a cause folded, `[cause]` /
  `[errors]`, own extra keys, cycles — for an error whose `stack` read runs
  no code (kept already, or rendered here with no
  `Error.prepareStackTrace` and data `name` / `message`); anything else
  (getters, a hook, a proxy) is the JS formatter's, whose duplicate-key,
  regex and null-prototype depth-cut forms now match Node's too. Per call
  (µs, before → after [Node 22]): an error 5.0 → 2.2 [0.9], with `code`
  6.4 → 2.2 [1.3], nested with a cause 17.5 → 3.9 [3.5]. 12 000
  generated cases (30 seeds) match Node byte for byte; with real frames
  the native and JS formatters agree (`testdata/node/inspect/errors_gen.js`).
  A null-prototype error cut at the depth limit is named by the native
  class that made it, as V8 keeps it (`[URIError: null prototype]`, a
  stack overflow's `[RangeError: …]`, a subclass's instance `[Error: …]`):
  [[SetPrototypeOf]] notes the class when an error leaves its intrinsic
  prototype (`ERROR_CLASS`), so making an error costs nothing more
  (`null_proto.cjs`). A `DOMException` (a class over `Error` here, a
  plain class in Node) prints as an object named by its class there
  (`[DOMException: null prototype] {}`), through the prelude's brand
  check (`DOM_BRAND_SLOT`).
- *Syntax errors in files*: `kataan run` of a plain script, a CommonJS
  module (entry or `require`d — its `SyntaxError`'s stack is decorated
  with the context, as Node's), TypeScript or an ES module (by its URL)
  prints `file:line`, the line, carets under the token (one per UTF-16
  unit, none at end of input), a blank line, `SyntaxError: <V8 message>`;
  exit 1 (`uncaught/syntax*`). *Frames under it (checked against Node
  22.13, 2026-12-10)*: Node lists its loader's frames there — `at wrapSafe
  (node:internal/modules/cjs/loader:1512:18)`, `Module._compile`, …,
  `run_main_module` for a CommonJS entry, the same plus `Module.require` /
  `require` and then the requiring code's frames for a required module, and
  `compileSourceTextModule (node:internal/modules/esm/utils:…)`, …,
  `ModuleJob._link` for an ES module. Matched: the requiring code's frames
  (`at load (…/a.cjs:16:10)`, `at Object.<anonymous> (…)`), uncaught or in
  a caught error's `stack` (`syntax_caught.cjs`). Left out on purpose: the
  `node:internal/…` frames themselves. They name Node's implementation
  functions at its own line numbers, which change between Node releases and
  correspond to nothing here; kataan prints its own loader's frames
  (`at loadKey (node:internal:89:16)`) where the error crosses the
  JavaScript side of the CommonJS loader, and none for a plain-script or ES
  module entry, which is compiled before any JavaScript runs. (Node's nine
  loader frames also count against `Error.stackTraceLimit`, so with the
  default of 10 a required module's report shows only the nearest
  requiring frame where kataan shows more.)
- *Messages*: a private method's / accessor's brand check names its class
  (`Receiver must be an instance of class P`, `Receiver must be class Q`,
  `anonymous`), writes and missing accessor halves name the member,
  `#x in 1` names both; `Function.prototype.call` / `apply` on no function
  name the script call that reached them (`Reflect.apply is not a
  function`); `await` outside an async function, misplaced / initialized
  rest parameters, non-binding arrow parameters, `for await` outside an
  async function: V8's messages and positions; `2n ** -1n` reads Node
  22's `undefined must be positive`.
- *Messages, the rest (2026-12-08)*: `Function.prototype.call` / `apply` /
  `bind` check a non-callable receiver before boxing it: the call that
  reached them (`fcall is not a function`, `f.bind(...) is not a
  function`), else, from a built-in, the value (`[1].map(fcall)`:
  `undefined is not a function`; `apply`'s own `Function.prototype.apply
  was called on 7, which is a number and not a function`). Syntax errors:
  of 239 surveyed against Node 22 (`testdata/stack/syntax/`, recorded by
  its `record.cjs`), 165 were worded or placed otherwise; 218 now match
  in message, line, caret column and width — `(await) => 1` in an async
  function (`Unexpected token ')'`) and in an async arrow's own
  parameters (`'await' is not a valid identifier name …`), `missing )
  after argument list`, strict-mode words, class constructors,
  accessors, single-statement declarations, numeric separators, escapes,
  regexp literals and more (`Error::js_message`; the parser's reasons are
  kept). *Re-surveyed (2026-12-08)*: 238 of the 239 match, and the
  fixture (`syntax/cases.txt`, 451 cases) adds rest elements and
  destructuring targets in every position (`Rest element must be last
  element` at an object rest's last token, an array rest from its `...`;
  `Invalid destructuring assignment target` at the first element that is
  no reference), escapes placed as V8 places them (`escape_fault`: a bad
  `\x` / `\uXXXX` from its backslash, `\u{…}` at its first wrong
  character or through the digit past U+10FFFF, legacy octal from its
  second character; a span past its line draws no carets, an empty one
  the indent alone, as Node draws them), invalid tokens (a digit or
  identifier after a numeric or BigInt literal, a stray `@`, a character
  no token starts with), strict-mode reserved words in a class body, a
  module or under a `"use strict"` prologue (the parser keeps a
  `strict_hint` for its messages), `await` as V8's own token (`Unexpected
  reserved word`), `Malformed arrow function parameter list`, and
  `import` / `export` in eval code. Left: `export { a }` compiled as a
  *script* — `vm.Script` in Node; kataan's `parse_program` infers a
  module, as Node's syntax detection does for a `.js` file (where both
  say `Export 'a' is not defined in module`; a `.cjs` file reads
  `Unexpected token 'export'` in both). Kataan prints that detected
  module's report under its path where Node shows its `file://` URL, and
  Node's warning for ESM syntax in a `.cjs` file is not printed. A
  decorator (`@dec class A {}`) parses (V8 has none). Class-set
  operations in `v`-mode regexps keep the engine's reasons (`/[a&&&b]/v`).
  The parser's bug — `({...a,} = 1)` parsed, as did `({...{a}} = 1)` — is
  fixed: object and array literals record their first spread a comma
  follows (`rest_not_last`), an early error once reinterpreted as a
  pattern. A call in tail position names its callee (`() => fcall()`:
  `fcall is not a function`, a built-in it reaches included): the tail
  call path noted no callee hint, and a one-op body (`(h) => h()`) noted
  no site. `util.inspect` shows a `DOMException` with no prototype as
  Node does (`[DOMException: null prototype] {}`: no native error to V8,
  named by its class; a subclass's instance an `Object`).

Still open: a permission model, JSX.

---

## 5. Performance frontier

### 5.0 Algorithmic complexity of the core data structures

Scaling probes (time a construct at *n*, *2n*, *4n*; a ~×4-per-doubling ratio is
quadratic) found several O(n²) paths in constructs that must be linear. **All
five are now fixed** — per-iteration `let` environments, the string `+=` type
test, the global regex match/replace/split path, `Array.prototype.push`/`pop`,
and `Map`/`Set` insert (a lazily-built index from a `SameValueZero`-compatible
key hash to candidate entry indices, dropped on `Relocate`/`delete`/`clear`).

Re-measured 2026-08-05: `Map`/`Set` insert scales linearly to 200 000 (Map
50k/100k/200k = 129/164/368 ms, `Set` of strings 131/222/404 ms, against node
14/27/91 and 18/21/271). The residual is a **~4–9× constant factor**, which is
interpreter dispatch and boxing — §5.1, not a scaling bug.

**The string cluster (2026-08-05) — six more, all fixed.** A second sweep found
that essentially every string operation was O(n) per call:

| n=40 000, n calls | before | after | node |
| --- | --- | --- | --- |
| `s.length` | 3838 ms | 35 ms | ~0 |
| `s.foo` (a *miss*) | 814 ms | 36 ms | ~0 |
| `charCodeAt(i)` | 5534 ms | 46 ms | ~0 |
| `charCodeAt` on a `+=`-built string | 59044 ms | 49 ms | 1 ms |
| `slice(i, i+1)` | 3739 ms | 39 ms | 1 ms |
| `indexOf(x, i)` | 2006 ms | 31 ms | 1 ms |

The causes, in rough order of blast radius: `Realm::string_object_len`
materialized *and* rescanned the string, and is consulted on every property
access (String exotic objects own `length` and their indices); `utf16_len` was
recomputed per call rather than memoized on the rope; UTF-8's variable width
made every indexed read O(i); a `Concat` was re-walked per read; and `concat`
and template literals copied into a flat buffer instead of rope-joining.

Two general tools came out of it. `Rope::is_ascii` — `byte_len == utf16_len`,
exact and O(1) once both are memoized — turns unit indices into byte indices
for the common case. And `Realm::flatten_string` is the **flatten in place**
this section asked for, done at the *cell* level: one flat copy replaces the
tree, so it does not repeat the reverted per-node cache's O(n²) memory (peak
RSS 2.3 MB on the append-and-read-at-every-stage pattern that took 1.5 GB).

What remains here:

- **Residual `push` superlinearity** (~×3.7 after the snapshot fix) and the rest
  of the per-dispatch work in `call_method`.
- **Swept (2026-08-05).** Re-measured at 20k/40k/80k, which separated two real
  quadratics from two false positives — `arr.join` and `JSON.stringify` were
  measurement noise at the smaller sizes. Fixed: **`delete`** was a linear
  `retain` over the dictionary's insertion-order vector (9682 ms → 91 ms for 80k
  deletes), and **built-in iterator `next`** cloned its whole backing buffer
  every step (`Array.from` on an 80 000-char string, 891 ms → 46 ms).
- **String iterator drain — fixed (2026-08-23).** 784 ms -> 58 ms for an
  80 000-char drain, now linear. There are **two** implementations of the
  built-in iterator's `next`: `Interp::gen_iter_next` and an arm in
  `call_method`. They diverge by receiver — an array iterator carries `GEN_ARR`
  and reaches the native path, a `GEN_BUF` iterator (a string's) is intercepted
  by the method-name dispatch first — so fixing the whole-buffer copy in one
  left the other O(n) per step.

  Worth keeping: the four hypotheses eliminated on the way (GC, heap-cell
  locality, `gen_iter_next`, `call_native`) were all *correct* observations that
  led nowhere, because the unexamined assumption was that there was a single
  implementation. The dual-builder rule is usually stated for nbvm vs nbexec; it
  holds within nbexec too.

- **Array methods — fixed (2026-08-05).** `at`/`indexOf`/`lastIndexOf`/`push`
  were each O(n) per call on an 80 000-element array: 3880 / 5573 / 1043 ms
  across 80 000 calls, now 78 / 77 / 78. Three separate causes, each hidden
  behind the previous — a whole-array hole mask built before the `push`/`pop`
  fast path, the `elements_vec` snapshot, and a `HOLE_AWARE_ITER` pre-scan
  ahead of the new fast path. The last was resolved by making hole handling
  *exact* (`HasProperty` + `[[Get]]`) rather than by skipping the scan, which
  also fixed a pre-existing bug where `[,,].at(1)` ignored an inherited
  `Array.prototype[1]` accessor.

  Methods that genuinely iterate (`map`, `filter`, `sort`, …) still take the
  snapshot; that is O(n) work anyway, so it is a constant factor rather than a
  scaling bug.

### 3.14 `await using`: disposal suspends per resource — **done**

`DisposeResources` awaits the result of **each** async disposer, and that await
is now a real coroutine suspension, so the disposers of one scope are separated
by microtask turns and an observer between them sees only the first:

```js
async function f() {
  await using x = { [Symbol.asyncDispose]() { v.push(42) } };
  await using y = { [Symbol.asyncDispose]() { v.push(43) } };
}
f();                       // not awaited
v;                         // [43], and [43, 42] once the microtasks drain
```

The disposal loop is a **resumable state machine** on the coroutine engine:
`Step::Dispose` (`src/nbexec/generator.rs`) holds a `DisposeState` — the
not-yet-disposed resources, the pending `SuppressedError` chain, the abrupt
completion the scope was unwinding, the scope and block label to restore, and
`needsAwait`/`hasAwaited` — and pushes one `Step::AwaitExpr` per async disposer,
resuming into itself. `gen_begin_dispose` is the single entry point for all four
scope exits (normal block/body completion, and the unwinder's `Seq` / `PopScope`
/ body-level arms); a scope with only synchronous `using` resources cannot
suspend and keeps the one-shot `dispose_resources` driver. Two spec details
landed with it: step **3.d** (a sync `using` reached while an `Await` is owed
pays it *before* its dispose method runs) and `GetDisposeMethod`'s
**`@@dispose` fallback wrapper** for the async hint, which resolves with
`undefined` — without it, an `await using` over `{[Symbol.dispose]() { return
neverSettles }}` parks forever.

`staging/explicit-resource-management` is 53/53.

### 5.1 Long-standing performance work

**Measured against node (2026-10-28; last two columns 2026-12-06).** `bench/run.sh 3` runs fourteen
original (clean-room) programs, takes best-of-3 wall clock, and checks each
program's output against node's. Ratios are kataan/node; lower is better.

| benchmark | start of campaign (42796a5) | 8ca64fb | c616086 | 9dc93cb | 1d39450 | ed4765fe | b3f37ff9 | fd93e0a4 | 34d0fff7 | 2e4a59e5 | 0f3ffe48 | f8cde115 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| fib | 19x | 4.5x | 1.6x | 1.4x | 1.3x | 1.3x | 1.2x | 1.4x | 0.8x | 0.8x | 0.7x | 0.6x |
| sort | 20x | 5.0x | 1.8x | 1.7x | 1.5x | 1.0x | 1.0x | 0.9x | 0.9x | 1.0x | 0.9x | 0.9x |
| json | 11x | 3.5x | 2.0x | 1.9x | 1.4x | 1.4x | 1.4x | 1.4x | 1.0x | 0.8x | 0.7x | 0.7x |
| array_ops | 44x | 7.6x | 2.6x | 2.6x | 2.5x | 1.6x | 1.6x | 1.6x | 0.9x | 0.9x | 0.8x | 0.9x |
| loop_arith | 372x | 25.6x | 3.2x | 0.9x | 0.9x | 0.9x | 0.8x | 0.9x | 0.8x | 0.8x | 0.8x | 0.8x |
| richards_like | (quadratic, fixed) | 9.4x | 4.0x | 3.2x | 2.7x | 2.5x | 2.2x | 2.0x | 1.5x | 1.2x | 1.0x | 1.0x |
| string_build | 14x | 7.4x | 4.1x | 3.1x | 2.7x | 2.0x | 1.1x | 1.1x | 1.0x | 0.8x | 0.5x | 0.6x |
| map_set | 400x | 6.6x | 4.6x | 3.2x | 1.4x | 1.4x | 1.5x | 1.2x | 0.9x | 0.8x | 0.9x | 0.8x |
| regex | 18x | 11.5x | 5.1x | 5.1x | 3.4x | 2.6x | 1.4x | 1.4x | 1.0x | 0.9x | 0.8x | 0.9x |
| prop_access | 101x | 9.4x | 7.0x | 5.3x | 2.3x | 1.7x | 1.0x | 1.1x | 1.0x | 0.7x | 1.0x | 0.7x |
| method_calls | 80x | 21.6x | 8.9x | 4.7x | 3.6x | 2.7x | 2.0x | 1.6x | 1.3x | 0.9x | 0.8x | 0.7x |
| closures | 69x | 16.9x | 12.4x | 3.9x | 2.0x | 1.8x | 1.6x | 1.3x | 0.8x | 0.9x | 0.9x | 0.9x |
| objects_alloc | 265x | 16.2x | 13.8x | 7.9x | 6.0x | 3.6x | 1.9x | 1.5x | 1.4x | 1.0x | 0.3x | 0.2x |
| nbody_like | 205x | 28.9x | 21.7x | 15.2x | 9.2x | 5.1x | 2.8x | 3.0x | 1.9x | 1.1x | 1.1x | 1.1x |

These runs are short and whole-process, so they include node's slower startup and warm-up. Steady state is
further behind: with the main loop scaled 4x (890ae8b3, best of 3, kataan/node, node run as plain `node FILE`),
map_set 0.72x, loop_arith 0.91x, regex 0.95x, json 0.95x, method_calls 0.97x, prop_access 1.0x, array_ops 1.0x,
string_build 1.1x, closures 1.3x, nbody_like 1.75x, richards_like 2.2x. (objects_alloc, 0.34x, no longer measures
allocation: its objects are scalar-replaced.) Pattern programs (`bench/run4.sh`, the clean-room `bench/js4`
programs scaled so steady state dominates; best of 7 on a loaded machine, kataan before → after the forwarding
constructor / class field / leave-arm / throw-tail work, node alongside): derived-class construction 5.1x → 3.3x → 3.1x
(default derived constructors inlined, static-key fields added inline; then, f8cde115, more guard memos per way, so
`s.area()` over four classes stops refilling its memo; still behind: the fifth property spills to an `extra` part
(`Object` is one 64-byte cache line with four inline slots), polymorphic reads of the merged variable, minor collections), array-destructuring swap
2.6x → 2.0x (the swap loops promoted, their iterator-protocol fallback a leave arm; the per-iteration iteration
check and a double `%` remain), `switch` dispatch 2.2x → 1.6x (speculative integer versions despite a
`throw new Error` default; the dispatch is still a compare chain, the string pick a hashed memo probe),
`for…in` 0.6x, accessor-heavy loops 0.4x. (2026-12-10, best of 5: swap 1.9x → 1.8x with the iteration check
hoisted (since, the swap's values and temporaries are int registers and its `%` an integer one: `fibPair` 42 → 31
instructions per iteration, `rot3` 22 fewer), `switch` 1.7x → 1.6x with
jump tables (its dense dispatch is well predicted either way; the gain is in instructions: a 32-case switch
−7%, the loop of a 12-case one −7%).)

The main contributors, by landing order:
- number fast paths;
- Map/Set tombstones (the iteration was quadratic);
- global binding slots and a `Box<Realm>` pointer swap at the host boundary;
- object and array literals without descriptor objects, a flat GC mark set, and a 96-byte `Object`;
- persistent and prototype-chain inline caches;
- the machine-code JIT on by default, with a frame-ABI generic tier, OSR, compiled exception handlers, and direct compiled-to-compiled calls;
- for-of over plain arrays and Math computed in the VM;
- warm tier state for host callbacks;
- a hashed shape index;
- since 8ca64fb: a machine-code call sequence into compiled callees with polymorphic call-site caches and a native `new`;
- typed int32/double arithmetic with promoted loop registers;
- an inline heap base and chain-cached method calls in compiled code;
- per-site direct calls to built-in methods;
- the array higher-order built-ins' loops run in the VM;
- JSON shape plans and a byte-level parser;
- unmaterialized regex matches;
- since c616086: method calls follow [[Get]] (by-name dispatch removed);
- inline property slots and compiled object-literal and `this.x` adds;
- an array side-state flag;
- loop variables kept out of closure cells;
- int32 speculation with wrapping expression trees;
- global bindings in registers in promoted loops;
- typed-array index fast paths;
- since fd93e0a4: method callee read before arguments without a slowdown, compiled-in constructor adds, type facts and receiver caches in numeric loops, cross-activation global addresses, numeric-callback array loops, Int-tier predicates, per-way call memos;
- JSON shortest-digit formatting and stringify/parse dispatch, Map/Set site memos and a lean compiled Map/Set helper, one-pass global regex replace/match;
- truthiness-filled receiver caches, inlined base-class constructors and computed-key calls, fewer prologue stores, an inline back-edge poll;
- heap arena pinned in r12/r13, promoted registers in allocating loops, a 9-instruction rooted handle walk, a one-counter native call sequence;
- substring/slice sharing the source buffer, O(1) amortized shift, indexed attribute lists, 2x cheaper realm startup.

As of 72c34b40 (2026-12-06, best of 3 on a loaded machine) fib is 0.6x (10 vs 17 ms; `fib(35)` alone 100 → 81 ms) and the other rows within noise of f8cde115's. As of f8cde115 (2026-12-06), kataan is at or ahead of node on thirteen of the fourteen programs, with every output matching node's; nbody_like (1.1x) is the one left behind. (These short runs moved within noise on a loaded machine; measured alone, `fib(35)` gained 3–6% and derived_class ~9%.) (objects_alloc's 0.3x reflects scalar replacement, not allocation speed.)

Startup is 3–6 ms against node's ~14 ms. (2026-12-07: `kataan run empty.js`
5.71M → 5.07M instructions, `Interp::new` 3.56M → 2.94M — the global object
built as the dictionary it becomes; see §2.3, realm boot.) (2026-12-08: a
CommonJS / ES-module hello world 154M → 35M instructions, ~23 → ~9 ms
against node's 14–16 ms — only `events` and `process` of the `node:`
modules run at startup; see §2.3.)


- **Top-level loops compiled (2026-12-08).** A hot loop at the top level
  of a CommonJS module, a worker script or an ES module ran interpreted
  or worse. A CJS (and worker, and `new Function`) body is built as eval
  code whose free names were `Op::Env` loads, and the generic tier refused
  any body with an environment op, so the wrapper — and every function
  nested in it — never compiled. A `Function`-made function closes over
  the global environment alone, so its free names now compile as a
  script function's do (`LoadGlobal` / `StoreGlobal` / …, slot-cached,
  inline in compiled code); and the generic tier refuses only a direct
  `eval`, handing every other environment op (eval code's, a `with`
  body's) back to its interpreter arm and splicing it when it inlines its
  function (it touches only the registers it names). An ES module's own top-level
  bindings went through the host's by-name resolution (cloning the import
  table each access, ~70 ns); they are now slot-cached in the module's
  scope, and `jit_helper_global_ref` validates their addresses for
  compiled code (a module scope bumps the global binding epoch like a
  root scope). A classic script's global `var`s were already compiled
  through the global binding cache on x86-64; the aarch64 tier had never
  planned the global-object mirror of such a write, so each one called
  the validation helper and then the interpreter (slower than not
  compiling) — it now mirrors inline, and reads typed arrays' `.length`
  inline too. x86-64, ns per element of a 4M-element `Int32Array` write
  loop plus four sum loops (`i < ta.length`), before → after: classic
  script (`var`) 2.5 → 2.9 (noise), classic script (`let`) 1.1 → 1.2,
  CJS 43 → 0.95, CJS body's nested function 43 → 0.9, worker
  (`eval: true`) 44 → 0.85, ESM 290 → 1.4 (interpreted: 280 → 80), CJS
  over a SAB 46 → 0.85. Verified on aarch64 under qemu (outputs; the
  classic-script `var` loop went from 2215 to 112 qemu-ns, i.e. it now
  beats the interpreter). **Stack traces of compiled code** (2026-12-08):
  with CJS code compiled, `tests/stack_traces.rs`' `.cjs` fixtures `hot`,
  `inlined`, `columns`, `compiled`, `native` and `spread` showed the
  compiled-code frame gaps the same programs already had as classic
  scripts (natively entered recursion, a callee reached from two sites or
  a polymorphic one, an inlined call's fallback op with no pc, receivers
  read from a stale window at a property helper's fault, engine errors in
  eager top-level code placed at the previous noted op). Now every
  Rust-entered compiled activation notes its register window
  (`jit_tier::native_path`), and a capture walks the register stack from
  there to the op's window: each activation's callee lies right after its
  window (past a call header when there is one), the call site and callee
  read from its body's cached call ways and checked against its callee and
  argument registers. A property helper notes the stack top; the value
  helpers' slow-path calls (add, arith, value_bin, lt, element and length
  reads and writes, `in`, for-in keys, `call_native`) note their op's site
  and window first (x86-64 and aarch64), and a global op's error is placed
  at its op. All six fixtures match node in every tier. Cost
  (cachegrind, 200k iterations, against master): `new Error` three calls
  deep +1.7% instructions, throw/catch from a callee +1.8%, a property
  read of `null` caught +2.7%, `fib(30)` unchanged.

- **Interpreter:** IC tuning, array element-kind fast paths, rope tuning,
  bump-allocation throughput.

  **Generational GC (2026-10-29): done.** Allocation-triggered collections
  are minor ones every 16k allocations (`GC_NURSERY`): they mark from the
  roots plus the remembered set, never trace an old object, and sweep only
  the slots allocated since the last collection (the free-list cursor
  `free_top` + `young_floor` record them); a full collection runs once the
  heap outgrows the last full one's live set by `GC_GROWTH`. The write
  barrier is the mutable borrow itself (`Heap::get_mut`/`peek_mut`/`swap`
  enter an old slot into the remembered set once per cycle), compiled code
  takes its helper for an old container + young target (`p_barrier_check`),
  and interior-mutable cells (`Cell::Env`, a pending `Cell::Promise`) are
  rescanned by every minor collection (`Trace::interior_mutable`).
  `KATAAN_GC_VERIFY` checks the invariant (no unremembered old→young edge)
  before every minor collection; `KATAAN_GC_MINOR=0` makes every collection
  full. Non-moving, so handles and cached slot addresses stay valid. What is
  left of the cost is per-object freeing (drop + free-list push, ~3 ns).

  A constant-factor sweep (2026-08-28) puts most operations within ~1.2x of the
  engine's own empty loop; **closure allocation was the one outlier at 12x** and
  is now ~8x, after dropping the eager `name`/`length` materialization in nbvm
  (58% of the cost, of which the per-closure `new_string` for the function name
  was 37%). What is left is the heap allocation itself — the `\0vmfn` tag was
  measured and is not significant. Measure this sweep **externally** (this
  box's variance is wide enough to need best-of-N).
- **Optimizing JIT (after the 2.1 baseline tier):** an SSA IR with inlining,
  escape analysis, range/redundancy elimination, type-feedback speculation with
  guard-based deopt — through the shared backend. The point where we contend with
  V8 on compute-bound code.
- **Benchmarks:** SunSpider/Kraken-style microbenchmarks + realistic scripts;
  cold-start vs `node -e` / `bun`; code-cache load/evict/reload throughput;
  per-object memory vs V8/JSC heaps.

#### Object layout (2026-12)

**Constraint.** The heap is a `Vec` of equal 72-byte slots (a 64-byte `Cell`
plus the slot header); handles are slot indices, and the moving collector
relocates by slot. A variable-size object cell (V8-style in-object slack
tracking) would need multi-slot cells or a second arena behind every
`heap.get`, so per-allocation inline capacity is out of reach without
rebuilding the heap. A bigger fixed cell (8 inline slots, 104-byte slots)
would grow every cell (strings, arrays, closures) by 44% and small objects'
memory by a third. So the object stays one 64-byte cell with four inline
slots, and the work went into what the fifth property costs.

**Measured before (e9e51e7f, 400K constructions + reads/writes,
callgrind):** 4 fields 121M instructions, 5 fields 261M, 8 fields 351M, 12
fields 470M; object literals of 4 / 5 / 8 / 12 keys 116M / 420M / 477M /
557M. 1M eight-field literals: 330 MB RSS (four fields: 95 MB; node 172 MB).
The spill allocated a ~240-byte `ObjectExtra` (the near spill plus every
rare list, the dictionary, the index and the key-order log); the literal
and constructor fast paths stopped at the inline slots.

**Design.**
- The out-of-line part is now **lean, 80 bytes**: the eight near-spill
  values, the class tag and one pointer to a `Rare` part holding everything
  else (far spill, dictionary, accessors, attribute marks, key-order log,
  attribute index, hidden-prefix count), allocated on first write. The
  spilled count is not stored (it is the slot count past the inline room).
  Every value of an object of up to 12 data properties is one load from the
  object; compiled code reads the far spill and the accessor/attribute words
  one load further, and a part without a rare part passes the add and
  `for…in` plainness checks on one test.
- Compiled code's **inline object literal** (up to `OBJ_LIT_MAX_KEYS` = 12
  keys), **pre-initialised constructor run** and **fresh-chain adds** reach
  the near spill: each takes a part from the heap's `ExtraPool` (checked
  before anything is written, so a miss changes nothing) and stores the
  values past the inline room into it. The slow paths that build such an
  object top an empty pool up with 256 parts. A dying object's plain part
  returns to the pool inline in the sweep.
- Both backends: x86-64 emits the new allocation paths; aarch64's generic
  tier reads spilled slots through the new layout (it has no inline
  allocation paths).

**After:** 5 / 8 / 12 fields 148M / 167M / 185M instructions (−43% / −52% /
−61%); literals of 5 / 8 / 12 keys 141M / 161M / 182M (−66% / −66% / −67%);
4 fields unchanged. 1M eight-field literals 173 MB (node 172 MB); 2- and
4-field objects unchanged at 95 MB (node 125 / 140 MB). Startup unchanged
(4.7M instructions for `kataan run empty.js`). derived_class (`bench/js4`)
−2.5% instructions: its remaining gap is compiled code, not layout.

**Past twelve properties (2026-12-10).** An object of more than
`INLINE_SLOTS + SPILL_NEAR` properties had each further one added by the
helper, which also allocated its rare part and far `Vec` (~1,000
instructions per add), and a literal's members past the twelfth
likewise. The heap's `ExtraPool` now also keeps emptied rare parts that
held only far values, with their far capacity (refilled by the sweeps,
at most 16,384, capacities up to 256 values), and compiled code's general
add (add cache, literal `InitProp`), compiled-in add, fresh-chain adds
and runs, and the pre-initialised constructor allocation write far slots
inline: room in the far `Vec`, or the pool's last rare part for the
first far value (`KATAAN_JIT_FARADD=0` off). A fresh chain covers up to
32 adds (was 16), and a `new` in a loop inlines its constructor within
the loop sites' limits, so a constructor of two dozen fields gets the
fresh adds. 400K constructions + reads, instructions: 16 fields 1411M →
442M, 24 fields 3496M → 666M; literals of 16 / 24 keys 965M → 450M,
2250M → 798M; 12 fields unchanged (202M). Still behind node there: each
add is its own fresh-chain step (~20 instructions with its shape count
moves) when the values are computed between the adds, and a far read is
three dependent loads.


**Derived classes and calls (2026-12-11).** Six narrower costs cut, each
behind a `KATAAN_JIT_*=0` switch: a class field's define joins the fresh-object
add path (`INITFRESH`, ~48 → ~14 instructions); adds separated by constant
stores batch into one run, one shape refcount update per run (`RUNCONST`);
super calls and field setup no longer block the polymorphic method guard's
in-loop proof (`CLASSKEYS`); plain inlined calls stop pinning the arena
(`PINCALL`); a call inside an inlined body skips re-testing the marker it set
(`MARKSKIP`); a field initializer's truthiness test is decided against the
guard's proved callee (`FNTEST`). Instructions: a three-level derived
construction with a field −10.6%, `bench/js4/derived_class` −3.3%, `fib`
−2.8%; wall time still ~2× node (derived) and ~1.3× (`fib(35)`). **Still
open:** shape refcounts elided across a whole construction (sound only where
no exit to Rust can intervene); preallocation at the most-derived `new` for a
`super()` chain (preallocation is off in promoted loops, whose copies emit
separate guards); per call, ~45 instructions of call sequence, ~30 re-checking
the inlined guard after the call, 9 per global read (whose empty-entry test
could go only if the cache filled every entry on an epoch change).
**Considered and deferred.**
- *Interned (atom) shape keys.* Realm boot creates ~1,100 shape nodes at
  ~325 instructions each (two allocations: node and key), about 13% of
  `Interp::new`. Interning would save the key allocation (~40 instructions)
  but add a table probe, about 1% of boot, while every shape API and caller
  takes `&str`; not worth the churn on its own. (Sharing built-in
  transition chains across realms turned out to be there already: every
  realm grows its layouts from the one `Realm::root_shape`, so a created
  realm's `install_globals` finds the main realm's transitions cached and
  makes only ~86 new nodes, under 2% of building it; see "Realm-aware fast
  paths" below.)
- *Per-site right-sized spill.* With one part size, right-sizing would need
  several part types behind one pointer; the 80-byte part already matches
  node's per-object memory at 8 fields.
- *Freeing a header word* (the prototype into the shape) for a fifth inline
  slot: every prototype-reading JIT path changes and shapes split per
  prototype, for one slot.

#### Realm-aware fast paths (2026-12)

The single-realm fast paths used to switch off for good once a second realm
existed; they are now keyed by the running realm (see §4.0, "Realm-aware
fast paths", for the mechanism). Measured on an otherwise idle machine
under load from other jobs (callgrind instructions, which load does not
skew):

| program | before, plain | before, one idle context | after, plain | after, one idle context |
|---|---:|---:|---:|---:|
| allocation loop with natives (`map`, `padStart`, `Map`, `Object.keys`) | 5.98 G | 62.9 G | 5.98 G | 5.62 G |
| `bench/js2/eventsim` | 2.46 G | — | 2.46 G | 2.55 G (`ShadowRealm`) |
| `bench/js2/imgfilter` | 3.20 G | — | 3.20 G | 3.22 G (`ShadowRealm`) |
| `bench/js2/linalg` | 2.58 G | — | 2.58 G | 2.59 G (`ShadowRealm`) |
| a loop *inside* a context calling a function there (3M calls) | — | 11.6 G | — | 6.6 G (main realm: 0.38 G) |
| main code calling a context's function (3M calls) | — | 10.5 G | — | 10.8 G |
| `kataan run empty.js` | 4.87 M | | 4.87 M | |

Then code inside a realm, calls across realms and making realms (§4.0,
"Code inside a realm"), measured the same way (callgrind instructions;
wall clock best of 3 on a loaded machine):

| program | before | after | the same in the main realm |
|---|---:|---:|---:|
| a 3M-call loop inside a context | 3.67 G (139 ms) | 0.108 G (15 ms) | 0.075 G |
| classes, arrays, `Map`, string methods, `map`/`filter`/`reduce`, `Object.keys` inside a context | 12.27 G (659 ms) | 1.58 G (81 ms) | 0.93 G (as a script) |
| main code calling a context's function, 1M iterations with property reads and method calls between | 12.32 G (722 ms) | 3.83 G (180 ms) | 0.45 G |
| main code calling a context's function, 3M bare calls | 10.18 G (452 ms) | 10.00 G (448 ms) | 0.075 G |
| a context made (`vm.createContext({})`, per context of 20) | 6.39 M | 4.25 M | |
| `kataan run empty.js` | 4.871 M | 4.872 M | |

Context creation: ~1.01 → ~0.78 ms each (1,000 contexts; node 0.19–0.25
ms); RSS 568.8 → 578.4 KB each (node 159 KB): the per-slot realm table is
a byte per heap slot (~6 KB a context at that count), the rest not
pinned down.

Wall clock (best of 3, `bench/js*` with a context or a `ShadowRealm` made
first and left idle): before, 3x–30x slower than plain (`minilang` 164 →
5,146 ms, `solver` 213 → 6,974 ms, `accessors` 73 → 5,104 ms); after,
mostly within the noise of a loaded machine (a few ms more for
`require('node:vm')` and the context itself; the programs whose wall clock
still read 10–40% slower count the same instructions as plain).

**Context creation** now costs ~4.25 M instructions per
`vm.createContext({})`: `install_globals` ~2.66 M (the shapes are shared
already, ~86 new nodes per realm), the minor collections its allocations
bring ~0.6 M, the rest the context's own setup; the tagging walk (~2.8 M)
is gone (the heap's allocation mark lists the functions the build made).

Then a created realm's default-prototype records, calls across realms and
the per-slot realm table (§4.0, "A created realm's default-prototype
records", "Calls across realms"), measured the same way (callgrind
instructions; wall clock best of 3 on a loaded machine):

| program | before | after | the same in the main realm |
|---|---:|---:|---:|
| classes, arrays, `Map`, string methods, `map`/`filter`/`reduce`, `Object.keys` inside a context | 1.567 G (79 ms) | 0.973 G (49 ms) | 0.926 G (43 ms, as a script) |
| `push` of an object in a loop inside a context (300k) | 0.414 G | 0.150 G | |
| `Map` `get`/`set` in a loop inside a context (200k) | 0.475 G | 0.158 G | |
| a closure and an array made per iteration inside a context (300k) | 0.676 G | 0.343 G | |
| main code calling a context's function, 3M bare calls | 10.00 G (441 ms) | 7.32 G (281 ms) | 0.075 G |
| main code calling a context's function, 1M iterations with property reads and method calls between | 3.83 G (179 ms) | 2.93 G (124 ms) | 0.45 G |
| a context made (`vm.createContext({})`, per context of 20) | 4.25 M | 3.88 M | |
| `kataan run empty.js` | 4.881 M | 4.880 M | |

1,000 contexts kept alive: 0.75 → 0.74 ms each (node 0.19 ms), RSS 579 →
570 KB each (node 159 KB): `Interp::fn_realm`'s `BTreeMap` entry per
function of a context is gone (the per-slot table records them), and a
context's closures, arrays and collections insert no side-table link. What
remains is the realm itself: ~3,400 cells (`Realm::reserve_for_intrinsics`
sizes the build for 3,600), ~960 auxiliary objects of its built-ins (the
`aux_props` entries and their index), their name strings, and the global
scope's bindings — the template clone below would not shrink those, only
lazily built built-ins would.

**Realms copied from a template (2026-12-10).** A created realm is now a
copy of a pristine template realm, not a fresh `install_globals`
(`nbexec::realm_template`, `realm::template`). The first
`create_realm_env` of an interpreter builds the template the ordinary
way and keeps it (so `kataan run empty.js`, which makes no realm, builds
none); each realm after (the first one included) is a copy:

- *Cells.* The build's cells (the allocation mark lists them, ~3,350):
  the ~2,010 mutable ones (objects, arrays, natives, bound natives) are
  copied with `Cell::try_clone` and forwarded with `Relocate` through a
  slot-indexed position table (a handle outside the build keeps its
  identity: shared shapes' prototypes, well-known symbols, the iterator
  prototypes the build borrowed from the main realm); the ~1,340
  immutable ones (strings, symbols, big integers) are shared — a symbol's
  identity is its id, which a copy would duplicate. Layouts (`Rc<Shape>`),
  native ids and property tables come along in bulk. A build that made a
  closure (`fn_protos` / `fn_ctor` are keyed by function id, so a copy
  would share its prototype), a collection or typed array (realm records,
  buffers), an environment or host state refuses the template, and realms
  are built as before.
- *Side tables, audited* (counted per build with a probe): `aux_props`
  (932 entries, the built-ins' own-property objects) and `native_protos`
  (81) are copied under forwarded keys, as are `callable_null_protos`,
  the array flag sets, `sparse_array_lengths`, `native_class_tags` and
  `fn_source` (empty for a build, copied if not). A build writes nothing
  into `fn_protos`, `fn_ctor`, `owed_fn_protos`, `typed_len_protos`,
  `length_tracking_views`, `host_exotic`, `host_native_state` or
  `private_classes` (checked: a build that does is refused);
  `intl_protos` is swapped per realm as before (the copy forwards the
  template's ten).
- *The interpreter's captures.* The global scope is forked
  (`Scope::fork_root`) and its values forwarded; the intrinsic slots,
  `%RegExp.prototype%`, the `Intl` and `Temporal` prototypes are
  forwarded; the realm's `%Array.prototype.values%` is recorded for the
  VM's array iteration as a build records it. Everything after — the
  realm's number, its default-prototype records (`realm_defaults`,
  `jit_array_tag` / `jit_coll_tag` follow), the per-slot realm tags of its
  functions (now listed by the template instead of a heap walk) — is the
  same code for a copy as for a build.
- *Pristine.* No code runs in the template and nothing hands its cells
  out: what a build leaves on the interpreter beyond its own records is
  put back after the template's (`builtin_iter_protos`, the VM's array
  iteration records). The audit found one such leak in every build:
  `Interp::temporal_protos` was overwritten by each realm built, so after
  any `createContext` the main realm made `Temporal` objects with the
  context's prototypes; each created realm now keeps its own
  (`CreatedRealm::temporal_protos`, read by `temporal_proto` for the
  running realm). A test-only check (`Interp::realm_template_leaks`)
  walks every root, every created realm's roots, every live cell's edges
  and the side tables for a reference into the template's copied cells.
- *GC.* The template's cells are roots of every full collection, and of
  minor ones until they are all old (they are never written, so old
  template cells need no remembered-set entry).

`KATAAN_REALM_TEMPLATE=0` (or `realm_template::set_thread_copying`)
builds every realm instead, for comparison. Tests: `tests/global_graph.rs`
(a copied realm's global graph — the first copy and a later one — equals
a built one's, 4,000+ lines), `host_vm::vm_contexts_copied_from_a_template`
(recorded from Node 22: distinct built-ins, a patched or frozen
`Array.prototype` / `Object.prototype` / `Math` reaching no other or later
context, `instanceof` across contexts, contexts made after heavy
collection), `nbexec::realm_template_tests` (independence, no leak after
collections, the leak check itself, per-realm `Temporal` prototypes).

Measured (release, x86-64, `vm.createContext({})` under `kataan run`;
instructions by callgrind as the difference between 40 and 20 contexts,
so the one-time template build is not counted; wall and RSS over 1,000
contexts kept alive, 5 interleaved runs, on a loaded machine):

| | before (built) | after (copied) | node 22 |
|---|---:|---:|---:|
| instructions per context | 4.95 M | 1.52 M | |
| of which making the realm (`create_realm_env`) | — | 1.35 M | |
| wall per context, 1,000 kept | 0.79–0.88 ms | 0.46–0.48 ms | 0.19–0.20 ms |
| RSS per context, 1,000 kept | 570 KB | 361 KB | 158 KB |
| `kataan run empty.js` | 4.964 M | 4.958 M | |

The first realm of a process pays the build once (~3.5 M instructions)
on top of its copy. Test262 (staging) unchanged at 53,374 in default and
`KATAAN_JIT=eager` modes (its `ShadowRealm` / `$262.createRealm` tests
make every realm by copy). What a copy costs now (per context, ~2,010
copied cells and 932 own-property objects): `Cell::try_clone` and the
object clones' allocations (~0.45 M), forwarding (~0.25 M), the
`aux_props` inserts and index growth (~0.15 M), the functions' realm tags
(~0.13 M), heap allocation (~0.07 M). The rest of the gap to Node is
memory: a cell is a 64-byte heap slot plus its object's spill and
attribute storage, where V8 deserializes a context from its startup
snapshot into compact pages.

**Lazily built namespaces — measured, not done.** Of a fresh realm's
~1,100 JS-reachable built-in objects, `Temporal` holds 242, `Intl` 82 and
`WebAssembly` 64 (with their own-property objects, roughly a third of a
copy's cells). Building them on first use would need the global binding
to stay an ordinary data property until then (`Object.getOwnPropertyDescriptor`,
`Reflect.ownKeys(globalThis)`, compiled code's global reads): a
materialize-on-read hook in every global read path, scope and object,
for at most a third of a copy (~0.5 M instructions, ~120 KB a context).
Left open: the copy took the larger share at a fraction of the risk.

**A created realm's own fast-path records (2026-12-11)** (§4.0, same
heading): each workload run as a function body inside a context
(`vm.runInContext('(function(){…})()', vm.createContext({console}))`)
and the same body as a main-realm script, callgrind instructions
(release, x86-64). The context's numbers include ~55 M of setup
(`require('node:vm')`, the template build and the copy: an empty body
counts 60.07 M in a context, 5.04 M in the main realm):

| workload (function body) | context, before | context, after | main realm |
|---|---:|---:|---:|
| closures: two made and called per iteration (300k) | 747.4 M | 600.3 M | 239.3 M |
| `for-of` over a 100-element array (20k) | 140.4 M | 131.7 M | 54.2 M |
| spreads: `[...a, k]`, `f(...a)`, `Math.max(...a)` (200k) | 1,952.3 M | 1,351.5 M | 1,243.6 M |
| RegExp `exec`, `replace(/\d/g)`, `split(/,/)` (100k) | 6,030.1 M | 1,260.2 M | 1,146.7 M |
| `async`/`await` of an async call (100k) | 740.9 M | 378.6 M | 321.2 M |
| generators: `for-of` over `g(10)` (20k) | 1,539.8 M | 384.9 M | 265.2 M |
| main code calling a context's function, 3M bare calls | 7,365 M (2,455 a call) | 6,732 M (2,244 a call) | 0.075 G |
| `kataan run empty.js` | 5.04 M | 5.03 M | |

Net of the setup, a context's RegExp, async and generator bodies are now
within 5–30% of the main realm's (they were 5x, 2.2x and 5.6x). What is
left: *closures* — compiled code's inline closure allocation still runs
in the main realm only (a context's closure is made by the op's helper,
~2.5x): it would have to note the closure in the per-slot realm table
(`Realm::created_fns`, a byte store and a push onto the young list the
minor collections prune) — a store, not a record read, so left for a
change to where a closure's realm is kept (a byte in `Cell::VmFunction`
that `fn_realm_no` and the collections' liveness step read); *`for-of`*
— the body's own loop is as fast; the difference is the dead-realm poll
compiled loops make every 32 back-edges once a realm exists
(`REALM_POLL_INTERVAL`: `jit_helper_backedge` and `wants_recompile`, ~18 M
of it). (Both since closed: "A closure's realm in its cell" below.) *Calls across realms:* a realm's intrinsics snapshot now carries a
stamp (`RealmIntrinsics::stamp`, minted by every intrinsic-slot setter
from a process-wide counter), so `restore_intrinsics` tells the record a
realm last ran with by the stamp instead of comparing 12 slots (~120
instructions a switch); entering moves the caller's scopes into the guard
instead of cloning them; the global binding epoch's two records take one
bounds check. A pointer swap of a realm record was measured and not
made: copying the 12 slots is ~40 of a switch's ~400 instructions, while
every allocation and compiled code read the slots at fixed offsets of the
realm (a record pointer would add a load to each). A cross-realm call is
still ~2,240 instructions: of them entering and leaving the realm ~800
(`restore_intrinsics` ~136 twice with `set_running_realm`, the guard and
its snapshot ~200, the two epoch switches ~150), the rest the helper
call itself (`call_compiled_with` found through the host's newest table,
the native entry), which a compiled call site of another realm's callee
— entering the realm in line — would remove. (Since closed: "Calls
across realms, compiled" below.)
(Also found on the way: `realm::tests::minor_collections_prune_only_the_young_owing_closures`
failed under `KATAAN_GC_VERIFY=panic` on a verification false positive,
not a collector bug: the verification mode's record of swept handles
outlived the compaction that dropped their slots, and a slot pushed
after it at generation `0` took a recorded handle's bits. The records
now end with the compaction (`Heap::compact_to`); regression test
`heap::tests::gc_verify_records_end_with_the_compaction_that_drops_their_slots`,
in the `--lib gc` filter.)

**A closure's realm in its cell (2026-12-11)** (§4.0): `Cell::VmFunction`
has a realm byte (a spare byte beside `owes_proto`; the cell does not
grow). A created realm with default-prototype records notes its closures
there instead of in the per-slot table (`Realm::note_created_fn`; a realm
past the tags keeps the table), so `fn_realm_no` — and with it
GetFunctionRealm, `is_running_realm_fn`, `object_proto` — reads the cell
when the table has no entry (only once a realm has records: a run without
one never looks), a marked closure reaches its realm's `keep` as an array
or a promise does (`Realm::realm_keep_edge`), and nothing is pushed for
the minor collections to prune. Compiled code's inline closure allocation
(x86-64; the aarch64 backend leaves `MakeClosure` to its helper) writes
`Realm::jit_vmfn_realm` there, and runs in such a realm too: the
interpreter's `link_vm_fn_proto` sets `jit_vmfn_plain` in that very realm
when its closure's `[[Prototype]]` is the realm's default record and it may
owe its `prototype` (`may_owe_in_created_realm`); any realm switch or
change of the realm's records clears it. (Still not inlined: the main
realm's closures while other realms exist, whose realm the interpreter
asks the host for — since closed below.) *`for-of`:* the activation that may leave at a loop
header polls through `jit_helper_backedge`'s slow path every time, which
returned the interval its entry chose and never looked again: once any
realm had been made, such a loop polled every 32 back-edges for good (each
poll a `wants_recompile`). Every poll now refreshes the interval, and only
a poll (not an entry into compiled code, e.g. a call the loop makes)
counts as the last look. Callgrind instructions, as the table above:

| workload | context, before | context, after | main realm, before | main realm, after |
|---|---:|---:|---:|---:|
| closures: two made and called per iteration (300k) | 601.4 M | 307.9 M | 240.4 M | 241.5 M |
| `for-of` over a 100-element array (20k) | 132.8 M | 110.3 M | 55.2 M | 55.2 M |
| `kataan run empty.js` | | | 6.01 M | 6.01 M |

Net of the context's ~55 M setup, its closures and `for-of` loop now run
at the main realm's cost (closures +4%, `for-of` level). The main realm's
closures pay the byte store (+0.5%); bench/js is unchanged (within
±0.02% but `closures.js` +0.14%). A loop making 3,000 `ShadowRealm`s
peaks at 61 MB RSS as before, 3,000 contexts at 66–70 MB (69–70 before;
the peak moves by a few MB between builds of the same code, on this
machine).

**Calls across realms, compiled (2026-12-11)** (§4.0): a call site's way
into another realm's compiled function is a *cross-realm way*
(`jit::call_seq::XRealmWay`): its code is a process-wide trampoline
(`call_seq::xrealm_trampoline`, x86-64 and aarch64) that the call
sequence calls as it calls any callee's native-call entry, header,
arguments and all. The trampoline keeps the entry's arguments, enters the
callee's realm and function table (`jit_xrealm_enter`, through
`VmHost::enter_realm_no`: the realm lent to the host without a host call's
pass over the owed closures or its crossing count), calls the callee's
entry, and leaves (`jit_xrealm_leave`). So stack traces (the walk names
the callee's entry for such a way), throws, the depth limit and
recompilation (`retarget_calls`) work as for a same-realm native call. A
way is made (`fill_xrealm_way`) only for a callee of the realm it names
(not one being built, nor one numbered past the per-slot table), and the
trampoline checks again: otherwise it makes the general call
(`jit_xrealm_fallback`, not reached in practice). The aarch64 call
sequence guards on the same `jit_calls_off` byte as x86-64's, so code
inside a context there calls its own realm's compiled functions directly
and other realms' through the trampoline too (see "Sloppy `this` inside a
context, aarch64" below). Entering a realm
no longer needs every owed closure made first: a main-realm closure first
materialized while another realm runs gets the main realm's
`%Object.prototype%` (`Realm::main_object_proto`). The switch itself
copies no intrinsics snapshot when the caller's slots are its realm's
record by the stamp (`SavedRealm::intrinsics` is then `None`, and leaving
restores from the record by reference, `Realm::restore_intrinsics_ref`).
And entering the main realm sets `jit_vmfn_plain` from its records
instead of clearing it, so compiled code makes the main realm's closures
inline again right after a call into a context (before, the first
closure after every switch took the interpreter's op). Callgrind
instructions (release, x86-64; each total includes the ~55 M of
`require('node:vm')` and the context):

| workload | before | after |
|---|---:|---:|
| 3M bare calls from main into a context's function | 6,853 M (~2,265 a call) | 3,548 M (~1,163 a call) |
| mixed: 300k iterations of `lib.add`, `lib.mk` (an object), every 8th `lib.sum(arr)`, every 1024th a throw caught across, and a main arrow | 1,953 M | 1,076 M |
| 300k iterations making two main closures and calling a context's identity function | 1,315 M | 651 M |
| the same with a main-realm identity function | 318 M | 318 M |
| closures (300k, two made and called), `require('node:vm')` loaded, no context | 296.5 M | 296.5 M |
| the same with an idle context | 304.8 M | 304.8 M |

The idle context's 8.3 M over the loop without one is its creation
(5.3 M) and one minor collection's sweep of its ~20k young cells
(2.5 M); the loop itself, closures inline, runs at the same count. Under
qemu (aarch64), 1M calls from main into a context: 1,024–1,057 ms against
2,040–2,054 ms with `KATAAN_JIT_XREALM=0`. What a call still costs
(~1,160): the switch's two halves (the intrinsics' 12 slots copied each
way, ~140; the global and prototype epochs, ~70 each; the host's guard,
~100 in and ~80 out; the realm's tags, ~80), the trampoline's two helpers
(~180) and the call itself. New fixture `testdata/node/vm/realm_calls.js`
(`host_vm::vm_realm_calls`, from Node 22).

**Sloppy `this` inside a context, aarch64 (2026-12-11)** (§4.0): the
aarch64 baseline (`a64_generic`) skips a `BindThis` whose register no
other op names, as the x86-64 lowering does; it had been the interpreter's
op on every bare call, and inside a created realm, whose global `this`
`jit_helper_exec_op`'s direct form declined, a one-op interpreter frame.
That direct form now binds a created realm's global `this` value (a
context's proxy included) as the interpreter's arm does, for both
backends. With that, a context's bare calls cost what the main realm's do
on aarch64 (its call sequences already entered same-realm and cross-realm
compiled callees from inside a context: the realm guard is
`jit_calls_off`, not `multi_realm`). Under qemu, guest instructions per
iteration (`-d in_asm,exec,nochain`, two loop counts differenced) and wall
time for 1M iterations:

| workload (aarch64, qemu) | before | after |
|---|---:|---:|
| main realm: `s = add(s, 1)` | 328 (132 ms) | 230 (~85 ms) |
| the same inside a context | 539 (236 ms) | 230 (~83 ms) |
| inside a context, `add` reads `this` | 607 (273 ms) | 413 (174 ms) |
| inside a context, calling the main realm's and another context's `add` | 1,454 (~975 ms) | 1,250 (~850 ms) |
| mixed (method, closure made and called, `new` + getter, element read): main / context | 5,426 / 5,899 | 5,328 / 5,590 |

The mixed loop's remaining gap inside a context is its minor collections
(the context's young cells), not its calls. The aarch64 baseline still has
none of x86-64's inline closure, array-method or collection paths, realm
aware or not (a `CallMethod` there is `jit_helper_call_method`, which
enters the callee through `call_compiled_with`): those are backend gaps,
not realm ones.

**aarch64 fast paths (2026-12-25)** (§4.0): the aarch64 baseline
(`a64_generic`) now has (1) inline `CallMethod` through the site's method
cache, entering the callee by the direct call sequence, with a site that
finds a built-in or a non-object receiver skipping the lookup for its next
64 calls; (2) inline plain-closure allocation from the free list (realm
byte, deferred `prototype`, off during incremental marking); (3) inline
array `push`/`pop` with x86-64's guards (element reads, writes and
`.length` were already inline); (4) `Map`/`Set` methods through
`jit_helper_coll_call` first. Guest instructions per iteration (qemu):

| loop (aarch64, qemu) | before | after |
|---|---:|---:|
| method call `p.add(s)` | 1,097 | 292 |
| two closures made per iteration | 1,030 | 382 |
| closure over a fresh `let` box | 1,202 | 802 |
| array push / read / pop | 1,275 | 407 |
| `Map` set / has / get | 1,652 | 1,391 |

`bench/js`: richards_like −33%, array_ops −18%, nbody_like +0.5%,
string_build +1.1%. Test: `tests/jit_fast_paths.rs` (differential against
node).

**aarch64 collections and cells (2026-12-25):** `Map`/`Set`
`get`/`has`/`set`/`add`/`delete` run inline (`src/jit/a64_coll.rs`: x86-64's
proof checks, scan, hash probe for Number and short String keys, in-place
update, tombstone, append), with the out-of-line helpers behind them;
`NewBox` allocates from the free list and `CellSet` writes a box or a
one-element cell in place behind the barrier check. Map set/has/get
1,391 → 526 instructions per iteration; a closure over a fresh `let`
~802 → ~489 (collector excluded); `bench/js` map_set −21%, closures −8%.
A real GC bug fixed alongside: the aarch64 global-binding cache was
stamped with the epoch read *after* its fill helper, so an epoch bump in
between let a collection drop the write-log entry while compiled code kept
writing young values through the address (x86-64 read it before); and
`src/env.rs` now drops log entries only on a real epoch change, not on a
realm switch back.

**aarch64 strings, lookup memo, read-first calls (2026-12-25):** the 25
`String.prototype` keys x86-64 serves go straight to `jit_helper_str_call`
(`src/jit/a64_str.rs`), `charCodeAt` on an ASCII string with an in-range
index needs no call, and a string's cached `.length`, string literals,
`PlainPrims` guards and the regexp lending flag are inline; x86-64's
`CollMemo` lives in three frame words cleared at entry and after every
call (`A64Assembler::clear_after_calls`); `CallWithMethod` sites
(`m.set(k, m.get(k) + 1)`) take the inline Map/Set and string paths.
Per iteration (qemu): `charCodeAt` loop 762 → 195, `indexOf` +
`charCodeAt` 1,714 → 872, `m.set(k, m.get(k)+1)` 1,093 → 512;
`bench/js` string_build −27%, map_set −24%, array_ops −11%, regex −7.5%.
Still open on aarch64: DataView accessors, multi-argument `push` at
`CallWithMethod` sites, the `while (q.length)` branch fusion, inline
`s === 'o'` comparisons, and the ~16 instructions a skipping built-in
method site still pays.

**aarch64 string equality, push, length branches, DataView (2026-12-25):**
the items left open above are done on aarch64. `v === 'lit'` (`!==`, `==`,
`!=`) compares a string held in its node inline (`a64_str::eq_const`), and
`a === b` decides identity-compared handles and two short strings inline;
`a.push(x, y, …)` of up to four values appends in place at `CallMethod`
sites and, when the method read is the proved built-in, at `CallWithMethod`
sites; a `JumpIfFalse` right after an `ArrayLen` or a `StrEqConst` is taken
by that op's fast path; the Number `DataView` accessors read and write the
memo's view in place (`src/jit/a64_dv.rs`); and constants of three or four
instructions are one load from a literal pool (`A64Assembler::mov_wide`),
not a base register (which every prologue would pay). Fixed alongside, on
both backends: an empty `StrProof`/`CollProof` recorded the method bits
`0`, the Number `+0`'s, so `String.prototype.slice = 0; s.slice(xs[i])`
ran the built-in under `KATAAN_JIT=eager`. Per iteration (qemu): `s ===
'o'` loop 556 → 212, three-value `push` 996 → 325, `while (q.length)`
drain 343 → 274, DataView set/get loops 3517 → 512 and 3450 → 427,
`Math.sqrt` 420 → 412; `bench/js` 44.23G → 43.97G instructions (sort −8%,
the rest −0.7% to +0.0%). Still open on aarch64: the inline array-method
read (`arr_push::method_read_enabled`: `a.push` read before its arguments
still calls `jit_helper_get_method_site`), `Math.f` computed inline, and
`shift`.

**aarch64 array-method reads, `Math.f`, `shift` (2026-12-26):** the three
items left open above are done on aarch64. The read of `a.push` / `pop` /
`shift` before a call's arguments is the built-in the `GetMethod` site's
proof found, with no call (an array with no side-table state and the
running realm's default `[[Prototype]]` record, the proof's slot still
holding the method); any other `GetMethod` reads through its site's chain
cache, as a `CallMethod` does (the shared `chain_ways`). `Math.sqrt`,
`abs`, `floor`, `ceil`, `trunc`, `round`, `clz32`, `imul` and `max` /
`min` of one to four Numbers are computed in place (`src/jit/a64_math.rs`)
under x86-64's proofs: the site's `MathMemo` at a `CallMethod` (a failed
refill backs off for 64 calls, `Sites::math_skips`), the call site's
identity memo at a `CallWithMethod`. `a.shift()` of an array of at most
one element removes it in place. An empty `MathMemo` now records the
method bits `u64::MAX`, not the Number `+0`'s. Per iteration (qemu,
collector excluded): read-first `push` 1,395 → 667, `Math.sqrt(i)` 412 →
116, five `Math` calls 1,954 → 440, `Math.sqrt(xs[i & 3] * xs[i & 3])`
1,408 → 354, `q.push(i); s += q.shift()` 705 → 219; `bench/js` 43.97G →
39.39G instructions (−10.4%: method_calls −23%, richards_like −22%,
sort −9%, json −0.5%; first reported as 38.58G / −12.3% with nbody_like
−19%, but that count's nbody_like runs were cut short by a binary
replaced under qemu — re-measured 2026-12-26 from read-only copies,
nbody_like is 10.02G after that round; its gain was not re-measured). Still
x86-64-only: the direct static built-ins (`direct_call`: `Array.isArray`,
`Object.hasOwn`, `String.fromCharCode`, …), the array higher-order
built-ins' direct run (`array_hof`), the `for-in` `hasOwnProperty` memo,
and the numeric tier's speculative loop versions around `Math.f`.

**aarch64 higher-order and static built-ins, `for-in` (2026-12-26):**
three of the four items left open above are done on aarch64. `a.map(f)`,
`forEach`, `filter`, `some`, `every`, the `find` family, `reduce`,
`reduceRight`, `flatMap` and `sort` on a plain array under the site's
proof of the built-in go straight to `jit_helper_hof_call`
(`array_hof::run`), past the general call's lookup. The static built-ins
x86-64's `direct_call` serves (`Array.isArray`, the `Number` predicates,
`Object.hasOwn`, `o.hasOwnProperty`, `String.fromCharCode`,
`Object.getPrototypeOf`, `Object.is`) are computed in place or by their
pure helpers under the same memos (`src/jit/a64_direct.rs`), and a
`GetMethod` whose receiver the chain cache turns away reads a built-in
function's own method from its site's `NativeOwn` memo. A hosted `for-in`
(`src/jit/a64_forin.rs`) takes its `EnumKeys` through its `ForInSite`,
reads its keys from the key table, makes its liveness check inline and
serves the body's `o[k]` and `o.hasOwnProperty(k)` from that check's memo
(four frame words, the object's emptied after every call; the object and
key words hold the bitwise NOT of their values, so an empty word is no
value's). Fixed alongside, on both backends: an empty direct proof
(`NativeOwn::direct`) was `0`, the Number `+0`'s bits, so `Array.isArray =
0` followed by a prototype change made `Array.isArray([])` return `true`
under the JIT; it is now `u64::MAX`. Per iteration (qemu, collector
excluded): `a.forEach(f)` over three elements 2,312 → 2,055,
`map`/`filter`/`reduce`/`some` 10,429 → 9,378, four static built-ins 2,700
→ 695, `for (k in o) if (o.hasOwnProperty(k)) s += o[k]` over four keys
7,431 → 1,284; `bench/js` 39.388G → 39.388G instructions (+0.002%; none of
its programs runs these paths; every program within ±0.1%). (The 38.58G
above undercounted nbody_like, 9.22G rather than 10.02G: a counting run's
binary was overwritten while it ran.) Still x86-64-only: the numeric tier
(`src/jit/numeric.rs` and `numeric/`, ~18.8k lines: type inference, loop
register promotion, speculative loop versions with entry-proved `Math.f`,
int32 versions). On x86-64 it is most of nbody_like: 0.93G instructions
(callgrind), 2.52G with every region's speculative version dropped, 3.28G
with no regions at all. An aarch64 port would reuse its planning over the
bytecode and the lowered ops (`infer`, `plan_regions_sa`, `plan_spec_sa`,
`plan_math_proofs`) and needs an aarch64 `NumGen` emitter: proven-Number
arithmetic without guards first, then promotion to `d8..d15` with flushes
around calls, then the speculative versions and their leaves to the plain
copy.

**aarch64 `for-in` key lists, `hasOwnProperty.call`, receiver cache
(2026-12-26):** a compiled `for-in`'s `EnumKeys` on aarch64 serves its
loop's key table inline when it still is the object's (x86-64's
`fi_enum_hit`: flags byte `0`, an `extra` part of spilled values only,
the table's shape word, slot count and `[[Prototype]]` at the current
prototype epoch), with no call to `jit_helper_enum_keys`; `f.call(o, k)`
in such a loop is `true` with no call when the loop's memo found `k` an
own data property of this `o` since the last call and the call site's
`FnCallMemo` proves `%Function.prototype.call%` of the built-in
`hasOwnProperty` (the `CallMethod` site's interpreter call now hands its
call site to `jit_helper_call_method`, which fills that memo); and
property and element sites keep a **receiver cache**
(`src/jit/a64_recv.rs`): up to eight ways of two frame words (the NOT of
the receiver's bits, its heap slot), emptied by the prologue and after
every call, per family (an ordinary shaped non-exotic object for
`GetProp`/`GetMethod`/`SetProp`, a plain array for `GetKey`/`SetKey`/
`ArrayLen`), so a later site on the same object skips the arena walk and
the family's tag checks. A site checks its way when an earlier site on
that register may have filled it with no call between their fast paths
(a call-free loop carries its loop-invariant receivers round the
back-edge); `KATAAN_JIT_A64RECV=0` turns it off. Per iteration (qemu,
collector excluded): `for (const k in o) s += o[k]` over two keys 616 →
506, `for … if (o.hasOwnProperty(k))` over four 1,284 → 1,174,
`has.call(o, k)` (the method in a variable) 6,526 → 1,194, three reads,
a write and three array reads of one object and one array 446 → 371,
`prop_access`'s inner loop 358 → 297; `bench/js` 39.388G → 38.107G
(−3.25%: nbody_like −10.1%, prop_access −9.3%, richards_like −1.3%,
method_calls −0.5%, the rest within +0.01%). Still x86-64-only from
these: the literal `Object.prototype.hasOwnProperty.call(o, k)` (on
aarch64 the `Object.prototype` read of a function is a helper call,
which empties the loop's memo: 8,062 → 8,165 per iteration, x86-64 782); the receiver
cache's ways that survive a call, its shape-free ways, stride
prediction, cell and truthiness-test ways; the `f.call(this, …)` call
sequence into a VM closure.

Assessed for aarch64, not ported (x86-64 measured with a scratch build
under callgrind):

- **Inlined callees** (`InlineGuard`; ported since, see "aarch64 inlined
  calls" below): `inline.rs` 2,469 lines (the
  bytecode splice, backend-independent), ~1,400 lines of x86-64
  emitters in `call_seq.rs` (`emit_inline_guard`, the `new` guards,
  `emit_inline_leave*`), and ~500 lines of plumbing in `jit.rs`. On
  x86-64 `bench/js` is 10.24G instructions with it, 16.42G without
  (+60%): method_calls 0.57G → 6.21G (11×), closures 0.42G → 0.74G,
  richards_like 0.38G → 0.55G, fib +10%, sort +2%. Plan: the aarch64
  body compiles the spliced copy once it lowers `InlineGuard` (the
  callee identified by the call site's ways, the depth checks, the
  captures loaded) and `InlineLeave`; the pending activation is pushed
  before any Rust code runs inside the inlined body, which on aarch64
  means before every helper call there (a pre-call hook in
  `A64Assembler`, as `clear_after_calls` is a post-call one); a throw
  out of the inlined body ends the activation at the throw exit; then
  the stack-trace and deopt maps (`Expanded::src_of`). Leaf callees of
  method and value calls first, then `new` of a small base constructor,
  then getters.
- **Allocation sinking** (`sink.rs`, 1,511 lines of analysis over the
  inlined bytecode, backend-independent, plus the `new` guard's
  `SinkMemo` check and the exits' materialization): needs inlining
  first. It buys `bench/js` nothing measurable on x86-64 (10.238G with
  it, 10.235G without); on three `new V(…)` per iteration of a
  two-field class it is 209 instructions per iteration with sinking,
  543 without, 1,293 without inlining (aarch64 today: 7,610). Plan: once `InlineGuard` is lowered, the
  stand-in guard (the `SinkMemo` at the prototype epoch) and the
  materialization of virtual objects before a forced exit; the rest is
  the shared rewrite.

**aarch64 inlined calls (2026-12-26)** (§2.1): the aarch64 baseline body
compiles the bytecode `inline::expand` splices callees into
(`src/jit/a64_inline.rs`), its pcs mapped back where they cross into the
interpreter (its on-stack entries are the function's own loop headers, a
suspension records its own pc, a handler its own catch pc) and its pc maps
kept (`JitProto::pc_map`) for the stack traces and the back-edge's exit
requests. `InlineGuard` identifies the callee as the call op's own
sequence would — a register's value, a method through the call op's chain
cache, an inherited accessor through the entries its property op's slow
path records (`MethodSite::fill_get` / `fill_set`), a `new`'s function
through the site's `jit_construct_info` (which also makes `this`) — checks
the native call sequence's limits (for as many activations as the body has
levels) and makes the activation pending; a guard in a loop keeps a
**proof** (the NOT of the callee's or the receiver's bits, emptied by the
prologue and after every call) that makes its next hit one compare, and a
polymorphic site's later ways compare their keys with the callee its first
way found (`a64_inline::Share`). Every call inside an inlined body first
runs the assembler's **pre-call hook** (`A64Assembler::set_pre_call`),
whose stub pushes the native-call header and counts the depths as
`emit_native_call` would have (an inner level's first materializes the
enclosing one); `InlineLeave` pops a materialized header and the throw
exit ends the activations innermost first. A call an inlined body still
makes is the interpreter's, whose noted site names the inlined activations
exactly (the walk of native headers could not tell which inlined copy, all
sharing their registers, made a native call); a site whose body would make
one, other than an inner guard's fallback, a built-in served in line or a
call on the way to a `throw`, is not inlined. Sites: method calls, calls
of a value, of a method read first and of a computed key, inherited
getters and setters, `new` of a base constructor, three levels deep; an
aarch64 body's call sites report their callees
(`JitProto::a64_call_hints`) to the callers that inline it. Per iteration
(qemu, collector excluded, against 5507fae6): `s = p.add(s)` 311 → 128, `s
= f(s)` of a closure 229 → 108, `s += g.v` through a getter 1,070 → 123,
`s += new V(i).x` 1,522 → 1,491, method_calls' loop (`v.add(d)` returning
a `new Vec`, `v.len2`) 3,982 → 3,096, a richards_like scheduler step
37,365 → 37,180; `bench/js` 26.778G → 24.928G (−6.9%: method_calls −21.5%,
closures −3.4%, richards_like −0.3%, sort −0.3%, the rest within +0.01%).
Still x86-64-only: derived constructors and `super(…)`, own accessors
(`OwnAccMemo`), spread calls, sinking, the polymorphic ways' own memos
(`IdentMemo`, `poly_direct`), the lazily pending markers, native and
headerless calls from inlined bodies (here the interpreter's), and the
pre-initialised `new` — what a `new` costs here is its allocation and its
field adds, both Rust helpers, as the a64 body has no inline object
allocation or fresh adds. A strict function's `return f()` is a proper
tail call, which keeps the aarch64 baseline from compiling the function at
all (as before).

**aarch64 inline objects (2026-12-26)** (§2.1): the aarch64 baseline body
allocates objects and adds properties inline (`src/jit/a64_obj.rs`, the
x86-64 tier's `p_alloc_object`, `ConstructFast` record, add-cache hit and
in-place store of any value). A `new` — its native call sequence and an
inlined construct's guard alike — first asks its call site's construct
record (the constructor, its `new.target`, the prototype epoch it was
stamped at; for an ordinary function, `new.target.prototype` checked
where compiled code may store it): then `this` is made from the heap's
free list (`Heap::alloc`'s path over `Object::new(root)`, when no
incremental marking runs) and the record's way entered, with no call (a
derived constructor's `this` the unbound sentinel); anything else is the
leaf `jit_construct_info`, as before. Every property write site gets a
method site, whose helper (`jit_helper_set_prop_site`) fills and serves
its add cache: an object of another shape than the store's cache takes
the cache's add inline (zero flags byte, the entry's `from` shape, room
inline or in the near spill, below the dictionary threshold, the chain as
recorded, `to`'s record of Number-only slots, nothing for the write
barrier), and the in-place store takes any value, not only Numbers
(`fieldrep`'s check and the barrier's). An inlined `new` in a loop keeps
a proof of its record and limits (`a64_inline::Proof`, empty after every
call), so a hit is one compare, the allocation and the prototype's check;
the object it allocates is **fresh** in two frame words (also emptied by
every call), and its constructor body's adds to `this` skip what only
Rust code changes of a fresh object (the walk, the flags, the `extra`
part's rare part, the write barrier). Far slots (past the near spill) and
literal definitions (`InitProp`) keep their helpers; the pre-initialised
`new` (x86-64's `PreInit`) is left out: it allocates in a layout compiled
in from the interpreter's warm memos, which this body does not bake, and
the fresh adds leave it ~15 instructions an add. Per iteration (qemu,
collector excluded, against 5f166e91; 2,000 → 12,000 iterations, and in
the steady state 20,000 → 60,000, past the first collection, before which
every allocation pushes a slot and so takes the leaf): `s += new V(i).x`
1,491 → 597 (steady 1,456 → 251), three `new V(…)` of a two-field class
6,927 → 1,097 (6,898 → 832), a linked list's `new N2(i, l)` 2,412 → 752
(2,378 → 383), an object literal grown by three writes 2,946 → 726 (2,912
→ 691), method_calls' loop (`v.add(d)` returning a `new Vec`) 3,096 →
1,298 (3,061 → 893). `KATAAN_JIT_A64OBJ=0` turns it off. New fixture
`testdata/inline_a64/objects.cjs` (adds by branch and in two orders, a
getter and a setter on the prototype, class fields, objects grown past the
inline slots and the near spill, frozen, sealed and non-extensible objects
and a frozen prototype, `Object.defineProperty` between adds, a prototype
gaining a setter and then a read-only property mid-loop, a replaced
`prototype`, values of every kind into Number-only fields and into an old
object, constructors that return an object or throw, null-prototype
receivers, collections during the loop, derived and forwarding classes).

**aarch64 proper tail calls (2026-12-26)** (§2.1): a strict function's
proper tail calls no longer keep the aarch64 baseline from compiling it
(as on x86-64): a `return f(…)` through a value (`Op::TailCallValue`) is
the ordinary native call sequence while the realm's call depth is under
half its limit, whose value the activation returns (its slow path the tail
helper's ordinary call, `jit_helper_tail_call(.., site, 0)`, which fills
the site); deeper, the helper hands the call to the trampoline when the
interpreter entered the activation (the exit sentinel, which
`jit_tier::left_at` turns into `FrameExit::Tail`), else makes it through
`call_with`, whose trampoline takes the callee's own tail calls — so
unbounded tail recursion runs in bounded space in every mode. A static
`Op::TailCall` is always the helper's; a tail call guard (a method's, a
spread's, one with `this`) is a depth test, the deep path the helper's
(the call op after it when the helper declines). `Op::TailCallThis` (a
callee a `with` object supplied) still refuses the body, as on x86-64; an
inlined body's tail calls are ordinary calls as before (`inline::untail`,
its guards no-ops). Per iteration (qemu, against 5f166e91): `s += f(10,
0)` of a self-recursive `return f(n - 1, acc + 1)`, 19,061 → 2,618 (the
whole function was interpreted). New fixtures `tailcalls.cjs` (self and
mutual recursion, more and fewer arguments than parameters, `arguments`
and rest parameters, a closure's, a method's, a spread's and a built-in
callee's tail calls, a callee redefined mid-loop, throwing tail calls
whose stacks Node prints alike) and `ptc.cjs` (recursion a million deep,
mutually, through a method, a closure, a spread, from a hot caller, and
throwing at the bottom; recorded from the interpreter, as Node has no
proper tail calls).

**aarch64 own accessors in inlined calls (2026-12-26)** (§2.1): an inlined
getter's or setter's guard (`a64_inline`) takes a receiver with accessors
of its own through its site's own-accessor memo
(`MethodSite::fill_own_acc`, which the site helpers fill; x86-64's
`emit_own_acc`): the memo's receiver (the same bits, so the same live
object) at the memo's key epoch (the same accessor list), its getter or
setter read from the memo's word, which a guard's proof then compares as
it does an inherited accessor's holder slot. Before, such a receiver
always missed (the guard was emitted and the call made). Per iteration
(qemu, against 5f166e91): `s += o.v` of an object literal's own getter
1,780 → 166. New fixture `ownacc.cjs` (an object literal's getter and
setter, `Object.defineProperty`'s, one redefined, deleted and turned into
a data property mid-loop, two receivers taking turns at one site, an own
accessor shadowing an inherited one, a throwing setter, an accessor on a
function).

**aarch64 inlined spread calls (2026-12-26)** (§2.1): a call with spread
arguments (`f(...xs)`, `o.m(...xs)`, `Op::CallSpreadPlain`) is inlined on
aarch64 as on x86-64: `inline::split_spread` makes it the spread into
registers (`Op::SpreadInto`) and the plain call of them, its guard's
fallback a `CallWithMethod`. The spread is inline (the x86-64 tier's):
over a plain array whose iteration the realm's published array-iteration
open still proves the built-in one, of exactly as many elements as the
callee's parameters, none a hole; anything else is the spread call itself.
That call now goes through `jit_helper_call_spread`, which first publishes
a plain array's iteration (`iter_fast::can_open`) — without it the
interpreter's op never did, and the inline test never held. Per iteration
(qemu, against 5f166e91): `s += add3(...arr)` 1,090 → 216. New fixture
`spread.cjs` (a function's and a method's spread calls, items before the
spread, arrays shorter and longer than the parameters, holes, a string's
and a `Set`'s spread, the array iterator replaced mid-loop, a callee
reading `arguments`).

**aarch64 inline literals (2026-12-26)** (§2.1): the aarch64 body makes
object and array literals from the heap's free list (`a64_obj`, the x86-64
tier's `p_alloc_object_lit` and `p_alloc_array`): an empty `{}`
(`Op::NewObject`, the realm's default `[[Prototype]]`), noted fresh for
the adds after it as an inlined `new`'s `this` is; a literal of constant
keys (`Op::NewObjectLit`) in its site's memoized shape, when the memo is
armed for this realm, every value keeps the shape's record of Number-only
slots, the dictionary threshold is above the key count and (past the
inline slots) the heap's pool has an `extra` part; and a small array
literal (`Op::NewArrayFrom`, `Op::NewArray` of a few `undefined`s), its
elements in the cell, when a new array needs no explicit `[[Prototype]]`
record. Anything else is the interpreter's op, as before. Per iteration
(qemu, against 5f166e91): an object grown by three writes after `{}` 2,946
→ 662 (steady 2,912 → 480; the previous entry's adds alone, 726 / 691); `{
a: i, b: 'x', c: [i, 1] }` stored into an array every iteration 973 → 588.
New fixture `literals.cjs` (adds of every kind after `{}`, past the inline
slots and the near spill, a literal frozen or given an accessor between
its adds, one kept in an old array while it grows, `Object.prototype`
gaining a setter and then a read-only property for a key the literals
add).

**aarch64 inlined derived constructors (2026-12-26)** (§2.1): `new` of a
derived class and its `super(…)` (`Op::SuperCallArgs`) are inlined on
aarch64 as on x86-64 (`a64_inline`, of the one shape
`inline::construct_ok` takes): the derived constructor's guard finds its
construct record's `derived` and leaves `this` unbound; a `super(…)`'s
guard requires its `this` unbound, identifies the super constructor by the
record of the op's own call site (`Sites::supers`, which
`jit_helper_super_call` points at the super constructor and
`jit_construct_info` records with that `new.target`) and allocates `this`
there; its materialized header carries the construct mark and the op's
`new.target`; the splice binds the caller's `this` after its leave.
GetSuperConstructor and a fields initializer that does nothing
(`Op::SuperCtor`, `Op::InitFields`) are their sites' identity memos inline
(`call_seq::IdentMemo`, filled by `jit_helper_ident_op`); a derived body's
call sites report the super constructor to a caller inlining it
(`JitProto::a64_call_hints`). Per iteration (qemu, against 5f166e91): `s
+= new B(i).x` of `class B extends A` (`super(x)`, one field each) 6,156 →
1,271 (4,119 with the inline objects alone). `bench/js` after this entry
and the five before it (qemu, against 5f166e91; on a build two small guard
fixes before this commit; method_calls re-measured on this commit: within
0.001%): 24.928G → 19.961G (−19.9%: method_calls 6.429G → 1.981G, −69.2%;
richards_like 2.192G → 1.689G, −23.0%; json −0.7%; prop_access −0.2%;
nbody_like −0.1%; the rest within +0.03%), 19.966G after the inline
objects alone. New fixture `derived.cjs` (two and three levels of classes,
`new.target` seen by the base, fields on the derived class, a throwing
base, the parent swapped mid-loop, a derived constructor that returns its
own object, collections during the loop).

**aarch64 numeric tier: loop regions (2026-12-26)** (§2.1): the aarch64
baseline body gets the numeric tier's loop regions
(`src/jit/a64_numtier.rs`). An innermost loop whose ops are all
arithmetic, `%`, the bitwise operators and shifts, comparisons, `!`,
constants, moves, branches and global binding reads and writes is emitted
a second time at its header, ahead of the baseline's code for that op, so
falling in, the baseline's back-edge and an on-stack entry all enter it.
Its types are the function's (`numeric::infer`, the analysis the x86-64
tier plans with; its transfer function is now shared by both backends)
narrowed by what its entry checks: the registers live at the header that
its arithmetic reads are Numbers, each global binding site is valid at the
current binding epoch, and a binding the loop reads as a Number and writes
only Numbers holds one. Arithmetic on proven or checked Numbers has no
guard. Up to sixteen Number values (registers by their live intervals in
the body, global bindings for the whole loop) live in `d16..d31`, the
caller-saved half of the FP file: the fast path makes no call, and the
back-edge poll stores them back before its call and enters the region
afresh after it. An operand not known to be a Number is checked where it
is read. Anything the fast path does not handle (a string operand, `%` of
non-integers, ToInt32 beyond 2^63) **leaves**: the values the region keeps
in registers are stored back (the ones written on every path to that op in
the iteration; a NaN as the canonical one) and the baseline's code for
that op runs it exactly, finishes the iteration and re-enters the region
through its back-edge. 1,024 leaves or failed entries with no back-edge
poll in between turn a region off. `i++` folds to one add, `op t; x = t`
to `op x`, constants to `fmov` immediates or entry loads, int32 constant
operands of the bitwise operators to immediates. x86-64 output is
unchanged (callgrind over `bench/js`: every program within ±0.011%). Per
iteration (qemu): `s += i` 66 → 7, a float recurrence 157 → 12, a
shift/xor/add hash 364 → 64, loop_arith's body 216 → 19; `bench/js`
39.388G → 33.481G instructions (−15.0%: loop_arith 6.49G → 0.58G, every
other program within +0.001%). Found on x86-64 while testing: a
`Math.f` call whose receiver switched mid-loop (`if (i === k) m = M;
s += m.sqrt(i)`) kept computing `Math.sqrt` for hundreds of iterations —
fixed in ed6591a3 (the per-call cached path kept the old receiver's proof;
not the entry proof, as first suspected), and `math_receiver` now runs on
x86-64 too.

**aarch64 numeric tier: property and element loops, `Math.f`
(2026-12-26)** (§2.1): the regions above take property reads and in-place
writes, plain-array elements and `.length`, `RequireObjectCoercible` and
the inline `Math` functions (`sqrt`, `abs`, `floor`, `ceil`, `trunc`,
`round`, `max` / `min`, `imul`, `clz32`). A property op serves its site's
monomorphic hit inline, as the baseline does (the cache's shape, its slot;
a write only of a Number, into an object no flag keeps stores out of line
for), and leaves on anything else. A property or element read that some
arithmetic reads is taken as a Number: a leave after the read when it is
not one, the value stored. A receiver walked once in a straight stretch
serves every site after it there (its arena slot and shape held in
`x0..x7`); a receiver the loop does not write is walked once, on entry,
where each of its sites is checked to hit and its slot's address kept in a
native frame word reserved below the stack pointer for the region's run
(no op of a region changes an object's layout or a cache). A repeated read
of one property of one receiver in a straight stretch, with no store of
that name between, is a copy of the first. `Math.f(…)` is computed in FP
registers under the baseline's proof of the built-in (its site's
`MathMemo`), checked once on entry when the receiver is read from a global
binding the loop does not write and no property of the method's name is
stored in the loop, else at each call. A failed entry now counts as a
leave. `KATAAN_JIT_A64NUM_LOG=1` reports each loop's plan. Per iteration
(qemu): nbody_like's `step` 33,846 → 16,837 (the inner loop a region; its
outer loop and `for-of` stay in the baseline), `s += Math.sqrt(i)` 116 →
18, an `imul` hash 386 → 78; `bench/js` 33.481G → 26.968G instructions
(−19.5%: nbody_like 10.02G → 4.92G, prop_access 2.09G → 0.82G, array_ops
1.86G → 1.72G, the rest within +0.002%).

**aarch64 numeric tier: integers in general registers (2026-12-26)**
(§2.1): a region keeps the exact integers its bitwise code works on in
general registers (`x4..x7`, and `x23..x28` with their callers' values
kept in the region's frame words), sign-extended: an int32 constant, a
bitwise operator or shift (`>>>`: a uint32), `~`, `Math.imul` /
`Math.clz32`, a plain array's `.length`, a copy, `++` / `--` of an int32
(a leave when it leaves int32), and `+` / `-` / `*` of two whose result
stays within 2^53 (so exact as a double); a value live at the header is
checked on entry to be an int32 (not `-0`) whose writes keep it one, and
one written by `*` (which can be `-0` where the double would be) is only
read by the bitwise operators. Only values that a bitwise operator, an
element read's index or `imul` / `clz32` reads or writes, or that flow to
or from one through integer arithmetic and copies, are kept so: any read
as a double costs a conversion. The bitwise operators then work on the
registers with no conversion, `(a + b) | 0` is one add and a
sign-extension, an integer index needs no check that it is integral, and
integers compare as integers. `KATAAN_JIT_A64INT=0` keeps every value a
double. (The receivers' walks are now held in `x0..x3`, two at once.) Per
iteration (qemu): a shift/xor/add hash 64 → 26, an `imul` hash 78 → 38,
loop_arith's body 19 → 20; `bench/js` 26.968G → 26.991G instructions
(+0.08%: loop_arith 583M → 613M, whose counter, now an integer, pays an
int32 overflow check per step and a materialized bound per comparison,
prop_access −1.2%, the rest within ±0.06%).

**aarch64 numeric tier: shared leaves, rebased on the receiver cache
(2026-12-26)** (§2.1): a leave now stores back every value its region
keeps in a register (one not live there is stored a Number no op reads),
so all of a region's leaves share one flush, each reaching it with its
target in `x17`; a branch out of the loop keeps its exact stores. Before,
each leave had its own stub of stores: a loop of 70 `%` statements made a
1.1 MB region, past its branches' reach, and the function stayed in the
interpreter. A bit test whose target is an exit is a `tbz` over a `b`. The
masks of promoted values are bitsets: a region promotes far more than 32
values (those whose intervals do not overlap share a register), and the
`u32` masks before overflowed (a debug build panicked; a release one
wrapped, and an exit could leave a live value unstored). The three entries
above were measured before the receiver cache landed; on top of it (master
8905eda0, `bench/js` 38.107G), per iteration (qemu): `s += i` 66 → 7, a
float recurrence 157 → 12, a shift/xor/add hash 364 → 26, an `imul` hash
386 → 38, `s += Math.sqrt(i)` 116 → 18, loop_arith's body 216 → 20,
nbody_like's `step` 30,493 → 16,435; `bench/js` 38.107G → 26.786G
instructions (−29.7%: loop_arith 6.49G → 0.61G, nbody_like 9.01G → 4.79G,
prop_access 1.90G → 0.81G, array_ops 1.86G → 1.72G, every other program
within +0.002%). Still open on aarch64: loop nests as one region (x86-64's
`plan_nests`: nbody_like's outer loop and its `for-of` stay in the
baseline), `GetMethod` + `CallWithMethod` `Math.f` (an argument read
first: `Math.max(a.m, 0.5)`), guard diamonds (a rare arm with a call keeps
a loop from being a region), carried fields and field facts, a double
version below the integer one (an int32 overflow leaves for the baseline),
and a recompile without speculation for a region that keeps leaving (it is
turned off instead).

**aarch64 numeric tier: loop nests, `for-of`, invariant arrays
(2026-12-26)** (§2.1): a loop nest whose ops are all region ops is one
region (`a64_numtier::candidates`): the outer loop's values stay in their
registers across the inner loops, whose back-edges poll as the region's
does, and each inner loop's header has an entry of its own
(`Emitter::run_inner`, emitted at the baseline's code for that header:
the baseline's back-edge of that loop takes it after a leave inside the
loop, falling into the header after a leave before it, and an on-stack
replacement there), which checks what the region assumes there and the
function's types do not prove (the registers live there it takes as
Numbers; an int32 for an integer) and loads the values live there. The
region's types are a fixpoint over the inner back-edges, and a value
carried around an inner loop is an int32 there as a region-carried one
is. A receiver an inner loop does not write but the region does is
walked on every entry into that loop (`Inner::inv`: nbody_like's `a`).
The array of an element read, `.length` or `for-of` step that the region
does not write, or reads from a global binding it does not write, is
walked once per entry, its length and elements kept in two frame words
(`Region::arrays`), and a `LoadGlobal` only such a read reads is left out.
A `for (… of …)` step by index over a plain array (`nbvm::iter_fast`'s
mode) is a region op: the present element and the cursor moved on,
`done` latched past the end, anything else (another iterator, a string,
a hole, side-table state) a leave with nothing changed. An arithmetic
op's result is a Number in the region's types (its fast path computes
only over Numbers), so `s += x` of a `for-of`'s `x` keeps `s` in an FP
register. Per iteration (qemu, collector excluded): nbody_like's `step`
16,424 → 12,083, a 64-element `for-of` sum 21,882 → 3,994, an outer
iteration around a 4-trip inner loop 114 → 45, an 8×8 row sum
6,234 → 3,596; `bench/js` 24.928G → 23.235G instructions (−6.8%:
nbody_like 4.79G → 3.39G, prop_access 812M → 562M, array_ops
1.72G → 1.67G, the rest within +0.007%: richards_like, planning).
x86-64 output is unchanged (no shared code changed).

**aarch64 numeric tier: leave points (2026-12-26)** (§2.1): an op no
region emits (a call, a string, `new`, an allocation the compiler sank
into an arm) no longer keeps a loop from being a region when the loop
does not always run it: an op every way on from which reaches such an op
before the back-edge or an exit is doomed, and the first doomed op on a
path is a **leave point** (`a64_numtier::run_ops`), where the region
leaves for the baseline, which runs the arm and the rest of the iteration
and enters the region again at its back-edge (x86-64's guard diamonds,
for any arm). What only an arm leads to is not the region's, nor are its
sites (the entry validates no binding the arm reads: `if (rare)
console.log(x)`). A site, array or `Math.f` proof the innermost loop
around it may pass over (a jump the region runs inside that loop passes
over it: `bypassed`) is checked where it runs rather than on entry, where
a cache cold because its arm never ran would fail every entry. The leave
count is halved at each back-edge poll instead of cleared, so a region
that leaves on about half its iterations or more is turned off. Per
iteration (qemu, collector excluded): a loop calling out once in 100,000
iterations 149 → 33; `bench/js` 23.235G → 22.799G instructions (−1.9%:
objects_alloc 509M → 72M, its object sunk into a 1-in-1,024 arm, the
rest within +0.02%: nbody_like +0.019%, loop_arith +0.011%, planning).

**aarch64 numeric tier: `Math.f` with its method read first (2026-12-26)**
(§2.1): `GetMethod` is a region op (its site's monomorphic hit, else an
own data property its method site's chain cache records for the receiver's
layout, which its helper fills for a method read so, as the baseline's
read finds it), and a `CallWithMethod` of a `Math` function is computed in
place (`Math.max(a.m, 0.5)`, `Math.min(a, Math.max(b, x))`,
`Math.round(o.v)`) when the method read is the very built-in the call
site's helper last served (its identity memo, the baseline's check) and
every argument is a Number, anything else a leave; an `imul` / `clz32` so
called keeps integers in general registers as the `CallMethod` form does.
A receiver read from a global binding the region does not write (`Math`, a
global object: every write of its register a read of that binding, not
carried) is walked on entry as an invariant register is (`Src::Global`):
its sites' slot addresses are frame words and its
`RequireObjectCoercible`s emit nothing. Per iteration (qemu, collector
excluded): `s += Math.max(o.m, 0.5) + Math.min(o.x, i)` 403 → 62;
`bench/js` 22.799G → 22.799G instructions (within +0.006%: no loop there
reads a `Math` method first).

**aarch64 numeric tier: a double version (2026-12-26)** (§2.1): a region
that keeps integers in general registers is planned a second time with
none (`Region::is_alt`) and emitted beneath it; when an integer its entry
would load is no int32 (an `i++` past 2^31 − 1 left for the baseline,
whose back-edge enters again; an inner loop's entry after such a leave
inside it), the entry goes to the double version's instead of the
baseline, so the loop goes on in a region, on doubles. Each version keeps
its own leave count. Per iteration (qemu, collector excluded): a `| 0`
hash whose counter starts 647 below 2^31 178 → 29; `bench/js` 22.799G →
22.800G instructions (+0.007%, the second plan: objects_alloc +0.19%, the
rest within +0.04%). Still open on aarch64: carried fields and field
facts, and Number checks left out of reads of Number-only slots (x86-64
compiles these from the layouts the interpreter's caches hold at compile
time; the aarch64 baseline compiles with fresh caches, so the region knows
a site's layout only from its cache at run time: a field no op of a loop
stores, on an invariant receiver, could be read once per entry into an FP
register, nbody_like's `a.x`, about 3% of its `step`; a snapshot of each
site's cache taken on entry saves a varying receiver's site only two
instructions while the baseline's slot-count check stays), and a recompile
without speculation for a region that keeps leaving (it is turned off
instead: a recompile needs the aarch64 body's tier-up path,
`nbvm::jit_tier`'s, to carry the region's veto into the next compile).

The four numeric-tier entries above were measured against 5f166e91. On top
of the inline objects and calls that landed before them (8a2f1484, 19.957G
measured alongside), `bench/js` on aarch64 is 17.835G instructions at
bf378d07 (−10.6%: nbody_like 4.780G → 3.395G, prop_access 0.811G →
0.561G, objects_alloc 0.509G → 0.072G, array_ops 1.718G → 1.668G, the
other ten unchanged within 0.03%). With the call work below on top
(ca9959b2) it is 15.876G. Per program against x86-64 at the same commit
(aarch64 guest instructions under qemu; x86-64 under callgrind, 10.256G in
all; across ISAs only a rough guide):

| program | x86-64 | aarch64 | ratio |
| --- | --- | --- | --- |
| nbody_like | 0.931G | 3.386G | 3.64× |
| method_calls | 0.567G | 1.840G | 3.24× |
| richards_like | 0.382G | 1.284G | 3.36× |
| closures | 0.423G | 0.889G | 2.10× |
| fib | 0.217G | 0.539G | 2.48× |
| prop_access | 0.304G | 0.561G | 1.85× |
| string_build | 0.260G | 0.359G | 1.38× |
| loop_arith | 0.510G | 0.614G | 1.21× |
| map_set, regex, json, sort | 4.661G | 4.665G | 1.00× |
| array_ops | 1.888G | 1.668G | 0.88× |
| objects_alloc | 0.113G | 0.072G | 0.63× |

**aarch64 computed-key calls (2026-12-26)** (§2.1): a `recv[key](args…)`
(`Op::CallKey`) the aarch64 body does not inline is no longer the
interpreter's op: as on x86-64, the method is read once — a plain array's
present element at an integer index inline, else `jit_helper_get_elem` —
into a frame word, and the native call sequence calls that value with
`this` the receiver, its slow path `jit_helper_call_this` (which fills the
call site; `CallKey` now has one). A top-level loop of `fs[i](r)` over
closures compiled before the site warmed (so not inlined), as closures'
second loop is, was the interpreter's call each time. Per call (qemu,
against 8a2f1484): `total = (total + fs[i](r)) | 0` at top level 941 →
350; `bench/js` closures 2.271G → 1.097G instructions (−51.7%), the twelve
other programs measured within ±0.001% (nbody_like, with no such call, not
re-measured for this commit). New fixture `callkey.cjs` (closures in an
array, methods by a computed name, `this` the receiver, holes, getters and
non-callables, built-in methods, recursion through the site, callees
replaced mid-loop, throws and their stacks).

**aarch64 literal definitions and far adds (2026-12-26)** (§2.1): an
object literal's members past its one-step part and class fields
(`Op::InitProp`) were `jit_helper_init_prop` on aarch64; they now take the
site's transition cache inline (`a64_obj::emit_init`, x86-64's
`p_init_prop_inline`: a zero flags byte, the cached shape's parent the
object's shape, the add's room, the record of Number-only slots and the
write barrier; a define consults no prototype chain), on a fresh object —
an empty literal's, or an inlined `new`'s `this`, as a class field's
define in the field initializer the constructor inlines — without what
only Rust code changes; `InitProp` is a receiver-cache site. Adds past the
near spill, for writes and definitions alike, go into the far spill array
inline (`props::far_adds_enabled`: the rare part's far array holding
exactly the values before with spare capacity, or for the first far value
the heap's rare-part pool's part, which has room for one). A write's fresh
literal is now found through the `Move` into its binding too (`const o =
{}` then `o.a = …`). Per iteration (qemu, against the entry above; 2,000 →
12,000 iterations, steady state 20,000 → 60,000): a literal with a
computed key, three `InitProp`s and a `DefineData`, 1,904 → 1,389 (steady
1,655 → 1,108); a 14-key literal (12 at once, two far `InitProp`s) 1,796 →
1,536 (1,310 → 946); an object grown to 16 properties by writes 3,605 →
2,368 (3,462 → 1,913; its far array's growth past the pooled part's one
value is still the helper's); three `new V(…)` of a class with two fields
and a constructor writing both 3,642 → 2,442 (3,346 → 2,146); `new P()` of
a class of three fields 1,748 → 1,185 (1,322 → 758); `new B(i)` of a
derived class with a field (its `InitFields` still the helper's) 1,851 →
1,637 (980 → 766). `bench/js` has no such loop. New fixture `defines.cjs`
(computed-key literals, literals of 20 keys, objects grown far, frozen,
given an accessor or a deleted key between adds, base, derived and
many-field classes, a setter and a read-only property on
`Object.prototype` for defined keys, collections during the loops).

**aarch64 inline truthiness (2026-12-26)** (§2.1): a `JumpIfFalse` or a
`Not` of anything but a boolean was `jit_helper_truthy` on aarch64 — `if
(p)`, `while (q.link)`, `if (!this.queue)` each a call, which also emptied
the receiver cache, the inlined guards' proofs and the fresh words.
ToBoolean is now decided inline (x86-64's `emit_truthy_branch`):
`undefined` and `null` (with the booleans, four consecutive words), a
Number (falsy at `±0` and NaN), and a heap handle that is a VM function,
an array or a shaped ordinary object without the `[[IsHTMLDDA]]` brand
(truthy); a String, a BigInt or any other cell keeps the helper. A base
class's field initializer, tested before its call, no longer empties the
fresh words its inlined defines (the entry above) then use. Per iteration
(qemu, against the entry above; steady state 20,000 → 60,000):
richards_like's scheduler step 27,867 → 22,080 (2,000 → 6,000 steps); `new
P()` of a class of three fields 758 → 501 (1,185 → 1,040 over 2,000 →
12,000); three `new V(…)` of a class with two fields 2,146 → 1,403 (2,442
→ 1,768); `bench/js` richards_like 1.689G → 1.342G instructions (−20.5%;
against the computed-key entry, this one and the definitions' entry
between), the twelve other programs measured within +0.002% (nbody_like,
whose conditions are comparisons, not re-measured for this commit). New
fixture `truthy.cjs` (values of every kind taking turns at one test, a
dictionary-mode object, wrappers, functions, BigInts, symbols, proxies,
built-ins, `while (x)` over Numbers, linked lists, class fields, a
condition whose kind changes mid-loop).

**aarch64 built-in functions' own properties (2026-12-26)** (§2.1): a
property read whose receiver is no ordinary object — `Object.prototype`,
`Number.MAX_SAFE_INTEGER`, `Symbol.iterator`, a built-in function's own
data property — was `jit_helper_get_prop` on aarch64, a call that also
emptied the loop's memos. Every property read now has a method site (as on
x86-64; `KATAAN_JIT_A64NATIVE=0` turns this off): a function receiver's
slow path is `jit_helper_get_prop_site`, which fills the site's
`NativeOwn` memo (any other receiver's keeps the lean
`jit_helper_get_prop`: the site's other fills would cost a polymorphic or
string read ~160 more instructions a miss), and a receiver the inline
cache turns away reads that memo (the same receiver at the memo's
prototype epoch, in one realm: the value at the recorded address of its
auxiliary object's slot) with no call. So the literal
`Object.prototype.hasOwnProperty.call(o, k)` in a compiled `for-in` keeps
the loop's memo and the `has.call` path of the entry "aarch64 `for-in` key
lists, `hasOwnProperty.call`, receiver cache". Per iteration (qemu,
against the entry above): that loop over four keys 8,165 → 1,462 (x86-64
782); `Array.prototype !== null` and `Number.MAX_SAFE_INTEGER > i` 904 →
241; `bench/js` has no such read (regex and json, with and without it on
the build through the layout proofs below: within 0.001%). New fixture
`fncall.cjs` (also for the next entry: `hasOwnProperty.call` in `for-in`
loops over own and inherited keys, built-ins' own properties, two
receivers at one site, a property added, changed and deleted on a built-in
mid-loop, `f.call` with sloppy and strict `this`, arrows, bound functions,
class constructors, more and fewer arguments, `Function.prototype.call`
redefined and an own `call`, throws).

**aarch64 `f.call(thisArg, …)` (2026-12-26)** (§2.1): a method call
`f.call(thisArg, …args)` whose site's `FnCallMemo` proves that `f`'s
`call` reaches `%Function.prototype.call%` (that very `f`, at the memo's
prototype epoch, the holder's `call` slot still the intrinsic; filled by
`jit_helper_call_method`, which also points the site at `f`) is the native
call sequence of `f` itself with `this` the first argument, as on x86-64;
its slow path the interpreter's call of the op. Before, aarch64 looked
`call` up, found a built-in and made the interpreter's call each time. Per
iteration (qemu, against the entry above): `s += add.call(o, i, 1)` 1,649
→ 337. A `Base.prototype.get.call(this, d)` inside a method the caller
inlined is unchanged (3,453): a call from an inlined body is still the
interpreter's on aarch64 (see "aarch64 inlined calls").

**aarch64 call identity memos (2026-12-26)** (§2.1): the native call
sequence decoded its callee value on every call (the walk, the cell tag,
the captures, the function key) and searched the site's ways for it. As on
x86-64, it now first asks the ways' identity memos (`call_seq::CallMemo`):
a value one names at the current prototype epoch is that way's callee with
the memo's captures, with no decode; a decode memoizes its value in the
way's memo, and a site whose memos keep being replaced (16 times:
`CallSite::fresh`, fresh closures of one function) decodes at once and
memoizes nothing; a site that never took a callee (one serving a built-in)
goes to its slow path at once (`KATAAN_JIT_A64CALLMEMO=0` turns it off).
Per call (qemu, against the entry above): `fib(n - 1)` 218 → 205; the
top-level `fs[i](r)` over a thousand closures of one function 350 → 355
(the fresh site's test). `bench/js`, measured on the build of the entries
through "aarch64 layout proofs" with and without this one: fib −6.10%,
regex −0.16%, richards_like −0.06%, json −0.01%, closures +0.92%. New
fixture `callmemo.cjs` (one closure again and again, fresh closures at one
site, more functions at one site than it has ways, a callee replaced
mid-loop, collections moving cells during the loops, recursion).

**aarch64 layout proofs of inlined method guards (2026-12-26)** (§2.1): an
inlined method call's or inherited accessor's guard proof (`a64_inline::
Proof`) was keyed by the receiver's identity, so a receiver made afresh
each iteration (method_calls' `v = v.add(d)`, then `v.len2`) took the full
lookup through the chain cache and the callee's decode every time. The
proof now also records the layout its last identification found the method
through — the receiver's shape word and `[[Prototype]]`, when the entry
that hit was an inherited one — emptied with its key by the prologue,
after every call and on a failed identification (x86-64's `GuardMemo`,
kept in the frame; `KATAAN_JIT_A64LAYOUTPROOF=0` turns it off): while it
holds no Rust code has run since, so another receiver of that layout (an
ordinary shaped object, not host-exotic) with no accessors of its own
finds the method in the same holder slot, whose value is still compared
with the one found. Per iteration (qemu, against the entry above):
method_calls' loop 930 → 789; richards_like's scheduler step 22,065 →
21,614. `bench/js`, on that build with and without this entry:
method_calls −6.92%, richards_like −2.02%. New fixture `layouts.cjs`
(fresh receivers each iteration, the method and the getter replaced on the
prototype mid-loop, own data properties and own accessors shadowing them,
receivers of other layouts and prototypes, two classes, collections).

**aarch64 recompilation for cold call sites (2026-12-26)** (§2.1): an
aarch64 body compiled before one of its call sites had a callee —
top-level code's later loop, entered by on-stack replacement when its
first loop got hot, as closures' `fs[i](r)` loop is — inlined nothing
there and was never recompiled: the back-edge poll's
`JitProto::wants_recompile` had no answer for an aarch64 body. It now
keeps the call half of the x86-64 tier's state (`src/jit/a64_tierup.rs`:
its loops, the call sites cold when it was compiled — `note_cold_calls`,
by its own call ops' sites — its generation and its function, hooked into
`tierup`): a cold site of the polled loop that settled on one callee an
inliner could use, not the function itself, checked every eight polls
while the recompilation budget lasts, makes the body leave at the header;
the VM recompiles it with that callee inlined (a `CallKey` site now
reports its callee, `a64_call_hints`) and goes on at the header. Per call
(qemu, against the entry above): the top-level `total = (total + fs[i](r))
| 0` 355 → 279 (recompiled once, the site inlined); `recompile.cjs`
recompiles as on x86-64 (its top level three times, `long` once). New
fixture `recompile.cjs` (computed-key calls of closures, method calls,
plain calls, a callee that throws and its stack, a loop in a `try`, a
callee replaced after the recompile), and a test that `long` is
recompiled.

**aarch64 shared limits proof of inlined guards (2026-12-26)** (§2.1):
every inlined call's guard of a body checks the same call-sequence limits
(both depth limits, no realm being built, the native stack, the register
window and room for the headers — for the body's largest argument count
and deepest level), and only Rust code, behind a call, changes what they
read. A frame word (`a64_inline::Slots::limits`) now records that one
guard's check passed, emptied by the prologue and after every call; a
guard whose identity proof misses — a closure of the same function with
other captures (`fs[i](r)`), a method guard without a layout proof —
decodes its callee and skips the check (`KATAAN_JIT_A64LIMITS=0` turns it
off). Per iteration (qemu, against the entry above): the recompiled
`fs[i](r)` 279 → 253 per call; richards_like's scheduler step 21,615 →
21,092. `bench/js` (qemu) after this entry and the eight before it,
against 8a2f1484: 19.957G → 17.991G instructions (−9.85%: closures 2.271G
→ 0.889G, −60.8%; richards_like 1.689G → 1.283G, −24.0%; method_calls
1.977G → 1.840G, −7.0%; fib −6.1%; nbody_like −0.17%; regex −0.16%;
loop_arith +0.18%, the back-edge poll's recompilation question now asked
of its aarch64 body; sort +0.07%; the rest within ±0.04%). Still open on
aarch64, by value: a call from an inlined body is the interpreter's
(`f.call(this, …)` in an inlined method, a callee past the inlining
depth); property reads in inlined bodies walk their receiver each time
(the receiver cache's shape-free ways and stride prediction); allocation
sinking (method_calls' `new Vec` per iteration, objects_alloc 4.5×
x86-64's); a derived class's `InitFields` with fields (the helper's, as on
x86-64); inlined callees that make tail calls (`inline::untail`, left out
here); the polymorphic ways' own memos (`IdentMemo`, `poly_direct`); a far
array's growth past the pooled part's one value (the helper's).

**Arrays with named properties.** An array keeps its named own properties
(a match result's `index`/`input`/`groups`, `arr.tag = 1`) in an
auxiliary object, which a realm finds through the `aux_props` hash map.
Reading such an array used to pay for that object:

- An element read looked the object up and probed it for the two internal
  markers that make a cell's indices the host's (`\0prim`, `\0argsmapped`).
- A named read missed every compiled-code cache.

The array's side-state byte is now bits. `ARRAY_SIDE_ANY` is the sticky flag
compiled code tests for zero. `ARRAY_SIDE_HOST_INDICES` is set by every realm
writer that gives an array's auxiliary object such a marker
(`Realm::note_aux_key`), by a snapshot restore, and by `mark_host_exotic`.
`plain_array_get` and `string_object_len` test that bit and skip the
object. An x86-64 element read that fills no
receiver-cache way accepts any array without that bit (`p_array_read_plain`).
A site with a way retries the read after its family check fails.

A 256-entry table of `array -> auxiliary object` links, direct-mapped by
slot index (`Realm::aux_links`), lets compiled code reach a named property
without a hash probe. It is emptied before every collection and compaction,
and per cell on a swap. It is read by `p_array_named_hit`, the miss path of
a property read before the helper, through the site's `PropertyCache`
shape.

Callgrind, release, per read: `a[1]` on such an array 694 -> 57
instructions. A fresh match result's `x.index` 570 -> 107. A kept array's
`a.foo` stays at the site memo's ~40.

The aarch64 JIT still sends both reads to their helpers, which answer them
first (~200 a read). Porting them needs:

- the `ARRAY_SIDE_HOST_INDICES` test in its element read;
- `p_array_named_hit`'s sequence: the table base from the realm at
  `Realm::jit_aux_links_offset`, the entry at the slot index's low byte times
  16, the cell-bits compare, the checked walk of the aux handle, the shape
  compare against the `PropertyCache` and the inline slot load. It is gated
  on the site's `NativeOwn::fills` being nonzero.

**Native calls from compiled code.** A built-in that no JIT lowers inline
is called through a helper (`jit_helper_call_method`,
`jit_helper_call_native_got`) and `native_call::try_call` / `try_call_got`,
whose per-site `NativeSite` memo serves most of them in the VM (`run_op`);
the rest cross to the host (`with_host_regs`). Callgrind, release, x86-64,
instructions per call (the loop is ~10 of it):

| call | before | after |
| --- | ---: | ---: |
| `re.exec(s)`, the dense `/w(or)d/g` loop | 3,384 | 3,198 |
| `re.exec(str)`, non-global, 12-unit subject | 3,479 | 3,292 |
| `re.test(str)`, the same subject | 2,567 | 1,956 |
| `"a".localeCompare("b")` (by the host) | 3,956 | 3,697 |
| `new Date(0).toISOString()` (by the host) | 6,818 | 6,576 |
| `JSON.stringify({ a, b, c })` (by the host) | 2,843 | 2,844 |
| `str.indexOf("w")` / `str.slice(1, 4)` | 679 / 955 | 679 / 949 |
| `"a,b,c".split(",")` / `Object.keys(o)` | 1,717 / 712 | 1,717 / 712 |
| `arr.indexOf(5)` / `(i & 255).toString()` | 845 / 1,050 | 848 / 1,051 |

Wall clock, best of 10 on a loaded machine: the dense `exec` loop 24 -> 22
ms (node 15); 120,000 `/ab[cg]/.test(t)` 15 -> 10 ms (node 2).

What a call costs before the built-in's own work, now:

- An op the VM serves (`indexOf`, `slice`, `Object.keys`, …): the helper
  (~80, with `jit_method_info`) and the site's proof of the method
  (`site_hit`, `site_stamped_get`, `plain_recv_lookup_start`: ~150-250).
  `str.*` calls with a code of their own go through `jit_helper_str_call`
  (~140) instead.
- `re.exec` / `re.test`: the helper, the RegExp read memo below (~60),
  `regexp_call` with the host crossing (~115: the crossing's link for the
  collector and two realm swaps through the host's vtable),
  `call_regexp_method` (~80) and the method's arm (~60).
- A built-in the host runs (`FastOp::HostDirect`): the same crossing, then
  the host's `call_with_this_serial` / `call_with_this_dispatch` /
  `call_native` cascade and its root scope (~450) before the method's
  body; a first-class method of a family dispatched by name then matches
  its name inside `call_method`.

Three changes made those numbers:

- A bound native carries an entry code (`Cell::BoundNative::entry`,
  `nbexec::native_entry`): its method's index in the name tables its
  family's prototype was built from, derived from the target string when
  the cell is made or a snapshot restore rebinds it. `RegExp.prototype`'s
  methods dispatch by it with no string matching, from the interpreter's
  call dispatch (taken before the cascade of cell kinds) and from the VM's
  `call_regexp_method`. The other families' host arms take the method's
  static name by it (`bound_method_name`) instead of copying the target
  string on every call (~250 per call).
- A site that resolved `exec` or `test` keeps a memo of the read off a
  plain RegExp (`RegexpRead` in its `NativeSite`; `Realm::regexp_read_hit`):
  the prototype that held the key, its key epoch, the slot and value, the
  cell-swap count and the running realm. No chain memo serves a RegExp
  receiver, so `re.test` was looked up in full (~500) and `re.exec`
  rechecked the mirrored protocol proof (~120). Its handles are compared
  with the realm's current ones before use, so a collection or compaction
  only makes it miss. It also records the prototype's `exec` slot when that
  holds the running realm's intrinsic on the running realm's own prototype;
  a `test` call that finds it still there passes the host `exec_proved`,
  which skips the host's own recheck (~170). That is checked at the call,
  after the arguments, and used only by the lean path, which takes a string
  subject and so runs no coercion first. `Realm::regexp_pristine_exec` is
  gone.
- `run_op`'s host calls hand up to three arguments over in an array of
  their own length (`host_call`), not an `ArgBuf`.

What is left:

- The match result's `aux_props` entry (~120 a result: the insert, then the
  removal at the next minor collection) has no contained fix. `aux_links`
  is a cache emptied at every collection. Making it the only record of a
  fresh result's auxiliary object needs every `aux_props` reader (~140 of
  them) and the collector's ephemeron passes to consult it. An aux handle in
  `ArrayElems` itself is the clean form, but it changes the array layout
  compiled code reads, which the aarch64 port of `p_array_named_hit` is
  using now.
- `regexp_exec_lean`'s bookkeeping per call: `lean_subject` ~115, the
  legacy-statics record `lean_record` ~140, `regex_compiled` ~43, the
  `lastIndex` read and write ~50.
- A by-entry dispatch inside `call_method` for the families the host still
  matches by name. That needs the interpreter's method bodies keyed by code.
- `matchAll`'s step (~3,800 a match) is iterator plumbing around the same
  matcher (`vm_iter_step`, `jit_helper_iter_next`,
  `realm_builtin_iter_step`, `HiddenLayout::peek`: ~800), not a native call.

**The host's side of a built-in call (2026-12-27).** Of the list above,
the one-step `exec`'s bookkeeping and the `matchAll` step are cut, and the
`Date` family no longer goes through `call_method`'s probes; the
`aux_props` entry is as it was. Callgrind, release, x86-64, instructions
per call or step from compiled code:

| call | before | after |
| --- | ---: | ---: |
| `re.exec(s)`, the dense `/w(or)d/g` loop | 3,198 | 2,875 |
| `re.exec(str)`, non-global, 12-unit subject | 3,292 | 3,000 |
| `re.test(str)`, the same subject | 1,957 | 1,685 |
| a `for-of` step over `s.matchAll(/(\w)\w*/g)` | 3,811 | 2,926 |
| `new Date(0).toISOString()` (by the host) | 6,576 | 5,446 |

The four suites against master (x86-64, the 46 programs): `bench/js`
-0.25% (`regex` -3.1%), `bench/js2` -0.05% (`textpipe` -0.6%, `minilang`
-0.1%), `bench/js3` -0.36% (`regextok` -3.9%, `dates` -3.3%), `bench/js4`
flat; an empty program 6,027K either way.

- `regexp_exec_lean` reads the RegExp's flags, `lastIndex` slot and
  program in one look at its cell (`Realm::regexp_lean_state`: the
  auxiliary-object `lastIndex` check only once some RegExp has an
  auxiliary object) and a flat subject's rope in one look, and stores
  `lastIndex` without the write barrier. The legacy static record (lazy
  already: its accessors build the strings) keeps the match's spans as one
  buffer, which a one-step `exec` / `test` swaps with its own instead of
  copying nine group spans.
- `vm_iter_step` steps a RegExp String Iterator first, by the host's
  `VmHost::rsi_step` with the state read from the learned layout
  (`nbexec::rsi_state`), not through the realm-only, generator,
  iterator-helper and VM-`next` steps and then the host's `iter_step`. The
  layout is learned when the first iterator is made, so no step reaches
  the realm-only steps, which would remember its `next` as the
  collections' (`coll_iter_next`, which compiled code tests first). The
  empty-match test reads the match's span.
- A `Date.prototype` method the host runs by its cell's entry code starts
  at the Date methods of `call_method_body` (`call_date_method`), past
  ~1,100 instructions of probes for receiver kinds a Date never is. A Date
  owning `name` and `message` no longer has its `toString` taken for an
  error's.

Tried and dropped, for no gain in the suites: the same start at the string
methods for a `String.prototype` method (`"a".localeCompare("b")` 3,698 ->
2,407 a call, but no suite program calls such a method through the host),
and a direct host entry for `FastOp::HostDirect` that skipped
`call_with_this`'s cascade of cell kinds (`JSON.stringify` of a small
object 2,845 -> 2,784, `bench/js3/dates` a further -0.2%, but `intlfmt`
+0.2%). Two other forms of the `matchAll` step (the realm-only step
returning the iterator's state, or telling it apart where it checks a
built-in `next`) cost ~3-15 instructions on every other built-in or
generator step (`iterproto`, `objchurn` +0.01-0.07%).

What is left: in a `matchAll` step, `regexp_pristine`'s recheck (~170: the
prototype's `exec` slot, which only a read shows unchanged), the host
crossing (~115) and `jit_helper_iter_next` with `vm_iter_step` (~320); in
`exec`, the call path (~550: `try_call`, the crossing, the read memo, the
host's dispatch) around ~350 of `regexp_exec_lean` itself.

**aarch64 compiled-in layouts, shape-proved receiver ways (2026-12-27)**
(§2.1): property reads and in-place writes on aarch64 compile in the
layout their site settled on while interpreted (`a64_generic::Baked`,
x86-64's `Baked`: the primary layout `poly::choose` picks from the warm
memo, its shape kept alive by the body): a receiver of that shape word
has its slot at a fixed place, with no read of the cache, no slot-count
check and no inline/spill branch; any other receiver takes the cache as
before, and every site's cache starts seeded with its memo. A
receiver-cache way whose sites all compile in one layout
(`a64_recv::Plan::prove_shapes`, x86-64's `recv_cache::shape_ways`) holds
only objects of it — each site fills it only past the shape compare, and
every inline add empties it (`A64Assembler::clear_after_adds`, run by
`a64_obj`'s commit) — so a hit there is the key compare and the load. An
aarch64 body now also reports its sites' memos (`JitProto::
a64_runtime_warm`, x86-64's `tierup::site_memo`: a compiled-in layout as
settled): the interpreter's caches went out with the activation that
compiled it, so a caller inlining an aarch64-compiled callee had no warm
memo for any of the callee's sites. `KATAAN_JIT_A64BAKE=0` turns the
compiled-in layouts off; `KATAAN_JIT_A64MAP=<file>` appends each aarch64
body's code address and op offsets (a profiling aid). Per iteration (qemu,
collector excluded, against ca9959b2): method_calls' loop 752 → 670,
richards_like's scheduler step 21,092 → 19,104. New fixture `baked.cjs`
(receivers of other layouts swapped in mid-loop, adds to an object a way
holds between its reads through another name, near-spill and far slots,
frozen, sealed and non-extensible receivers, a property turned into an
accessor, deleted and redefined mid-loop, dictionary-mode receivers,
inlined methods on receivers of two layouts, collections during the
loops, a throw from an inlined body and its stack).

**aarch64 receiver ways from inlined guards, pointer-chasing loops
(2026-12-27)** (§2.1): an inlined method call's or accessor's guard whose
walk of its receiver passed the object family's checks fills that
register's receiver-cache way for the inlined body's own sites on its
`this` (`a64_recv::guard_recv`, a fill-only site; for a way of a proved
layout only with an object of it), and guards, leaves and truthiness tests
(`JumpIfFalse`, `Not`, decided inline but for a string or another cell)
no longer end what the receiver cache knows. `while (q.link) q = q.link`
(`chase::plan`'s loops, now shared) gets x86-64's accelerator on aarch64
(`src/jit/a64_chase.rs`): `q` an object of the layout the read compiled
in (from its way, else walked), the hops step it along the chain while the
next object is a plain object of that layout (so truthy, and the field
read the same read), about 20 instructions each, then fall into the
ordinary loop, or take the loop's exit themselves on `undefined`, `null`
or `false`, at most `chase::MAX_HOPS` between two ordinary iterations
(`KATAAN_JIT_A64CHASE=0` turns it off). A property site's cache hit on
aarch64 now counts in the cache, as the interpreter's and x86-64's do:
an aarch64 callee compiled before its sites settled reported them
unsettled to every caller inlining it (`JitProto::a64_runtime_warm`), so
richards_like's inlined `give` loop compiled in no layout. Per iteration
(qemu, collector excluded, against the entry above): method_calls' loop
670 → 650, richards_like's scheduler step 19,104 → 14,353. New fixture
`chase.cjs` (chains ending in `null`, `undefined`, `false`, `0`, `''`, a
Number and a string, a node of another layout or with an inherited getter
part-way, a proxy, a frozen node, chains grown and cut between walks,
collections during the walks, the loop in an inlined method, a throw from
the last read and its stack).

**aarch64 calls from inlined bodies, entry polls, polymorphic memos,
fresh runs (2026-12-27)** (§2.1): a call an inlined body makes is the
native call sequence on aarch64 too, as on x86-64 (it was the
interpreter's): its pre-call hook makes the enclosing activations concrete
before it reads the register stack, and a stack capture tells which
inlined copy made the call by the caller's registers at its call sites
(`jit_tier::native_path`, as for x86-64); a site whose body makes such a
call is no longer left out of inlining (`a64_inline::heavy_sites`;
`KATAAN_JIT_A64INLCALL=0` restores the interpreter's call). An aarch64
body compiled with cold call sites polls for its recompilation at its
native-call entry, as x86-64's does (`a64_tierup`'s
`JitProto::a64_entry_poll`, `tierup::ENTRY_POLL`): a recursive function
compiled before its calls of itself had a callee (`fib`) is recompiled
once with itself inlined one level, its copies' own calls native ones. A
polymorphic method site's first way keeps its ways' memos
(`a64_inline::PolyMemo`, in the body's sites, surviving calls: the
chain-cache entry that last found each way's callee, the receiver's
`[[Prototype]]`, the callee's bits, its captures and the epoch), checked
before the chain lookup and the callee's decode
(`KATAAN_JIT_A64POLYMEMO=0` turns them off). A constructor's straight run
of writes to its fresh `this` whose adds settled while interpreted
(`props::BakedAdd`, now compiled in on aarch64 and reported to inlining
callers as settled) is made at once (`a64_obj::emit_fresh_run`, x86-64's
`p_add_fresh_run`: the first add's `from` layout, the dictionary
threshold, the run's prototype chain through the head site's run proof,
the values against the last layout's record of Number-only slots, then
the values, the count, one strong count moved and the key epoch;
`KATAAN_JIT_A64RUN=0` turns it off). The native-call entry no longer
stores `undefined` in the registers the body writes before it reads them
(`prologue::entry_fill`, as x86-64's; `KATAAN_JIT_A64FILL=0`), and a loop
header carries the receiver-cache ways of registers its loop never writes
even when the loop's fast paths make calls (a call empties the ways, and
the check then walks; `KATAAN_JIT_A64RECVLOOP=0`). Per iteration (qemu,
collector excluded, against the entry above): method_calls' loop 650 →
585, richards_like's scheduler step 14,353 → 14,128, a `fib` call 102.5 →
90.1. New fixtures `inlcalls.cjs` (a callee inlined at two sites, each
copy calling a function too big to inline, its stack and its throws
naming the right copy; `fib` and a recursion throwing at the bottom;
`Base.prototype.m.call(this, …)` and `new` of a big class from inlined
methods; calls two levels down; a callee replaced mid-loop; collections
during the callee; `arguments`), `polymemo.cjs` (classes taking turns, a
method replaced, a prototype swapped, own properties and accessors
shadowing the method, a class arriving mid-loop, a shared base's method,
collections, a throwing method) and `runs.cjs` (values of every kind into
Number-only fields, a setter and a read-only property appearing on the
chain mid-loop, the prototype replaced, a field written twice, `this`
stored in a field, collections).

**aarch64 reads of arrays with named properties (2026-12-27)** (§2.1):
the two reads "Arrays with named properties" above leaves to the
aarch64 helpers are inline. An element read whose site fills no
receiver-cache way accepts an array whose side state leaves its present
elements plain, testing only `cell::ARRAY_SIDE_HOST_INDICES` of its side
byte (x86-64's `p_array_read_plain`); one whose way's family check refuses
the array reads it the same way past that check, without filling the way
(`KATAAN_JIT_A64SIDE=0`: any side state is the helper's). A read of a key
an array keeps among its named ones (`realm::array_named_key`) finds an
array receiver in the realm's aux-link table (`a64_generic::
emit_aux_read`, x86-64's `p_array_named_hit`: the table base at
`Realm::jit_aux_links_offset`, the entry at the slot index's low byte
times 16, the cell-bits compare, the checked walk of the auxiliary
object's handle, its shape against the site's `PropertyCache`, the inline
slot), once the site's `NativeOwn` memo has recorded a receiver — for
which an array receiver of such a read now takes the filling site helper
rather than the lean one (`KATAAN_JIT_A64AUX=0` turns it off). Per
iteration (qemu, collector excluded): `s += a[1] + a.tag` over arrays
with a named property 592 → 273; a `matchAll` loop's `k += x.index & 1`
3,761 → 3,581 per match; an `exec` loop's `n += m[1].length` 3,186 →
3,068 per match (the rest is the match itself).

**aarch64 fused compares, constant operands, direct way hits
(2026-12-27)** (§2.1): a Number comparison (`<`, `>`, `<=`, `>=`, `===`)
whose result the next op tests, when nothing else enters that test, takes
the branch on the flags (the boolean still stored; a NaN operand fails
every condition, whose inverse is the taken branch; `KATAAN_JIT_A64FUSE=0`
tests the stored boolean); a bitwise operator's or `%`'s operand that the
op right before loaded as an integral constant (`(t + x) | 0`, `v % 7`)
is taken as that constant, with no check of it (`KATAAN_JIT_A64CONSTOP=0`);
a property read hitting a receiver-cache way that proves its compiled-in
layout, the slot inline, loads the value straight from the way's slot (a
miss walks with no second compare of the way); the receiver cache's plan
counts a call op as writing only its result, so a loop's receivers that
are its calls' arguments or receivers are carried round it; and the
arena walk multiplies by the 72-byte slot stride with two shifted adds.
Per iteration (qemu, collector excluded, against the entry before the
array reads): method_calls' loop 585 → 559, richards_like's scheduler step
14,128 → 13,418, a `fib` call 90.1 → 86.4, closures' `fs[i](r)` call 253.3
→ 217.3, its `counter()` loop 672 → 653.

`bench/js` on aarch64 after the six entries above (qemu guest
instructions, against master 23c6ae9a; x86-64 from callgrind at
ca9959b2): 15.846G → 14.798G (−6.6%): richards_like 1.284G → 0.825G
(−35.8%; x86-64 0.382G), method_calls 1.840G → 1.439G (−21.8%; 0.567G),
fib 0.539G → 0.454G (−15.8%; 0.217G), closures 0.889G → 0.836G (−6.0%;
0.423G), string_build −2.8%, map_set −1.5%, regex −0.9%, the rest within
±0.5%. Still open on aarch64, by value: richards_like's polymorphic
`this.tasks[i].run(this)` guard (~100 instructions a call through its
memos) and the method guards whose receivers are of several classes
(`take`/`give`: the layout proof keeps one layout; a direct-mapped memo by
`[[Prototype]]` was tried and saved nothing measurable); method_calls'
three guards (~175 an iteration, x86-64 ~115), its arithmetic's Number
checks (x86-64 compiles in Number-only field facts) and the class
binding's cell read; the native call sequence itself (`fib`: ~90 a call,
x86-64's headerless calls, lazy hidden counts and whole-activation limit
proofs are not ported); closures' fresh-closure guard decode, box reads
and writes and `MakeClosure`; then allocation sinking, the lazily pending
markers, inlining callees that make tail calls, a derived class's
`InitFields` with fields and a far array's growth past the pooled part.

### 5.2 Regex throughput

The O(subject) costs on matches that should be O(1) are fixed (an anchored
scan retrying every offset, a per-call transcode, unfiltered start offsets,
per-attempt allocations). Candidate starts are found by the units a match
opens with (`regex/prefix.rs`): for each of its first (up to 16) units the
union of what every atom that can consume there accepts, through
alternations and a loop's first iteration; the two positions whose units are
rarest are tested a 64-bit word of units at a time and the whole opening only
where both hold. A `for-of` over `matchAll` steps without iterator result
objects, and a global `match` shares one string between equal matches.

Against node 22, release build, best of 5-8 runs on a loaded shared machine
(the instruction counts, from callgrind, are the steadier measure; whole
process, ~6M of it start-up):

| | kataan before | kataan now | node | instructions |
| --- | --- | --- | --- | --- |
| `s.split(/\s+/)`, `s = "word ".repeat(120000)` | 11 ms | 11-13 ms | 10-15 ms | |
| `s.replace(/o/g, '0')` | 1 ms | 1 ms | 11-14 ms | |
| `exec` loop `/w(or)d/g`, summing `m[1].length` | 27 ms | 22-25 ms | 6-23 ms | 535M -> 405M |
| `for (const x of s.matchAll(/(\w)\w*/g))` | 37 ms | 19-20 ms | 5-10 ms | 711M -> 465M |
| `/abc/.test(t)` x 20, `t = "abd abe abf ".repeat(100000)` | 20 ms | 3 ms | 28-37 ms | 594M -> 69M |
| `/ab[cg]x/.test(t)` x 20 | 55 ms | 3 ms | 6-13 ms | 1,602M -> 70M |
| `t.match(/abf/g)` | 8 ms | 4 ms | 4-6 ms | 114M -> 71M |

What is left is the dense `exec` / `matchAll` loop, and it is per match, not
the matcher. Of ~3,640 instructions per `exec` (it was ~4,400) the scan is
~550. Reading the result is cheap now. `n += m[1].length` costs ~110 in
compiled code, where it was ~790: an array's side bits tell its plain
elements apart without a look at its auxiliary object (§5.1). In
`matchAll`, `k += x.index & 1` costs ~107 through the aux-link table, where
it was ~570. The result's array and auxiliary object take
~360 (was ~530). They are built in one step from a layout the interpreter
keeps (`index`, `input`, `groups`; under `d` also `indices`, whose array
holds `groups`), with no keyed define and no barrier work a fresh young cell
does not need. Of what remains, ~140 is the `aux_props` hash entry, made and
then pruned by the next collection.

The rest:

- The capture strings cost ~465 for two. Each is one `Small` rope node (up
  to 37 bytes inline, one allocation) and a heap cell; a one-unit capture is
  the interned string. A `Slice` of the subject's buffer would only save the
  copy of a capture longer than 37 bytes, and would keep the whole subject
  alive, so it is not worth it for typical captures.
- The collections the allocations bring cost ~440.
- The native call from compiled code cost ~750 and costs ~450 now (§5.1,
  "Native calls from compiled code"): the method read is a site memo of
  the plain RegExp's prototype slot, the host dispatches `exec` / `test`
  by the cell's entry code, and `test`'s `RegExpExec` is proved at the call
  site. Per `exec` in the dense loop, 3,636 -> ~3,450 instructions (the
  whole program 428M -> 405M). `/ab[cg]/.test(t)` of a 15-unit subject,
  120,000 times: 355M -> 283M.
- The one-step `exec`'s bookkeeping and the `matchAll` step's plumbing
  (§5.1, "The host's side of a built-in call"): the whole dense `exec`
  program 405M -> 366M instructions, the `matchAll` one 464M -> 356M, and
  120,000 `/wor/.test(str)` of a 12-unit subject 240M -> 208M.

---

## 6. Design invariants that still constrain remaining work

- **Own JS bytecode + VM; WASM is a *peer* engine sharing the backend, not a
  compile target.** Routing JS through WASM would forfeit guard-based deopt. The
  engines share the GC + heap, the native backend, the value/interop boundary,
  and the host runtime; the two bytecodes stay distinct. The one place emitting
  WASM *for JS* is the sandbox fallback (2.1).
- **Serializable, host-native artifacts.** Position-independent (indexed, never
  live pointers), host-native integer encoding with a cheap on-demand byte-swap
  for a mismatched host — not a slow canonical encoding, not a recompile.
  Versioned + integrity-checked: version/flags mismatch or bad checksum →
  recompile; host-encoding mismatch, same version → convert. Atoms module-local +
  remapped on load; IC slots/shapes are runtime state, never serialized; function
  bodies lazy. One artifact store for JS bytecode and compiled WASM.
- **Two engines, one truth.** `nbvm` and `nbexec` must agree; `nbvm` faults
  cleanly to `nbexec` rather than producing a wrong-but-silent result. A new
  builtin landed only in `nbexec` is reached via that fallback — acceptable, but
  note it.
- **No raw handles across the host boundary.** The GC compacts, so any JS value
  held by host (Rust/C) code between engine calls must be rooted through a handle
  scope or a persistent handle (§4.0), never a bare relocatable `Handle`. Host
  callbacks are called at engine safepoints and must not stash un-rooted values;
  a Rust `panic` / C longjmp must be trapped at the boundary and turned into a JS
  throw rather than unwinding through engine frames.

---

## 7. Definition of done

Kataan is "complete" when:

1. **JS:** the full upstream Test262 ledger is **empty** for every implemented
   feature area, and the skip-gated subsystems (Temporal, Atomics/SAB + agents,
   decorators, modules) are themselves implemented and passing — not merely
   skipped.
   (Status 2026-12: decorators done — semantics, not just syntax.)
2. **Runtime:** real npm packages run; the module system, event loop, web-platform
   globals, `fetch`/`crypto`, and the Node-compat subset (§4) cover common
   programs; a CLI + REPL stand beside `node`/`bun` for everyday use.
3. **JIT:** hot functions JIT regardless of object/string/closure content, with a
   baseline + optimizing tier, type-feedback speculation, sound deopt, and a
   GC-safe native re-entry substrate — proven against the interpreter and fuzz.
4. **WASM:** the upstream spec suite passes for MVP + reference-types + the
   implemented proposals, with full JS↔WASM interop, WASI, and a compiling tier
   on the shared backend.
5. **D′ / code-cache:** any initialized heap snapshots, `mmap`-reloads zero-copy
   (or via one-time conversion) and executes; the content-addressed,
   verifier-guarded, cross-context-shareable store passes the hundreds-of-bases
   churn scenario.
6. **Always:** pure Rust, `unsafe` quarantined + audited; CI green across the
   feature matrix incl. `no_std`; embeddable in <30 lines via the Rust and C APIs
   — including the §4.0 host-function registration API (register native
   functions/constructors, marshal values through rooted handle scopes, throw and
   re-enter JS) that the runtime globals themselves are built on.

---

## 8. Reused Karpelès Lab crates

- **`purecrypto`** — `crypto.subtle`/WebCrypto, `getRandomValues`, `randomUUID`,
  TLS. No foreign crypto.
- **`rsurl`** — HTTP/HTTPS behind `fetch` and the Node `http(s)` compat layer.
- **`intl`** — Unicode/Intl primitives (normalization, case mapping/folding, char
  properties, collation) behind the Intl services (§3.3).
- **`puremp`** — multi-precision maths (bignum, …). **Now the `BigInt` backend**:
  `src/bignum.rs` is a thin wrapper (`pub struct BigInt(puremp::Int)`) over
  `puremp = { default-features = false, features = ["int"] }` (no_std + `alloc`),
  preserving the prior API so `Cell::BigInt` and all call sites are untouched.
  Truncated `div_rem`, two's-complement bit ops, `mod_2k` wrapping, and
  `write_radix` map directly.

Patterns shared: tri-modal lib/CLI/C-FFI packaging, `unsafe` quarantine,
feature-gated layered modules, sans-I/O core, cargo-fuzz harnesses.
