//! The **interpreter**: the runtime the bytecode VM ([`crate::nbvm`]) runs in
//! (`ROADMAP.md` §2.0).
//!
//! [`Interp`] owns one [`Realm`] (the GC heap and its intrinsics), the global
//! environment, every built-in object and native function, the promise job
//! and timer queues, the module loader, created realms / ShadowRealms,
//! `$262.agent` workers, and the console. User code — scripts, modules, eval
//! code, `Function` bodies — is compiled to bytecode and runs on the VM
//! *hosted* by the interpreter through [`crate::nbvm::VmHost`]: the VM keeps
//! its values in registers and delegates everything else (property access on
//! exotic objects, built-ins, coercions, environments of `eval`/`with`,
//! declaration instantiation, job queues) to the interpreter. There is no
//! second execution engine: the interpreter never evaluates AST statements or
//! expressions itself (the tree-walker it started as was retired once the VM
//! ran the whole Test262 corpus).
//!
//! [`Realm`]: crate::realm::Realm
//!
//! Pure, safe `alloc`-only Rust.

use crate::ast::{BinaryOp, BindingTarget, Expr, Program, Stmt, UnaryOp};
use crate::common::Span;
use crate::env::Scope;
use crate::heap::Handle;
use crate::nanbox::{NanBox, Unpacked};
use crate::realm::{Realm, RealmIntrinsics};
use alloc::string::String;
use alloc::vec::Vec;

/// Why execution stopped.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ExecError {
    /// Something the engine cannot run with correct semantics: a program the
    /// bytecode compiler refuses, or a fault of the bytecode VM. Not a JS throw
    /// (`try`/`catch` never sees it).
    Unsupported(&'static str),
    /// A thrown JS value, propagating until a `catch` handles it.
    Throw(NanBox),
    /// The host's watchdog tripped (see [`crate::interrupt`]). It is *not* a
    /// throw, so `try`/`catch` never sees it — otherwise `while (true) { try {}
    /// catch (e) {} }` would swallow the deadline and the watchdog would be
    /// advisory rather than enforced. `finally` and `using` disposal are skipped
    /// for the same reason: a hard deadline cannot promise to run cleanup that
    /// may itself loop forever.
    Interrupted,
}

/// One SplitMix64 step: scrambles an input word into a well-distributed output.
/// Used to derive `Math.random`'s initial `xorshift128+` state — SplitMix64 is
/// the standard finalizer for xorshift seeding (it spreads the mixed entropy
/// across the state and avoids the all-zero fixed point).
const fn splitmix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A high-resolution monotonic cycle counter (the CPU timestamp counter), read
/// for entropy. Roughly tracks machine uptime in cycles and changes on every
/// call. Returns 0 on architectures without a cheap unprivileged counter, where
/// the caller leans on its other entropy sources.
// One of the small, audited VM primitives the crate's `unsafe_code = "deny"`
// policy permits to opt back in: both reads are unprivileged, have no
// preconditions, and no memory effects.
#[allow(unsafe_code)]
fn cycle_counter() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `rdtsc` is unconditionally available on x86_64 and has no
        // preconditions or memory effects.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    #[cfg(target_arch = "aarch64")]
    {
        let v: u64;
        // SAFETY: reading the virtual count register is an unprivileged,
        // side-effect-free instruction on aarch64.
        unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
        v
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        0
    }
}

/// Produces the initial `xorshift128+` state for a new interpreter's
/// `Math.random`.
///
/// With the `crypto` feature it draws 128 bits from purecrypto's OS CSPRNG
/// ([`purecrypto::rng::OsRng`], i.e. `getrandom(2)` on Linux). Otherwise (the
/// `no_std` / no-`crypto` core) it builds a best-effort, non-deterministic seed
/// by mixing every cheap entropy source available — a high-resolution cycle
/// counter, the wall clock (with `std`), the process id, and an ASLR-derived
/// stack address — through SplitMix64. There is no fixed compile-time seed.
///
/// Either way `Math.random` is *not* a security RNG; WebCrypto
/// (`crypto.getRandomValues`) is the path for that. The fallback may be weak on
/// a target that exposes none of the above, but it is never constant.
fn math_random_seed() -> [u64; 2] {
    #[cfg(feature = "crypto")]
    {
        use purecrypto::rng::{OsRng, RngCore};
        // `OsRng::next_u64` can `panic!` on a getrandom failure (seccomp without
        // the syscall allowed, no `/dev/urandom`, …). A sandboxed embedder must
        // not be aborted by that during `Interp::new`; catch the unwind (when
        // `std` is available) and fall through to the best-effort entropy mix
        // below (RNG-1). Untrusted JS cannot reach this path — it is robustness
        // for the host.
        #[cfg(feature = "std")]
        let drawn: Result<[u64; 2], _> = std::panic::catch_unwind(|| {
            let mut rng = OsRng;
            [rng.next_u64(), rng.next_u64()]
        });
        #[cfg(not(feature = "std"))]
        let drawn: Result<[u64; 2], ()> = {
            let mut rng = OsRng;
            Ok([rng.next_u64(), rng.next_u64()])
        };
        // An all-zero draw (probability 2^-128) would be the generator's fixed
        // point; fall through to the entropy mix rather than accept it.
        if let Ok(s) = drawn
            && s[0] | s[1] != 0
        {
            return s;
        }
    }

    // The golden-ratio value is the SplitMix64 avalanche basis (not a seed): the
    // output varies because the entropy sources below are XOR-mixed into `acc`.
    let mut acc: u64 = 0x9E37_79B9_7F4A_7C15;
    acc ^= cycle_counter();
    #[cfg(all(
        feature = "std",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    {
        if let Ok(d) =
            std::time::SystemTime::now().duration_since(std::time::SystemTime::UNIX_EPOCH)
        {
            acc ^= (d.as_nanos() as u64).rotate_left(32);
        }
        acc ^= u64::from(std::process::id()).wrapping_mul(0x2545_F491_4F6C_DD1D);
    }
    // ASLR / stack-layout entropy: the address of a local variable.
    let here = 0u8;
    acc ^= (&here as *const u8 as u64).rotate_left(17);

    // Avalanche `acc` into two independent state words; forcing a low bit keeps
    // the pair off the all-zero fixed point without reintroducing a constant.
    let s0 = splitmix64(acc) | 1;
    let s1 = splitmix64(acc.wrapping_add(0x9E37_79B9_7F4A_7C15));
    [s0, s1]
}

/// The interpreter: the realm, built-ins and host services the bytecode VM
/// runs in. [`Interp::run`] compiles and runs a Script; values are
/// [`NanBox`]es over the realm's GC heap.
pub struct Interp {
    /// Boxed so a hosted VM run can take it and hand it back for each
    /// delegated call by swapping a pointer (see [`VmHost::take_realm`]).
    ///
    /// [`VmHost::take_realm`]: crate::nbvm::VmHost::take_realm
    realm: alloc::boxed::Box<Realm>,
    /// While the reviver-aware `JSON.parse` runs: the first code point of the
    /// private-use block standing in for the text's lone surrogates (see
    /// `json::json_text_chars`), 0 when it has none.
    json_lone_base: u32,
    /// Empty stand-in realms parked in `realm` while a hosted VM run holds the
    /// real one — reused, so entering the VM from a host call (a callback) does
    /// not build a fresh `Realm` each time. Boxed: a spare is swapped into
    /// `realm` by pointer.
    #[allow(clippy::vec_box)]
    realm_spares: Vec<alloc::boxed::Box<Realm>>,
    /// The current lexical scope (innermost).
    current: Scope,
    /// The current *variable* environment — the function/program/eval scope that
    /// `var` and top-level function declarations hoist into. Tracks where the
    /// Annex B.3.3 runtime binding-update writes a block-level function value.
    var_scope: Scope,
    /// Override for the variable environment of the *next* eval body's hoisting
    /// pass (the spec's `varEnv`, distinct from the fresh lexical env `lexEnv`).
    /// A sloppy `eval` runs its lexical (`let`/`const`/`class`) declarations in a
    /// fresh child scope, but hoists its `var`/function declarations OUT into the
    /// caller's variable environment (direct) or the global environment
    /// (indirect). Set by `eval_string`, consumed (taken) by the eval body's
    /// `hoist_with_kind`; `None` for ordinary function/program hoisting (where
    /// `varEnv == lexEnv`).
    eval_var_scope: Option<Scope>,
    /// True while running a `$262.evalScript` body, which is a *Script* (its
    /// `var`/function global bindings are non-configurable per
    /// GlobalDeclarationInstantiation), not an indirect `eval` (whose global
    /// `var`/function bindings are configurable/deletable). It otherwise shares
    /// the eval-body machinery (`run_eval_body`).
    script_eval_globals: bool,
    /// The block-level function declarations that the Annex B.3.3 legacy
    /// extension var-hoists into the current variable environment — i.e. the only
    /// declarations whose outer `var` binding is updated when they are *executed*.
    /// Excludes names that conflict with a parameter or an already-present binding
    /// (where the extension does not apply).
    ///
    /// Each entry is `(name, declaration span)`. The span is what makes it a
    /// *declaration* set rather than a name set: applicability is decided per
    /// declaration, so a nested block that redeclares an applicable name — where
    /// the enclosing block's lexical binding makes the inner one inapplicable —
    /// must not trigger the update on the outer declaration's behalf. Spans are
    /// unique within one program, and the list is saved/restored per invocation
    /// and per `eval`, so it only ever holds one program's declarations.
    annexb_block_fns: Vec<(String, Span)>,
    /// Lazily-created built-in iterator prototypes keyed by `@@toStringTag`
    /// (`"Array Iterator"`, `"String Iterator"`, `"Map Iterator"`, …). Each is an
    /// object chained to `%IteratorPrototype%` with an inherited `next` and the
    /// tag, so `Object.getPrototypeOf(arr.values())` is a real
    /// `%ArrayIteratorPrototype%` (reflection tests).
    builtin_iter_protos: alloc::collections::BTreeMap<&'static str, Handle>,
    /// The comparison settings of the collator `localeCompare` makes from no
    /// locales and no options (`default_locale_compare`), once made.
    #[cfg(feature = "intl")]
    default_collator: Option<alloc::rc::Rc<intl_fmt::CollatorParams>>,
    /// The settings of the last few collators compared with, by handle
    /// (`Interp::collator_ordering`).
    #[cfg(feature = "intl")]
    collator_memo: alloc::vec::Vec<(u64, alloc::rc::Rc<intl_fmt::CollatorParams>)>,
    /// Intrinsic `Temporal.<Type>.prototype` handles, indexed by `TemporalKind`.
    temporal_protos: Vec<Option<Handle>>,
    /// Whether `new.target` is lexically in scope at the current execution point —
    /// true inside a non-arrow function/method/constructor body, a class field
    /// initializer, or a static block; false at top-level script/module code. An
    /// arrow inherits the enclosing value (it is transparent to `new.target`). A
    /// *direct* `eval` uses this to decide whether `new.target` is a valid token in
    /// the eval code (the dynamic call depth is wrong here because an arrow defined
    /// at the top level is on the call stack but has no `new.target` in scope).
    new_target_in_scope: bool,
    /// Whether `super(...)` is lexically in scope for a *direct* `eval` at the
    /// current point — true inside a derived class constructor, transparently
    /// inherited by arrows defined there, reset by any other non-arrow function.
    super_call_in_scope: bool,
    /// How many `eval` / `$262.evalScript` bodies are running nested: each one
    /// parses, compiles and enters a VM run on the native stack. Checked
    /// against `limits.max_eval_depth` (a catchable `RangeError` past the cap).
    eval_depth: usize,
    /// `xorshift128+` PRNG state backing `Math.random` (pure Rust, no foreign
    /// code). Two 64-bit words give a 2^128-1 period; seeded by
    /// [`math_random_seed`].
    rng_state: [u64; 2],
    /// The current `this` binding (method/constructor receiver).
    this_val: NanBox,
    /// `new.target` for the current invocation (the constructor when reached via
    /// `new`, else `undefined`; arrows inherit the enclosing value).
    new_target: NanBox,
    /// One-shot `newTarget` override for the next `construct` (set by
    /// `Reflect.construct(target, args, newTarget)`); else `new.target` is the callee.
    reflect_new_target: Option<NanBox>,
    /// One-shot: the next `call_method` was reached through a *generic*
    /// `Array.prototype.<m>` invocation (e.g. `Array.prototype.reduce.call(o)`),
    /// so a primitive-wrapper `this` must be treated as an array-like object
    /// (read its own `length`/indexed properties) rather than unwrapped to its
    /// boxed primitive and dispatched as a String/Number/Boolean method.
    array_proto_generic: bool,
    /// One-shot: `RegExp(pattern)` called as a function already ran step 1's
    /// `IsRegExp(pattern)` (an observable `@@match` read) before handing over to
    /// the constructor path, which takes this result instead of re-reading it.
    regexp_pattern_is_regexp: Option<bool>,
    /// The arrays whose `join`/`toString`/`toLocaleString` is in progress, so a
    /// cycle (`a = [b]; b = [a]`) renders the revisited array as `""`, as every
    /// web engine does, instead of recursing natively until the stack overflows.
    join_stack: Vec<Handle>,
    /// `JSON.stringify`'s per-shape key plans, kept from one call to the next
    /// (a plan depends on the shape alone), so serializing many objects built
    /// alike, one call each, plans each shape once.
    json_shape_memo: Vec<alloc::rc::Rc<json::JsonShapeKeys>>,
    /// `JSON.stringify`'s "no `toJSON` on this prototype's chain" proofs,
    /// `(prototype, prototype epoch)`, kept from one call to the next.
    json_proofs: [(u64, u64); 4],
    /// The capacity `JSON.stringify` gives its next output buffer: the last
    /// output's size, clamped.
    json_out_hint: usize,
    /// `JSON.parse`'s transition caches, record templates and stack storage,
    /// kept from one call to the next (see `json_parse::JsonParseMemo`);
    /// taken out for the length of a parse.
    json_parse_memo: Option<alloc::boxed::Box<json_parse::JsonParseMemo>>,
    /// When a *generic* array-like receiver is materialized for an iteration
    /// method (`map`/`filter`/`forEach`/`reduce`/…), this records which indices
    /// were actually *present* (`HasProperty`) on the source object, so those
    /// methods skip the holes per spec (`Array.prototype.filter.call({1:11,
    /// length:2})` skips the absent index 0). `None` for a dense real array (no
    /// holes are tracked — the dense fast path is unchanged).
    array_like_present: Option<alloc::vec::Vec<bool>>,
    /// The interpreter's WebAssembly world: one shared store holding every
    /// instance, plus the JS objects and values bridged into it (see
    /// [`wasm::WasmState`]).
    wasm: alloc::boxed::Box<wasm::WasmState>,
    /// The `Symbol.for` global registry: shared symbols keyed by string.
    symbol_registry: alloc::collections::BTreeMap<String, NanBox>,
    /// The registry the other way round, keyed by the symbol's value bits
    /// (`Symbol.keyFor`, CanBeHeldWeakly): a registered symbol is rooted for
    /// good and the collector does not move cells, so its bits identify it.
    symbol_registry_keys: alloc::collections::BTreeMap<u64, String>,
    /// Cached well-known symbols (e.g. `Symbol.iterator`), created on first use.
    well_known_symbols: alloc::collections::BTreeMap<&'static str, NanBox>,
    /// The property-storage key of `Symbol.hasInstance`, once computed (the
    /// `instanceof` fast path probes it on every evaluation).
    has_instance_key: Option<alloc::boxed::Box<str>>,
    /// The frozen template-strings object for each tagged-template site (keyed by the
    /// compiler's site identity — see `Compiler::template_site` — *and* the eval-site epoch, so the same array is passed to the
    /// tag on every evaluation of that site). The epoch disambiguates distinct `eval`
    /// calls whose identical source text shares one cached-and-leaked AST: per
    /// GetTemplateObject each `eval` invocation is a *different* site, but a loop inside
    /// one eval is the *same* site.
    ///
    /// The site identity is a 64-bit hash, so each entry also keeps the site's
    /// raw strings: a hit must match them (a colliding site — distinct text
    /// under one hash — gets its own array instead of another site's), and a
    /// bucket holds every distinct site under its key.
    #[allow(clippy::type_complexity)]
    tagged_template_cache:
        alloc::collections::BTreeMap<(u64, u64), Vec<(alloc::boxed::Box<[String]>, NanBox)>>,
    /// Set by the first-class `String.prototype.{match,…,split}` call path once it
    /// has done `GetMethod(searchValue, @@method)` (found nothing) and is about to
    /// run the string algorithm: the method-dispatch delegate then does not look
    /// the symbol method up a second time (a getter / Proxy `get` saw two reads).
    string_symbol_checked: bool,
    /// Set by the first-class `Date.prototype.<method>` call path, whose
    /// method is the built-in itself (already resolved): the by-name dispatch
    /// then runs it rather than re-resolving `<method>` on the receiver's
    /// chain, which for a subclass overriding it (`super.getUTCDate()` in
    /// its override) would call the override again, without end.
    date_method_resolved: bool,
    /// The template-cache epoch of the currently executing eval body (0 at the top
    /// level / outside any eval). Set for the dynamic extent of one `run_eval_body`.
    eval_site_epoch: u64,
    /// Monotonic counter minting a fresh `eval_site_epoch` for each eval invocation.
    eval_site_counter: u64,
    /// `RegExp.prototype`, recorded at setup so RegExp instances can link their
    /// `[[Prototype]]` to it (and species lookups resolve cheaply).
    regexp_proto: Option<Handle>,
    /// The *main* realm's `%RegExp.prototype%`, captured once after the main
    /// `install_globals` (before any `$262.createRealm()` can clobber
    /// `regexp_proto`). Used together with each created realm's own
    /// `%RegExp.prototype%` to make the `get RegExp.prototype.source`/flag-getter
    /// `SameValue(R, %RegExpPrototype%)` special-case *realm-aware*: only the
    /// currently-running realm's prototype sentinel returns `"(?:)"`/`undefined`;
    /// a foreign-realm prototype (or any other non-RegExp) throws a `TypeError`.
    main_regexp_proto: Option<Handle>,
    /// The `%RegExp%` intrinsic constructor handle, recorded at setup. Used to
    /// brand-check the receiver of the Annex B.2.5 legacy static accessors
    /// (`RegExp.$1`/`input`/`lastMatch`/…), which require `this === RegExp`.
    regexp_ctor: Option<Handle>,
    /// `(%AbstractModuleSource%, %AbstractModuleSource.prototype%)`, built on
    /// first use (source-phase-imports). Memoized because the intrinsic must be
    /// *one* object: a module source bound by `import source x from …` has to be
    /// an `instanceof` the very constructor a host hook (`$262.AbstractModuleSource`)
    /// handed out earlier.
    module_source_intrinsic: Option<(Handle, Handle)>,
    /// Leak-once cache interning `Intl.NumberFormat` currency/unit codes to `&'static str`
    /// (the `intl` crate's options take `'static`); bounded by the distinct codes a program
    /// uses.
    #[cfg(feature = "intl")]
    intl_intern: alloc::collections::BTreeMap<String, &'static str>,
    /// The `[[HomeObject]]` of the currently-running object-literal method — the
    /// object the method was defined on — so its `super.x` resolves through that
    /// object's prototype (when there is no enclosing class home).
    current_home_object: Option<Handle>,
    /// Whether execution is directly inside a class field initializer or static
    /// initialization block (with no intervening non-arrow function boundary). A
    /// *direct* `eval` here inherits the ContainsArguments early error: an
    /// `arguments` reference in the eval body is a SyntaxError. Reset to `false`
    /// across ordinary function/method calls (an arrow keeps it, matching the
    /// lexical `arguments` inheritance).
    in_field_initializer: bool,
    /// While a *parameter default value* is being evaluated, the BoundNames of
    /// the enclosing function's formal parameters (plus `arguments` for a
    /// non-arrow). A sloppy direct `eval("var X")` running here is an
    /// EvalDeclarationInstantiation early error (SyntaxError) when `X` is one of
    /// these names — the function has a separate parameter environment that
    /// already binds them (`function f(a = eval("var a")) {}`). `None` outside
    /// parameter-default evaluation; cleared across function boundaries so a
    /// nested call / the body never sees the outer parameter set.
    eval_param_names: Option<Vec<String>>,
    /// The promise-reaction microtask queue, drained after the script.
    microtasks: alloc::collections::VecDeque<Job>,
    /// The host's **async context** ([`Interp::async_context`]): an opaque
    /// value (`undefined` when none) captured by every promise reaction and
    /// restored while its job runs.
    async_context: NanBox,
    /// Saved async contexts of the jobs running now (each the context
    /// around a job, kept rooted while the job runs; only ones that are
    /// objects).
    async_saved: Vec<NanBox>,
    /// The host's promise hook ([`Ctx::set_promise_hook`]), a persistent
    /// handle: told about promise creation, reaction jobs and settlement.
    promise_hook: Option<u32>,
    /// Whether the promise hook is running (its own promises are not reported).
    in_promise_hook: bool,
    /// HostPromiseRejectionTracker events, when the host asked for them
    /// ([`Interp::track_promise_rejections`]): a persistent handle on the
    /// promise, whether the event is a late `handle` (else a `reject`), and
    /// for a `reject` the async context then current (a persistent handle;
    /// `None` when there was none).
    rejection_tracker: Option<Vec<(u32, bool, Option<u32>)>>,
    /// Whether the running job is one of a plain microtask drain's (not of a
    /// wait for one promise to settle): a VM resumption job may then run the
    /// resumption jobs queued right behind it in its own context (see
    /// `VmHost::peek_batch_job`), as the drain would run them next.
    async_batch: bool,
    /// Whether the running job is one of the collecting event loop's
    /// (`run_event_loop_collecting`): a batch of resumptions (see
    /// `async_batch`) then ends once a collection is due, so the loop can
    /// make it between two jobs.
    async_batch_gc: bool,
    /// Set by the collecting event loop for the job it runs next, and taken
    /// by that job first thing (so no job run from inside it sees it): a VM
    /// resumption job then runs with collection enabled inside the resumed
    /// body (see `nbvm::resume_vm_async`), its host frames holding nothing
    /// [`gc_roots`](Self::gc_roots) misses.
    job_gc: bool,
    /// The serial number of the innermost running host function call (see
    /// `crate::realm::host_roots`): whether a built-in's call was the first
    /// one a VM crossing (or a stepping root scope) made.
    call_serial: u32,
    /// The running host function call's number and the root-scope
    /// activation it got (`HostRoots::activation` of the call
    /// `call_with_this` made: nonzero when it is the first host call since
    /// a linked crossing, or one relayed to): what
    /// [`run_rooted`](Self::run_rooted) checks before letting a script it
    /// runs collect. `(0, 0)` outside host calls, and inside a scoped call's
    /// `HostScope::with_ctx` (whose closure holds bare values).
    run_gc: (u32, u32),
    /// The values the collecting event loop keeps alive (the script's
    /// completion value) while it runs, rooted by [`gc_roots`](Self::gc_roots)
    /// for a collection inside one of its jobs.
    loop_keep: Vec<NanBox>,
    /// The inline cache of `PromiseResolve`'s read of `%Promise.prototype%`'s
    /// `constructor` (see `Realm::plain_promise_constructor`).
    promise_ctor_ic: crate::ic::PropertyCache,
    /// The inline cache of the read of `%Promise.prototype%`'s `then` (see
    /// `Realm::plain_promise_then`).
    promise_then_ic: crate::ic::PropertyCache,
    /// The intrinsic `Promise` machinery captured at start-up, for the
    /// promise fast paths (see `promise::PromiseIntrinsics`).
    promise_intrinsics: Option<promise::PromiseIntrinsics>,
    /// Pending `setTimeout` callbacks (macrotasks), run after the microtask queue
    /// drains — ordered by absolute virtual fire-time `at`, then insertion (`seq`).
    macrotasks: TimerQueue,
    /// Monotonic id handed out by `setTimeout` (for `clearTimeout`).
    timer_next_id: u64,
    /// Monotonic insertion counter breaking equal-`at` ties.
    timer_seq: u64,
    /// The **virtual clock** (milliseconds). There is no real time source in the
    /// cooperative single-threaded model, so time is modeled: dispatching a
    /// macrotask advances `virtual_now` to that timer's scheduled fire-time
    /// (`at = virtual_now-at-schedule + delay`). `$262.agent.monotonicNow()` reads
    /// this clock, so a worker that parks in `Atomics.waitAsync(…, timeout)` and is
    /// released by the timeout observes `monotonicNow()` advance by ~`timeout`.
    /// (`Date.now()` is deliberately NOT tied to this — it uses the wall clock so
    /// `Date` tests see a real epoch timestamp.)
    virtual_now: f64,
    /// Whether the currently-executing code is in strict mode (`"use strict"`),
    /// which propagates into nested functions.
    strict: bool,
    /// The global object (`globalThis`) — substituted for an `undefined`/`null`
    /// `this` when calling a non-strict function.
    global_this: NanBox,
    /// Captured `console.log` output (a line per call).
    output: String,
    /// The global (root) lexical scope, captured once at construction. Indirect
    /// `eval` and the `Function` constructor run against a fresh child of this,
    /// regardless of the caller's current nesting.
    global_scope: Scope,
    /// Per-`$262.createRealm()` **and** per-`ShadowRealm`-instance global
    /// environments — each a *genuinely distinct* realm: its own global scope
    /// populated by a fresh `install_globals` (so its `Array`/`Object`/`TypeError`/…
    /// are separate heap cells from every other realm's), its own global object, and
    /// a snapshot of its intrinsic prototype pointers. These back cross-realm
    /// identity (`other.Array !== Array`) and `ShadowRealm` isolation (a shadow
    /// realm's `globalThis` side effects never leak out). The realm object /
    /// `ShadowRealm` instance returned to JS stores an index into this vector under a
    /// hidden slot.
    created_realms: Vec<CreatedRealm>,
    /// The pristine realm new realms are copied from (see
    /// `realm_template`), made by the first `create_realm_env`; its cells
    /// are roots while it is kept.
    realm_template: Option<alloc::boxed::Box<realm_template::RealmTemplate>>,
    /// The template was refused (see `realm_template`): realms are built.
    realm_template_refused: bool,
    /// `GetFunctionRealm` side table: maps a callable's raw handle to the index of
    /// the `$262.createRealm()` realm (`created_realms`) it belongs to. A function
    /// *absent* from this map belongs to the main realm. Populated for every
    /// callable installed into a created realm's global (so `other.Object`,
    /// `other.Function`, … carry their realm) and for functions built *by* a
    /// created realm's `Function`/`GeneratorFunction` constructor (so
    /// `new other.Function()` carries the other realm). Consulted only on the
    /// cross-realm `GetPrototypeFromConstructor` fallback (a `newTarget` whose
    /// `.prototype` is not an Object), so it never perturbs same-realm construction.
    fn_realm: alloc::collections::BTreeMap<u64, usize>,
    /// The environment values (`Cell::Env`) made over a scope chain rooted at
    /// a created realm's global scope, by raw handle, and that realm's index.
    /// Weak, as `fn_realm` is: each one keeps its realm alive while it lives
    /// (code reaching that environment resolves the realm from it, see
    /// [`Interp::realm_of_scope`]), and is dropped with it.
    env_realm: alloc::collections::BTreeMap<u64, usize>,
    /// The `created_realms` slots a collection freed (see `gc`), reused by
    /// the next realms made.
    free_realms: Vec<usize>,
    /// The running-realm states [`Interp::enter_realm`] saved, innermost last
    /// (see [`call::RealmGuard`]): roots of every collection.
    realm_guards: Vec<call::SavedRealm>,
    /// What Rust frames that swap the running environment by hand saved
    /// (see [`gc::HeldEnv`]), innermost last: roots of every collection.
    held_envs: Vec<gc::HeldEnv>,
    /// The `created_realms` index of the realm whose function is *currently
    /// executing* — `None` for the main realm. Pushed on entry to every native
    /// method dispatch and every user-closure invocation (derived from the
    /// callee's `GetFunctionRealm`, falling back to the callee's captured global
    /// scope), restored on return. Consulted by [`Interp::make_error`] so an error
    /// thrown by a cross-realm intrinsic (e.g. `otherRealm.String.prototype.valueOf`
    /// called on a bad `this`) carries *that realm's* `%TypeError%`, and by
    /// [`Interp::array_species_create`] to identify the current Realm Record for the
    /// `SameValue(C, realmC.[[%Array%]])` cross-realm nullification step.
    cur_realm: Option<usize>,
    /// The *main* realm's global object and global (root) lexical scope, captured
    /// once after the main `install_globals`. `global_this`/`global_scope` are
    /// swapped to a `$262.createRealm()` realm's while a cross-realm function
    /// executes (so its indirect `eval` / `Function` body / sloppy-`this` binding
    /// see *that* realm's globals); these anchors are what they are restored to
    /// when execution returns to a main-realm function (`cur_realm` = `None`).
    main_global_this: NanBox,
    main_global_scope: Scope,
    /// The main realm's realm-wide intrinsic slots, captured alongside them. Those
    /// slots are a single set of `Realm` fields that [`Self::enter_realm`] swaps to
    /// the running realm's, so returning to the main realm needs its own snapshot
    /// to restore (a created realm's lives in `created_realms[i].intrinsics`).
    main_intrinsics: crate::realm::RealmIntrinsics,
    /// Programs parsed at runtime by `eval` / the `Function` constructor, keyed by
    /// source string. The interpreter's function/AST tables hold `&'a` references
    /// into the running program; a dynamically-parsed `Program` must therefore
    /// outlive the borrow. Each distinct source is parsed once, boxed, and leaked
    /// to a `&'static Program` (which coerces to `&'a`); the cache dedupes so a
    /// loop calling `eval` on the same string (or repeated `Function` bodies) does
    /// not re-leak. The leak is bounded by the number of *distinct* eval/Function
    /// sources a program produces.
    eval_programs: alloc::collections::BTreeMap<alloc::vec::Vec<u8>, &'static Program>,
    /// The ES-module loader/linker/evaluator state, present only while running a
    /// module graph (or after a dynamic `import()` has loaded one). `None` for a
    /// plain script — module support is purely additive. See [`module`].
    #[cfg(all(feature = "module", feature = "std"))]
    modules: module::ModuleRegistry,
    /// The import-binding alias table of the *currently evaluating* module:
    /// `local name -> (exporting module's scope, that module's local name)`.
    /// An identifier read consults this first so an imported binding resolves —
    /// *live* — through the exporting module's own scope (so a post-evaluation
    /// mutation in the exporter is observed here). Swapped on each module
    /// boundary; empty for a script.
    #[cfg(all(feature = "module", feature = "std"))]
    module_imports: alloc::rc::Rc<alloc::collections::BTreeMap<String, (Scope, String)>>,
    /// `import.meta` for the currently evaluating module (an object with at least
    /// `url`); `None` outside module code.
    #[cfg(all(feature = "module", feature = "std"))]
    import_meta: Option<NanBox>,
    /// The script origin the next [`Interp::run`] stamps on the code it
    /// compiles (its stack frames' location), taken by that run.
    pub(crate) script_origin: Option<alloc::rc::Rc<crate::nbvm::srcpos::ScriptOrigin>>,
    /// While `Error.prepareStackTrace` runs: a stack it reads renders in the
    /// default format (no recursion into the hook).
    pub(crate) in_prepare_stack: bool,
    /// V8's error shape (a Node host turns it on, [`Interp::set_v8_error_stack`]):
    /// each error has its own `stack` accessor, `Error.prototype` none.
    pub(crate) own_stack: bool,
    /// The persistent slots of the getter and setter every own `stack` shares
    /// (made on first use).
    pub(crate) stack_pair: Option<(u32, u32)>,
    /// The head of Node's report of the last module that failed to parse
    /// (`file:///…:line`, the line, carets; [`Interp::take_module_syntax_context`]).
    #[cfg(all(feature = "module", feature = "std"))]
    pub(crate) module_syntax_note: Option<String>,
    /// The persistent slots of a realm's global object, then of its
    /// intrinsic constructor of each `ERROR_NAMES` entry, once looked up
    /// ([`Interp::error_ctor_cached`]).
    error_ctor_cache: alloc::vec::Vec<Option<u32>>,
    /// `--enable-source-maps`: stack frames map through their scripts'
    /// source maps (see [`Interp::enable_source_maps`]).
    pub(crate) source_maps: Option<alloc::boxed::Box<error_stack::SourceMaps>>,
    /// Set by [`Interp::make_error_ctor`] for the error it makes: capture an
    /// `Error` constructor's stack, skipping the frames up to the innermost
    /// one of this function (a subclass constructor), if any.
    pub(crate) error_ctor_skip: Option<Option<u32>>,
    /// A base "referrer" key for dynamic `import()` evaluated from *script* code
    /// (which has no enclosing module). Lets a script's `import("./x.js")`
    /// resolve relative to the script file rather than the process cwd. `None`
    /// for an ordinary script run.
    #[cfg(all(feature = "module", feature = "std"))]
    script_import_base: Option<String>,
    /// While [`Ctx::compile_function_with_referrer`] compiles, the VM referrer
    /// index its dynamic `import()` calls are stamped with (so a CommonJS
    /// module's `import("./x")` resolves against that module's file).
    #[cfg(all(feature = "module", feature = "std"))]
    dyn_import_referrer: Option<u32>,
    /// Live-binding backing for **module namespace exotic objects**: a namespace
    /// object's heap-handle (raw) maps each exported name to the
    /// `(scope, local name)` slot it reflects. A property read of one of these
    /// names refreshes from the slot so a post-materialisation mutation in the
    /// exporting module is observed (`ns.x` is a *live* binding, per §28.3), while
    /// the property itself stays an ordinary writable/non-configurable data
    /// property so `getOwnPropertyDescriptor` still reports a value.
    #[cfg(all(feature = "module", feature = "std"))]
    module_namespaces:
        alloc::collections::BTreeMap<u64, alloc::collections::BTreeMap<String, (Scope, String)>>,
    /// Deferred Module Namespace exotic objects (import-defer proposal): maps the
    /// object handle to the resolved key of its still-unevaluated target module.
    /// A property access naming one of the module's exports triggers synchronous
    /// evaluation (the spec's deferred semantics) before the live read.
    #[cfg(all(feature = "module", feature = "std"))]
    deferred_namespaces: alloc::collections::BTreeMap<u64, String>,
    /// The key of the module whose body is currently executing, used as the
    /// referrer for a dynamic `import()` when the active scope can't be matched to
    /// a module record (e.g. the `import()` runs inside a nested function/arrow,
    /// so `self.current` is the callee's scope rather than the module's). Saved /
    /// restored around each module body. `None` outside module code.
    #[cfg(all(feature = "module", feature = "std"))]
    active_module_key: Option<String>,
    /// Dynamically-registered **host** native functions (`ROADMAP.md` §4.0),
    /// indexed by the [`Cell::HostFn`](crate::cell::Cell::HostFn) id that names
    /// them. Each slot is `None` while its closure is *taken out* for the
    /// duration of a call (so a re-entrant call to the *same* host function is
    /// detected rather than aliasing a `&mut` closure); it is restored when the
    /// call returns. The boxed closures are runtime state — they capture Rust
    /// data the GC cannot trace and are not serialized (a snapshot drops them,
    /// like IC slots), which is why they live here rather than in the heap.
    host_fns: Vec<Option<HostFn>>,
    /// Test262 `$262.agent` cooperative-scheduler state (see [`agent`]).
    agent: AgentState,
    /// The host's structured-clone hooks (see `structured_clone`).
    clone_hooks: structured_clone::CloneHooks,
    /// Two-entry memo of the last regex subjects' UTF-16 code units (most recent
    /// first), keyed by the string cell's raw handle. `RegExpBuiltinExec` needs
    /// the subject as `[u16]`, and every `@@replace`/`@@match`/`@@split` — plus
    /// any user `while ((m = re.exec(s)))` — re-execs against the *same* string,
    /// so re-deriving the units per match made those operations quadratic in the
    /// subject length; the second entry keeps a long subject's units while the
    /// loop body runs other regexps over each match (one entry was evicted every
    /// iteration there). A raw handle encodes the slot generation, so a freed and
    /// reused slot never matches a stale entry; string cells are immutable, so a
    /// live match is always still valid.
    subject_units_cache: [Option<(u64, alloc::rc::Rc<Vec<u16>>)>; 2],
    /// The reusable code-unit buffer of the one-step string/RegExp
    /// operations (see `regexp::Subject`).
    #[cfg_attr(not(feature = "regex"), allow(dead_code))]
    lean_units: Vec<u16>,
    /// The match spans buffer of the one-step RegExp operations, reused.
    #[cfg_attr(not(feature = "regex"), allow(dead_code))]
    lean_spans: Vec<Option<(usize, usize)>>,
    /// `RegExpExec`'s `Get(R, "exec")` memo (see `regexp_exec_method`).
    regexp_exec_lookup: crate::realm::builtins_fast::MethodSiteCache,
    /// The `%RegExp.prototype%` (with its realm, key epoch and the realm's
    /// cell-swap count) last found to hold the intrinsic `flags` getter and
    /// flag getters (see `regexp_flags_fast`).
    regexp_flags_proof: Option<(usize, u64, u32, u32)>,
    /// The `%RegExp.prototype%` last proven to hold every intrinsic the
    /// string/RegExp protocol reads (see `regexp_pristine`).
    #[cfg(feature = "regex")]
    regexp_proto_proof: Option<regexp::RegexpProtoProof>,
    /// The last `@@split` splitter program made by
    /// `regexp_split_pristine`: the RegExp's own program (held, so its
    /// address names it) and the splitter's (its source with `y` added).
    #[cfg(feature = "regex")]
    regexp_split_memo: Option<(
        alloc::rc::Rc<crate::regex::Regex>,
        alloc::rc::Rc<crate::regex::Regex>,
    )>,
    /// `RegExp.prototype[@@replace]` / `[@@match]` / `[@@split]` lookup memos
    /// (see `regexp_symbol_method`), and those keys' storage strings.
    regexp_symbol_lookup: [crate::realm::builtins_fast::MethodSiteCache; 3],
    /// `%String.prototype%[@@iterator]`'s lookup memo (`find_iterator_fn_recv`
    /// for a string) and `@@iterator`'s storage key in a realm.
    str_iter_site: crate::realm::builtins_fast::MethodSiteCache,
    iter_symbol_key: Option<(usize, alloc::rc::Rc<str>)>,
    regexp_symbol_keys: [Option<(usize, alloc::rc::Rc<str>)>; 5],
    /// The layout of a RegExp match array's `index`/`input`/`groups`.
    #[cfg(feature = "regex")]
    match_array_shape: crate::realm::builtins_fast::AuxShapeCache,
    /// … with `indices` too (the `d` flag), and of its `indices` array's
    /// `groups`.
    #[cfg(feature = "regex")]
    match_array_shape_d: crate::realm::builtins_fast::AuxShapeCache,
    #[cfg(feature = "regex")]
    indices_array_shape: crate::realm::builtins_fast::AuxShapeCache,
    /// **Mapped `arguments` exotic objects** (sloppy-mode functions with a simple
    /// parameter list): the arguments object's heap-handle (raw) maps each
    /// currently-mapped integer index to the `(scope, parameter name)` binding it
    /// aliases (10.4.4 `[[ParameterMap]]`). A `[[Get]]` of a mapped index reads the
    /// live parameter binding, a `[[Set]]` writes it, and `delete` / a
    /// `defineProperty` that installs an accessor or a non-writable data property
    /// *breaks* the mapping for that index (drops the slot). Empty for strict
    /// functions and any non-simple parameter list (which are unmapped).
    arg_maps: alloc::collections::BTreeMap<u64, ArgMap>,
    /// While this interpreter hosts a bytecode-VM run (`ROADMAP.md` §2.0), the
    /// run's function table, so a VM function value the interpreter is asked to
    /// call (a callback handed to a built-in) runs on the VM.
    vm_table: Option<crate::nbvm::FnTable>,
    /// The function table eval code extended (functions it defined appended to
    /// the run's table; see `vm_env`).
    vm_ext_table: Option<crate::nbvm::FnTable>,
    /// The running realms bytecode-VM activations of cross-realm functions
    /// entered (see `VmHost::enter_fn_realm`), innermost last.
    vm_realm_guards: Vec<call::RealmGuard>,
    /// Per realm (`Realm::running_realm`'s numbering): the global scope (its
    /// identity) and global `this` it last ran with, as the global binding
    /// epoch's realm part knows them (see [`Interp::switch_global_epoch`]).
    glob_epoch_keys: Vec<(usize, u64)>,
    /// Compiled eval code by (program address, flags): an eval of the same
    /// source in the same kind of context reuses it.
    vm_eval_cache:
        alloc::collections::BTreeMap<(usize, u16, String), alloc::rc::Rc<crate::nbvm::FnProto>>,
    /// Set while EvalDeclarationInstantiation runs for VM-compiled eval code:
    /// its function declarations are instantiated by the VM code itself.
    hoist_skip_fns: bool,
    /// The home object of the VM method whose direct eval is running (its
    /// eval code's `super`).
    vm_eval_home: Option<NanBox>,
    /// The private names (and keys) in scope at the VM direct eval that is
    /// running.
    vm_eval_privates: Vec<(String, NanBox)>,
    /// The running VM direct eval's derived-constructor `this` cell and
    /// constructor, when it is inside one before `super()` may have run.
    vm_eval_derived: Option<(NanBox, NanBox)>,
}

/// The `[[ParameterMap]]` of one mapped `arguments` object: the shared parameter
/// scope plus each still-mapped index's parameter name (see [`Interp::arg_maps`]).
struct ArgMap {
    /// The function-call scope holding the aliased parameter bindings.
    scope: Scope,
    /// Currently-mapped `index → parameter name`. An index is removed when its
    /// mapping breaks (delete / accessor or non-writable redefine). (A
    /// bytecode-VM function's map is on its arguments object instead: see
    /// `Realm::attach_argument_cells`.)
    slots: alloc::collections::BTreeMap<usize, String>,
}

/// What a mapped `arguments` index aliases: an interpreter binding or a VM
/// parameter cell.
pub(crate) enum ArgRef {
    Scope(Scope, String),
    Cell(Handle),
}

/// This agent's slice of the Test262 `$262.agent` model (see the `agent` and
/// `agent_pool` modules).
///
/// With the `std` feature every agent is a real OS thread running its own
/// `Interp`, and the *cross-agent* state (reports, the `(block, index)` waiter
/// lists, the execution baton) lives in the shared [`agent_pool::AgentPool`] the
/// `pool` field points at. `pool` is `None` until the first `$262.agent.start`,
/// so an ordinary single-agent program pays nothing and keeps using the
/// same-agent `waiters` list below.
#[derive(Default)]
struct AgentState {
    /// Same-agent FIFO report queue, used only when no [`agent_pool::AgentPool`]
    /// exists (no worker was ever started, or a `no_std` build).
    reports: alloc::collections::VecDeque<String>,
    /// `receiveBroadcast(cb)` callbacks this agent registered, awaiting a
    /// `broadcast`. The `usize` is the created-realm index a callback must be
    /// restored into (the `no_std` cooperative model); a threaded worker owns its
    /// whole `Interp`, so it stores `usize::MAX` and needs no realm swap.
    broadcasts: Vec<(usize, NanBox)>,
    /// Same-agent `Atomics.waitAsync` waiters, keyed by `(buffer handle, byte
    /// index)`. Used only when no pool exists; with a pool the waiter lives in
    /// the pool (so another agent's `notify` can find it) and this agent keeps
    /// only the id→promise mapping in `pool_waiters`.
    waiters: Vec<AtomicsWaiter>,
    /// The created-realm index of the worker whose source is *currently* running
    /// eagerly under the `no_std` cooperative `$262.agent.start`.
    current_agent_realm: Option<usize>,
    /// The shared scheduler, once this program has started an agent (or, in a
    /// worker, from the moment its `Interp` is built).
    #[cfg(feature = "std")]
    pool: Option<alloc::sync::Arc<agent_pool::AgentPool>>,
    /// This agent's id in the pool (0 = the main agent).
    #[cfg(feature = "std")]
    id: usize,
    /// Worker threads this agent started (empty in a worker) — joined at teardown.
    #[cfg(feature = "std")]
    workers: Vec<std::thread::JoinHandle<()>>,
    /// This agent's parked `Atomics.waitAsync` waiters, as `(pool waiter id, the
    /// promise to settle)`. The waiter itself (its location and deadline) lives
    /// in the pool, where every agent's `notify` can see it.
    #[cfg(feature = "std")]
    pool_waiters: Vec<(u64, Handle)>,
}

#[cfg(feature = "std")]
impl Drop for AgentState {
    fn drop(&mut self) {
        // Only the agent that *started* workers tears the pool down: signal every
        // parked/looping worker to unwind, then join so no thread outlives the
        // `Interp` whose reports it writes into.
        if self.workers.is_empty() {
            return;
        }
        if let Some(pool) = &self.pool {
            pool.shutdown();
        }
        for h in core::mem::take(&mut self.workers) {
            let _ = h.join();
        }
    }
}

/// One pending `Atomics.waitAsync` async waiter.
struct AtomicsWaiter {
    /// The backing buffer's handle (raw), identifying the wait location together
    /// with `byte_index` across all views over the same SharedArrayBuffer.
    buffer: u64,
    /// The absolute byte offset of the waited-on element within the buffer.
    byte_index: usize,
    /// The promise to settle with `"ok"` (a matching `notify`) or `"timed-out"`.
    promise: Handle,
}

/// A dynamically-registered host (native) function: the Rust closure
/// [`Interp::register_fn`] wraps, plus the spec-shaped own `name`/`length` the
/// function object reports. Called from JS exactly like a built-in, receiving a
/// [`Ctx`] to build values, read/write properties, throw, and re-enter JS
/// (`ROADMAP.md` §4.0).
pub struct HostFn {
    name: String,
    length: u32,
    call: HostCall,
    /// Whether `new f(...)` is allowed: `register_constructor` sets this, so the
    /// closure runs as a `[[Construct]]` (with a fresh `this`); a plain
    /// `register_fn` leaves it `false` and `new f()` is a `TypeError`.
    is_constructor: bool,
}

/// The boxed Rust closure backing a [`HostFn`]: it receives a [`Ctx`] handle,
/// the call's `this` value, and the argument list, and returns either a result
/// value or a value to `throw` (raised as a JS exception). It is `'static`
/// (captured state must outlive the interpreter's runs) and `FnMut` (it may hold
/// mutable host state between calls).
pub type HostCallback =
    alloc::boxed::Box<dyn FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox>>;

/// A host function's closure: over bare values ([`Interp::register_fn`]) or
/// over [`Local`]s in a [`HostScope`] ([`Interp::register_scoped_fn`]), or a
/// shared one that may be re-entered ([`Interp::register_reentrant_fn`]).
enum HostCall {
    Raw(HostCallback),
    Scoped(host_scope::ScopedCallback),
    Shared(alloc::rc::Rc<ReentrantCallback>),
}

/// The closure of a host function that may be re-entered
/// ([`Interp::register_reentrant_fn`]): an `Fn`, so a nested call shares it.
type ReentrantCallback = dyn Fn(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox>;

/// The context handle a registered host function ([`Interp::register_fn`]) uses
/// to talk back to the engine: construct values, read/write properties, throw
/// JS errors, coerce arguments, and re-enter JS by calling other functions
/// (`ROADMAP.md` §4.0). It borrows the interpreter for the duration of one host
/// call; values it hands out are ordinary [`NanBox`] handles that stay valid
/// while the call runs — no collection happens while a closure registered
/// with [`Interp::register_fn`] is on the stack — but **not** across calls: the
/// collector runs whenever the program allocates enough, host functions
/// registered or not, so a value the host keeps for later goes through
/// [`persist`](Self::persist). (A host function that loops calling back into
/// JS, and should let that JS collect, is a scoped one instead:
/// [`Interp::register_scoped_fn`], [`HostScope`].)
pub struct Ctx<'c> {
    interp: &'c mut Interp,
}

impl<'c> Ctx<'c> {
    /// The JS `undefined` value.
    #[must_use]
    pub fn undefined(&self) -> NanBox {
        NanBox::undefined()
    }

    /// The JS `null` value.
    #[must_use]
    pub fn null(&self) -> NanBox {
        NanBox::null()
    }

    /// A JS Number.
    #[must_use]
    pub fn number(&self, n: f64) -> NanBox {
        NanBox::number(n)
    }

    /// A JS Boolean.
    #[must_use]
    pub fn boolean(&self, b: bool) -> NanBox {
        NanBox::boolean(b)
    }

    /// A JS String (heap-allocated, rope-backed).
    pub fn string(&mut self, s: &str) -> NanBox {
        self.interp.new_str(s)
    }

    /// A fresh empty ordinary object (`{}` with `%Object.prototype%`).
    pub fn new_object(&mut self) -> NanBox {
        let h = self.interp.realm.new_object();
        NanBox::handle(h.to_raw())
    }

    /// A fresh dense array with the given `elements`.
    pub fn new_array(&mut self, elements: Vec<NanBox>) -> NanBox {
        let h = self.interp.realm.new_array(elements);
        NanBox::handle(h.to_raw())
    }

    /// The realm's global object (`globalThis`).
    #[must_use]
    pub fn global(&self) -> NanBox {
        self.interp.global_this
    }

    /// Reads property `key` of `obj` (walking the prototype chain), coercing a
    /// primitive receiver to its wrapper first (ordinary `[[Get]]`). A `null` /
    /// `undefined` receiver reads `undefined`.
    ///
    /// # Errors
    /// The thrown value if a getter (or proxy trap) along the chain throws.
    pub fn get(&mut self, obj: NanBox, key: &str) -> Result<NanBox, NanBox> {
        let recv = self.interp.coerce_to_object(obj);
        let Some(h) = recv.as_handle().map(Handle::from_raw) else {
            return Ok(NanBox::undefined());
        };
        self.interp
            .read_member(h, key)
            .map_err(|e| self.interp.exec_error_value(e))
    }

    /// Sets an own data property `key` of the object `obj` to `value`. A
    /// non-object `obj` is a no-op. (This writes an own data property directly;
    /// inherited setters are not invoked — a full `[[Set]]` is future work.)
    pub fn set(&mut self, obj: NanBox, key: &str, value: NanBox) {
        if let Some(h) = obj.as_handle().map(Handle::from_raw) {
            self.interp.realm.set_property(h, key, value);
        }
    }

    /// Builds (but does not raise) a `TypeError` with `message`. Return it as
    /// `Err(..)` from the host closure to throw it.
    pub fn type_error(&mut self, message: &str) -> NanBox {
        let m = self.interp.new_str(message);
        self.interp.make_error(N_TYPE_ERROR, Some(m))
    }

    /// Builds (but does not raise) a `RangeError` with `message`.
    pub fn range_error(&mut self, message: &str) -> NanBox {
        let m = self.interp.new_str(message);
        self.interp.make_error(N_RANGE_ERROR, Some(m))
    }

    /// Builds (but does not raise) a plain `Error` with `message`.
    pub fn error(&mut self, message: &str) -> NanBox {
        let m = self.interp.new_str(message);
        self.interp.make_error(N_ERROR_BASE, Some(m))
    }

    /// `ToNumber(v)` — the JS numeric coercion (calls `valueOf`/`toString` for an
    /// object, parses a string, …).
    ///
    /// # Errors
    /// The thrown value if coercion throws (e.g. a `BigInt`, a `Symbol`, or a
    /// throwing `valueOf`).
    pub fn to_number(&mut self, v: NanBox) -> Result<f64, NanBox> {
        let n = self
            .interp
            .coerce_to_number(v)
            .map_err(|e| self.interp.exec_error_value(e))?;
        Ok(self.interp.realm.to_number(n))
    }

    /// `ToString(v)` — the JS string coercion.
    ///
    /// # Errors
    /// The thrown value if coercion throws (e.g. a `Symbol`, or a throwing
    /// `toString`).
    pub fn to_string(&mut self, v: NanBox) -> Result<String, NanBox> {
        self.interp
            .coerce_to_string(v)
            .map_err(|e| self.interp.exec_error_value(e))
    }

    /// `ToBoolean(v)` — JS truthiness.
    #[must_use]
    pub fn to_boolean(&self, v: NanBox) -> bool {
        self.interp.realm.truthy(v)
    }

    /// Calls the JS function `callee` with the given `this` and `args`,
    /// re-entering the engine. Works for user functions, natives, other host
    /// functions, bound functions, and callable proxies.
    ///
    /// # Errors
    /// The thrown value if `callee` is not callable or the call throws.
    pub fn call(
        &mut self,
        callee: NanBox,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, NanBox> {
        self.interp
            .call_with_this(callee, this, args)
            .map_err(|e| self.interp.exec_error_value(e))
    }

    /// The JS `typeof` of `v` (`"undefined"`, `"boolean"`, `"number"`, `"string"`,
    /// `"symbol"`, `"bigint"`, `"object"`, or `"function"`).
    #[must_use]
    pub fn type_of(&self, v: NanBox) -> &'static str {
        self.interp.realm.type_of_value(v)
    }

    /// Whether `v` is a callable function (an ordinary function, a native, a bound
    /// function, a class constructor, or a callable proxy).
    #[must_use]
    pub fn is_callable(&self, v: NanBox) -> bool {
        self.interp.is_callable_value(v)
    }

    /// Whether `v` is an object (not a primitive, `null`, or `undefined`).
    #[must_use]
    pub fn is_object(&self, v: NanBox) -> bool {
        self.interp.is_object_value(v)
    }

    /// Whether `v` is an `Array` exotic object (`Array.isArray(v)`).
    #[must_use]
    pub fn is_array(&self, v: NanBox) -> bool {
        v.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.interp.realm.is_array(h))
    }

    /// The `length` of the Array `arr`, or `None` if `arr` is not an Array.
    #[must_use]
    pub fn array_len(&self, arr: NanBox) -> Option<usize> {
        arr.as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.interp.realm.array_length(h))
    }

    /// The element at index `i` of the Array `arr` (`undefined` when `arr` is not
    /// an Array or `i` is out of range). Present holes read as `undefined`.
    pub fn array_get(&mut self, arr: NanBox, i: usize) -> NanBox {
        match arr.as_handle().map(Handle::from_raw) {
            Some(h) if self.interp.realm.is_array(h) => self.interp.realm.get_element(h, i),
            _ => NanBox::undefined(),
        }
    }

    /// Sets element `i` of the Array `arr` to `value` (growing the array's length
    /// if `i` is past the end), returning whether the write happened (`false` when
    /// `arr` is not an Array). Pairs with [`array_get`](Self::array_get).
    pub fn array_set(&mut self, arr: NanBox, i: usize, value: NanBox) -> bool {
        match arr.as_handle().map(Handle::from_raw) {
            Some(h) if self.interp.realm.is_array(h) => self.interp.realm.set_element(h, i, value),
            _ => false,
        }
    }

    /// `HasProperty(obj, key)` — whether `obj` or its prototype chain has `key`
    /// (the `in` operator; runs proxy `has` traps). A non-object `obj` is `false`.
    pub fn has(&mut self, obj: NanBox, key: &str) -> bool {
        obj.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.interp.has_property(h, key))
    }

    /// Whether `obj` has an *own* property `key` (`Object.hasOwn`); a non-object
    /// `obj` is `false`.
    #[must_use]
    pub fn has_own(&self, obj: NanBox, key: &str) -> bool {
        obj.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.interp.realm.has_own(h, key))
    }

    /// Deletes own property `key` of `obj` (`delete obj[key]`), returning whether
    /// the property is gone afterward. A non-object `obj` is a vacuous `true`.
    pub fn delete(&mut self, obj: NanBox, key: &str) -> bool {
        match obj.as_handle().map(Handle::from_raw) {
            Some(h) => self.interp.realm.delete_property(h, key),
            None => true,
        }
    }

    /// Appends `text` verbatim (no newline) to the captured program output,
    /// the stream `console.log` writes to (`process.stdout.write`).
    pub fn write_output(&mut self, text: &str) {
        self.interp.output.push_str(text);
    }

    /// Removes and returns the captured program output so far (a host that
    /// hands the real stdout to someone else — a child process, an exiting
    /// process — flushes it first).
    pub fn take_output(&mut self) -> String {
        core::mem::take(&mut self.interp.output)
    }

    /// The interpreter behind this context, for host code that installs more
    /// host surface while a call is in flight (the CLI's deferred globals,
    /// `crate::host::lazy`). Nothing collects while a raw host call is on the
    /// stack — but for a script it runs through `Interp::run_rooted` (or
    /// `with_rooted_run`), across which it holds only what it roots
    /// ([`holding`](Self::holding), the run's `keep`, persistent handles).
    #[cfg(feature = "host")]
    pub(crate) fn interp_mut(&mut self) -> &mut Interp {
        self.interp
    }

    /// Runs `f` with `keep` on the root stack (`HostRoots::vals`, a root of
    /// every collection): for a raw host call that holds bare values across
    /// something that may start a collecting run deeper down
    /// (`Interp::run_rooted`). The collector does not move objects there, so
    /// the caller's copies stay valid.
    #[cfg(feature = "host")]
    pub(crate) fn holding<R>(&mut self, keep: &[NanBox], f: impl FnOnce(&mut Self) -> R) -> R {
        let mark = self.interp.realm.host_roots.vals.len();
        self.interp.realm.host_roots.vals.extend_from_slice(keep);
        let r = f(self);
        self.interp.realm.host_roots.vals.truncate(mark);
        r
    }

    /// `Function(...params, body)` — a sloppy global-scope function built
    /// from source, exactly as the `Function` constructor would — except that
    /// a dynamic `import()` inside it resolves against `referrer` (a file
    /// path key of the module host) instead of the script import base. A
    /// CommonJS loader compiles each module's wrapper with it.
    ///
    /// # Errors
    /// The `SyntaxError` the `Function` constructor would throw.
    #[cfg(all(feature = "module", feature = "std"))]
    pub fn compile_function_with_referrer(
        &mut self,
        params: &[&str],
        body: &str,
        referrer: &str,
    ) -> Result<NanBox, NanBox> {
        let index = self.interp.register_import_referrer(referrer);
        // Through the code cache, when there is one (`unit_cache`).
        if let Some(cache) = self.interp.modules.code_cache.clone()
            && let Some(r) = self
                .interp
                .cached_dynamic_function(&*cache, params, body, index)
        {
            return r.map_err(|e| self.interp.exec_error_value(e));
        }
        let mut args = Vec::with_capacity(params.len() + 1);
        for p in params {
            args.push(self.interp.new_str(p));
        }
        args.push(self.interp.new_str(body));
        let saved = self.interp.dyn_import_referrer.replace(index);
        let r =
            self.interp
                .build_function_constructor(&args, NanBox::undefined(), NanBox::undefined());
        self.interp.dyn_import_referrer = saved;
        r.map_err(|e| self.interp.exec_error_value(e))
    }

    /// The own string-keyed property names of `obj`, in ordinary ownKeys order
    /// (integer indices ascending, then insertion order); empty if not an object.
    #[must_use]
    pub fn own_keys(&self, obj: NanBox) -> Vec<String> {
        obj.as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.interp.realm.own_property_names(h))
            .unwrap_or_default()
    }

    /// A promise resolved with `value` (`Promise.resolve(value)`): an existing
    /// promise is returned as-is and a thenable is adopted; any other value
    /// fulfills the new promise. Lets an async host function hand JS a promise.
    pub fn resolved_promise(&mut self, value: NanBox) -> NanBox {
        let p = self.interp.promise_resolve(value);
        NanBox::handle(p.to_raw())
    }

    /// A promise already rejected with `reason` (`Promise.reject(reason)`).
    pub fn rejected_promise(&mut self, reason: NanBox) -> NanBox {
        let p = self.interp.fresh_promise();
        self.interp.settle(p, reason, false);
        NanBox::handle(p.to_raw())
    }

    /// Whether `v` is a promise object (a genuine promise with `[[PromiseState]]`,
    /// not merely a thenable).
    #[must_use]
    pub fn is_promise(&self, v: NanBox) -> bool {
        v.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.interp.realm.is_promise(h))
    }

    /// Whether `v` is a constructor (usable as the target of `new` / `construct`).
    #[must_use]
    pub fn is_constructor(&self, v: NanBox) -> bool {
        self.interp.is_constructor_value(v)
    }

    /// `Construct(callee, args)` — invoke `callee` as a constructor (`new
    /// callee(...args)`) and return the constructed object, re-entering JS.
    ///
    /// # Errors
    /// A `TypeError` if `callee` is not a constructor, or the thrown value if the
    /// constructor (or a base it chains to) throws.
    pub fn construct(&mut self, callee: NanBox, args: &[NanBox]) -> Result<NanBox, NanBox> {
        self.interp
            .construct(callee, args)
            .map_err(|e| self.interp.exec_error_value(e))
    }

    /// Pins `value` as a **persistent handle**, returning a stable index the host
    /// can hold *across* engine calls — the value survives GC and stays valid when
    /// the moving collector relocates it (a bare `NanBox` handle would not; see the
    /// `Ctx` note). Read it back later with [`Interp::persistent`] and free it with
    /// [`Interp::release_persistent`]. (`ROADMAP.md` §4.0 handle scope.)
    pub fn persist(&mut self, value: NanBox) -> u32 {
        self.interp.realm.persist(value)
    }

    /// Reads a value pinned earlier by [`persist`](Self::persist) (`undefined` if
    /// the index was released or never allocated), reflecting any GC relocation.
    #[must_use]
    pub fn persistent(&self, idx: u32) -> NanBox {
        self.interp
            .realm
            .persistent(idx)
            .unwrap_or(NanBox::undefined())
    }

    /// [`Interp::track_promise_rejections`] from inside a host call.
    pub fn track_promise_rejections(&mut self, on: bool) {
        self.interp.track_promise_rejections(on);
    }

    /// [`Interp::async_context`] from inside a host call.
    #[must_use]
    pub fn async_context(&self) -> NanBox {
        self.interp.async_context
    }

    /// [`Interp::set_async_context`] from inside a host call.
    pub fn set_async_context(&mut self, ctx: NanBox) {
        self.interp.async_context = ctx;
    }

    /// Installs (`Some`) or removes the host's **promise hook**, a function
    /// the engine calls as `hook(event, promise, parent)` with `event` one of
    /// `"init"` (a promise made by `new Promise` or by `then` / `catch` /
    /// `finally`, `parent` the promise it was chained from, else
    /// `undefined`), `"before"` / `"after"` (around a `then` reaction's job,
    /// `promise` being the one it settles) and `"resolve"` (a promise
    /// settled). Not reported: the internal promises of `await` and of
    /// async functions. A throw from the hook is ignored; the hook's own
    /// promise operations are not reported to it.
    pub fn set_promise_hook(&mut self, hook: Option<NanBox>) {
        let idx = hook.map(|f| self.interp.realm.persist(f));
        if let Some(old) = core::mem::replace(&mut self.interp.promise_hook, idx) {
            self.interp.realm.release_persistent(old);
        }
    }

    /// Creates a **deferred** promise for async host work: returns the promise to
    /// hand back to JS, plus a `token` the host settles later from a timer/IO
    /// completion via [`Interp::resolve_deferred`] / [`Interp::reject_deferred`].
    /// The promise's resolve/reject functions are pinned (a persistent handle)
    /// until it settles, so they survive GC across the wait.
    ///
    /// # Errors
    /// Propagates a failure building the promise capability.
    pub fn deferred(&mut self) -> Result<(NanBox, u32), NanBox> {
        let ctor = self
            .interp
            .current
            .get("Promise")
            .unwrap_or(NanBox::undefined());
        let cap = self
            .interp
            .new_promise_capability(ctor)
            .map_err(|e| self.interp.exec_error_value(e))?;
        let arr = self
            .interp
            .realm
            .new_array(alloc::vec![cap.resolve, cap.reject]);
        let token = self.interp.realm.persist(NanBox::handle(arr.to_raw()));
        Ok((cap.promise, token))
    }

    /// Releases a persistent handle so its value is no longer pinned.
    pub fn release_persistent(&mut self, idx: u32) {
        self.interp.realm.release_persistent(idx);
    }

    /// Attaches opaque native `state` (any `'static` Rust value) to the object
    /// `obj`, à la N-API `napi_wrap`: retrievable with [`native_state`](Self::native_state)
    /// and **dropped (its `Drop` run as a finalizer) when `obj` is
    /// garbage-collected**. The attachment is weak — it does not keep `obj` alive.
    /// A non-object `obj` is ignored.
    pub fn set_native_state<T: core::any::Any>(&mut self, obj: NanBox, state: T) {
        if let Some(h) = obj.as_handle().map(Handle::from_raw) {
            self.interp
                .realm
                .set_native_state(h, alloc::boxed::Box::new(state));
        }
    }

    /// Borrows the native state attached to `obj`, downcast to `T` (`None` if
    /// absent or a different type).
    #[must_use]
    pub fn native_state<T: core::any::Any>(&self, obj: NanBox) -> Option<&T> {
        obj.as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.interp.realm.native_state::<T>(h))
    }

    /// Registers a host function from inside a host call (or [`Interp::with_ctx`])
    /// — the [`Ctx`] counterpart of [`Interp::register_fn`].
    pub fn register_fn<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        self.interp.register_fn(name, length, f)
    }

    /// Registers a host constructor — the [`Ctx`] counterpart of
    /// [`Interp::register_constructor`].
    pub fn register_constructor<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        self.interp.register_constructor(name, length, f)
    }

    /// Full `[[Set]]` of `obj[key] = value` (`OrdinarySet`): invokes an own or
    /// inherited accessor **setter**, honors non-writable data properties, and
    /// runs a proxy `set` trap — unlike [`set`](Self::set), which writes an own
    /// data property directly. A non-object `obj` is a no-op.
    ///
    /// # Errors
    /// The thrown value if a setter (or proxy trap) along the chain throws.
    pub fn set_property(&mut self, obj: NanBox, key: &str, value: NanBox) -> Result<(), NanBox> {
        let Some(h) = obj.as_handle().map(Handle::from_raw) else {
            return Ok(());
        };
        let key_box = self.interp.new_str(key);
        self.interp
            .assign_member_value(h, key_box, value)
            .map_err(|e| self.interp.exec_error_value(e))
    }
}

/// A queued promise reaction: run `handler` with `value`, then settle `result`
/// with the outcome (or pass `value` through with the source status when
/// `handler` is `undefined`).
struct Job {
    handler: NanBox,
    value: NanBox,
    result: Handle,
    fulfilled: bool,
    /// A `finally` job: run the handler for side effects, then pass the original
    /// value/rejection through to `result`.
    finally: bool,
    /// An `await`'s resumption (see [`crate::cell::Reaction::resume`]):
    /// `handler` is the suspended VM frame's holder, resumed directly.
    resume: bool,
    /// A PromiseResolveThenableJob: `handler` is the thenable's `then` method, and
    /// the pair is `(resolve, reject)` to pass to it (with `this` = `value`, the
    /// thenable). When set, the job calls `then.call(thenable, resolve, reject)`
    /// instead of the ordinary reaction handling.
    thenable: Option<(NanBox, NanBox)>,
    /// A foreign capability's `(resolve, reject)` that receives the outcome
    /// in place of `result` (see [`crate::cell::Reaction::cap`]).
    cap: Option<(NanBox, NanBox)>,
    /// The async context the job runs in (see [`Interp::async_context`]).
    ctx: NanBox,
}

/// A pending `setTimeout` / `setInterval` callback.
struct Timer {
    id: u64,
    /// Absolute virtual fire-time (ms on the [`Interp::virtual_now`] clock).
    at: f64,
    seq: u64,
    callback: NanBox,
    args: Vec<NanBox>,
    /// `Some(ms)` for a `setInterval`: after firing it is due again `ms` later.
    period: Option<f64>,
}

/// The macrotask queue is a max-heap whose greatest element is the timer due
/// first: the least fire-time `at`, ties by insertion order (`seq`).
impl Ord for Timer {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        other.at.total_cmp(&self.at).then(other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Timer {}

/// The pending `setTimeout` macrotasks: a heap ordered by fire-time (see
/// [`Timer`]'s `Ord`) plus a liveness flag per timer id, so `clearTimeout` is
/// O(1) instead of a linear scan and heap rebuild per call. A cleared timer
/// stays in the heap as a dead entry (skipped when popped, never rooted) until
/// dead entries outnumber live ones, when the heap is compacted, which keeps
/// clearing amortized O(log n) and the heap at most twice the live count.
///
/// Ids are handed out in increasing order, so liveness is a window of flags
/// starting at the oldest still-tracked id (`base`); the window's front is
/// trimmed as soon as it is dead.
#[derive(Default)]
struct TimerQueue {
    heap: alloc::collections::BinaryHeap<Timer>,
    /// `live[i]`: whether the timer with id `base + i` is pending.
    live: alloc::collections::VecDeque<bool>,
    base: u64,
    /// How many `live` flags are set.
    count: usize,
}

impl TimerQueue {
    fn push(&mut self, t: Timer) {
        if self.live.is_empty() {
            self.base = t.id;
        }
        // An interval re-queued after firing keeps its (older) id: widen the
        // window down to it.
        while t.id < self.base {
            self.live.push_front(false);
            self.base -= 1;
        }
        let idx = (t.id - self.base) as usize;
        while self.live.len() <= idx {
            self.live.push_back(false);
        }
        if !self.live[idx] {
            self.live[idx] = true;
            self.count += 1;
        }
        self.heap.push(t);
    }

    fn slot(&self, id: u64) -> Option<usize> {
        let idx = usize::try_from(id.checked_sub(self.base)?).ok()?;
        (idx < self.live.len() && self.live[idx]).then_some(idx)
    }

    /// Clears `id`'s flag, returning whether it was pending.
    fn take(&mut self, id: u64) -> bool {
        let Some(idx) = self.slot(id) else {
            return false;
        };
        self.live[idx] = false;
        self.count -= 1;
        while self.live.front() == Some(&false) {
            self.live.pop_front();
            self.base += 1;
        }
        if self.count == 0 {
            self.heap.clear();
        }
        true
    }

    /// The live timer due first, discarding any cleared entries ahead of it.
    fn pop(&mut self) -> Option<Timer> {
        while let Some(t) = self.heap.pop() {
            if self.take(t.id) {
                return Some(t);
            }
        }
        None
    }

    /// Whether no live timer is pending.
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Cancels the timer with id `id` (a no-op for an unknown or fired id).
    fn cancel(&mut self, id: u64) {
        if self.take(id) && self.heap.len() > 64 && self.heap.len() > 2 * self.count {
            let mut heap = core::mem::take(&mut self.heap);
            heap.retain(|t| self.slot(t.id).is_some());
            self.heap = heap;
        }
    }

    /// The live timers, in no particular order.
    fn iter(&self) -> impl Iterator<Item = &Timer> {
        self.heap.iter().filter(|t| self.slot(t.id).is_some())
    }
}

impl Default for Interp {
    fn default() -> Self {
        Self::new()
    }
}

// Built-in (native) function ids.
pub(crate) const N_MATH_MAX: u16 = 0;
pub(crate) const N_MATH_MIN: u16 = 1;
pub(crate) const N_MATH_ABS: u16 = 2;
pub(crate) const N_STRING: u16 = 3;
pub(crate) const N_NUMBER: u16 = 4;
pub(crate) const N_BOOLEAN: u16 = 5;
pub(crate) const N_PARSE_INT: u16 = 6;
const N_CONSOLE_LOG: u16 = 7;
pub(crate) const N_JSON_STRINGIFY: u16 = 8;
pub(crate) const N_JSON_PARSE: u16 = 27;
pub(crate) const N_OBJECT_KEYS: u16 = 9;
pub(crate) const N_OBJECT_VALUES: u16 = 10;
pub(crate) const N_ARRAY_IS_ARRAY: u16 = 11;
pub(crate) const N_MATH_FLOOR: u16 = 12;
pub(crate) const N_MATH_CEIL: u16 = 13;
pub(crate) const N_MATH_ROUND: u16 = 14;
pub(crate) const N_MATH_SQRT: u16 = 15;
const N_MAP: u16 = 16;
const N_SET: u16 = 17;
/// `get Map.prototype.size` — a brand-checking accessor (requires `[[MapData]]`).
const N_MAP_SIZE: u16 = 580;
/// `get Set.prototype.size` — a brand-checking accessor (requires `[[SetData]]`).
const N_SET_SIZE: u16 = 581;
pub(crate) const N_OBJECT_ASSIGN: u16 = 18;
pub(crate) const N_OBJECT_ENTRIES: u16 = 19;
pub(crate) const N_ARRAY_FROM: u16 = 20;
const N_ARRAY_OF: u16 = 21;
pub(crate) const N_PROMISE: u16 = 22;
pub(crate) const N_DATE: u16 = 25;
const N_REGEXP: u16 = 26;
pub(crate) const N_MATH_POW: u16 = 28;
pub(crate) const N_MATH_SIGN: u16 = 29;
pub(crate) const N_MATH_TRUNC: u16 = 30;
pub(crate) const N_OBJECT_FROM_ENTRIES: u16 = 34;
const N_OBJECT_FREEZE: u16 = 35;
const N_OBJECT_IS_FROZEN: u16 = 36;
const N_OBJECT_SEAL: u16 = 125;
const N_OBJECT_IS_SEALED: u16 = 126;
const N_OBJECT_PREVENT_EXT: u16 = 127;
const N_OBJECT_IS_EXTENSIBLE: u16 = 128;
pub(crate) const N_OBJECT_GET_OWN_NAMES: u16 = 37;
const N_OBJECT_GET_OWN_SYMBOLS: u16 = 158;
const N_ENCODE_URI_COMPONENT: u16 = 159;
const N_DECODE_URI_COMPONENT: u16 = 160;
const N_ENCODE_URI: u16 = 161;
const N_DECODE_URI: u16 = 162;
const N_STRUCTURED_CLONE: u16 = 163;
const N_BTOA: u16 = 164;
const N_ATOB: u16 = 165;
const N_INTL_NUMBER_FORMAT: u16 = 166;
const N_INTL_DATETIME_FORMAT: u16 = 167;
const N_SET_TIMEOUT: u16 = 211;
const N_CLEAR_TIMEOUT: u16 = 212;
/// The `has` handler of a `for-in` liveness stand-in (see
/// `Interp::for_in_liveness`), bound to the enumerated object.
const N_FOR_IN_LIVE: u16 = 1293;
const N_SET_INTERVAL: u16 = 1290;
const N_CLEAR_INTERVAL: u16 = 1291;
/// `console.error` / `console.warn` (the diagnostic stream).
const N_CONSOLE_ERROR: u16 = 1292;
const N_QUEUE_MICROTASK: u16 = 213;
const N_ARRAY_BUFFER_IS_VIEW: u16 = 214;
const N_INTL_FORMAT: u16 = 215;
const N_EVAL: u16 = 216;
const N_INTL_RESOLVED_OPTIONS: u16 = 217;
const N_INTL_SUPPORTED_LOCALES: u16 = 218;
const N_INTL_FORMAT_TO_PARTS: u16 = 219;
/// `Intl.NumberFormat/DateTimeFormat.prototype.formatRange(x, y)` and
/// `formatRangeToParts(x, y)` (high, collision-free ids).
const N_INTL_FORMAT_RANGE: u16 = 900;
const N_INTL_FORMAT_RANGE_TO_PARTS: u16 = 901;
/// `get %IteratorPrototype%[Symbol.toStringTag]` → the string "Iterator".
const N_ITERATOR_TAG_GET: u16 = 902;
/// `set %IteratorPrototype%[Symbol.toStringTag]` — SetterThatIgnoresPrototypeProperties.
const N_ITERATOR_TAG_SET: u16 = 903;
/// `get %IteratorPrototype%.constructor` → `%Iterator%`.
const N_ITERATOR_CTOR_GET: u16 = 914;
/// `set %IteratorPrototype%.constructor` — SetterThatIgnoresPrototypeProperties.
const N_ITERATOR_CTOR_SET: u16 = 915;
/// A readable static method bound to a `[constructor, name]` pair (so a detached call
/// still routes to the constructor's `call_method` static dispatch).
pub(crate) const N_STATIC_METHOD: u16 = 220;
const N_INTL_COLLATOR: u16 = 207;
const N_INTL_PLURAL_RULES: u16 = 208;
/// `Intl.Collator.prototype.compare` (a bound function value).
const N_INTL_COMPARE: u16 = 209;
/// `Intl.PluralRules.prototype.select`.
const N_INTL_PLURAL_SELECT: u16 = 210;
/// `Intl.PluralRules.prototype.selectRange`.
const N_INTL_PLURAL_SELECT_RANGE: u16 = 671;
/// `Intl.ListFormat` constructor.
const N_INTL_LIST_FORMAT: u16 = 221;
/// `Intl.ListFormat.prototype.format`.
const N_INTL_LIST_FORMAT_FORMAT: u16 = 222;
/// `Intl.RelativeTimeFormat` constructor.
const N_INTL_REL_TIME: u16 = 223;
/// `Intl.RelativeTimeFormat.prototype.format`.
const N_INTL_REL_TIME_FORMAT: u16 = 224;
/// `Intl.DisplayNames` constructor.
const N_INTL_DISPLAY_NAMES: u16 = 225;
/// `Intl.DisplayNames.prototype.of`.
const N_INTL_DISPLAY_NAMES_OF: u16 = 226;
/// `Intl.Segmenter` constructor.
const N_INTL_SEGMENTER: u16 = 227;
/// `Intl.Segmenter.prototype.segment`.
const N_INTL_SEGMENTER_SEGMENT: u16 = 228;
/// `Intl.getCanonicalLocales(locales)` — canonicalizes a locale list.
const N_INTL_GET_CANONICAL_LOCALES: u16 = 460;
/// `Intl.supportedValuesOf(key)` — the supported values for a key.
const N_INTL_SUPPORTED_VALUES_OF: u16 = 461;
/// `Intl.Locale` constructor. (New `N_*` ids for the prototype/branding work start
/// at 500 per the task spec.)
const N_INTL_LOCALE: u16 = 500;
/// A `get Intl.Locale.prototype.<accessor>` getter (`language`/`script`/`region`/
/// `baseName`/`calendar`/`numberingSystem`/`hourCycle`/`caseFirst`/`collation`/
/// `numeric`). A bound native whose target string names the accessor; rejects a
/// `this` lacking the `[[InitializedLocale]]` slot with a TypeError.
const N_INTL_LOCALE_ACCESSOR: u16 = 501;
/// `Intl.Locale.prototype.maximize` / `minimize` / `toString`. A bound native whose
/// target string names the operation; brand-checks the `this` Locale receiver.
const N_INTL_LOCALE_METHOD: u16 = 502;
/// `Intl.DurationFormat` constructor.
const N_INTL_DURATION_FORMAT: u16 = 503;
/// `Intl.DurationFormat.prototype.format` / `formatToParts` / `resolvedOptions`.
/// A bound native whose target string names the method; brand-checks `this`.
const N_INTL_DURATION_METHOD: u16 = 504;
/// A prototype-installed Intl method wrapper that brand-checks its `this` receiver
/// for the service's internal slot before delegating to the underlying native
/// (`format`/`resolvedOptions`/`formatToParts`/`compare`/`select`/`of`/`segment`).
/// The bound-native target is a two-element `[slotMarker, methodName]` array. Lets
/// the existing method natives stay receiver-agnostic while the prototype entry
/// points enforce branding.
const N_INTL_PROTO_METHOD: u16 = 505;
/// A `get Intl.NumberFormat.prototype.format` / `get …DateTimeFormat….format` /
/// `get Intl.Collator.prototype.compare` accessor. A bound native whose target is
/// the `[markerKey, selector]` pair; brand-checks `this`, then returns the
/// per-instance bound function (cached on the instance), an `N_INTL_BOUND_CALL`.
const N_INTL_BOUND_GETTER: u16 = 506;
/// The per-instance bound `format`/`compare` function returned by the
/// `N_INTL_BOUND_GETTER` accessor. A bound native whose target is the
/// `[instance, selector]` pair; it formats/compares against the captured instance,
/// independent of how it is later called (`this` is ignored, per BoundFunction).
const N_INTL_BOUND_CALL: u16 = 507;
/// The shared abstract `%TypedArray%` intrinsic constructor — the value
/// `Object.getPrototypeOf(Int8Array)` returns. Calling or `new`-ing it directly
/// throws a `TypeError`; it carries the generic `from`/`of`/`get [Symbol.species]`
/// statics that every concrete typed-array constructor inherits.
const N_TYPED_ARRAY_ABSTRACT: u16 = 229;
/// `%TypedArray%.from(source, mapFn?, thisArg?)` — builds an instance of the
/// `this` constructor from an array-like / iterable.
const N_TYPED_ARRAY_FROM: u16 = 230;
/// `%TypedArray%.of(...items)` — builds an instance of the `this` constructor.
const N_TYPED_ARRAY_OF: u16 = 231;
/// `get %TypedArray%[Symbol.species]` — returns `this` (the receiver constructor).
pub(crate) const N_TYPED_ARRAY_SPECIES: u16 = 232;
/// `get %TypedArray%.prototype[Symbol.toStringTag]` — the concrete view name.
const N_TYPED_ARRAY_TO_STRING_TAG: u16 = 241;
/// A `get %TypedArray%.prototype.<accessor>` getter (`buffer`/`byteLength`/
/// `byteOffset`/`length`). A bound native whose target string names the accessor;
/// rejects a `this` lacking a `[[TypedArrayName]]` slot with a TypeError.
pub(crate) const N_TYPED_ARRAY_ACCESSOR: u16 = 247;
/// A `get DataView.prototype.<accessor>` getter (`buffer`/`byteLength`/
/// `byteOffset`). A bound native whose target string names the accessor; rejects
/// a `this` lacking a `[[DataView]]` internal slot with a TypeError. (New-id
/// block at 300+ to avoid sibling collisions.)
const N_DATA_VIEW_ACCESSOR: u16 = 300;
/// A `get ArrayBuffer.prototype.<accessor>` getter (`byteLength`/`maxByteLength`/
/// `resizable`/`detached`). A bound native whose target string names the
/// accessor; rejects a `this` lacking an `[[ArrayBufferData]]` slot with a
/// TypeError.
const N_AB_ACCESSOR: u16 = 301;
/// A first-class `DataView.prototype.<method>` (`getInt8`/`setFloat64`/…): a
/// bound native carrying the method name. Calling it requires the call's `this`
/// to have a `[[DataView]]` internal slot (else a TypeError), then re-dispatches
/// through `call_method` so `DataView.prototype.getInt8.call(dv, 0)` and a direct
/// `dv.getInt8(0)` share one implementation.
pub(crate) const N_DATA_VIEW_PROTO_FN: u16 = 302;
/// `$262_detachArrayBuffer(buffer)` — the Test262 host hook (`$262.detachArrayBuffer`).
/// Detaches the given `ArrayBuffer`: zero-lengths its backing store, empties every
/// typed-array view over it, and flags it detached so subsequent operations throw
/// per spec. Returns `null` (the spec-mandated result of `DetachArrayBuffer`).
/// New-id block at 360+ per the batch's allocation rule.
const N_DETACH_ARRAY_BUFFER: u16 = 360;
/// `escape(string)` (Annex B.2.1): legacy percent/`%u`-escape of a string.
const N_ESCAPE: u16 = 420;
/// `unescape(string)` (Annex B.2.2): inverse of [`N_ESCAPE`].
const N_UNESCAPE: u16 = 421;
/// A RegExp legacy static getter (Annex B.2.5) — a bound native carrying the
/// accessor's key (`input`/`lastMatch`/`$1`/…); brand-checks `this === RegExp`.
const N_REGEXP_LEGACY_GET: u16 = 422;
/// The `set RegExp.input` / `set RegExp.$_` legacy setter (Annex B.2.5).
const N_REGEXP_LEGACY_SET: u16 = 423;
/// Sentinel "native base kind" id for `Array` — a namespace-object constructor
/// (no real native id), used by the native-subclassing machinery
/// (`class S extends Array {}`) to mark that a derived instance must be created as
/// a dense `Cell::Array` rather than a plain object. Never a real callable's id.
pub(crate) const N_BASE_ARRAY: u16 = 480;
/// Sentinel "native base kind" id for `Object` — a namespace-object constructor,
/// marking that a derived instance is an ordinary object (its `[[Prototype]]`
/// from the subclass). Never a real callable's id.
const N_BASE_OBJECT: u16 = 481;
/// `%IteratorHelperPrototype%.next` — drives a lazy ES2025 iterator-helper object
/// (`map`/`filter`/`take`/`drop`/`flatMap`) one step at a time.
pub(crate) const N_ITER_HELPER_NEXT: u16 = 340;
/// `%IteratorHelperPrototype%.return` — closes the helper's underlying iterator.
const N_ITER_HELPER_RETURN: u16 = 341;
/// `%WrapForValidIteratorPrototype%.next` — the `Iterator.from` wrapper's `next`.
const N_ITER_WRAP_NEXT: u16 = 342;
/// `%WrapForValidIteratorPrototype%.return` — the `Iterator.from` wrapper's `return`.
const N_ITER_WRAP_RETURN: u16 = 343;
/// `Iterator.concat` — the `iterator-sequencing` static (lazy concatenation).
const N_ITERATOR_CONCAT: u16 = 344;
/// `%ConcatIteratorPrototype%.next` — drives the lazy `Iterator.concat` result.
const N_ITER_CONCAT_NEXT: u16 = 345;
/// The eager-generator iterator's `next` — surfaced as a real method so it can be
/// read once (GetIteratorDirect) and called by the lazy iterator helpers.
const N_GEN_ITER_NEXT: u16 = 346;
/// The eager-generator iterator's `return` method.
const N_GEN_ITER_RETURN: u16 = 347;
/// A lazy generator's `next(v)` — resumes the suspended frame, injecting `v`.
pub(crate) const N_GEN_NEXT: u16 = 520;
/// A lazy generator's `return(v)` — resumes as `return v` (runs `finally`s).
pub(crate) const N_GEN_RETURN: u16 = 521;
/// A lazy generator's `throw(e)` — resumes by throwing `e` at the suspension.
pub(crate) const N_GEN_THROW: u16 = 522;
/// An async generator's `next(v)` — like `N_GEN_NEXT` but *always* returns a
/// promise, so even a brand-check failure (a `this` that is not an async
/// generator) rejects rather than throwing synchronously.
pub(crate) const N_ASYNC_GEN_NEXT: u16 = 523;
/// An async generator's `return(v)` — the promise-returning counterpart.
const N_ASYNC_GEN_RETURN: u16 = 524;
/// An async generator's `throw(e)` — the promise-returning counterpart.
const N_ASYNC_GEN_THROW: u16 = 525;
/// Async-coroutine resume on fulfilment: bound to the controller object, called
/// as a microtask reaction when an awaited promise fulfils — resumes the parked
/// async body with the fulfilment value at the `await` point.
pub(crate) const N_ASYNC_RESUME_FULFILL: u16 = 560;
/// Async-coroutine resume on rejection: bound to the controller object, called as
/// a microtask reaction when an awaited promise rejects — resumes the parked async
/// body by throwing the rejection reason at the `await` point.
pub(crate) const N_ASYNC_RESUME_REJECT: u16 = 561;
/// `AsyncFromSyncIteratorContinuation`'s value-unwrap closure (27.1.4.4 step 8):
/// bound to a `[done, syncIterator]` state array, it turns the settled
/// `valueWrapper` into `CreateIterResultObject(value, done)`.
const N_ASYNC_FROM_SYNC_UNWRAP: u16 = 568;
/// `AsyncFromSyncIteratorContinuation`'s `closeOnRejection` closure (step 10): the
/// non-done value wrapper rejected — close the underlying *sync* iterator, then
/// re-throw so the capability rejects with the original reason.
const N_ASYNC_FROM_SYNC_CLOSE: u16 = 569;
/// `Object.prototype.__defineGetter__(P, getter)` (Annex B).
const N_OBJ_DEFINE_GETTER: u16 = 348;
/// `Object.prototype.__defineSetter__(P, setter)` (Annex B).
const N_OBJ_DEFINE_SETTER: u16 = 349;
/// `Object.prototype.__lookupGetter__(P)` (Annex B).
const N_OBJ_LOOKUP_GETTER: u16 = 350;
/// `Object.prototype.__lookupSetter__(P)` (Annex B).
const N_OBJ_LOOKUP_SETTER: u16 = 351;
/// `get/set Object.prototype.__proto__` (Annex B accessor).
const N_OBJ_PROTO_GET: u16 = 352;
const N_OBJ_PROTO_SET: u16 = 353;
/// `%ConcatIteratorPrototype%.return` — closes the active inner iterator.
const N_ITER_CONCAT_RETURN: u16 = 354;
/// `Iterator.zip` / `Iterator.zipKeyed` (the `joint-iteration` statics).
const N_ITERATOR_ZIP: u16 = 355;
const N_ITERATOR_ZIP_KEYED: u16 = 356;
/// `%ZipIteratorPrototype%.next` / `.return` driving a lazy zip result.
const N_ITER_ZIP_NEXT: u16 = 357;
const N_ITER_ZIP_RETURN: u16 = 358;
/// `%IteratorPrototype%[Symbol.dispose]` — calls the iterator's `return`.
const N_ITERATOR_DISPOSE: u16 = 359;
/// `%ThrowTypeError%` — the shared poisoned accessor used as a strict
/// `arguments` object's `callee` getter/setter; calling it always throws a
/// `TypeError`. (New native-id range starts at 400.)
const N_THROW_TYPE_ERROR: u16 = 400;
/// `Function.prototype[Symbol.hasInstance]` — OrdinaryHasInstance(this, V):
/// reports whether `V` is in `this` function's `.prototype` chain (a bound
/// function defers to its target).
const N_FN_HAS_INSTANCE: u16 = 401;
/// The `%TypedArray%.prototype` methods exposed as first-class own properties,
/// each paired with its spec `length` (own `length` data property). Dispatched
/// through [`N_TYPED_ARRAY_PROTO_FN`].
const TYPED_ARRAY_PROTO_METHODS: &[(&str, u32)] = &[
    ("at", 1),
    ("copyWithin", 2),
    ("entries", 0),
    ("every", 1),
    ("fill", 1),
    ("filter", 1),
    ("find", 1),
    ("findIndex", 1),
    ("findLast", 1),
    ("findLastIndex", 1),
    ("forEach", 1),
    ("includes", 1),
    ("indexOf", 1),
    ("join", 1),
    ("keys", 0),
    ("lastIndexOf", 1),
    ("map", 1),
    ("reduce", 1),
    ("reduceRight", 1),
    ("reverse", 0),
    ("set", 1),
    ("slice", 2),
    ("some", 1),
    ("sort", 1),
    ("subarray", 2),
    ("toLocaleString", 0),
    ("toReversed", 0),
    ("toSorted", 1),
    ("toString", 0),
    ("values", 0),
    ("with", 2),
];
/// The typed-array constructors occupy `[BASE, BASE + KINDS.len())`; the id minus
/// the base indexes [`TYPED_ARRAY_KINDS`].
const N_TYPED_ARRAY_BASE: u16 = 168;
/// `(name, bytes-per-element)` for each typed-array kind, in id order. Kinds 9
/// and 10 hold **BigInt** elements (8 bytes, signed i64 / unsigned u64); the
/// element read/write paths special-case them (see [`encode_typed_element`] /
/// [`decode_typed_element`] and the BigInt coercion in [`Realm::typed_set`]).
const TYPED_ARRAY_KINDS: [(&str, u8); 12] = [
    ("Int8Array", 1),
    ("Uint8Array", 1),
    ("Uint8ClampedArray", 1),
    ("Int16Array", 2),
    ("Uint16Array", 2),
    ("Int32Array", 4),
    ("Uint32Array", 4),
    ("Float32Array", 4),
    ("Float64Array", 8),
    ("BigInt64Array", 8),
    ("BigUint64Array", 8),
    // Kind 11: IEEE-754 half precision (ES2025). Not contiguous with the other
    // float kinds, but the encode/decode paths dispatch by index, so its position
    // after the BigInt kinds is fine (`is_bigint_typed_kind` only matches 9/10).
    ("Float16Array", 2),
];
/// Whether typed-array `kind` index holds BigInt elements (9 = `BigInt64Array`,
/// 10 = `BigUint64Array`).
#[must_use]
pub(crate) fn is_bigint_kind(kind: u8) -> bool {
    kind == 9 || kind == 10
}
// Moved out of [168, 179) so the typed-array kind block can grow to 11 entries
// (the two BigInt kinds occupy the former 177/178 slots).
const N_ARRAY_BUFFER: u16 = 234;
const N_DATA_VIEW: u16 = 235;
// `WebAssembly.validate` — decode a module and report well-formedness.
const N_WASM_VALIDATE: u16 = 184;
// `WebAssembly.instantiate` — build an instance object with callable exports.
const N_WASM_INSTANTIATE: u16 = 185;
// A WASM export wrapper (a bound native whose target carries the module bytes +
// the export name).
const N_WASM_CALL: u16 = 186;
/// The `Function` global — supports `typeof`/`instanceof` (any callable); the
/// dynamic `Function(...)` constructor (runtime code compilation) is unsupported.
const N_FUNCTION: u16 = 187;
/// `new WebAssembly.Module(bytes)` — a decoded/validated module object.
const N_WASM_MODULE: u16 = 188;
/// `new WebAssembly.Instance(module, imports?)` — an instance with `.exports`.
const N_WASM_INSTANCE: u16 = 189;
/// `WebAssembly.compile(bytes)` — async compile → `Promise<Module>`.
const N_WASM_COMPILE: u16 = 190;
/// `new WebAssembly.Global({value, mutable}, init)` — a typed value cell.
const N_WASM_GLOBAL: u16 = 191;
/// `WebAssembly.Global.prototype.value` getter (also `valueOf`) / setter: bound
/// natives dispatched on their `this` (`wasm::wasm_proto_call`).
const N_WASM_GLOBAL_GET: u16 = 192;
const N_WASM_GLOBAL_SET: u16 = 193;
/// `new WebAssembly.Memory({initial, maximum?})`; `Memory.prototype.buffer`'s
/// getter and `Memory.prototype.grow`.
const N_WASM_MEMORY: u16 = 194;
const N_WASM_MEM_BUFFER_GET: u16 = 195;
const N_WASM_MEM_GROW: u16 = 196;
/// A WASM linear-memory page is 64 KiB.
const WASM_PAGE: usize = 65536;
/// `new WebAssembly.Table({element, initial, maximum?})`; `Table.prototype`'s
/// `length` getter and `get`/`set`/`grow`.
const N_WASM_TABLE: u16 = 197;
const N_WASM_TABLE_LEN: u16 = 198;
const N_WASM_TABLE_GET: u16 = 199;
const N_WASM_TABLE_SET: u16 = 200;
const N_WASM_TABLE_GROW: u16 = 201;
/// `WebAssembly.Instance.prototype.exports`'s getter.
const N_WASM_INSTANCE_EXPORTS: u16 = 1504;
/// `WebAssembly.Module.customSections(module, name)`.
const N_WASM_MODULE_CUSTOM_SECTIONS: u16 = 1505;
/// `new WebAssembly.Tag(type)` / `new WebAssembly.Exception(tag, payload)`.
const N_WASM_TAG: u16 = 1506;
const N_WASM_EXCEPTION: u16 = 1507;
/// `WebAssembly.Exception.prototype.getArg` / `.is`.
const N_WASM_EXN_GETARG: u16 = 1508;
const N_WASM_EXN_IS: u16 = 1509;
/// `WebAssembly.{Global,Memory,Table,Tag}.prototype.type()` (type reflection).
const N_WASM_GLOBAL_TYPE: u16 = 1900;
const N_WASM_MEM_TYPE: u16 = 1901;
const N_WASM_TABLE_TYPE: u16 = 1902;
const N_WASM_TAG_TYPE: u16 = 1903;
/// The traps of a GC object's JS object (a proxy over a frozen,
/// prototype-less target): every write, `delete`, `defineProperty`,
/// `preventExtensions` and `setPrototypeOf` throws a `TypeError`.
const N_WASM_GC_TRAP: u16 = 1904;
/// `WebAssembly.Memory.prototype.toFixedLengthBuffer()` /
/// `toResizableBuffer()`.
const N_WASM_MEM_TO_FIXED: u16 = 1905;
const N_WASM_MEM_TO_RESIZABLE: u16 = 1906;
/// JS Promise Integration: `WebAssembly.promising(f)`, `new
/// WebAssembly.Suspending(f)`, a promising wrapper (bound to its state), and
/// the reactions that resume a suspended activation when the promise it
/// waits on settles (bound to their state).
const N_WASM_PROMISING: u16 = 1907;
const N_WASM_SUSPENDING: u16 = 1908;
const N_WASM_PROMISING_CALL: u16 = 1909;
const N_WASM_JSPI_FULFILLED: u16 = 1910;
const N_WASM_JSPI_REJECTED: u16 = 1911;
/// Type reflection: `new WebAssembly.Function(type, callable)` and
/// `WebAssembly.Function.prototype.type()`.
const N_WASM_FUNCTION: u16 = 1912;
const N_WASM_FUNC_TYPE: u16 = 1913;
/// A decorator context's `addInitializer` (bound to its state object).
const N_DEC_ADD_INIT: u16 = 1510;
/// A decorator access object's `get` (bound to its state object).
const N_DEC_ACCESS_GET: u16 = 1511;
/// A decorator access object's `set`.
const N_DEC_ACCESS_SET: u16 = 1512;
/// A decorator access object's `has`.
const N_DEC_ACCESS_HAS: u16 = 1513;
/// `WebAssembly.compileStreaming(source)` / `instantiateStreaming(source, imports)`.
const N_WASM_COMPILE_STREAMING: u16 = 1500;
const N_WASM_INSTANTIATE_STREAMING: u16 = 1501;
/// The streaming chain's reactions (bound to their state object): the
/// `Response` arrived / its body bytes arrived.
const N_WASM_STREAM_RESPONSE: u16 = 1502;
const N_WASM_STREAM_BYTES: u16 = 1503;
/// Static `WebAssembly.Module.exports(module)` / `.imports(module)` introspection.
const N_WASM_MODULE_EXPORTS: u16 = 202;
const N_WASM_MODULE_IMPORTS: u16 = 203;
/// Hidden slot of a `WebAssembly.Instance`: its exports object.
const WASM_INSTANCE_EXPORTS: &str = "\u{0}wexports";
/// Hidden slots on a `WebAssembly.Memory`: its `ArrayBuffer`, page count, and max.
const WASM_MEM_BUFFER: &str = "\u{0}mbuf";
const WASM_MEM_PAGES: &str = "\u{0}mpages";
const WASM_MEM_MAX: &str = "\u{0}mmax";
// `Object.prototype.*` methods (the receiver arrives as `this`). (Moved off 179
// to a free id so the 12th typed-array kind, `Float16Array`, can take
// `N_TYPED_ARRAY_BASE + 11 = 179` and keep the kind ids contiguous.)
const N_OBJ_PROTO_TOSTRING: u16 = 675;
/// `Object.prototype.toLocaleString` — per spec it is `return Invoke(this,
/// "toString")` (NOT the `[[Class]]` tag), so a user-overridden `toString` on the
/// receiver (or its prototype) is honored, with the *original* `this` value.
const N_OBJ_PROTO_TOLOCALESTRING: u16 = 964;
/// `Function.prototype.toString` — a dedicated dispatch id (distinct from the
/// shared `N_ARRAY_PROTO_FN` used by `call`/`apply`/`bind`) so an *indirect*
/// invocation (`Function.prototype.toString.call(fn)`, `String(fn)`, `fn + ""`,
/// ToPrimitive) renders the callable's source-representation instead of being
/// misrouted to `Array.prototype.toString` (which would yield `"[object
/// Function]"`). Reads its receiver from `this`; a non-callable `this` throws.
const N_FUNCTION_TO_STRING: u16 = 965;
/// `%Segments.prototype%.containing(index)` — a bound native on the object
/// returned by `Intl.Segmenter.prototype.segment`.
const N_INTL_SEGMENTS_CONTAINING: u16 = 676;
/// `%Segments.prototype%[@@iterator]()` — a bound native on that same object.
/// It exists separately from `Array.prototype.values` only so the function's
/// `name` is the spec's `"[Symbol.iterator]"`.
const N_INTL_SEGMENTS_ITER: u16 = 967;
/// `Atomics.*` methods (single-agent semantics over an integer `TypedArray`;
/// atomicity is trivial without concurrent agents).
const N_ATOMICS_ADD: u16 = 677;
const N_ATOMICS_SUB: u16 = 678;
const N_ATOMICS_AND: u16 = 679;
const N_ATOMICS_OR: u16 = 680;
const N_ATOMICS_XOR: u16 = 681;
const N_ATOMICS_EXCHANGE: u16 = 682;
const N_ATOMICS_COMPARE_EXCHANGE: u16 = 683;
const N_ATOMICS_LOAD: u16 = 684;
const N_ATOMICS_STORE: u16 = 685;
const N_ATOMICS_IS_LOCK_FREE: u16 = 686;
/// `Atomics.pause([N])` — a spin-loop hint; a single-agent no-op returning
/// `undefined` (validates that `N`, if present, is an integral Number).
const N_ATOMICS_PAUSE: u16 = 904;
/// `Atomics.notify(typedArray, index, count)` — wakes up to `count` agents
/// waiting on the `(Shared Data Block, byte index)` waiter list, in FIFO order,
/// and returns how many it woke (`0` when no `$262.agent` has been started, since
/// then nothing can be waiting).
const N_ATOMICS_NOTIFY: u16 = 909;
/// `Atomics.wait(typedArray, index, value, timeout)` — blocks the agent until
/// notified. Requires a shared integer TypedArray. Once other agents exist this
/// genuinely parks the calling agent's thread (see the `agent` module); with a
/// single agent nothing could ever notify it, so it resolves `"timed-out"` at
/// once rather than really sleeping.
const N_ATOMICS_WAIT: u16 = 910;
/// `SharedArrayBuffer.prototype` getter (byteLength / maxByteLength / growable).
/// Like [`N_AB_ACCESSOR`] but brand-validates the receiver is a *shared* buffer —
/// so `SharedArrayBuffer.prototype.byteLength` called on a plain `ArrayBuffer`
/// (or vice versa for the AB getter) throws a TypeError.
const N_SAB_ACCESSOR: u16 = 911;
/// `SharedArrayBuffer.prototype` method (`grow` / `slice`). Like
/// [`N_AB_PROTO_FN`] but brand-validates the receiver is a *shared* buffer, so
/// `SharedArrayBuffer.prototype.slice` on a plain `ArrayBuffer` is a TypeError
/// (and the AB methods reject a shared receiver).
const N_SAB_PROTO_FN: u16 = 912;
/// `$262_IsHTMLDDA()` — the Test262 host hook (`$262.IsHTMLDDA`). Returns a fresh
/// [[IsHTMLDDA]] exotic object (the Annex-B `document.all` value): an ordinary
/// object branded with [`crate::realm::HTMLDDA_SLOT`], so `typeof` reports
/// `"undefined"`, it is falsy, it is loosely equal to `null`/`undefined`, and its
/// `[[Call]]` returns `null`.
const N_HTMLDDA: u16 = 913;
/// `$262_createRealm()` — the Test262 host hook (`$262.createRealm`). Builds a
/// second global environment (a fresh set of intrinsics: distinct `Array`,
/// `Object`, `TypeError`, … from the current realm's) on the shared heap and
/// returns a `$262`-shaped realm object whose `.global` is the new global object
/// and whose `.evalScript(src)` runs code in that environment.
const N_262_CREATE_REALM: u16 = 950;
/// `$262.createRealm().evalScript(src)` — evaluates `src` in the receiver
/// realm's global environment (swapping in its scope + intrinsics), returning the
/// completion value.
const N_262_EVAL_SCRIPT: u16 = 951;
/// `$262.evalScript(src)` — evaluates `src` as a **Script** in the *current*
/// realm's global environment (distinct from an indirect `eval`: a script's
/// top-level `let`/`const`/`class` become persistent global lexical bindings,
/// and a sloppy script's `var`/function bindings persist too). Wired by the
/// runner's JS prelude to the top-level `$262.evalScript`.
const N_262_EVAL_SCRIPT_MAIN: u16 = 963;
/// `$262.agent.start(src)` — spawn a worker agent: with `std`, an OS thread
/// running `src` in an `Interp` of its own (see the `agent` module); without it,
/// a fresh realm of this `Interp` that runs `src` eagerly to completion.
const N_262_AGENT_START: u16 = 952;
/// `$262.agent.broadcast(sab)` / `safeBroadcast(sab)` — deliver the
/// SharedArrayBuffer to every worker's registered `receiveBroadcast` callback.
const N_262_AGENT_BROADCAST: u16 = 953;
/// `$262.agent.getReport()` — pop the front of the shared report queue (or `null`).
const N_262_AGENT_GET_REPORT: u16 = 954;
/// `$262.agent.getReportAsync()` — the same, wrapped in a resolved promise.
const N_262_AGENT_GET_REPORT_ASYNC: u16 = 955;
/// `$262.agent.report(msg)` — push `ToString(msg)` onto the shared report queue.
const N_262_AGENT_REPORT: u16 = 956;
/// `$262.agent.receiveBroadcast(cb)` — register a worker callback for the next
/// `broadcast` (deferred: invoked when the main agent broadcasts).
const N_262_AGENT_RECEIVE_BROADCAST: u16 = 957;
/// `$262.agent.sleep(ms)` — hand the execution baton to the other agents for
/// `ms` (and advance this agent's virtual clock by it).
const N_262_AGENT_SLEEP: u16 = 958;
/// `$262.agent.monotonicNow()` — a monotonic millisecond clock reading.
const N_262_AGENT_MONOTONIC_NOW: u16 = 959;
/// `$262_AbstractModuleSource()` — the Test262 host hook exposing the
/// `%AbstractModuleSource%` intrinsic (source-phase-imports proposal). Builds and
/// returns the abstract `%AbstractModuleSource%` constructor with its
/// `%AbstractModuleSource.prototype%` (see [`Interp::abstract_module_source`]).
const N_262_ABSTRACT_MODULE_SOURCE: u16 = 1214;
/// `%AbstractModuleSource%()` — the abstract constructor. It has no usable
/// `[[Construct]]`/`[[Call]]`: invoking it (directly or via `new`) throws a
/// TypeError per the source-phase-imports proposal (§28.1.1.1).
const N_ABSTRACT_MODULE_SOURCE_CTOR: u16 = 1215;
/// `get %AbstractModuleSource%.prototype[@@toStringTag]` — returns the receiver's
/// `[[ModuleSourceClassName]]`, or `undefined` when the receiver is not an object
/// or lacks that internal slot. Since no loadable module-source objects exist yet
/// (only the intrinsic shape), this always returns `undefined`.
const N_ABSTRACT_MODULE_SOURCE_TAG_GET: u16 = 1216;
/// `Atomics.waitAsync(view, idx, value, timeout)` — the async, non-blocking
/// counterpart of `Atomics.wait`; returns `{ async, value }` (a promise when it
/// would block) settled `"ok"` by a matching `notify` or `"timed-out"`.
const N_ATOMICS_WAIT_ASYNC: u16 = 960;
/// A bound native (target = the waitAsync promise) that a finite-timeout waiter's
/// macrotask calls to settle it `"timed-out"` if still pending.
const N_ATOMICS_ASYNC_TIMEOUT: u16 = 961;
/// `%GeneratorFunction%` — builds a `function*` from dynamic source (like
/// `%Function%`); reachable via `Object.getPrototypeOf(function*(){}).constructor`.
const N_GENERATOR_FUNCTION_CTOR: u16 = 905;
/// `%AsyncGeneratorFunction%` — builds an `async function*` from dynamic source.
const N_ASYNC_GENERATOR_FUNCTION_CTOR: u16 = 906;
/// `%AsyncFunction%` — builds an `async function` from dynamic source. Reachable
/// as `Object.getPrototypeOf(async function(){}).constructor`.
const N_ASYNC_FUNCTION_CTOR: u16 = 966;
/// `%AsyncIteratorPrototype%[@@asyncDispose]` — calls the iterator's `return` and
/// returns a promise (fulfilled with `undefined`, rejected if `return` throws).
const N_ASYNC_ITERATOR_DISPOSE: u16 = 907;
/// An anonymous fulfillment handler that ignores its argument and returns
/// `undefined` — the `onFulfilled` of the `@@asyncDispose` `.then`-chain.
const N_RETURN_UNDEFINED: u16 = 908;
/// `SharedArrayBuffer` — a growable byte store (single-agent: no cross-agent
/// sharing, so it behaves as an `ArrayBuffer` that only ever grows). Its bytes
/// live in the same `ARRAY_BUFFER_BYTES` slot, so typed arrays and `Atomics`
/// operate over it unchanged.
const N_SHARED_ARRAY_BUFFER: u16 = 687;
pub(crate) const N_OBJ_PROTO_VALUEOF: u16 = 180;
pub(crate) const N_OBJ_PROTO_HASOWN: u16 = 181;
const N_OBJ_PROTO_ISPROTOTYPEOF: u16 = 182;
const N_OBJ_PROTO_PROPISENUM: u16 = 183;
pub(crate) const N_OBJECT_CREATE: u16 = 107;
pub(crate) const N_OBJECT_GET_PROTO: u16 = 108;
const N_OBJECT_SET_PROTO: u16 = 109;
const N_OBJECT_DEFINE_PROP: u16 = 110;
const N_OBJECT_GET_OWN_DESC: u16 = 111;
const N_WEAKMAP: u16 = 112;
pub(crate) const N_OBJECT_IS: u16 = 123;
pub(crate) const N_OBJECT_HAS_OWN: u16 = 129;
const N_OBJECT_GROUP_BY: u16 = 138;
const N_OBJECT_GET_OWN_DESCS: u16 = 130;
const N_WEAKREF: u16 = 131;
const N_FINALIZATION_REGISTRY: u16 = 132;
// The `%Iterator%` abstract constructor and its `Iterator.from` static.
const N_ITERATOR: u16 = 236;
const N_ITERATOR_FROM: u16 = 237;
// `%IteratorPrototype%[Symbol.iterator]` — returns its `this` receiver.
pub(crate) const N_ITERATOR_PROTO_SELF: u16 = 238;
// A first-class `Iterator.prototype.<helper>` (map/filter/take/…) bound native:
// the method name rides in the bound target, the receiver is `this`.
pub(crate) const N_ITERATOR_PROTO_FN: u16 = 239;

/// The ES2025 `Iterator.prototype` helper method names installed on
/// `%IteratorPrototype%` as first-class functions.
const ITERATOR_PROTO_METHODS: &[&str] = &[
    "map", "filter", "take", "drop", "flatMap", "reduce", "toArray", "forEach", "some", "every",
    "find",
];
const N_OBJECT_DEFINE_PROPS: u16 = 124;
const N_WEAKSET: u16 = 113;
pub(crate) const N_REFLECT_GET: u16 = 114;
pub(crate) const N_REFLECT_SET: u16 = 115;
pub(crate) const N_REFLECT_HAS: u16 = 116;
const N_REFLECT_OWN_KEYS: u16 = 117;
const N_REFLECT_DELETE: u16 = 118;
pub(crate) const N_REFLECT_APPLY: u16 = 119;
const N_REFLECT_CONSTRUCT: u16 = 120;
const N_REFLECT_DEFINE_PROP: u16 = 135;
const N_REFLECT_GET_OWN_DESC: u16 = 136;
pub(crate) const N_REFLECT_GET_PROTO: u16 = 137;
/// `Reflect.setPrototypeOf` / `preventExtensions` — like the `Object.*` forms but
/// returning a boolean success flag.
const N_REFLECT_SET_PROTO: u16 = 204;
const N_REFLECT_PREVENT_EXT: u16 = 205;
/// `Reflect.isExtensible(target)` — like `Object.isExtensible` but the target
/// MUST be an Object (a primitive throws a TypeError, where `Object.isExtensible`
/// returns `false`), so it has its own dispatch id.
const N_REFLECT_IS_EXTENSIBLE: u16 = 252;
/// A first-class `Array.prototype.<method>` value: a bound native carrying the
/// method name; calling it (via `.call`/`.apply`) dispatches that array method on
/// the supplied `this` (so `Array.prototype.slice.call(arguments)` works).
pub(crate) const N_ARRAY_PROTO_FN: u16 = 206;
/// A first-class `ArrayBuffer.prototype.<method>` (e.g. `slice`). Like
/// [`N_ARRAY_PROTO_FN`] but validates that the call's `this` has an
/// `[[ArrayBufferData]]` internal slot first (throwing a `TypeError` otherwise),
/// so `ArrayBuffer.prototype.slice.call(nonBuffer)` rejects per spec rather than
/// being silently treated as a generic array-like.
const N_AB_PROTO_FN: u16 = 233;
/// A first-class `BigInt.prototype.<method>` (`toString`/`valueOf`/
/// `toLocaleString`). Like [`N_ARRAY_PROTO_FN`] but applies `thisBigIntValue`:
/// the call's `this` must be a BigInt or a BigInt wrapper object, else a
/// `TypeError` (so `BigInt.prototype.valueOf.call({})` rejects per spec).
const N_BIGINT_PROTO_FN: u16 = 240;
/// A first-class `Date.prototype.<method>`: a bound native carrying the method
/// name. Calling it requires the call's `this` to have a `[[DateValue]]`
/// (i.e. be a Date), else a `TypeError`; otherwise it re-dispatches through
/// `call_method` so `Date.prototype.getTime.call(d)` and direct `d.getTime()`
/// share one implementation.
pub(crate) const N_DATE_PROTO_FN: u16 = 242;
/// The `Date.prototype` methods exposed as first-class values.
const DATE_PROTO_METHODS: &[&str] = &[
    "toTemporalInstant",
    "getTime",
    "valueOf",
    "getFullYear",
    "getUTCFullYear",
    "getMonth",
    "getUTCMonth",
    "getDate",
    "getUTCDate",
    "getDay",
    "getUTCDay",
    "getHours",
    "getUTCHours",
    "getMinutes",
    "getUTCMinutes",
    "getSeconds",
    "getUTCSeconds",
    "getMilliseconds",
    "getUTCMilliseconds",
    "getTimezoneOffset",
    "toISOString",
    "toDateString",
    "toTimeString",
    "toString",
    "toUTCString",
    "toLocaleDateString",
    "toLocaleTimeString",
    "toLocaleString",
    "setTime",
    "setFullYear",
    "setUTCFullYear",
    "setMonth",
    "setUTCMonth",
    "setDate",
    "setUTCDate",
    "setHours",
    "setUTCHours",
    "setMinutes",
    "setUTCMinutes",
    "setSeconds",
    "setUTCSeconds",
    "setMilliseconds",
    "setUTCMilliseconds",
    // Annex B.2.4: legacy two-digit-year accessors.
    "getYear",
    "setYear",
];
/// A first-class `%TypedArray%.prototype.<method>` (e.g. `map`, `slice`, `every`).
/// Like [`N_ARRAY_PROTO_FN`] but validates that the call's `this` has a
/// `[[TypedArrayName]]` internal slot first (throwing a `TypeError` otherwise),
/// and never applies the plain-`Array` result conversion — so e.g.
/// `Int8Array.prototype.map.call(ta, fn)` returns a same-kind typed array.
pub(crate) const N_TYPED_ARRAY_PROTO_FN: u16 = 246;
/// A first-class `RegExp.prototype.<method>` (`exec`/`test`/`compile`/`toString`
/// and the `@@match`/`@@matchAll`/`@@replace`/`@@search`/`@@split` symbol
/// methods). A bound native carrying the method name; calling it brand-validates
/// the call's `this` inside the handler (most methods only require an Object —
/// they read `exec`, `global`, … off it — while `exec`/`compile` require an
/// actual RegExp). The new ids start at 280 to avoid sibling collisions.
pub(crate) const N_REGEXP_PROTO_FN: u16 = 280;
/// A `get RegExp.prototype.<accessor>` getter (`source`/`flags`/`global`/
/// `ignoreCase`/`multiline`/`dotAll`/`sticky`/`unicode`/`unicodeSets`/
/// `hasIndices`). A bound native carrying the accessor name; calling it validates
/// the receiver is a RegExp (or the `RegExp.prototype` sentinel) and returns the
/// flag/source/flags value, else a `TypeError`.
const N_REGEXP_ACCESSOR: u16 = 281;
/// `get RegExp[Symbol.species]` — a bound native (target: the `RegExp`
/// constructor) whose getter returns its `this` receiver.
const N_REGEXP_SPECIES: u16 = 282;
/// The `RegExp.prototype` methods exposed as first-class string-keyed values.
const REGEXP_PROTO_METHODS: &[&str] = &["exec", "test", "compile", "toString"];
/// The `RegExp.prototype` `get` accessors (string keys).
const REGEXP_ACCESSORS: &[&str] = &[
    "source",
    "flags",
    "global",
    "ignoreCase",
    "multiline",
    "dotAll",
    "sticky",
    "unicode",
    "unicodeSets",
    "hasIndices",
];
/// The `RegExp.prototype` well-known-symbol methods (`@@match`, …) and the method
/// name `call_method` dispatches each to.
const REGEXP_SYMBOL_METHODS: &[(&str, &str)] = &[
    ("match", "match"),
    ("matchAll", "matchAll"),
    ("replace", "replace"),
    ("search", "search"),
    ("split", "split"),
];
/// The `Array.prototype` methods exposed as first-class values (each re-dispatched
/// through `call_method`).
const ARRAY_PROTO_METHODS: &[&str] = &[
    "slice",
    "splice",
    "map",
    "filter",
    "forEach",
    "reduce",
    "reduceRight",
    "indexOf",
    "lastIndexOf",
    "includes",
    "find",
    "findIndex",
    "findLast",
    "findLastIndex",
    "some",
    "every",
    "join",
    "concat",
    "reverse",
    "sort",
    "fill",
    "copyWithin",
    "flat",
    "flatMap",
    "at",
    "push",
    "pop",
    "shift",
    "unshift",
    "keys",
    "values",
    "entries",
    "toString",
    "toLocaleString",
    "with",
    "toReversed",
    "toSorted",
    "toSpliced",
];
/// `String.prototype` methods exposed as first-class values.
const STRING_PROTO_METHODS: &[&str] = &[
    "slice",
    "substring",
    "substr",
    "charAt",
    "charCodeAt",
    "codePointAt",
    "indexOf",
    "lastIndexOf",
    "includes",
    "startsWith",
    "endsWith",
    "split",
    "replace",
    "replaceAll",
    "match",
    "matchAll",
    "search",
    "toUpperCase",
    "toLowerCase",
    "toLocaleUpperCase",
    "toLocaleLowerCase",
    "trim",
    "trimStart",
    "trimEnd",
    "padStart",
    "padEnd",
    "repeat",
    "concat",
    "at",
    "normalize",
    "localeCompare",
    "toString",
    "valueOf",
    "isWellFormed",
    "toWellFormed",
    // Annex B.2.3: legacy HTML wrapper methods.
    "anchor",
    "big",
    "blink",
    "bold",
    "fixed",
    "fontcolor",
    "fontsize",
    "italics",
    "link",
    "small",
    "strike",
    "sub",
    "sup",
];
/// `Number.prototype` methods exposed as first-class values.
const NUMBER_PROTO_METHODS: &[&str] = &[
    "toFixed",
    "toPrecision",
    "toExponential",
    "toString",
    "valueOf",
    "toLocaleString",
];
/// `Boolean.prototype` methods exposed as first-class values.
const BOOLEAN_PROTO_METHODS: &[&str] = &["toString", "valueOf"];
/// `BigInt.prototype` methods exposed as first-class values.
const BIGINT_PROTO_METHODS: &[&str] = &["toString", "toLocaleString", "valueOf"];
/// `Set.prototype` methods exposed as first-class values.
const SET_PROTO_METHODS: &[&str] = &[
    "add",
    "has",
    "delete",
    "clear",
    "forEach",
    "keys",
    "values",
    "entries",
    "union",
    "intersection",
    "difference",
    "symmetricDifference",
    "isSubsetOf",
    "isSupersetOf",
    "isDisjointFrom",
];
/// `Map.prototype` methods exposed as first-class values.
const MAP_PROTO_METHODS: &[&str] = &[
    "set",
    "get",
    "has",
    "delete",
    "clear",
    "forEach",
    "keys",
    "values",
    "entries",
    "getOrInsert",
    "getOrInsertComputed",
];
/// `WeakMap.prototype` methods exposed as first-class values.
const WEAKMAP_PROTO_METHODS: &[&str] = &[
    "set",
    "get",
    "has",
    "delete",
    "getOrInsert",
    "getOrInsertComputed",
];
/// `WeakSet.prototype` methods exposed as first-class values.
const WEAKSET_PROTO_METHODS: &[&str] = &["add", "has", "delete"];
/// `Promise.prototype` methods exposed as first-class values.
const PROMISE_PROTO_METHODS: &[&str] = &["then", "catch", "finally"];
/// `Function.prototype` methods exposed as first-class values.
const FUNCTION_PROTO_METHODS: &[&str] = &["call", "apply", "bind", "toString"];
/// `DataView.prototype` accessor methods — dispatched in `call_method`, exposed here as
/// readable bound natives (for `typeof dv.getUint8` and detached `dv.getUint8.call(dv, …)`).
/// `ArrayBuffer.prototype` methods exposed as first-class own functions (dispatched
/// through [`N_AB_PROTO_FN`] → `call_method`). `slice`/`resize`/`transfer`/
/// `transferToFixedLength` each require an `[[ArrayBufferData]]` `this`.
const AB_PROTO_METHODS: &[&str] = &[
    "slice",
    "resize",
    "transfer",
    "transferToFixedLength",
    "transferToImmutable",
    "sliceToImmutable",
];

const DATA_VIEW_METHODS: &[&str] = &[
    "getInt8",
    "getUint8",
    "getInt16",
    "getUint16",
    "getInt32",
    "getUint32",
    "getFloat16",
    "getFloat32",
    "getFloat64",
    "getBigInt64",
    "getBigUint64",
    "setInt8",
    "setUint8",
    "setInt16",
    "setUint16",
    "setInt32",
    "setUint32",
    "setFloat16",
    "setFloat32",
    "setFloat64",
    "setBigInt64",
    "setBigUint64",
];
/// The spec `length` (declared arity) of a first-class built-in *method* — an
/// `Array`/`String`/`Map`/`Set`/… prototype method or a readable static method,
/// exposed as a bound native. Per ECMA-262 each built-in function's `length` is
/// the count of required leading parameters. Names not listed default to 1
/// (the overwhelmingly common arity), which keeps unknown/auxiliary methods from
/// reporting a misleading 0.
#[must_use]
fn builtin_method_arity(name: &str) -> u32 {
    match name {
        // Zero-argument methods (predicates, coercion, iterators, accessors).
        "pop" | "shift" | "reverse" | "keys" | "values" | "entries" | "toString"
        | "toLocaleString" | "valueOf" | "flat" | "clear" | "trim" | "trimStart" | "trimEnd"
        | "toUpperCase" | "toLowerCase" | "toLocaleUpperCase" | "toLocaleLowerCase"
        | "toReversed" | "isWellFormed" | "of" | "toWellFormed" | "getInt8" | "getUint8"
        | "toArray" | "normalize" | "toTemporalInstant"
        // Annex B.2.3 zero-argument HTML wrapper methods.
        | "big" | "blink" | "bold" | "fixed" | "italics" | "small"
        | "strike" | "sub" | "sup"
        // `Date.prototype` getters / serializers (length 0).
        | "getTime" | "getFullYear" | "getUTCFullYear" | "getMonth" | "getUTCMonth"
        | "getDate" | "getUTCDate" | "getDay" | "getUTCDay" | "getHours" | "getUTCHours"
        | "getMinutes" | "getUTCMinutes" | "getSeconds" | "getUTCSeconds"
        | "getMilliseconds" | "getUTCMilliseconds" | "getTimezoneOffset"
        | "toISOString" | "toDateString" | "toTimeString" | "toUTCString"
        | "toLocaleDateString" | "toLocaleTimeString"
        // Annex B.2.4 `Date.prototype.getYear` (length 0).
        | "getYear"
        // `ArrayBuffer.prototype.transfer`/`transferToFixedLength`/
        // `transferToImmutable` — `length` 0 (the optional `newLength` is not counted).
        | "transfer" | "transferToFixedLength" | "transferToImmutable"
        // `Date.now()` and `Promise.withResolvers()` take no arguments.
        | "now" | "withResolvers" => 0,
        // Two-argument methods.
        "slice" | "sliceToImmutable" | "substring" | "substr" | "splice" | "copyWithin" | "split" | "replace"
        | "replaceAll" | "with" | "setInt8" | "setUint8" | "asIntN"
        | "asUintN" | "setMonth" | "setUTCMonth" | "setSeconds" | "setUTCSeconds" | "subarray"
        // `Map.prototype.getOrInsert(key, value)` / `getOrInsertComputed(key, fn)`.
        | "getOrInsert" | "getOrInsertComputed"
        // `Map/WeakMap.prototype.set(key, value)`; `Map.groupBy(items, cb)` /
        // `Object.groupBy`.
        | "set" | "groupBy" | "assign" | "toSpliced"
        // `Promise.prototype.then(onFulfilled, onRejected)`.
        | "then"
        // `Function.prototype.apply(thisArg, argArray)`.
        | "apply"
        // `Proxy.revocable(target, handler)`.
        | "revocable" => 2,
        // Three-argument `Date` setters.
        "setFullYear" | "setUTCFullYear" | "setMinutes" | "setUTCMinutes" => 3,
        // Four-argument `Date` setters.
        "setHours" | "setUTCHours" => 4,
        // `Date.UTC(year, month, …, ms)` — 7 declared parameters.
        "UTC" => 7,
        // Three-argument typed-array helpers (none currently bound) → fall through.
        // Everything else (map/filter/forEach/reduce/indexOf/slice/at/push/…)
        // declares a single required parameter.
        _ => 1,
    }
}

/// The spec `length` of a built-in *constructor*/global function, keyed by its
/// native dispatch id. Only ids that escape as first-class values need an exact
/// answer for `verifyProperty`; unmapped ids default to 1.
#[must_use]
fn builtin_native_arity(id: u16) -> u32 {
    match id {
        // Length 0.
        N_MATH_RANDOM
        | N_TYPED_ARRAY_ABSTRACT
        | N_TYPED_ARRAY_OF
        | N_TYPED_ARRAY_SPECIES
        | N_MAP_SIZE
        | N_SET_SIZE
        | N_TYPED_ARRAY_TO_STRING_TAG
        // Intl services with optional `locales`/`options` all have `length === 0`.
        | N_INTL_DURATION_FORMAT
        | N_INTL_LIST_FORMAT
        | N_INTL_REL_TIME
        | N_INTL_PLURAL_RULES
        | N_INTL_NUMBER_FORMAT
        | N_INTL_DATETIME_FORMAT
        | N_INTL_COLLATOR
        | N_INTL_SEGMENTER
        // `DisposableStack`/`AsyncDisposableStack`/`ShadowRealm` take no parameters.
        | N_DISPOSABLE_STACK
        | N_ASYNC_DISPOSABLE_STACK
        | N_SHADOW_REALM
        // `Uint8Array.prototype.toBase64([options])` / `.toHex()` — `length` 0
        // (the optional `options` is not counted; `toHex` takes none).
        | N_UINT8_TO_BASE64
        | N_UINT8_TO_HEX
        // `WeakRef.prototype.deref()` / `Symbol.prototype.toString()` /
        // `…valueOf()` / `get Symbol.prototype.description` all take no args.
        | N_WEAKREF_DEREF
        | N_SYMBOL_PROTO_TOSTRING
        | N_SYMBOL_PROTO_VALUEOF
        | N_SYMBOL_PROTO_DESC_GET
        // `get Error.prototype.stack` takes no arguments.
        | N_ERROR_PROTO_STACK_GET
        | error_stack::N_CAPTURED_STACK_GET
        // Constructors whose sole argument is optional have `length` 0:
        // `Map`/`Set`/`WeakMap`/`WeakSet`([iterable]), `Symbol`([description]),
        // `Iterator`() (abstract).
        | N_MAP
        | N_SET
        | N_WEAKMAP
        | N_WEAKSET
        | N_SYMBOL
        | N_ITERATOR
        // `Array.of(...items)` is variadic → `length` 0.
        | N_ARRAY_OF
        // `Atomics.pause([N])` — the optional `N` is not counted.
        | N_ATOMICS_PAUSE => 0,
        // `Atomics.compareExchange(ta, index, expected, replacement)` = 4;
        // `load(ta, index)` = 2; the read-modify-write ops and `store` = 3;
        // `isLockFree(size)` = 1.
        N_ATOMICS_COMPARE_EXCHANGE | N_ATOMICS_WAIT | N_ATOMICS_WAIT_ASYNC => 4,
        N_ATOMICS_LOAD => 2,
        N_ATOMICS_ADD | N_ATOMICS_SUB | N_ATOMICS_AND | N_ATOMICS_OR | N_ATOMICS_XOR
        | N_ATOMICS_EXCHANGE | N_ATOMICS_STORE | N_ATOMICS_NOTIFY => 3,
        N_GENERATOR_FUNCTION_CTOR | N_ASYNC_GENERATOR_FUNCTION_CTOR | N_ASYNC_FUNCTION_CTOR => 1,
        N_ASYNC_ITERATOR_DISPOSE => 0,
        N_RETURN_UNDEFINED => 1,
        // Length 2.
        // `FinalizationRegistry.prototype.register(target, heldValue [, token])`.
        N_FINREG_REGISTER
        // `Intl.DisplayNames(locales, options)` — both required (options is not
        // optional), so `length === 2`.
        | N_INTL_DISPLAY_NAMES
        | N_PROXY
        | N_OBJECT_SET_PROTO
        | N_OBJECT_IS
        | N_OBJECT_HAS_OWN
        | N_OBJECT_DEFINE_PROPS
        | N_REFLECT_GET
        | N_REFLECT_HAS
        | N_REFLECT_GET_OWN_DESC
        | N_REFLECT_SET_PROTO
        | N_REFLECT_DELETE
        | N_REFLECT_CONSTRUCT
        | N_PARSE_INT
        | N_OBJECT_GET_OWN_DESC
        | N_MATH_MAX
        | N_MATH_MIN
        | N_MATH_POW
        | N_MATH_ATAN2
        | N_MATH_HYPOT
        | N_MATH_IMUL
        // `JSON.parse(text, reviver)`.
        | N_JSON_PARSE
        // `Object.groupBy(items, callbackfn)`; `Object.assign(target, ...sources)`.
        | N_OBJECT_GROUP_BY
        | N_OBJECT_ASSIGN
        // `Object.create(O, Properties)` — two declared parameters.
        | N_OBJECT_CREATE
        // `RegExp(pattern, flags)` — two declared parameters.
        | N_REGEXP => 2,
        // Length 3.
        N_OBJECT_DEFINE_PROP | N_REFLECT_SET | N_REFLECT_DEFINE_PROP | N_REFLECT_APPLY
        // `SuppressedError(error, suppressed, message)`.
        | N_SUPPRESSED_ERROR
        // `JSON.stringify(value, replacer, space)`.
        | N_JSON_STRINGIFY => 3,
        // A concrete TypedArray constructor (`Int8Array`, …) has `length` 3
        // (`new T(buffer, byteOffset, length)`).
        id if (N_TYPED_ARRAY_BASE..N_TYPED_ARRAY_BASE + TYPED_ARRAY_KINDS.len() as u16)
            .contains(&id) =>
        {
            3
        }
        // `Date` constructor: `Date(year, month, …, ms)` — 7 declared parameters.
        N_DATE => 7,
        // Default (String, Number, Boolean, Array, Object, Error family, RegExp,
        // Promise, Map, Set, Symbol, parseFloat, the single-arg Object/Reflect
        // statics, …) — one declared parameter.
        _ => 1,
    }
}

/// Whether a built-in identified by its native dispatch `id` has a `[[Construct]]`
/// (i.e. `new id(...)` and using it as a `Reflect.construct` newTarget is allowed).
/// This is the set of ids the `construct` method accepts; everything else — global
/// functions (`parseInt`, `eval`, `Symbol`, `BigInt`), `Math`/`JSON` methods, and
/// the `Object`/`Reflect`/`Number`/… statics — is callable but not a constructor.
/// (`Object` and `Array` are matched by identity, not id, so are handled separately.)
#[must_use]
fn is_native_constructor(id: u16) -> bool {
    if crate::nbexec::temporal::is_temporal_ctor_id(id) {
        return true;
    }
    if (N_TYPED_ARRAY_BASE..N_TYPED_ARRAY_BASE + TYPED_ARRAY_KINDS.len() as u16).contains(&id) {
        return true;
    }
    if (N_ERROR_BASE..N_ERROR_BASE + ERROR_NAMES.len() as u16).contains(&id) {
        return true;
    }
    matches!(
        id,
        // The `Object`/`Array` namespace-object constructors carry these native
        // ids; recognizing them here (not just via global-binding identity) makes
        // a *cross-realm* `Object`/`Array` — a distinct heap cell with the same id
        // — pass `IsConstructor` (`Reflect.construct(other.Array, …)`).
        N_BASE_OBJECT
            | N_BASE_ARRAY
            | N_STRING
            | N_NUMBER
            | N_BOOLEAN
            // `Symbol`/`BigInt` have a `[[Construct]]` (so `IsConstructor` is true)
            // even though invoking it always throws a TypeError.
            | N_SYMBOL
            | N_BIGINT
            // The abstract `Iterator` constructor has a `[[Construct]]` (throws when
            // `newTarget` is `Iterator` itself, like `%TypedArray%`), so
            // `IsConstructor(Iterator)` is true and `class X extends Iterator {}` is
            // valid.
            | N_ITERATOR
            | N_MAP
            | N_SET
            | N_WEAKMAP
            | N_WEAKSET
            | N_WEAKREF
            | N_FINALIZATION_REGISTRY
            | N_PROMISE
            | N_PROXY
            | N_DATE
            | N_REGEXP
            | N_FUNCTION
            | N_GENERATOR_FUNCTION_CTOR
            | N_ASYNC_GENERATOR_FUNCTION_CTOR
            | N_ASYNC_FUNCTION_CTOR
            | N_ARRAY_BUFFER
            | N_SHARED_ARRAY_BUFFER
            | N_DATA_VIEW
            | N_WASM_MODULE
            | N_WASM_INSTANCE
            | N_WASM_GLOBAL
            | N_WASM_MEMORY
            | N_WASM_TABLE
            | N_WASM_SUSPENDING
            | N_WASM_FUNCTION
            | N_WASM_TAG
            | N_WASM_EXCEPTION
            | N_INTL_NUMBER_FORMAT
            | N_INTL_DATETIME_FORMAT
            | N_INTL_COLLATOR
            | N_INTL_PLURAL_RULES
            | N_INTL_LIST_FORMAT
            | N_INTL_REL_TIME
            | N_INTL_DISPLAY_NAMES
            | N_INTL_SEGMENTER
            | N_INTL_LOCALE
            | N_INTL_DURATION_FORMAT
            | N_DISPOSABLE_STACK
            | N_ASYNC_DISPOSABLE_STACK
            | N_SHADOW_REALM
            | N_SUPPRESSED_ERROR
    )
}

/// Bound native: the `revoke` function from `Proxy.revocable` (carries the proxy).
const N_PROXY_REVOKE: u16 = 122;
const N_SYMBOL: u16 = 38;
pub(crate) const N_BIGINT: u16 = 39;
const N_PROXY: u16 = 106;
pub(crate) const N_PARSE_FLOAT: u16 = 31;
pub(crate) const N_IS_NAN: u16 = 32;
pub(crate) const N_IS_FINITE: u16 = 33;
// Error constructors (id − N_ERROR_BASE indexes ERROR_NAMES).
const N_ERROR_BASE: u16 = 40;
/// Abbreviated weekday names (index 0 = Sunday), for `Date` string methods.
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
/// Abbreviated month names (index 0 = January).
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const ERROR_NAMES: [&str; 12] = [
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "AggregateError",
    // The `WebAssembly.*` error subclasses (exposed under the WebAssembly
    // namespace, not as globals — see the registration below).
    "CompileError",
    "LinkError",
    "RuntimeError",
    // Standard global error subclasses (registered as globals below).
    "URIError",
    "EvalError",
    // `WebAssembly.SuspendError` (JS Promise Integration).
    "SuspendError",
];
/// Count of `Error` subclasses exposed as JS globals (`Error`…`AggregateError`);
/// the `WebAssembly.*` ones are namespaced, and `URIError`/`EvalError` are
/// registered separately as globals.
const N_GLOBAL_ERROR_COUNT: usize = 6;
const N_TYPE_ERROR: u16 = N_ERROR_BASE + 1;
const N_RANGE_ERROR: u16 = N_ERROR_BASE + 2;
const N_SYNTAX_ERROR: u16 = N_ERROR_BASE + 3;
const N_REFERENCE_ERROR: u16 = N_ERROR_BASE + 4;
const N_WASM_COMPILE_ERROR: u16 = N_ERROR_BASE + 6;
const N_WASM_LINK_ERROR: u16 = N_ERROR_BASE + 7;
const N_WASM_RUNTIME_ERROR: u16 = N_ERROR_BASE + 8;
const N_URI_ERROR: u16 = N_ERROR_BASE + 9;
const N_EVAL_ERROR: u16 = N_ERROR_BASE + 10;
const N_WASM_SUSPEND_ERROR: u16 = N_ERROR_BASE + 11;
/// A reserved, non-identifier key under which a `new fn()` instance records its
/// constructor function (a hidden, GC-traced slot) so `instanceof` can match it.
const CTOR_KEY: &str = "\u{0}ctor";
/// Hidden own-property brand stamped onto every genuine `Error` instance (the
/// engine's stand-in for the spec's `[[ErrorData]]` internal slot). Set at every
/// error-construction site (`make_error`, `super()` into an Error base, the
/// `AggregateError`/`SuppressedError` paths) and checked *only* by `Error.isError`.
/// Like `CTOR_KEY` it uses a `\u{0}` prefix so it is non-enumerable / invisible to
/// `Object.keys`, `getOwnPropertyNames`, `for-in`, and `JSON.stringify`.
pub(crate) const ERROR_DATA: &str = "\u{0}errordata";
/// The native error class an error was made by, as V8 keeps it past its
/// prototype (`util.inspect` names a null-prototype `URIError` cut at the
/// depth limit `[URIError: null prototype]`): the index in [`ERROR_NAMES`]
/// of the class whose intrinsic prototype the error left (noted by
/// [`Interp::note_error_class`]); absent while it has not (`Error`).
pub(crate) const ERROR_CLASS: &str = "\u{0}errclass";
/// Reserved hidden keys for an eager generator's result object: the buffer of
/// yielded values and the current `next()` cursor.
/// Sentinel description for a `Symbol()` created with no argument (so its
/// `.description` is `undefined`, distinct from `Symbol("")`).
// The call-depth, allocation-length, string-length, native-recursion,
// BigInt-size, and JSON-depth caps now live in [`crate::limits::Limits`] and are
// read live from `self.realm.limits`, so an embedder can tune them per realm.
pub(crate) const SYMBOL_NO_DESC: &str = "\u{0}nodesc";
/// Hidden key holding a `WeakRef`'s `[[WeakRefTarget]]`: a one-entry weak
/// box (`Realm::new_weak_box`), empty once the target died.
pub(crate) const WEAKREF_TARGET: &str = "\u{0}wrtarget";
/// Hidden slot tagging a `FinalizationRegistry` instance: its cleanup
/// callback.
const FINREG_TAG: &str = "\u{0}finreg";
const GEN_BUF: &str = "\u{0}gbuf";
const GEN_IDX: &str = "\u{0}gidx";
/// Hidden slot on a **lazy** String Iterator: the (flat) string it walks.
/// `GEN_IDX` holds the cursor as a WTF-8 byte offset; each `next()` decodes
/// one code point there, so opening the iterator copies nothing per
/// character.
const GEN_STR: &str = "\u{0}gstr";
/// A generator's `return` value, surfaced once after its yields are exhausted.
const GEN_RET: &str = "\u{0}gret";
/// Hidden slots on a **live** Set/Map iterator (a spec-faithful iterator that
/// re-reads the collection on each `next()`, so mutation mid-iteration is
/// visible). `GEN_COLL` = the collection handle (its presence marks the iterator
/// live) and `GEN_CSTATE` its cursor. `GEN_KIND` (0 keys / 1 values / 2 entries)
/// and `GEN_DONE` (exhausted) are shared with the other live iterators.
const GEN_COLL: &str = "\u{0}gcoll";
const GEN_KIND: &str = "\u{0}gkind";
const GEN_DONE: &str = "\u{0}gdone";
/// A live Set/Map iterator's cursor state: an internal array laid out as
/// [`Realm::collection_iter_advance`] describes (kind, cursor, epoch, last key,
/// status), so a step reads and writes one cell instead of five named slots.
const GEN_CSTATE: &str = "\u{0}gcstate";
/// Hidden slot on a **live** typed-array iterator: the typed-array handle. Its
/// `next()` re-reads the live length (`typed_len`) and each element by index, so
/// growing/shrinking the backing resizable buffer — or writing an element —
/// mid-iteration is observed (`GEN_IDX` holds the cursor, `GEN_KIND` the 0/1/2
/// keys/values/entries selector).
const GEN_TA: &str = "\u{0}gta";
/// Hidden slot on a **live** plain-array iterator (from an explicit
/// `arr.values()`/`.keys()`/`.entries()`): the array handle. Each `next()`
/// re-reads the array's current `length` and `Get`s the element at the cursor,
/// so elements pushed/assigned after the iterator was created are observed (per
/// spec `CreateArrayIterator`). `GEN_IDX` is the cursor, `GEN_KIND` the 0/1/2
/// keys/values/entries selector.
const GEN_ARR: &str = "\u{0}garr";
/// Hidden slots on a *lazy* RegExp String Iterator (from `RegExp.prototype
/// [@@matchAll]` / `String.prototype.matchAll`). Each `next()` calls
/// `RegExpExec(matcher, subject)` — honoring a user-overridden `exec` — instead
/// of iterating a snapshot, so a custom `exec` installed between `next()` calls
/// is observed (per spec `%RegExpStringIteratorPrototype%.next`). `RSI_MATCHER`
/// is the (species-constructed) matcher, `RSI_STR` the subject string, and
/// `RSI_FLAGS` a bitfield (`1`=global, `2`=fullUnicode); `GEN_DONE` marks it
/// exhausted.
const RSI_MATCHER: &str = "\u{0}rsim";
const RSI_STR: &str = "\u{0}rsis";
const RSI_FLAGS: &str = "\u{0}rsif";
/// Hidden slots of a dynamic-import continuation's bound state object: the
/// resolved module key, the `type` import attribute (absent when none), the
/// `import()` promise to settle, and whether the request is `import.defer`.
#[cfg(all(feature = "module", feature = "std"))]
const DYN_KEY: &str = "\u{0}dynkey";
#[cfg(all(feature = "module", feature = "std"))]
const DYN_TYPE: &str = "\u{0}dyntype";
#[cfg(all(feature = "module", feature = "std"))]
const DYN_PROMISE: &str = "\u{0}dynprom";
#[cfg(all(feature = "module", feature = "std"))]
const DYN_DEFER: &str = "\u{0}dyndefer";
/// Hidden slots of a `SafePerformPromiseAll` state object: the outstanding
/// element count and the aggregate promise to settle.
#[cfg(all(feature = "module", feature = "std"))]
const SAFE_ALL_REMAINING: &str = "\u{0}sparem";
#[cfg(all(feature = "module", feature = "std"))]
const SAFE_ALL_TARGET: &str = "\u{0}spatgt";
/// Reserved hidden slots for a lazy ES2025 iterator-helper object (the object
/// returned by `Iterator.prototype.{map,filter,take,drop,flatMap}` and
/// `Iterator.from`). The helper pulls from its underlying iterator one step at a
/// time, so it interleaves correctly with direct `.next()` calls and never
/// over-consumes (it works on infinite iterators).
/// The helper kind discriminant (see `HelperKind`).
pub(crate) const HELPER_KIND: &str = "\u{0}hkind";
/// The underlying iterator *object* (what `next`/`return` are invoked on).
pub(crate) const HELPER_SOURCE: &str = "\u{0}hsrc";
/// The cached `next` method of the underlying iterator (looked up once).
pub(crate) const HELPER_NEXT: &str = "\u{0}hnext";
/// The mapper/filter/flatMap callback (absent for take/drop/from).
pub(crate) const HELPER_FN: &str = "\u{0}hfn";
/// A numeric helper parameter: the remaining count for take/drop.
pub(crate) const HELPER_LIMIT: &str = "\u{0}hlimit";
/// The element counter passed to the callback (`fn(value, counter)`).
pub(crate) const HELPER_COUNTER: &str = "\u{0}hcounter";
/// Set once the helper is exhausted/closed; further `next` returns `{done:true}`.
pub(crate) const HELPER_DONE: &str = "\u{0}hdone";
/// Set while an iterator helper's `next` is executing; a reentrant `next` (a
/// callback that resumes the same helper) sees it and throws a TypeError
/// (GeneratorValidate: state is executing).
pub(crate) const HELPER_RUNNING: &str = "\u{0}hrun";
/// For flatMap: the current inner iterator being drained (absent when none).
pub(crate) const HELPER_INNER: &str = "\u{0}hinner";
const HELPER_INNER_NEXT: &str = "\u{0}hinnext";
/// Parallel array of the per-item `@@iterator` methods captured once at
/// `Iterator.concat` call time (`undefined` for a built-in iterable drained
/// directly), so iteration re-invokes the stored method rather than re-reading
/// `@@iterator` (a getter must fire exactly once).
const HELPER_METHODS: &str = "\u{0}hmethods";
/// Hidden slots on the `Iterator` constructor caching the three helper-result
/// prototypes (`%IteratorHelperPrototype%`, `%WrapForValidIteratorPrototype%`,
/// `%ConcatIteratorPrototype%`).
const ITER_HELPER_PROTO_SLOT: &str = "\u{0}ihproto";
const ITER_WRAP_PROTO_SLOT: &str = "\u{0}iwproto";
const ITER_CONCAT_PROTO_SLOT: &str = "\u{0}icproto";
const ITER_ZIP_PROTO_SLOT: &str = "\u{0}izproto";
/// Reserved hidden slots for a lazy `Iterator.zip`/`zipKeyed` result: the array
/// of open underlying iterators, their cached `next` methods, the live/done
/// flags, the mode (0=shortest,1=longest,2=strict), the padding array, the
/// (optional) result keys (zipKeyed), and the done flag.
const ZIP_ITERS: &str = "\u{0}zits";
const ZIP_NEXTS: &str = "\u{0}znexts";
const ZIP_MODE: &str = "\u{0}zmode";
const ZIP_PADDING: &str = "\u{0}zpad";
const ZIP_KEYS: &str = "\u{0}zkeys";
const ZIP_DONE: &str = "\u{0}zdone";
/// Per-iterator "already finished" flags (longest mode), as a parallel array.
const ZIP_FINISHED: &str = "\u{0}zfin";
/// Set once the zip result has yielded a value (generator moved to
/// "suspended-yield"); distinguishes a `return()` that closes as "executing"
/// (reentrant calls throw) from a "suspended-start" one (reentrant calls
/// return done).
const ZIP_STARTED: &str = "\u{0}zstart";
/// Reserved hidden keys for a bound function (`Function.prototype.bind`).
/// Hidden slot holding a primitive-wrapper object's boxed value, and its
/// constructor id (for `instanceof`).
const PRIM_WRAP: &str = "\u{0}prim";
const PRIM_WRAP_TYPE: &str = "\u{0}primtype";
/// Marks an ordinary object as an `arguments` exotic object, so
/// `Object.prototype.toString` reports `[object Arguments]`. (A mapped/sloppy
/// arguments object additionally carries `ARGS_CALLEE` parameter linkage.)
pub(crate) const ARGS_MARKER: &str = "\u{0}args";
/// Hidden slot on a realm's `%Array.prototype%` holding its intrinsic
/// `%Array.prototype.values%`, the `@@iterator` of every `arguments` object of
/// that realm (read from here, never from the live `Array` global binding or
/// the current, possibly replaced, `Array.prototype.values`).
const ARRAY_VALUES_INTRINSIC: &str = "\u{0}arrvalues";
/// Prefix of the hidden slots on a realm's global object that capture, once
/// its globals are installed, every global binding holding an object (the
/// intrinsic constructors and namespaces). The engine resolves its intrinsics
/// through these ([`Interp::intrinsic_global`]), never through the live global
/// bindings a script may rebind (`Map = …`, `TypeError = …`).
const INTRINSIC_GLOBAL_PREFIX: &str = "\u{0}intr:";
/// A global-scope binding (unnameable from source) holding the realm's global
/// object once its intrinsics are captured under [`INTRINSIC_GLOBAL_PREFIX`].
const INTRINSIC_GLOBAL_OWNER: &str = "\u{0}intr-owner";
/// `ArrayBuffer` byte store (an array of 0–255 numbers) and `DataView` linkage.
const ARRAY_BUFFER_BYTES: &str = "\u{0}abytes";
/// Marks an `ArrayBuffer` as detached (after `transfer()`): its `byteLength` reads 0 and its
/// views have been emptied.
pub(crate) const ARRAY_BUFFER_DETACHED: &str = "\u{0}abdetached";
/// An `ArrayBuffer`'s `maxByteLength` — present iff it was constructed resizable (via
/// `new ArrayBuffer(n, { maxByteLength })`), bounding `resize`.
const ARRAY_BUFFER_MAXLEN: &str = "\u{0}abmaxlen";
/// Marks an `ArrayBuffer` as immutable (produced by `transferToImmutable` /
/// `sliceToImmutable`): its bytes may not be modified, and it cannot be resized
/// or transferred. The `immutable` getter reports `true` (unless detached).
pub(crate) const ARRAY_BUFFER_IMMUTABLE: &str = "\u{0}abimmutable";
/// Marks a buffer as a `SharedArrayBuffer` (vs a plain `ArrayBuffer`): drives its
/// `[Symbol.toStringTag]`, the `growable`/`maxByteLength` accessors, and `grow`.
const SHARED_ARRAY_BUFFER_BRAND: &str = "\u{0}sab";
const DATA_VIEW_BUF: &str = "\u{0}dvbuf";
const DATA_VIEW_OFF: &str = "\u{0}dvoff";
/// An explicit `DataView` byteLength (the 3rd constructor arg); absent → the rest
/// of the buffer from the offset.
const DATA_VIEW_LEN: &str = "\u{0}dvlen";
/// Brands the `ArrayBuffer.prototype` / `DataView.prototype` / `%TypedArray%`-kind
/// prototype objects. The `byteLength`/`buffer`/`byteOffset`/`detached`/… accessors
/// are spec accessor *properties* defined on these prototypes: invoking the getter
/// with a receiver that lacks the matching internal slot throws a `TypeError`. A
/// branded prototype itself has no slot, so reading the accessor on it (or on any
/// non-branded receiver inheriting it) must throw rather than return `undefined`.
const ARRAY_BUFFER_PROTO_BRAND: &str = "\u{0}abproto";
const DATA_VIEW_PROTO_BRAND: &str = "\u{0}dvproto";
const TYPED_ARRAY_PROTO_BRAND: &str = "\u{0}taproto";
/// Marks the `RegExp.prototype` object so its accessor getters (`source`/`flags`/
/// flag getters) recognise it as the sentinel receiver — `source` → `"(?:)"`,
/// `flags` → `""`, and each flag getter → `undefined` — rather than throwing the
/// non-RegExp `TypeError`.
const REGEXP_PROTO_BRAND: &str = "\u{0}reproto";
pub(crate) const BOUND_TARGET: &str = "\u{0}bnd_t";
pub(crate) const BOUND_THIS: &str = "\u{0}bnd_this";
pub(crate) const BOUND_ARGS: &str = "\u{0}bnd_args";
/// Marks a function built by the dynamic `Function`/`GeneratorFunction`/… constructor.
/// Such a function's `.caller`/`.arguments` keep the conservative poisoned-accessor
/// throw (the engine cannot yet distinguish a dynamically-built *generator* from an
/// ordinary one, and a restricted dynamic generator must throw).
const DYN_FN_MARKER: &str = "\u{0}dynfn";
/// A safety cap on eagerly-collected `yield`s (an infinite generator would
/// otherwise hang); exceeding it throws instead.
const GEN_CAP: usize = 1_000_000;

// `Array.fromAsync` runs as a spec async closure: it suspends at every `Await`
// and resumes from the microtask queue, so its loop state cannot live on the
// Rust stack. It lives in an ordinary array instead — the GC traces the handles
// in it, and the two continuation functions (`BoundNative`s over that array,
// held by the promise's reaction) keep it alive. These name its slots.
/// The iterator object (`undefined` on the array-like path).
const FA_ITER: usize = 0;
/// `iteratorRecord.[[NextMethod]]`, read once and reused for every step.
const FA_NEXT: usize = 1;
/// `mapfn`, or `undefined` when there is no mapping.
const FA_MAP: usize = 2;
/// `thisArg` for `mapfn`.
const FA_THIS: usize = 3;
/// `A` — the result object being populated.
const FA_A: usize = 4;
/// `k` — the index of the element being produced.
const FA_K: usize = 5;
/// Whether the iterator is a genuine async iterator (vs a sync one wrapped as
/// async-from-sync), which decides what gets awaited and how a close behaves.
const FA_ASYNC: usize = 6;
/// The promise `fromAsync` returned, settled when the loop ends.
const FA_PROMISE: usize = 7;
/// Which `Await` the loop is suspended at — one of the `FA_STAGE_*` values.
const FA_STAGE: usize = 8;
/// The array-like source (`undefined` on the iterable path).
const FA_SRC: usize = 9;
/// `len` for the array-like path.
const FA_LEN: usize = 10;
/// The abrupt completion's value a close is awaiting `return()` before it
/// rejects with (stage [`FA_STAGE_CLOSE`]).
const FA_ERR: usize = 11;
/// The number of slots in the state array.
const FA_SLOTS: usize = 12;

/// Suspended awaiting the promise a genuine async iterator's `next()` returned.
const FA_STAGE_NEXT_RESULT: f64 = 0.0;
/// Suspended awaiting the iterator's `return()` while closing it under an
/// abrupt completion (rejects with [`FA_ERR`] when it settles).
const FA_STAGE_CLOSE: f64 = 1.0;
/// Suspended awaiting `mapfn`'s result on the iterable path.
const FA_STAGE_MAPPED: f64 = 2.0;
/// Suspended awaiting `Get(arrayLike, k)` on the array-like path.
const FA_STAGE_LIKE_VALUE: f64 = 3.0;
/// Suspended awaiting `mapfn`'s result on the array-like path.
const FA_STAGE_LIKE_MAPPED: f64 = 4.0;
// Bound natives (carry a target promise handle):
const N_RESOLVE: u16 = 100;
const N_REJECT: u16 = 101;
/// The fresh resolving functions a PromiseResolveThenableJob hands the
/// thenable's `then`: bound to a record holding the promise
/// ([`THENABLE_PROMISE`]) and their own `[[AlreadyResolved]]` flag
/// ([`THENABLE_DONE`]), separate from the promise's original pair.
const N_THENABLE_RESOLVE: u16 = 1251;
const N_THENABLE_REJECT: u16 = 1252;
/// Hidden slots of the [`N_THENABLE_RESOLVE`] record.
const THENABLE_PROMISE: &str = "\0tj_promise";
const THENABLE_DONE: &str = "\0tj_done";
pub(crate) const N_MATH_HYPOT: u16 = 102;
pub(crate) const N_MATH_CBRT: u16 = 103;
const N_MATH_LOG2: u16 = 104;
const N_MATH_LOG10: u16 = 105;
pub(crate) const N_MATH_EXP: u16 = 133;
pub(crate) const N_MATH_LOG: u16 = 134;
const N_MATH_RANDOM: u16 = 139;
// Trig / hyperbolic / extra Math functions (140..=157).
pub(crate) const N_MATH_SIN: u16 = 140;
pub(crate) const N_MATH_COS: u16 = 141;
pub(crate) const N_MATH_TAN: u16 = 142;
const N_MATH_ASIN: u16 = 143;
const N_MATH_ACOS: u16 = 144;
pub(crate) const N_MATH_ATAN: u16 = 145;
pub(crate) const N_MATH_ATAN2: u16 = 146;
const N_MATH_SINH: u16 = 147;
const N_MATH_COSH: u16 = 148;
const N_MATH_TANH: u16 = 149;
const N_MATH_ASINH: u16 = 150;
const N_MATH_ACOSH: u16 = 151;
const N_MATH_ATANH: u16 = 152;
const N_MATH_EXPM1: u16 = 153;
const N_MATH_LOG1P: u16 = 154;
const N_MATH_FROUND: u16 = 155;
pub(crate) const N_MATH_CLZ32: u16 = 156;
pub(crate) const N_MATH_IMUL: u16 = 157;
const N_MATH_F16ROUND: u16 = 248;
/// `Date.prototype[Symbol.toPrimitive]` (a named native, length 1).
pub(crate) const N_DATE_TO_PRIMITIVE: u16 = 243;
/// `Date.prototype.toJSON` — a generic method (length 1) callable on any object.
const N_DATE_TO_JSON: u16 = 244;
/// A first-class `String.prototype.<method>`: applies RequireObjectCoercible and
/// ToString to the call's `this` (so `String.prototype.slice.call(true)` coerces
/// to `"true"` and a `null`/`undefined` `this` throws), then dispatches. The two
/// identity methods `toString`/`valueOf` instead require a String value.
pub(crate) const N_STRING_PROTO_FN: u16 = 245;

/// A first-class `Number.prototype.<method>`: `thisNumberValue(this)` must yield
/// a Number (the `this` is a Number primitive or a Number wrapper object), else a
/// `TypeError` (so `Number.prototype.valueOf.call({})` rejects per spec).
pub(crate) const N_NUMBER_PROTO_FN: u16 = 249;

/// A first-class `Boolean.prototype.<method>`: `thisBooleanValue(this)` must
/// yield a Boolean (the `this` is a Boolean primitive or a Boolean wrapper
/// object), else a `TypeError`.
const N_BOOLEAN_PROTO_FN: u16 = 250;

/// `Error.prototype.toString` — its receiver must be an Object (else a
/// `TypeError`); reads the receiver's `name`/`message` (each ToString'd) and
/// renders `"name: message"` (or just one part when the other is empty).
const N_ERROR_PROTO_TOSTRING: u16 = 251;

/// A first-class `Set.prototype.<method>`: the receiver must have a `[[SetData]]`
/// internal slot (a non-weak Set), else a `TypeError` (so
/// `Set.prototype.add.call(new Map(), …)` rejects).
pub(crate) const N_SET_PROTO_FN: u16 = 253;

/// A first-class `Map.prototype.<method>`: the receiver must have a `[[MapData]]`
/// internal slot (a non-weak Map), else a `TypeError`.
pub(crate) const N_MAP_PROTO_FN: u16 = 254;

/// A first-class `WeakMap.prototype.<method>`: the receiver must be a WeakMap
/// (`[[WeakMapData]]`), else a `TypeError`.
pub(crate) const N_WEAKMAP_PROTO_FN: u16 = 255;

/// A first-class `WeakSet.prototype.<method>`: the receiver must be a WeakSet
/// (`[[WeakSetData]]`), else a `TypeError`.
pub(crate) const N_WEAKSET_PROTO_FN: u16 = 256;

// --- ES2025 explicit resource management + ShadowRealm (see `resource.rs`) ---
/// The `DisposableStack` constructor.
const N_DISPOSABLE_STACK: u16 = 540;
/// A brand-checked `DisposableStack.prototype.<method>` (bound to the method name).
const N_DISPOSABLE_STACK_PROTO: u16 = 541;
/// The `get DisposableStack.prototype.disposed` accessor.
const N_DISPOSABLE_STACK_DISPOSED: u16 = 542;
/// The `AsyncDisposableStack` constructor.
const N_ASYNC_DISPOSABLE_STACK: u16 = 543;
/// A brand-checked `AsyncDisposableStack.prototype.<method>`.
const N_ASYNC_DISPOSABLE_STACK_PROTO: u16 = 544;
/// The `get AsyncDisposableStack.prototype.disposed` accessor.
const N_ASYNC_DISPOSABLE_STACK_DISPOSED: u16 = 545;
/// The `ShadowRealm` constructor.
const N_SHADOW_REALM: u16 = 546;
/// A `ShadowRealm.prototype.<method>` (`evaluate`/`importValue`).
const N_SHADOW_REALM_PROTO: u16 = 547;
/// A wrapped callable returned across a `ShadowRealm` boundary.
const N_SHADOW_REALM_WRAPPED: u16 = 548;
/// The dispose callback recorded by `DisposableStack.prototype.adopt`
/// (`[value, onDispose]`; calls `onDispose(value)`).
const N_DSTACK_ADOPT_CALL: u16 = 549;
/// The `SuppressedError` constructor (ES2025) — thrown when multiple disposers
/// throw during `DisposableStack`/`AsyncDisposableStack` disposal.
const N_SUPPRESSED_ERROR: u16 = 550;
/// `GetDisposeMethod(V, async-dispose)`'s `@@dispose` fallback wrapper: `target`
/// is the resource's *synchronous* `[Symbol.dispose]` method. Calling it invokes
/// that method on the receiver and returns a promise **resolved with undefined**
/// (a throw becomes a rejection), so the sync method's own return value — which
/// may be a promise that never settles — is deliberately discarded rather than
/// awaited.
const N_DISPOSE_SYNC_WRAP: u16 = 551;

// --- Promise combinator helper natives (resolve/reject element closures). ---
// Each is a *bound* native whose target is a per-call state object carrying the
// shared accounting (remaining counter, values array, capability promise) plus
// this element's index, all as hidden properties. New ids begin at 640.
/// `Promise.all` Resolve Element: records its value at the captured index and,
/// when the last input fulfills, resolves the capability with the values array.
const N_PROMISE_ALL_ELEMENT: u16 = 640;
/// `Promise.allSettled` Resolve Element: records `{status:"fulfilled", value}`.
const N_PROMISE_ALLSETTLED_FULFILL: u16 = 641;
/// `Promise.allSettled` Reject Element: records `{status:"rejected", reason}`.
const N_PROMISE_ALLSETTLED_REJECT: u16 = 642;
/// `Promise.any` Reject Element: records its rejection reason and, when the last
/// input rejects, rejects the capability with an `AggregateError`.
const N_PROMISE_ANY_ELEMENT: u16 = 643;
/// `Promise.allKeyed` Resolve Element (await-dictionary proposal): records its
/// value at the captured *key* of the result object.
const N_PROMISE_ALLKEYED_ELEMENT: u16 = 672;
/// `Promise.allSettledKeyed` Fulfill / Reject Elements: record
/// `{status, value|reason}` at the captured key.
const N_PROMISE_ALLSETTLEDKEYED_FULFILL: u16 = 673;
const N_PROMISE_ALLSETTLEDKEYED_REJECT: u16 = 674;
/// `Promise.prototype.finally` Then Finally / Catch Finally functions: run the
/// captured `onFinally()`, then thread the original value/reason through
/// `C.resolve(result).then(valueThunk)`.
const N_PROMISE_THEN_FINALLY: u16 = 644;
const N_PROMISE_CATCH_FINALLY: u16 = 645;
/// `finally` value/throw thunk (`() => value` / `() => { throw reason }`).
const N_PROMISE_VALUE_THUNK: u16 = 646;
const N_PROMISE_THROW_THUNK: u16 = 647;
/// Hidden keys for the `finally` closures' bound state object.
const PFIN_ONFINALLY: &str = "\u{0}pf_onf";
const PFIN_CTOR: &str = "\u{0}pf_ctor";
const PFIN_VALUE: &str = "\u{0}pf_val";
/// `GetCapabilitiesExecutor` function passed to a user/subclass Promise
/// constructor by `NewPromiseCapability`: captures the `(resolve, reject)` pair
/// into the capability state object (its bound target).
const N_PROMISE_CAPABILITY_EXECUTOR: u16 = 649;
/// `JSON.rawJSON(text)` / `JSON.isRawJSON(value)` (the JSON source-text proposal).
const N_JSON_RAW: u16 = 650;
const N_JSON_IS_RAW: u16 = 651;
/// `Array.fromAsync(asyncItems, mapFn?, thisArg?)` — returns a promise of an
/// array, awaiting each value of an (a)sync iterable / array-like.
const N_ARRAY_FROM_ASYNC: u16 = 652;
/// `Array.fromAsync`'s fulfillment continuation, bound to its loop state.
const N_FROM_ASYNC_STEP: u16 = 1217;
/// `Array.fromAsync`'s rejection continuation, bound to its loop state.
const N_FROM_ASYNC_THROW: u16 = 1218;
/// `AsyncModuleExecutionFulfilled` / `AsyncModuleExecutionRejected`, bound to a
/// string holding the module's resolved key: the reactions
/// [`ExecuteAsyncModule`](module) hooks on a top-level-await module's evaluation
/// promise.
#[cfg(all(feature = "module", feature = "std"))]
const N_MODULE_FULFILLED: u16 = 1219;
#[cfg(all(feature = "module", feature = "std"))]
const N_MODULE_REJECTED: u16 = 1220;
/// `ContinueDynamicImport`'s onFulfilled / onRejected closures, bound to a state
/// object carrying the imported key, the `import()` promise, and whether this is
/// the `import.defer` phase.
#[cfg(all(feature = "module", feature = "std"))]
const N_DYNAMIC_IMPORT_FULFILLED: u16 = 1221;
#[cfg(all(feature = "module", feature = "std"))]
const N_DYNAMIC_IMPORT_REJECTED: u16 = 1222;
/// The job that runs a dynamic import's load/link/evaluate continuation once the
/// enclosing module-graph `Evaluate()` has returned (bound to the same state).
#[cfg(all(feature = "module", feature = "std"))]
const N_DYNAMIC_IMPORT_JOB: u16 = 1223;
/// `SafePerformPromiseAll`'s element reactions, bound to the shared count/target
/// state (used by import-defer to await hoisted asynchronous dependencies without
/// touching `Promise.prototype.then`).
#[cfg(all(feature = "module", feature = "std"))]
const N_SAFE_ALL_FULFILL: u16 = 1224;
#[cfg(all(feature = "module", feature = "std"))]
const N_SAFE_ALL_REJECT: u16 = 1225;
/// `RegExp.escape(S)` — escapes `S` so it matches literally in a pattern.
const N_REGEXP_ESCAPE: u16 = 653;
/// The ES2025 `uint8array-base64` proposal methods. Instance methods on
/// `Uint8Array.prototype` (`this` must be a `Uint8Array`) and statics on the
/// `Uint8Array` constructor; all six are pure byte↔string codecs (see
/// [`base64`]).
const N_UINT8_TO_BASE64: u16 = 654;
const N_UINT8_TO_HEX: u16 = 655;
const N_UINT8_SET_FROM_BASE64: u16 = 656;
const N_UINT8_SET_FROM_HEX: u16 = 657;
const N_UINT8_FROM_BASE64: u16 = 658;
const N_UINT8_FROM_HEX: u16 = 659;
/// `Error.isError(arg)` (ES2025) — `true` iff `arg` carries the [`ERROR_DATA`]
/// brand (i.e. is a genuine Error instance). A static on the `Error` constructor.
const N_ERROR_IS_ERROR: u16 = 660;
/// `Math.sumPrecise(items)` (ES2025) — the correctly-rounded exact sum of a
/// sequence of Numbers. Iterates `items` one value at a time (closing the
/// iterator on a non-Number element), runs the spec's Infinity/NaN/-0 state
/// machine, and accumulates finite values with a Shewchuk-style exact
/// (error-free) partials list rounded once at the end. `.length` is 1.
const N_MATH_SUM_PRECISE: u16 = 661;
/// `WeakRef.prototype.deref()` — brand-checks `this` (a `[[WeakRefTarget]]`
/// slot, a weak box) and returns the target while it lives, else undefined.
/// `.length` is 0.
pub(crate) const N_WEAKREF_DEREF: u16 = 662;
/// `FinalizationRegistry.prototype.register(target, heldValue [, token])` —
/// brand-checks `this` (a `[[Cells]]` slot), validates CanBeHeldWeakly(target)
/// and `target !== heldValue`, appends a cell, returns undefined. `.length` 2.
const N_FINREG_REGISTER: u16 = 663;
/// `FinalizationRegistry.prototype.unregister(token)` — brand-checks `this`,
/// validates CanBeHeldWeakly(token), removes every cell whose unregister token
/// SameValue-matches, returns whether any were removed. `.length` is 1.
const N_FINREG_UNREGISTER: u16 = 664;
/// `Symbol.prototype.toString()` — `thisSymbolValue(this)` then `SymbolDescriptiveString`.
const N_SYMBOL_PROTO_TOSTRING: u16 = 665;
/// `Symbol.prototype.valueOf()` — returns `thisSymbolValue(this)`.
const N_SYMBOL_PROTO_VALUEOF: u16 = 666;
/// `get Symbol.prototype.description` — returns `thisSymbolValue(this).[[Description]]`.
const N_SYMBOL_PROTO_DESC_GET: u16 = 667;
/// `Symbol.prototype[Symbol.toPrimitive](hint)` — returns `thisSymbolValue(this)`.
const N_SYMBOL_PROTO_TOPRIMITIVE: u16 = 668;
/// `get Error.prototype.stack` (the error-stack-accessor proposal). A non-object
/// `this` throws a TypeError; an object lacking the `[[ErrorData]]` brand (see
/// `ERROR_DATA`) returns `undefined`; a genuine Error instance returns an
/// implementation string. Defined on `Error.prototype` as an accessor property.
const N_ERROR_PROTO_STACK_GET: u16 = 669;
/// `set Error.prototype.stack` (the error-stack-accessor proposal). Implements
/// `SetterThatIgnoresPrototypeProperties(this, %Error.prototype%, "stack", v)`:
/// a non-object `this` or a non-String `v` throws a TypeError; `this ===
/// %Error.prototype%` throws; otherwise an own data property "stack" is created
/// (or `[[Set]]` runs if one already exists).
const N_ERROR_PROTO_STACK_SET: u16 = 670;
/// `String.prototype[Symbol.iterator]()` — a real own function property (name
/// `"[Symbol.iterator]"`, length 0). RequireObjectCoercible + ToString the
/// receiver (so a poisoned `toString` propagates), then return a
/// `%StringIteratorPrototype%` iterator over the string's code points.
pub(crate) const N_STRING_PROTO_ITER: u16 = 962;
/// Hidden `Map` property holding a `FinalizationRegistry`'s `[[Cells]]`: each
/// cell maps a weak box holding its target (`Realm::new_weak_box`) to
/// `[heldValue, unregisterToken box]`, so the target and the token are held
/// weakly, the held value strongly (see `realm::weak_coll`); an absent
/// (~empty~) token is stored as `undefined` (safe: `undefined` can never be a
/// real token — `CanBeHeldWeakly(undefined)` is false, so `unregister` never
/// matches against it).
pub(crate) const FINREG_CELLS: &str = "\u{0}finregcells";
/// Hidden brand + payload on a RawJSON object (the validated source text).
const RAW_JSON_BRAND: &str = "\u{0}rawjson";
/// Hidden-property keys for a capability state object built around a foreign `C`.
const PCAP_RESOLVE: &str = "\u{0}pcap_res";
const PCAP_REJECT: &str = "\u{0}pcap_rej";

// The slots of a combinator element's state (an internal array, the
// element functions' bound target): the shared remaining-count cell, the
// values/result container, the capability, the element's index or key, and
// whether one of its functions has run.
const PCOMB_REMAINING: usize = 0;
const PCOMB_VALUES: usize = 1;
const PCOMB_CAP: usize = 2;
const PCOMB_RESOLVE: usize = 3;
const PCOMB_REJECT: usize = 4;
const PCOMB_INDEX: usize = 5;
const PCOMB_CALLED: usize = 6;

mod agent;
#[cfg(feature = "std")]
mod agent_pool;
mod array_search;
mod array_sparse;
use array_search::ArraySearch;
mod base64;
mod call;
pub(crate) use call::sort_binary_insertion;
mod convert;
mod decorate;
mod expr;
mod gc;
#[cfg(test)]
mod gc_reentry_tests;
#[cfg(test)]
mod gc_tests;
#[cfg(test)]
mod gc_weak_tests;
mod generator;
mod host_bytes;
#[cfg(test)]
mod realm_template_tests;
pub use host_bytes::BufferKind;
mod host_roots;
mod host_scope;
#[cfg(feature = "host")]
mod inspect_probe;
#[cfg(feature = "host")]
pub(crate) use agent::AgentCanceller;
pub use host_scope::{HostScope, Local};
pub use script_decls::ScriptDecls;
pub use structured_clone::Serialized;
mod intl_aliases;
mod intl_fmt;
mod iter_plain;
mod iterator;
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use iterator::coll_iter_step_lean;
pub(crate) use iterator::{realm_builtin_entry_step, realm_builtin_iter_step, rsi_state};
mod dataview_fast;
mod error_stack;
mod json;
mod json_msg;
mod json_parse;
mod method_dispatch;
pub(crate) use dataview_fast::{DvAccess, dataview_fast, dv_access_any};
#[cfg(all(feature = "jit", jit_native))]
pub(crate) use dataview_fast::{dv_access_for, dv_view_facts};
#[cfg(all(feature = "module", feature = "std"))]
pub mod module;
mod native_dispatch;
pub(crate) mod native_entry;
mod object;
pub(crate) mod promise;
#[cfg(feature = "std")]
pub mod realm_boot;
pub mod realm_template;
mod regexp;
#[cfg(feature = "regex")]
pub(crate) use regexp::regexp_syntax_message;
mod resource;
pub mod script_decls;
mod snapshot_host;
pub(crate) mod str_rope;
mod structured_clone;
mod temporal;
mod temporal_astro;
mod temporal_calendar;
mod temporal_duration;
mod temporal_instant;
mod temporal_plaindate;
mod temporal_plaindatetime;
mod temporal_plainmonthday;
mod temporal_plaintime;
mod temporal_plainyearmonth;
mod temporal_zoneddatetime;
mod typed_array;
#[cfg(all(feature = "module", feature = "std"))]
mod unit_cache;
mod vm_context;
mod vm_env;
mod wasm;

/// A second global environment created by `$262.createRealm` — a genuinely
/// distinct realm sharing the host heap. Holds the realm's global scope (its own
/// `Array`/`Object`/… bindings), its global object, and its intrinsic prototype
/// pointers, so `.evalScript` can swap the interpreter into this environment.
struct CreatedRealm {
    /// The realm's populated global scope (a fresh `Scope::root()` filled by a
    /// dedicated `install_globals`).
    global_scope: Scope,
    /// The realm's `globalThis` object (its `.global`).
    global_this: NanBox,
    /// The realm's intrinsic prototype pointers, swapped in during `evalScript`.
    intrinsics: RealmIntrinsics,
    /// This realm's own `%RegExp.prototype%` sentinel object. Consulted by the
    /// realm-aware `SameValue(R, %RegExpPrototype%)` special-case in the
    /// `get RegExp.prototype.source`/flag getters (see [`Interp::current_regexp_proto`]).
    regexp_proto: Option<Handle>,
    /// The realm's `Intl` service `.prototype` intrinsics (`%Intl.X.prototype%`),
    /// keyed by ctor id. Swapped into `Realm::intl_protos` while executing in this
    /// realm (they are a distinct set of objects from every other realm's), and
    /// consulted by `GetPrototypeFromConstructor` when a cross-realm `newTarget`
    /// belonging to this realm has a non-object `.prototype`.
    intl_protos: alloc::collections::BTreeMap<u16, Handle>,
    /// A `node:vm` context: the realm's global object is a host-supplied
    /// ("contextified") object, whose global `var`/function properties stay
    /// configurable as Node's do (see `vm_context`).
    contextified: bool,
    /// `false` when the realm refuses code generation from strings (`eval`,
    /// `Function(…)`): `vm.createContext`'s `codeGeneration: { strings: false }`.
    strings_allowed: bool,
    /// The realm's global `this` value when it is not its global object: a
    /// `node:vm` context's proxy in front of the contextified object.
    this_value: Option<NanBox>,
    /// A `node:vm` context made with `microtaskMode: 'afterEvaluate'`: the
    /// promise jobs a script run in it queues run right after it.
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    own_jobs: bool,
    /// The object that names this realm to JS by its index: the
    /// `$262.createRealm()` realm object or the `ShadowRealm` instance. While
    /// it lives, the realm does (see `gc`).
    owner: Option<Handle>,
    /// Never freed: a `$262.agent` worker's realm, or one a module graph was
    /// loaded into (whose records name it by index).
    pinned: bool,
    /// Freed by a collection (nothing could reach it any more): its slot
    /// holds no values and waits in `Interp::free_realms` for reuse.
    freed: bool,
    /// The realm's `Temporal` prototypes, by `TemporalKind` (the main
    /// realm's are `Interp::temporal_protos`).
    temporal_protos: Vec<Option<Handle>>,
    /// The realm's `%RegExp%` (the main realm's is `Interp::regexp_ctor`).
    regexp_ctor: Option<Handle>,
    /// The realm's [`promise::PromiseIntrinsics`] (the main realm's are
    /// `Interp::promise_intrinsics`).
    promise_intrinsics: Option<promise::PromiseIntrinsics>,
}

impl CreatedRealm {
    /// A realm built by `install_globals` into `global_scope`.
    fn new(
        global_scope: Scope,
        global_this: NanBox,
        intrinsics: RealmIntrinsics,
        regexp_proto: Option<Handle>,
        intl_protos: alloc::collections::BTreeMap<u16, Handle>,
    ) -> Self {
        CreatedRealm {
            global_scope,
            global_this,
            intrinsics,
            regexp_proto,
            intl_protos,
            contextified: false,
            strings_allowed: true,
            this_value: None,
            own_jobs: false,
            owner: None,
            pinned: false,
            freed: false,
            temporal_protos: Vec::new(),
            regexp_ctor: None,
            promise_intrinsics: None,
        }
    }

    /// The empty slot of a freed realm.
    fn freed() -> Self {
        CreatedRealm {
            freed: true,
            ..Self::new(
                Scope::root(),
                NanBox::undefined(),
                RealmIntrinsics::default(),
                None,
                alloc::collections::BTreeMap::new(),
            )
        }
    }
}

impl Interp {
    /// A fresh interpreter with a single (global) scope and a starter stdlib,
    /// using default [`Limits`](crate::limits::Limits).
    #[must_use]
    pub fn new() -> Self {
        Self::new_with_limits(crate::limits::Limits::default())
    }

    /// A fresh interpreter with the given resource [`Limits`](crate::limits::Limits).
    #[must_use]
    pub fn new_with_limits(limits: crate::limits::Limits) -> Self {
        // A runtime booted from this thread's realm template (a copy of an
        // initialized interpreter, see `realm_boot`) when the policy says so;
        // otherwise, and as the fallback, the intrinsics are built afresh.
        #[cfg(feature = "std")]
        if let Some(interp) = realm_boot::boot(limits) {
            return interp;
        }
        Self::new_fresh(limits)
    }

    /// A fresh interpreter whose intrinsics are all built now (`install_globals`):
    /// what [`new_with_limits`](Self::new_with_limits) does without a realm
    /// template.
    pub(crate) fn new_fresh(limits: crate::limits::Limits) -> Self {
        let mut interp = Self::bare(limits);
        // The constructor's `current` IS the root scope; capture it as the global
        // scope before `install_globals` populates it, so indirect eval can run
        // against it later.
        interp.global_scope = interp.current.clone();
        interp.var_scope = interp.current.clone();
        interp.install_globals();
        // Anchor the main realm's globals so a cross-realm swap can restore them
        // when execution returns to a main-realm function (`cur_realm` = `None`).
        interp.main_global_this = interp.global_this;
        interp.main_global_scope = interp.global_scope.clone();
        interp.main_intrinsics = interp.realm.intrinsics_snapshot();
        interp.main_regexp_proto = interp.regexp_proto;
        interp
    }

    /// An interpreter with every field in its initial state and no intrinsics
    /// yet (the starting point of `new_fresh` and of a realm-template fork).
    fn bare(limits: crate::limits::Limits) -> Self {
        Self {
            json_lone_base: 0,
            realm: alloc::boxed::Box::new(Realm::with_limits(limits)),
            realm_spares: Vec::new(),
            subject_units_cache: [None, None],
            lean_units: Vec::new(),
            lean_spans: Vec::new(),
            regexp_exec_lookup: Default::default(),
            regexp_flags_proof: None,
            #[cfg(feature = "regex")]
            regexp_proto_proof: None,
            #[cfg(feature = "regex")]
            regexp_split_memo: None,
            regexp_symbol_lookup: Default::default(),
            str_iter_site: Default::default(),
            iter_symbol_key: None,
            regexp_symbol_keys: [None, None, None, None, None],
            #[cfg(feature = "regex")]
            match_array_shape: Default::default(),
            #[cfg(feature = "regex")]
            match_array_shape_d: Default::default(),
            #[cfg(feature = "regex")]
            indices_array_shape: Default::default(),
            current: Scope::root(),
            var_scope: Scope::root(),
            eval_var_scope: None,
            script_eval_globals: false,
            annexb_block_fns: Vec::new(),
            builtin_iter_protos: alloc::collections::BTreeMap::new(),
            #[cfg(feature = "intl")]
            default_collator: None,
            #[cfg(feature = "intl")]
            collator_memo: alloc::vec::Vec::new(),
            temporal_protos: Vec::new(),
            new_target_in_scope: false,
            super_call_in_scope: false,
            eval_depth: 0,
            rng_state: math_random_seed(),
            this_val: NanBox::undefined(),
            new_target: NanBox::undefined(),
            reflect_new_target: None,
            array_proto_generic: false,
            regexp_pattern_is_regexp: None,
            join_stack: Vec::new(),
            json_shape_memo: Vec::new(),
            json_proofs: [(0, 0); 4],
            json_out_hint: 64,
            json_parse_memo: None,
            array_like_present: None,
            wasm: alloc::boxed::Box::new(wasm::WasmState::new(limits.wasm)),
            symbol_registry: alloc::collections::BTreeMap::new(),
            symbol_registry_keys: alloc::collections::BTreeMap::new(),
            well_known_symbols: alloc::collections::BTreeMap::new(),
            has_instance_key: None,
            tagged_template_cache: alloc::collections::BTreeMap::new(),
            string_symbol_checked: false,
            date_method_resolved: false,
            eval_site_epoch: 0,
            eval_site_counter: 0,
            regexp_proto: None,
            main_regexp_proto: None,
            regexp_ctor: None,
            module_source_intrinsic: None,
            #[cfg(feature = "intl")]
            intl_intern: alloc::collections::BTreeMap::new(),
            current_home_object: None,
            in_field_initializer: false,
            eval_param_names: None,
            microtasks: alloc::collections::VecDeque::new(),
            async_context: NanBox::undefined(),
            async_saved: Vec::new(),
            promise_hook: None,
            in_promise_hook: false,
            rejection_tracker: None,
            async_batch: false,
            async_batch_gc: false,
            job_gc: false,
            call_serial: 0,
            run_gc: (0, 0),
            loop_keep: Vec::new(),
            promise_ctor_ic: crate::ic::PropertyCache::default(),
            promise_then_ic: crate::ic::PropertyCache::default(),
            promise_intrinsics: None,
            macrotasks: TimerQueue::default(),
            timer_next_id: 1,
            timer_seq: 0,
            virtual_now: 0.0,
            strict: false,
            global_this: NanBox::undefined(),
            output: String::new(),
            global_scope: Scope::root(),
            created_realms: Vec::new(),
            realm_template: None,
            realm_template_refused: false,
            fn_realm: alloc::collections::BTreeMap::new(),
            env_realm: alloc::collections::BTreeMap::new(),
            free_realms: Vec::new(),
            realm_guards: Vec::new(),
            held_envs: Vec::new(),
            cur_realm: None,
            main_global_this: NanBox::undefined(),
            main_global_scope: Scope::root(),
            main_intrinsics: crate::realm::RealmIntrinsics::default(),
            eval_programs: alloc::collections::BTreeMap::new(),
            #[cfg(all(feature = "module", feature = "std"))]
            modules: module::ModuleRegistry::new(),
            #[cfg(all(feature = "module", feature = "std"))]
            module_imports: alloc::rc::Rc::new(alloc::collections::BTreeMap::new()),
            #[cfg(all(feature = "module", feature = "std"))]
            import_meta: None,
            script_origin: None,
            in_prepare_stack: false,
            own_stack: false,
            stack_pair: None,
            #[cfg(all(feature = "module", feature = "std"))]
            module_syntax_note: None,
            error_ctor_cache: alloc::vec::Vec::new(),
            source_maps: None,
            error_ctor_skip: None,
            #[cfg(all(feature = "module", feature = "std"))]
            script_import_base: None,
            #[cfg(all(feature = "module", feature = "std"))]
            dyn_import_referrer: None,
            #[cfg(all(feature = "module", feature = "std"))]
            module_namespaces: alloc::collections::BTreeMap::new(),
            #[cfg(all(feature = "module", feature = "std"))]
            deferred_namespaces: alloc::collections::BTreeMap::new(),
            #[cfg(all(feature = "module", feature = "std"))]
            active_module_key: None,
            host_fns: Vec::new(),
            agent: AgentState::default(),
            clone_hooks: structured_clone::CloneHooks::default(),
            arg_maps: alloc::collections::BTreeMap::new(),
            vm_table: None,
            vm_ext_table: None,
            vm_realm_guards: Vec::new(),
            glob_epoch_keys: Vec::new(),
            vm_eval_cache: alloc::collections::BTreeMap::new(),
            hoist_skip_fns: false,
            vm_eval_home: None,
            vm_eval_privates: Vec::new(),
            vm_eval_derived: None,
        }
    }

    /// The accumulated `console.log` output.
    #[must_use]
    pub fn output(&self) -> &str {
        &self.output
    }

    /// Renders a result value as a display string (for surfacing a completion
    /// value to a caller / REPL).
    #[must_use]
    pub fn display(&self, value: NanBox) -> String {
        self.realm.to_display_string(value)
    }

    /// Installs the built-in function `name` and `length` own data properties on
    /// `f` with the spec attributes `{ writable: false, enumerable: false,
    /// configurable: true }`. Storing them physically (rather than synthesizing on
    /// read) makes `f.hasOwnProperty("name")`, `delete f.length`, and
    /// `defineProperty` redefinitions behave per spec — exactly what Test262's
    /// `verifyProperty` exercises.
    pub(crate) fn install_fn_name_length(&mut self, f: Handle, name: &str, length: u32) {
        let name_v = self.new_str(name);
        self.install_fn_name_length_value(f, name_v, length);
    }

    /// [`Self::install_fn_name_length`] with the `name` value already made.
    pub(crate) fn install_fn_name_length_value(&mut self, f: Handle, name_v: NanBox, length: u32) {
        let length_v = NanBox::number(f64::from(length));
        // A function that owns no property yet (every built-in as it is
        // made) gets both in one step.
        if self.realm.init_builtin_fn_props(f, length_v, name_v) {
            return;
        }
        // Spec own-key order for a function is `length` before `name`. Clear any
        // prior readonly flag first so a re-install (e.g. a NamedEvaluation name
        // overwriting the "" placeholder set at creation) actually takes effect —
        // `set_property` is a no-op on a readonly property.
        self.realm.clear_readonly_property(f, "length");
        self.realm.set_property(f, "length", length_v);
        self.realm.mark_hidden(f, "length");
        self.realm.set_readonly_property(f, "length");
        self.realm.clear_readonly_property(f, "name");
        self.realm.set_property(f, "name", name_v);
        self.realm.mark_hidden(f, "name");
        self.realm.set_readonly_property(f, "name");
    }

    /// Installs the own `prototype` data property on the constructable function
    /// `f` with value `proto`. Per spec it is `{ enumerable: false, configurable:
    /// false }`; `writable` is `true` for ordinary/generator functions and
    /// `false` for classes. Own-key order is `length`, `name`, `prototype`, so
    /// this must run *after* [`Self::install_fn_name_length`].
    pub(crate) fn install_fn_prototype(&mut self, f: Handle, proto: Handle, writable: bool) {
        self.realm
            .set_property(f, "prototype", NanBox::handle(proto.to_raw()));
        self.realm.mark_hidden(f, "prototype");
        self.realm.set_non_configurable_property(f, "prototype");
        if !writable {
            self.realm.set_readonly_property(f, "prototype");
        }
    }

    /// Installs `%Function.prototype%`'s `arguments` and `caller`: poisoned
    /// accessors whose getter and setter are the realm's `%ThrowTypeError%`,
    /// which this creates.
    fn install_poisoned_caller_arguments(&mut self, func_proto: Handle) {
        // `Function.prototype.caller` / `.arguments` are poisoned accessors
        // (`%ThrowTypeError%` for both get and set), enumerable: false,
        // configurable: true. Strict and bound functions inherit them, so
        // `boundFn.caller` / `strictFn.arguments` throw a TypeError without a
        // (forbidden) own property.
        let thrower_h = self.realm.new_native(N_THROW_TYPE_ERROR);
        // %ThrowTypeError% is a frozen function: own `name` "" / `length` 0
        // that are uniquely NON-configurable (as well as non-writable/
        // non-enumerable).
        self.install_fn_name_length(thrower_h, "", 0);
        self.realm.set_non_configurable_property(thrower_h, "name");
        self.realm
            .set_non_configurable_property(thrower_h, "length");
        // …and it is created with [[Extensible]] false (ECMA-262 10.2.4
        // step 6: "Perform ! SetIntegrityLevel(F, frozen)"), so
        // `Object.isExtensible` is false and `Object.isFrozen` is true.
        self.realm.freeze_object(thrower_h);
        // Record it as the realm's single canonical `%ThrowTypeError%` so a
        // strict `arguments` object's `callee` accessor is the *same* function
        // object (ECMA-262: there is exactly one `%ThrowTypeError%` per realm).
        self.realm.set_throw_type_error_intrinsic(thrower_h);
        let thrower = NanBox::handle(thrower_h.to_raw());
        for key in ["arguments", "caller"] {
            self.realm
                .define_accessor(func_proto, key, thrower, thrower);
            self.realm.mark_hidden(func_proto, key);
        }
    }

    /// Reserves the own `prototype` key of the built-in constructor `ctor`
    /// right after its `length` and `name`, for a constructor whose static
    /// methods are installed before its prototype object exists: own keys keep
    /// creation order, and every engine lists a constructor's `prototype`
    /// third (`Reflect.ownKeys(Array)` is `length, name, prototype, isArray,
    /// …`). The prototype's installation later fills the slot in place.
    fn reserve_ctor_prototype(&mut self, ctor: Handle) {
        self.realm
            .set_hidden_property(ctor, "prototype", NanBox::undefined());
    }

    /// Creates a native function carrying its own `name`/`length` data properties,
    /// per the spec's named built-ins (`Math.max.name === "max"`,
    /// `Math.max.length === 2`), each with attributes `{ writable: false,
    /// enumerable: false, configurable: true }`.
    fn new_named_native(&mut self, name: &str, id: u16) -> Handle {
        let f = self.realm.new_native(id);
        self.install_fn_name_length(f, name, builtin_native_arity(id));
        f
    }

    /// Builds `<ctor>.prototype` as a real object whose `methods` are first-class
    /// values — each a bound native re-dispatching that method on the call's `this`
    /// — so `Ctor.prototype.method.call(thisArg, …)` works. Methods are
    /// non-enumerable; `proto.constructor` links back to the constructor.
    fn setup_first_class_prototype(&mut self, ctor_name: &str, methods: &[&str]) {
        self.setup_first_class_prototype_id(ctor_name, methods, N_ARRAY_PROTO_FN);
    }

    /// Installs `obj[Symbol.toStringTag] = tag` as a data property with the
    /// built-in attributes `{ writable: false, enumerable: false,
    /// configurable: true }` — used for `Set.prototype`, `Map.prototype`,
    /// `Promise.prototype`, the `Reflect`/`JSON`/`Math` namespaces, etc. (so
    /// `Object.prototype.toString.call(new Set())` is `"[object Set]"` and
    /// `Ctor.prototype[Symbol.toStringTag]` is introspectable).
    /// `Symbol.for(key)` for a host installer: the registered symbol for the
    /// ASCII `key`, registering it on first use (what the script-visible
    /// `Symbol.for` does, minus the `ToString` of its argument).
    #[cfg(feature = "std")]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn symbol_for(&mut self, key: &str) -> NanBox {
        let key = crate::realm::user_key_wtf8_owned(key.as_bytes().to_vec());
        if let Some(s) = self.symbol_registry.get(&key) {
            return *s;
        }
        let sym = NanBox::handle(self.realm.new_symbol(&key).to_raw());
        self.symbol_registry_keys.insert(sym.to_bits(), key.clone());
        self.symbol_registry.insert(key, sym);
        sym
    }

    /// `Object.defineProperty(obj, sym, { value, configurable: true })` for a
    /// fresh symbol-keyed property of an ordinary object `obj` a host
    /// installer owns: non-writable, non-enumerable, configurable.
    #[cfg(feature = "std")]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn define_symbol_constant(&mut self, obj: Handle, sym: NanBox, value: NanBox) {
        let key = self.member_key(sym);
        self.realm.set_property(obj, &key, value);
        self.realm.mark_hidden(obj, &key);
        self.realm.set_readonly_property(obj, &key);
    }

    fn install_to_string_tag(&mut self, obj: Handle, tag: &str) {
        let sym = self.well_known_symbol("toStringTag");
        let key = self.member_key(sym);
        let val = self.new_str(tag);
        self.realm.set_property(obj, &key, val);
        self.realm.mark_hidden(obj, &key);
        self.realm.set_readonly_property(obj, &key);
    }

    /// Installs `Ctor.prototype[Symbol.toStringTag] = tag` for a named global
    /// constructor (no-op if the constructor / its prototype is absent).
    /// Installs `get <Ctor>.prototype.size` (a brand-checking accessor — the
    /// `size` getter native validates `[[MapData]]`/`[[SetData]]`) and the
    /// `get <Ctor>[Symbol.species]` static accessor (returns the receiver
    /// constructor). Matches ECMA-262: `size` is non-enumerable + configurable
    /// with no setter; `[Symbol.species]` likewise on the constructor.
    fn install_collection_accessors(&mut self, ctor_name: &str, size_native: u16) {
        let Some(ctor) = self
            .current
            .get(ctor_name)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        let Some(proto) = self
            .realm
            .get_property(ctor, "prototype")
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        // `get <Ctor>.prototype.size`.
        let size_get = self.new_named_native("get size", size_native);
        self.install_fn_name_length(size_get, "get size", 0);
        self.realm.define_accessor(
            proto,
            "size",
            NanBox::handle(size_get.to_raw()),
            NanBox::undefined(),
        );
        self.realm.mark_hidden(proto, "size");
        // `get <Ctor>[Symbol.species]` returns `this` (shared species getter).
        let species_sym = self.well_known_symbol("species");
        let species_key = self.member_key(species_sym);
        let species_get = self.new_named_native("get [Symbol.species]", N_TYPED_ARRAY_SPECIES);
        self.install_fn_name_length(species_get, "get [Symbol.species]", 0);
        self.realm.define_accessor(
            ctor,
            &species_key,
            NanBox::handle(species_get.to_raw()),
            NanBox::undefined(),
        );
        self.realm.mark_hidden(ctor, &species_key);
    }

    /// Installs `get <Ctor>[Symbol.species]` (returning `this`, no setter,
    /// non-enumerable + configurable) on a constructor that has no `size`
    /// accessor (e.g. `Array`).
    fn install_ctor_species(&mut self, ctor_name: &str) {
        let Some(ctor) = self
            .current
            .get(ctor_name)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        let species_sym = self.well_known_symbol("species");
        let species_key = self.member_key(species_sym);
        let species_get = self.new_named_native("get [Symbol.species]", N_TYPED_ARRAY_SPECIES);
        self.install_fn_name_length(species_get, "get [Symbol.species]", 0);
        self.realm.define_accessor(
            ctor,
            &species_key,
            NanBox::handle(species_get.to_raw()),
            NanBox::undefined(),
        );
        self.realm.mark_hidden(ctor, &species_key);
        // Recorded for the VM's array higher-order built-ins (`array_hof`).
        if ctor_name == "Array" && self.realm.vm_array_iter().species_key.is_none() {
            self.realm.vm_array_iter_mut().species_key = Some(species_key.into());
            let spreadable = self.well_known_symbol("isConcatSpreadable");
            let spreadable_key = self.member_key(spreadable);
            self.realm.vm_array_iter_mut().concat_spreadable_key = Some(spreadable_key.into());
        }
    }

    fn install_proto_to_string_tag(&mut self, ctor_name: &str, tag: &str) {
        if let Some(proto) = self
            .current
            .get(ctor_name)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.install_to_string_tag(proto, tag);
        }
    }

    /// The realm's `Object.prototype` handle (the root of the ordinary prototype
    /// chain), resolved from the `Object` global's `prototype` property. Returns
    /// `None` only before `Object.prototype` has been installed.
    fn object_prototype(&self) -> Option<Handle> {
        self.current
            .get("Object")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
    }

    /// As [`Self::setup_first_class_prototype`] but binds each method to the given
    /// native id (so a prototype with a `this`-validating dispatch arm — e.g.
    /// `N_BIGINT_PROTO_FN` — can route `.call`/`.apply` through it).
    fn setup_first_class_prototype_id(
        &mut self,
        ctor_name: &str,
        methods: &[&str],
        native_id: u16,
    ) {
        let Some(ns) = self
            .current
            .get(ctor_name)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        // The prototype object inherits `Object.prototype` (so inherited methods
        // like `hasOwnProperty`/`isPrototypeOf`/`propertyIsEnumerable` and a
        // `toString`/`valueOf` fallback resolve through the chain — e.g.
        // `Number.prototype.hasOwnProperty("constructor")`).
        let obj_proto = self.object_prototype();
        // `Array.prototype` is itself an Array exotic object (23.1.3): its
        // `[[Class]]` is Array, so `Array.isArray(Array.prototype)` is true, and it
        // has the array `length`, so `Array.prototype[2] = 42` widens it to 3. It
        // still inherits `Object.prototype` and carries its methods as ordinary
        // (auxiliary) named properties.
        let proto = if ctor_name == "Array" {
            let h = self.realm.new_array(Vec::new());
            self.realm.set_object_proto(h, obj_proto);
            h
        } else {
            self.realm.new_object_with_proto(obj_proto)
        };
        // `%Function.prototype%` is itself a function with own `length` 0 and
        // `name` "" (`{ w:false, e:false, c:true }`), which lead its own keys.
        if ctor_name == "Function" {
            self.install_fn_name_length(proto, "", 0);
        }
        // `constructor` is the prototype's first own key (after an Array
        // prototype's `length`, or the function prototype's `length`/`name`),
        // as in every engine.
        // (Its methods follow, all non-enumerable: made first, then added
        // to the prototype in one go.)
        let mut entries = Vec::with_capacity(methods.len() + 1);
        entries.push(("constructor", NanBox::handle(ns.to_raw())));
        // (Each method's entry code by its place in `methods`, with no
        // search of its family's names.)
        let base = native_entry::table_entry_base(native_id, methods);
        for (i, &name) in methods.iter().enumerate() {
            let name_h = self.realm.new_string(name);
            let f = match base.and_then(|b| u16::try_from(i).ok()?.checked_add(b)) {
                Some(e) => self.realm.new_bound_native_entry(native_id, name_h, e),
                None => self.realm.new_bound_native(native_id, name_h),
            };
            // The method's name string doubles as its `name` value.
            self.install_fn_name_length_value(
                f,
                NanBox::handle(name_h.to_raw()),
                builtin_method_arity(name),
            );
            entries.push((name, NanBox::handle(f.to_raw())));
        }
        self.realm.define_hidden_data_bulk(proto, &entries);
        self.realm
            .set_property(ns, "prototype", NanBox::handle(proto.to_raw()));
        // A built-in constructor's `prototype` is `{ writable: false,
        // enumerable: false, configurable: false }` (ECMA-262 — every built-in
        // constructor object).
        self.realm.mark_hidden(ns, "prototype");
        self.realm.set_readonly_property(ns, "prototype");
        self.realm.set_non_configurable_property(ns, "prototype");
    }

    /// Builds `<ctor>.prototype` as a real object whose methods are *direct-id*
    /// natives (each reads its receiver from `this_val` and brand-checks itself) —
    /// for `WeakRef`/`FinalizationRegistry`, whose methods carry distinct logic
    /// rather than name-based re-dispatch. Each method is non-enumerable; the
    /// `prototype` is `{ writable:false, enumerable:false, configurable:false }`
    /// and `proto.constructor` links back to the constructor (non-enumerable).
    fn setup_direct_prototype(&mut self, ctor_name: &str, methods: &[(&str, u16)]) {
        let Some(ns) = self
            .current
            .get(ctor_name)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        let obj_proto = self.object_prototype();
        let proto = self.realm.new_object_with_proto(obj_proto);
        self.realm
            .set_hidden_property(proto, "constructor", NanBox::handle(ns.to_raw()));
        for &(name, id) in methods {
            let f = self.new_named_native(name, id);
            self.realm
                .set_property(proto, name, NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(proto, name);
        }
        self.realm
            .set_property(ns, "prototype", NanBox::handle(proto.to_raw()));
        self.realm.mark_hidden(ns, "prototype");
        self.realm.set_readonly_property(ns, "prototype");
        self.realm.set_non_configurable_property(ns, "prototype");
    }

    /// Installs the shared abstract `%TypedArray%` intrinsic constructor and wires
    /// the concrete typed-array constructors (`Int8Array`, …) into its hierarchy:
    ///
    /// - `Object.getPrototypeOf(Int8Array) === %TypedArray%` (every kind shares it),
    /// - `Object.getPrototypeOf(%TypedArray%) === Function.prototype`,
    /// - `%TypedArray%.prototype` is a real object (proto `Object.prototype`) and
    ///   `Object.getPrototypeOf(Int8Array.prototype) === %TypedArray%.prototype`,
    /// - the generic `from`/`of` statics and the `get [Symbol.species]` accessor
    ///   live on `%TypedArray%` and are inherited by every concrete constructor,
    /// - `%TypedArray%` is abstract: calling/`new`-ing it throws a `TypeError`,
    ///   `%TypedArray%.name === "TypedArray"`, `%TypedArray%.length === 0`.
    ///
    /// `obj_proto` is the realm's `Object.prototype`.
    fn setup_typed_array_intrinsic(&mut self, obj_proto: Handle) {
        // The abstract constructor itself (a native; abstract behavior is enforced
        // in `dispatch_native`).
        let ta = self.new_named_native("TypedArray", N_TYPED_ARRAY_ABSTRACT);
        self.realm
            .set_hidden_property(ta, "length", NanBox::number(0.0));
        self.realm.set_readonly_property(ta, "length");
        self.realm.set_typed_array_intrinsic(ta);
        // Its `[[Prototype]]` is `Function.prototype`.
        if let Some(func_proto) = self
            .current
            .get("Function")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|f| self.realm.get_property(f, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_native_proto(ta, func_proto);
        }
        // `%TypedArray%.prototype`: a real object inheriting `Object.prototype`,
        // with a back-link to the constructor. Concrete-kind prototypes inherit it.
        let ta_proto = self.realm.new_object_with_proto(Some(obj_proto));
        self.realm
            .set_hidden_property(ta_proto, "constructor", NanBox::handle(ta.to_raw()));
        // Brand `%TypedArray%.prototype` so its `buffer`/`byteLength`/`byteOffset`/
        // `length` accessors throw a TypeError on a receiver without the
        // `[[TypedArrayName]]` internal slot (e.g. the prototype itself).
        self.realm
            .set_hidden_property(ta_proto, TYPED_ARRAY_PROTO_BRAND, NanBox::boolean(true));
        self.realm
            .set_property(ta, "prototype", NanBox::handle(ta_proto.to_raw()));
        self.realm.mark_hidden(ta, "prototype");
        self.realm.set_readonly_property(ta, "prototype");
        self.realm.set_non_configurable_property(ta, "prototype");
        // Generic statics `from` (length 1) and `of` (length 0).
        let from_fn = self.new_named_native("from", N_TYPED_ARRAY_FROM);
        self.realm
            .set_hidden_property(from_fn, "length", NanBox::number(1.0));
        self.realm.set_readonly_property(from_fn, "length");
        self.realm
            .set_property(ta, "from", NanBox::handle(from_fn.to_raw()));
        self.realm.mark_hidden(ta, "from");
        let of_fn = self.new_named_native("of", N_TYPED_ARRAY_OF);
        self.realm
            .set_hidden_property(of_fn, "length", NanBox::number(0.0));
        self.realm.set_readonly_property(of_fn, "length");
        self.realm
            .set_property(ta, "of", NanBox::handle(of_fn.to_raw()));
        self.realm.mark_hidden(ta, "of");
        // `get %TypedArray%[Symbol.species]` (returns `this`).
        let species_sym = self.well_known_symbol("species");
        let species_key = self.member_key(species_sym);
        let species_get = self.new_named_native("get [Symbol.species]", N_TYPED_ARRAY_SPECIES);
        self.install_fn_name_length(species_get, "get [Symbol.species]", 0);
        self.realm.define_accessor(
            ta,
            &species_key,
            NanBox::handle(species_get.to_raw()),
            NanBox::undefined(),
        );
        // Every well-known-symbol accessor on a built-in is `enumerable: false`.
        self.realm.mark_hidden(ta, &species_key);
        // Install the `%TypedArray%.prototype` methods as first-class own data
        // properties (each a bound native re-dispatched through `call_method` with
        // the call's typed-array `this`), so `typeof ta.map === "function"`, the
        // method's own `name`/`length`, and `%TypedArray%.prototype.map.call(ta, …)`
        // all behave per spec. Arities (the `length` own property) follow the spec.
        // `%TypedArray%.prototype.toString` *is* the same built-in function object
        // as `Array.prototype.toString` (23.2.3.30 — SameValue). Reuse Array's
        // (installed earlier). The shared array-method dispatch already handles a
        // typed-array receiver, so direct `ta.toString()` keeps working.
        let array_to_string = self
            .current
            .get("Array")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
            .and_then(|ap| self.realm.get_property(ap, "toString"));
        let mut entries = Vec::with_capacity(TYPED_ARRAY_PROTO_METHODS.len());
        for &(name, arity) in TYPED_ARRAY_PROTO_METHODS {
            if name == "toString"
                && let Some(shared) = array_to_string
            {
                entries.push((name, shared));
                continue;
            }
            let name_h = self.realm.new_string(name);
            let f = self.realm.new_bound_native(N_TYPED_ARRAY_PROTO_FN, name_h);
            self.install_fn_name_length_value(f, NanBox::handle(name_h.to_raw()), arity);
            entries.push((name, NanBox::handle(f.to_raw())));
        }
        self.realm.define_hidden_data_bulk(ta_proto, &entries);
        // `%TypedArray%.prototype[Symbol.iterator]` is the same function object as
        // `%TypedArray%.prototype.values` (per spec — SameValue), exposed under the
        // well-known iterator symbol.
        let values_fn = self
            .realm
            .get_property(ta_proto, "values")
            .unwrap_or(NanBox::undefined());
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        self.realm.set_property(ta_proto, &iter_key, values_fn);
        self.realm.mark_hidden(ta_proto, &iter_key);
        // `get %TypedArray%.prototype[Symbol.toStringTag]` — returns the concrete
        // typed-array name (e.g. "Int8Array") for a view, else `undefined`.
        let tag_sym = self.well_known_symbol("toStringTag");
        let tag_key = self.member_key(tag_sym);
        let tag_get =
            self.new_named_native("get [Symbol.toStringTag]", N_TYPED_ARRAY_TO_STRING_TAG);
        self.realm.define_accessor(
            ta_proto,
            &tag_key,
            NanBox::handle(tag_get.to_raw()),
            NanBox::undefined(),
        );
        // A spec accessor property is non-enumerable (`{ enumerable: false,
        // configurable: true }`).
        self.realm.mark_hidden(ta_proto, &tag_key);
        // The `buffer`/`byteLength`/`byteOffset`/`length` accessors as own
        // get-only properties on `%TypedArray%.prototype` (each a bound native
        // carrying its name; rejects a non-TypedArray receiver). `name`/`length`
        // of a getter are `get <accessor>` / 0.
        for accessor in ["buffer", "byteLength", "byteOffset", "length"] {
            let name_h = self.realm.new_string(accessor);
            let getter = self.realm.new_bound_native(N_TYPED_ARRAY_ACCESSOR, name_h);
            self.install_fn_name_length(getter, &alloc::format!("get {accessor}"), 0);
            self.realm.define_accessor(
                ta_proto,
                accessor,
                NanBox::handle(getter.to_raw()),
                NanBox::undefined(),
            );
            // Spec accessor properties are non-enumerable.
            self.realm.mark_hidden(ta_proto, accessor);
        }
        // Wire every concrete typed-array constructor: its `[[Prototype]]` is
        // `%TypedArray%`, and its `.prototype` is a real object inheriting
        // `%TypedArray%.prototype` with a back-link to the concrete constructor.
        for (i, (name, _)) in TYPED_ARRAY_KINDS.iter().enumerate() {
            let Some(ctor) = self
                .current
                .get(name)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            else {
                continue;
            };
            self.realm.set_native_proto(ctor, ta);
            let kind_proto = self.realm.new_object_with_proto(Some(ta_proto));
            self.realm.set_hidden_property(
                kind_proto,
                "constructor",
                NanBox::handle(ctor.to_raw()),
            );
            self.realm
                .set_property(ctor, "prototype", NanBox::handle(kind_proto.to_raw()));
            // A TypedArray constructor's `prototype` is `{ writable: false,
            // enumerable: false, configurable: false }`.
            self.realm.mark_hidden(ctor, "prototype");
            self.realm.set_readonly_property(ctor, "prototype");
            self.realm.set_non_configurable_property(ctor, "prototype");
            // (`length` of 3 comes from `builtin_native_arity` via the
            // `new_named_native` constructor creation above.)
            // `<TypedArray>.BYTES_PER_ELEMENT` and
            // `<TypedArray>.prototype.BYTES_PER_ELEMENT` are real own data
            // properties `{ writable: false, enumerable: false,
            // configurable: false }` whose value is the element size.
            let bpe = f64::from(TYPED_ARRAY_KINDS[i].1);
            for target in [ctor, kind_proto] {
                self.realm
                    .set_property(target, "BYTES_PER_ELEMENT", NanBox::number(bpe));
                self.realm.mark_hidden(target, "BYTES_PER_ELEMENT");
                self.realm
                    .set_readonly_property(target, "BYTES_PER_ELEMENT");
                self.realm
                    .set_non_configurable_property(target, "BYTES_PER_ELEMENT");
            }
        }
        // `ArrayBuffer.prototype` / `DataView.prototype`: real objects (inheriting
        // `Object.prototype`) with a `constructor` back-link, so feature probes like
        // the Test262 harness's `if (ArrayBuffer.prototype.resize)` read `undefined`
        // rather than null-dereferencing on a missing `.prototype`. The actual
        // ArrayBuffer/DataView methods continue to dispatch via `call_method`.
        for name in ["ArrayBuffer", "DataView"] {
            let Some(ctor) = self
                .current
                .get(name)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            else {
                continue;
            };
            let proto = self.realm.new_object_with_proto(Some(obj_proto));
            if name == "ArrayBuffer" {
                self.realm.set_array_buffer_proto_intrinsic(proto);
            }
            self.realm
                .set_hidden_property(proto, "constructor", NanBox::handle(ctor.to_raw()));
            // Brand the prototype so its slot-requiring accessors throw a TypeError
            // when read with a receiver (e.g. the prototype itself) that has no
            // internal slot.
            let brand = if name == "ArrayBuffer" {
                ARRAY_BUFFER_PROTO_BRAND
            } else {
                DATA_VIEW_PROTO_BRAND
            };
            self.realm
                .set_hidden_property(proto, brand, NanBox::boolean(true));
            // Install the spec accessor properties (`get`-only) as real
            // getter/setter descriptors on the prototype, so
            // `Object.getOwnPropertyDescriptor(DataView.prototype, "buffer").get`
            // is the getter function and `getter.call(badThis)` throws a
            // TypeError (RequireInternalSlot). Each getter is a bound native
            // carrying its accessor name; a real instance read still takes the
            // fast special-cased path in `read_member` (its slot is present).
            let (accessor_id, accessors): (u16, &[&str]) = if name == "ArrayBuffer" {
                (
                    N_AB_ACCESSOR,
                    &[
                        "byteLength",
                        "maxByteLength",
                        "resizable",
                        "detached",
                        "immutable",
                    ],
                )
            } else {
                (
                    N_DATA_VIEW_ACCESSOR,
                    &["buffer", "byteLength", "byteOffset"],
                )
            };
            for accessor in accessors {
                let name_h = self.realm.new_string(accessor);
                let getter = self.realm.new_bound_native(accessor_id, name_h);
                self.install_fn_name_length(getter, &alloc::format!("get {accessor}"), 0);
                self.realm.define_accessor(
                    proto,
                    accessor,
                    NanBox::handle(getter.to_raw()),
                    NanBox::undefined(),
                );
                // Spec accessor properties are non-enumerable.
                self.realm.mark_hidden(proto, accessor);
            }
            // `DataView.prototype` get*/set* methods as first-class own data
            // properties (each a bound native re-dispatched through `call_method`
            // with a `[[DataView]]`-validated `this`), so `typeof dv.getInt8 ===
            // "function"`, the method's own `name`/`length`
            // (`getXxx`.length === 1, `setXxx`.length === 2), and
            // `DataView.prototype.getInt8.call(dv, 0)` all behave per spec.
            if name == "DataView" {
                for &m in DATA_VIEW_METHODS {
                    let m_h = self.realm.new_string(m);
                    let f = self.realm.new_bound_native(N_DATA_VIEW_PROTO_FN, m_h);
                    let arity = if m.starts_with("set") { 2 } else { 1 };
                    self.install_fn_name_length(f, m, arity);
                    self.realm
                        .set_property(proto, m, NanBox::handle(f.to_raw()));
                    self.realm.mark_hidden(proto, m);
                }
                // `DataView.prototype[Symbol.toStringTag]` is "DataView"
                // `{ writable: false, enumerable: false, configurable: true }`.
                let tag_sym = self.well_known_symbol("toStringTag");
                let tag_key = self.member_key(tag_sym);
                let tag_val = self.realm.new_string("DataView");
                self.realm
                    .set_property(proto, &tag_key, NanBox::handle(tag_val.to_raw()));
                self.realm.mark_hidden(proto, &tag_key);
                self.realm.set_readonly_property(proto, &tag_key);
            }
            // `ArrayBuffer.prototype` methods as first-class own data properties
            // (each a bound native re-dispatched through `call_method` with an
            // `[[ArrayBufferData]]`-validated `this`), so `typeof ab.slice ===
            // "function"`, each method's own `name`/`length`, and
            // `ArrayBuffer.prototype.transfer.call(ab)` all behave per spec.
            if name == "ArrayBuffer" {
                for &m in AB_PROTO_METHODS {
                    let f = self.readable_ab_method(m);
                    self.realm.set_property(proto, m, f);
                    self.realm.mark_hidden(proto, m);
                }
                // `ArrayBuffer.prototype[Symbol.toStringTag]` is "ArrayBuffer"
                // `{ writable: false, enumerable: false, configurable: true }`.
                let tag_sym = self.well_known_symbol("toStringTag");
                let tag_key = self.member_key(tag_sym);
                let tag_val = self.realm.new_string("ArrayBuffer");
                self.realm
                    .set_property(proto, &tag_key, NanBox::handle(tag_val.to_raw()));
                self.realm.mark_hidden(proto, &tag_key);
                self.realm.set_readonly_property(proto, &tag_key);
            }
            self.realm
                .set_property(ctor, "prototype", NanBox::handle(proto.to_raw()));
            // A constructor's `prototype` is `{ writable: false, enumerable: false,
            // configurable: false }`.
            self.realm.mark_hidden(ctor, "prototype");
            self.realm.set_readonly_property(ctor, "prototype");
            self.realm.set_non_configurable_property(ctor, "prototype");
        }
    }

    /// A readable bound native for an `ArrayBuffer.prototype` method
    /// whose dispatch must first reject a `this` lacking the `[[ArrayBufferData]]`
    /// internal slot (see [`N_AB_PROTO_FN`]).
    fn readable_ab_method(&mut self, name: &str) -> NanBox {
        self.readable_buffer_method(name, N_AB_PROTO_FN)
    }

    /// Like [`readable_ab_method`](Self::readable_ab_method) but with an explicit
    /// dispatch id — `N_AB_PROTO_FN` for `ArrayBuffer.prototype` methods,
    /// `N_SAB_PROTO_FN` for `SharedArrayBuffer.prototype` methods (which
    /// brand-validate a shared receiver).
    fn readable_buffer_method(&mut self, name: &str, id: u16) -> NanBox {
        let name_h = self.realm.new_string(name);
        let f = self.realm.new_bound_native(id, name_h);
        self.install_fn_name_length_value(
            f,
            NanBox::handle(name_h.to_raw()),
            builtin_method_arity(name),
        );
        NanBox::handle(f.to_raw())
    }

    /// Exposes a constructor's *static* methods (dispatched in `call_method`) as readable
    /// own properties — each a bound native that routes a read-then-call back through
    /// `call_method` with the constructor as `this`. So `typeof Promise.allSettled ===
    /// "function"` (feature detection) holds, not just `Promise.allSettled(...)` working.
    fn setup_static_methods(&mut self, ctor_name: &str, methods: &[&str]) {
        let Some(ns) = self
            .current
            .get(ctor_name)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        let mut entries = Vec::with_capacity(methods.len());
        for &name in methods {
            let name_h = self.realm.new_string(name);
            let pair = self.realm.new_array(alloc::vec![
                NanBox::handle(ns.to_raw()),
                NanBox::handle(name_h.to_raw()),
            ]);
            let f = self.realm.new_bound_native(N_STATIC_METHOD, pair);
            self.install_fn_name_length(f, name, builtin_method_arity(name));
            entries.push((name, NanBox::handle(f.to_raw())));
        }
        self.realm.define_hidden_data_bulk(ns, &entries);
    }

    /// Installs the ES2025 `uint8array-base64` proposal's six methods. The four
    /// instance methods (`toBase64`/`toHex`/`setFromBase64`/`setFromHex`) go on
    /// `Uint8Array.prototype`; the two statics (`fromBase64`/`fromHex`) on the
    /// `Uint8Array` constructor. Each is a named native (carrying its own
    /// `name`/`length`) installed as an own `{ writable: true, enumerable: false,
    /// configurable: true }` data property — exactly the proposal's descriptors.
    /// These are `Uint8Array`-specific, never on `%TypedArray%.prototype`.
    fn install_uint8array_base64(&mut self) {
        let Some(ctor) = self
            .current
            .get("Uint8Array")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        let proto = self
            .realm
            .get_property(ctor, "prototype")
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw);
        let install = |this: &mut Self, target: Handle, name: &str, id: u16| {
            let f = this.new_named_native(name, id);
            this.realm
                .set_property(target, name, NanBox::handle(f.to_raw()));
            this.realm.mark_hidden(target, name);
        };
        if let Some(proto) = proto {
            install(self, proto, "toBase64", N_UINT8_TO_BASE64);
            install(self, proto, "toHex", N_UINT8_TO_HEX);
            install(self, proto, "setFromBase64", N_UINT8_SET_FROM_BASE64);
            install(self, proto, "setFromHex", N_UINT8_SET_FROM_HEX);
        }
        install(self, ctor, "fromBase64", N_UINT8_FROM_BASE64);
        install(self, ctor, "fromHex", N_UINT8_FROM_HEX);
    }

    /// Installs a small built-in library: the `Math` object and the global
    /// coercion/parse functions. (A token stdlib to prove the native-call path;
    /// the full port is the remaining migration work.)
    fn install_globals(&mut self) {
        // About what the intrinsics take (3,399 cells, 896 of them functions
        // with own properties, as of this writing): a hint, so the heap and
        // the property side table do not regrow and copy themselves while
        // they are built.
        self.realm.reserve_for_intrinsics(3600, 960);
        // An object whose properties are native methods, bound to `global_name`.
        let install_namespace = |this: &mut Self, global_name: &str, methods: &[(&str, u16)]| {
            let obj = this.realm.new_object();
            // Built-in static/namespace methods are non-enumerable.
            let entries: Vec<(&str, NanBox)> = methods
                .iter()
                .map(|&(name, id)| {
                    (
                        name,
                        NanBox::handle(this.new_named_native(name, id).to_raw()),
                    )
                })
                .collect();
            this.realm.define_hidden_data_bulk(obj, &entries);
            this.current
                .declare(global_name, NanBox::handle(obj.to_raw()));
        };
        // Like `install_namespace`, but the global itself is a real callable
        // function cell carrying `ctor_id` (so `typeof Array === "function"`,
        // `Array instanceof Function`, `[[Prototype]] === Function.prototype`,
        // and `Object.prototype.toString` report `[object Function]`). Used for
        // the constructor globals `Object`/`Array`, which are otherwise dispatched
        // by global-binding identity in `call`/`construct`.
        let install_ctor_namespace =
            |this: &mut Self, global_name: &str, ctor_id: u16, methods: &[(&str, u16)]| {
                let obj = this.new_named_native(global_name, ctor_id);
                this.reserve_ctor_prototype(obj);
                let entries: Vec<(&str, NanBox)> = methods
                    .iter()
                    .map(|&(name, id)| {
                        (
                            name,
                            NanBox::handle(this.new_named_native(name, id).to_raw()),
                        )
                    })
                    .collect();
                this.realm.define_hidden_data_bulk(obj, &entries);
                this.current
                    .declare(global_name, NanBox::handle(obj.to_raw()));
            };
        install_namespace(
            self,
            "Math",
            &[
                ("max", N_MATH_MAX),
                ("min", N_MATH_MIN),
                ("abs", N_MATH_ABS),
                ("floor", N_MATH_FLOOR),
                ("ceil", N_MATH_CEIL),
                ("round", N_MATH_ROUND),
                ("sqrt", N_MATH_SQRT),
                ("pow", N_MATH_POW),
                ("sign", N_MATH_SIGN),
                ("hypot", N_MATH_HYPOT),
                ("cbrt", N_MATH_CBRT),
                ("log2", N_MATH_LOG2),
                ("log10", N_MATH_LOG10),
                ("exp", N_MATH_EXP),
                ("log", N_MATH_LOG),
                ("random", N_MATH_RANDOM),
                ("trunc", N_MATH_TRUNC),
                ("sin", N_MATH_SIN),
                ("cos", N_MATH_COS),
                ("tan", N_MATH_TAN),
                ("asin", N_MATH_ASIN),
                ("acos", N_MATH_ACOS),
                ("atan", N_MATH_ATAN),
                ("atan2", N_MATH_ATAN2),
                ("sinh", N_MATH_SINH),
                ("cosh", N_MATH_COSH),
                ("tanh", N_MATH_TANH),
                ("asinh", N_MATH_ASINH),
                ("acosh", N_MATH_ACOSH),
                ("atanh", N_MATH_ATANH),
                ("expm1", N_MATH_EXPM1),
                ("log1p", N_MATH_LOG1P),
                ("fround", N_MATH_FROUND),
                ("f16round", N_MATH_F16ROUND),
                ("clz32", N_MATH_CLZ32),
                ("imul", N_MATH_IMUL),
                ("sumPrecise", N_MATH_SUM_PRECISE),
            ],
        );
        // The `Math` numeric constants.
        if let Some(mh) = self.current.get("Math").and_then(NanBox::as_handle) {
            let math = Handle::from_raw(mh);
            for (name, value) in [
                ("PI", core::f64::consts::PI),
                ("E", core::f64::consts::E),
                ("LN2", core::f64::consts::LN_2),
                ("LN10", core::f64::consts::LN_10),
                ("LOG2E", core::f64::consts::LOG2_E),
                ("LOG10E", core::f64::consts::LOG10_E),
                ("SQRT2", core::f64::consts::SQRT_2),
                ("SQRT1_2", core::f64::consts::FRAC_1_SQRT_2),
            ] {
                self.realm.set_property(math, name, NanBox::number(value));
                // The `Math` constants are `{ writable: false, enumerable: false,
                // configurable: false }`.
                self.realm.mark_hidden(math, name);
                self.realm.set_readonly_property(math, name);
                self.realm.set_non_configurable_property(math, name);
            }
            // `Math[Symbol.toStringTag]` is the string "Math"
            // `{ writable: false, enumerable: false, configurable: true }`.
            let tag_sym = self.well_known_symbol("toStringTag");
            let tag_key = self.member_key(tag_sym);
            let tag_val = self.new_str("Math");
            self.realm.set_property(math, &tag_key, tag_val);
            self.realm.mark_hidden(math, &tag_key);
            self.realm.set_readonly_property(math, &tag_key);
        }
        // `info` / `debug` print like `log`; `error` / `warn` go to the
        // diagnostic stream (see `N_CONSOLE_ERROR`). A program calling
        // `console.error` used to die with "error is not a function".
        install_namespace(
            self,
            "console",
            &[
                ("log", N_CONSOLE_LOG),
                ("info", N_CONSOLE_LOG),
                ("debug", N_CONSOLE_LOG),
                ("error", N_CONSOLE_ERROR),
                ("warn", N_CONSOLE_ERROR),
            ],
        );
        // `Atomics` — single-agent read-modify-write over an integer `TypedArray`.
        install_namespace(
            self,
            "Atomics",
            &[
                ("add", N_ATOMICS_ADD),
                ("sub", N_ATOMICS_SUB),
                ("and", N_ATOMICS_AND),
                ("or", N_ATOMICS_OR),
                ("xor", N_ATOMICS_XOR),
                ("exchange", N_ATOMICS_EXCHANGE),
                ("compareExchange", N_ATOMICS_COMPARE_EXCHANGE),
                ("load", N_ATOMICS_LOAD),
                ("store", N_ATOMICS_STORE),
                ("isLockFree", N_ATOMICS_IS_LOCK_FREE),
                ("pause", N_ATOMICS_PAUSE),
                ("notify", N_ATOMICS_NOTIFY),
                ("wait", N_ATOMICS_WAIT),
                ("waitAsync", N_ATOMICS_WAIT_ASYNC),
            ],
        );
        if let Some(ah) = self.current.get("Atomics").and_then(NanBox::as_handle) {
            let atomics = Handle::from_raw(ah);
            let tag_sym = self.well_known_symbol("toStringTag");
            let tag_key = self.member_key(tag_sym);
            let tag_val = self.new_str("Atomics");
            self.realm.set_property(atomics, &tag_key, tag_val);
            self.realm.mark_hidden(atomics, &tag_key);
            self.realm.set_readonly_property(atomics, &tag_key);
        }
        // `Promise` is a native constructor (`new Promise(executor)`); its
        // `.resolve`/`.reject` statics are dispatched in `call_method`.
        let promise_ctor = self.new_named_native("Promise", N_PROMISE);
        self.current
            .declare("Promise", NanBox::handle(promise_ctor.to_raw()));
        // `Date` is a native constructor; `Date.now()` is a static.
        let date_ctor = self.new_named_native("Date", N_DATE);
        self.current
            .declare("Date", NanBox::handle(date_ctor.to_raw()));
        // `RegExp` is a native constructor.
        let regexp_ctor = self.new_named_native("RegExp", N_REGEXP);
        self.reserve_ctor_prototype(regexp_ctor);
        self.current
            .declare("RegExp", NanBox::handle(regexp_ctor.to_raw()));
        // `RegExp.escape` (ES2025) — a static method on the constructor.
        let escape_fn = self.new_named_native("escape", N_REGEXP_ESCAPE);
        self.realm
            .set_property(regexp_ctor, "escape", NanBox::handle(escape_fn.to_raw()));
        self.realm.mark_hidden(regexp_ctor, "escape");
        // The `Error` family — native constructors producing `{ name, message }`.
        // Only the standard errors are globals; the `WebAssembly.*` error
        // subclasses are installed under the WebAssembly namespace below.
        for (i, name) in ERROR_NAMES.iter().enumerate().take(N_GLOBAL_ERROR_COUNT) {
            let ctor = self.new_named_native(name, N_ERROR_BASE + i as u16);
            self.reserve_ctor_prototype(ctor);
            self.current.declare(name, NanBox::handle(ctor.to_raw()));
            // `Error.isError` (ES2025) — a static method on the base `Error`
            // constructor only (a `{writable, !enumerable, configurable}` data
            // property, like `RegExp.escape`).
            if i == 0 {
                let is_error_fn = self.new_named_native("isError", N_ERROR_IS_ERROR);
                self.realm
                    .set_property(ctor, "isError", NanBox::handle(is_error_fn.to_raw()));
                self.realm.mark_hidden(ctor, "isError");
                // V8's stack-trace API: `Error.captureStackTrace` and
                // `Error.stackTraceLimit` (writable, enumerable, configurable
                // as in V8).
                let capture = self.new_named_native(
                    "captureStackTrace",
                    error_stack::N_ERROR_CAPTURE_STACK_TRACE,
                );
                self.realm.set_property(
                    ctor,
                    "captureStackTrace",
                    NanBox::handle(capture.to_raw()),
                );
                self.realm.mark_hidden(ctor, "captureStackTrace");
                self.realm.set_property(
                    ctor,
                    "stackTraceLimit",
                    NanBox::number(crate::nbvm::stack_trace::DEFAULT_LIMIT as f64),
                );
            }
        }
        install_namespace(
            self,
            "JSON",
            &[
                ("stringify", N_JSON_STRINGIFY),
                ("parse", N_JSON_PARSE),
                ("rawJSON", N_JSON_RAW),
                ("isRawJSON", N_JSON_IS_RAW),
            ],
        );
        install_ctor_namespace(
            self,
            "Object",
            N_BASE_OBJECT,
            &[
                ("keys", N_OBJECT_KEYS),
                ("values", N_OBJECT_VALUES),
                ("assign", N_OBJECT_ASSIGN),
                ("entries", N_OBJECT_ENTRIES),
                ("fromEntries", N_OBJECT_FROM_ENTRIES),
                ("freeze", N_OBJECT_FREEZE),
                ("isFrozen", N_OBJECT_IS_FROZEN),
                ("seal", N_OBJECT_SEAL),
                ("isSealed", N_OBJECT_IS_SEALED),
                ("preventExtensions", N_OBJECT_PREVENT_EXT),
                ("isExtensible", N_OBJECT_IS_EXTENSIBLE),
                ("getOwnPropertyNames", N_OBJECT_GET_OWN_NAMES),
                ("getOwnPropertySymbols", N_OBJECT_GET_OWN_SYMBOLS),
                ("create", N_OBJECT_CREATE),
                ("getPrototypeOf", N_OBJECT_GET_PROTO),
                ("setPrototypeOf", N_OBJECT_SET_PROTO),
                ("defineProperty", N_OBJECT_DEFINE_PROP),
                ("defineProperties", N_OBJECT_DEFINE_PROPS),
                ("getOwnPropertyDescriptor", N_OBJECT_GET_OWN_DESC),
                ("getOwnPropertyDescriptors", N_OBJECT_GET_OWN_DESCS),
                ("is", N_OBJECT_IS),
                ("hasOwn", N_OBJECT_HAS_OWN),
                ("groupBy", N_OBJECT_GROUP_BY),
            ],
        );
        install_ctor_namespace(
            self,
            "Array",
            N_BASE_ARRAY,
            &[
                ("isArray", N_ARRAY_IS_ARRAY),
                ("from", N_ARRAY_FROM),
                ("fromAsync", N_ARRAY_FROM_ASYNC),
                ("of", N_ARRAY_OF),
            ],
        );
        install_namespace(
            self,
            "Reflect",
            &[
                ("get", N_REFLECT_GET),
                ("set", N_REFLECT_SET),
                ("has", N_REFLECT_HAS),
                ("ownKeys", N_REFLECT_OWN_KEYS),
                ("defineProperty", N_REFLECT_DEFINE_PROP),
                ("getOwnPropertyDescriptor", N_REFLECT_GET_OWN_DESC),
                ("getPrototypeOf", N_REFLECT_GET_PROTO),
                ("setPrototypeOf", N_REFLECT_SET_PROTO),
                ("deleteProperty", N_REFLECT_DELETE),
                ("apply", N_REFLECT_APPLY),
                ("construct", N_REFLECT_CONSTRUCT),
                ("isExtensible", N_REFLECT_IS_EXTENSIBLE),
                ("preventExtensions", N_REFLECT_PREVENT_EXT),
            ],
        );
        for (name, id) in [
            ("String", N_STRING),
            ("Number", N_NUMBER),
            ("Boolean", N_BOOLEAN),
            ("parseInt", N_PARSE_INT),
            ("parseFloat", N_PARSE_FLOAT),
            ("isNaN", N_IS_NAN),
            ("isFinite", N_IS_FINITE),
            ("Map", N_MAP),
            ("Set", N_SET),
            ("Symbol", N_SYMBOL),
            ("BigInt", N_BIGINT),
            ("Function", N_FUNCTION),
            ("Proxy", N_PROXY),
            ("WeakMap", N_WEAKMAP),
            ("WeakSet", N_WEAKSET),
            ("WeakRef", N_WEAKREF),
            ("FinalizationRegistry", N_FINALIZATION_REGISTRY),
            ("encodeURIComponent", N_ENCODE_URI_COMPONENT),
            ("decodeURIComponent", N_DECODE_URI_COMPONENT),
            ("encodeURI", N_ENCODE_URI),
            ("decodeURI", N_DECODE_URI),
            ("escape", N_ESCAPE),
            ("unescape", N_UNESCAPE),
            ("structuredClone", N_STRUCTURED_CLONE),
            ("setTimeout", N_SET_TIMEOUT),
            ("clearTimeout", N_CLEAR_TIMEOUT),
            ("setInterval", N_SET_INTERVAL),
            ("clearInterval", N_CLEAR_INTERVAL),
            ("queueMicrotask", N_QUEUE_MICROTASK),
            ("btoa", N_BTOA),
            ("atob", N_ATOB),
            ("URIError", N_URI_ERROR),
            ("EvalError", N_EVAL_ERROR),
            ("eval", N_EVAL),
        ] {
            let f = self.new_named_native(name, id);
            self.current.declare(name, NanBox::handle(f.to_raw()));
        }
        // The Test262 host hooks: opt-in (`Limits::test262_host_hooks`), so an
        // ordinary embedder or `kataan run` never exposes them to user code.
        if self.realm.limits.test262_host_hooks {
            for (name, id) in [
                // Test262 host hook: `$262.detachArrayBuffer` is wired (by the runner's
                // JS prelude) to this global so detach-dependent tests can run.
                ("$262_detachArrayBuffer", N_DETACH_ARRAY_BUFFER),
                // Test262 host hook: `$262.IsHTMLDDA` is wired (by the runner's JS
                // prelude) to this global so [[IsHTMLDDA]] tests can obtain the value.
                ("$262_IsHTMLDDA", N_HTMLDDA),
                // Test262 host hook: `$262.createRealm` is wired (by the runner's JS
                // prelude) to this global so cross-realm tests can obtain a second
                // realm with a distinct set of intrinsics.
                ("$262_createRealm", N_262_CREATE_REALM),
                // Test262 host hook: `$262.evalScript` runs code as a Script in the
                // current realm (so top-level lexical declarations persist globally).
                ("$262_evalScript", N_262_EVAL_SCRIPT_MAIN),
                // Test262 `$262.agent` host hooks (wired by the runner's JS prelude,
                // and by the worker-side prelude `$262.agent.start` installs). See the
                // `agent` module for the cooperative-scheduler model.
                ("$262_agent_start", N_262_AGENT_START),
                ("$262_agent_broadcast", N_262_AGENT_BROADCAST),
                ("$262_agent_getReport", N_262_AGENT_GET_REPORT),
                ("$262_agent_getReportAsync", N_262_AGENT_GET_REPORT_ASYNC),
                ("$262_agent_report", N_262_AGENT_REPORT),
                ("$262_agent_receiveBroadcast", N_262_AGENT_RECEIVE_BROADCAST),
                ("$262_agent_sleep", N_262_AGENT_SLEEP),
                ("$262_agent_monotonicNow", N_262_AGENT_MONOTONIC_NOW),
                // Test262 host hook: `$262.AbstractModuleSource` is wired (by the
                // runner's JS prelude) to the `%AbstractModuleSource%` intrinsic so
                // the source-phase-imports intrinsic-shape tests can introspect it.
                ("$262_AbstractModuleSource", N_262_ABSTRACT_MODULE_SOURCE),
            ] {
                let f = self.new_named_native(name, id);
                self.current.declare(name, NanBox::handle(f.to_raw()));
            }
        }
        // The `Intl` namespace with its format constructors.
        let intl = self.realm.new_object();
        for (name, id) in [
            ("NumberFormat", N_INTL_NUMBER_FORMAT),
            ("DateTimeFormat", N_INTL_DATETIME_FORMAT),
            ("Collator", N_INTL_COLLATOR),
            ("PluralRules", N_INTL_PLURAL_RULES),
            ("ListFormat", N_INTL_LIST_FORMAT),
            ("RelativeTimeFormat", N_INTL_REL_TIME),
            ("DisplayNames", N_INTL_DISPLAY_NAMES),
            ("Segmenter", N_INTL_SEGMENTER),
            ("DurationFormat", N_INTL_DURATION_FORMAT),
        ] {
            let f = self.new_named_native(name, id);
            // Its `prototype` (built by `install_intl_prototypes`) is the third
            // own key.
            self.reserve_ctor_prototype(f);
            // `Intl.X.supportedLocalesOf(locales)` — static on every constructor.
            let sl = self.new_named_native("supportedLocalesOf", N_INTL_SUPPORTED_LOCALES);
            self.realm
                .set_hidden_property(f, "supportedLocalesOf", NanBox::handle(sl.to_raw()));
            self.realm
                .set_property(intl, name, NanBox::handle(f.to_raw()));
            // ECMA-402: every service constructor is a non-enumerable property of
            // `Intl` (`{ writable:true, enumerable:false, configurable:true }`).
            self.realm.mark_hidden(intl, name);
        }
        // `Intl.Locale` — a constructor with no `supportedLocalesOf` static.
        {
            let f = self.new_named_native("Locale", N_INTL_LOCALE);
            self.realm
                .set_property(intl, "Locale", NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(intl, "Locale");
        }
        // `Intl.getCanonicalLocales` / `Intl.supportedValuesOf` — namespace functions.
        for (name, id) in [
            ("getCanonicalLocales", N_INTL_GET_CANONICAL_LOCALES),
            ("supportedValuesOf", N_INTL_SUPPORTED_VALUES_OF),
        ] {
            let f = self.new_named_native(name, id);
            self.realm
                .set_property(intl, name, NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(intl, name);
        }
        // ECMA-402: the `Intl` namespace object is an ordinary object whose
        // [[Prototype]] is %Object.prototype% and which carries an own
        // `[Symbol.toStringTag]` of `"Intl"`. Both are installed later (with the
        // other namespace objects, once `Object.prototype` exists) — see the
        // `Reflect`/`JSON`/`Math` fix-up loop.
        self.current.declare("Intl", NanBox::handle(intl.to_raw()));
        // The typed-array constructors.
        for (i, (name, _)) in TYPED_ARRAY_KINDS.iter().enumerate() {
            let f = self.new_named_native(name, N_TYPED_ARRAY_BASE + i as u16);
            self.current.declare(name, NanBox::handle(f.to_raw()));
        }
        for (name, id) in [("ArrayBuffer", N_ARRAY_BUFFER), ("DataView", N_DATA_VIEW)] {
            // `new_named_native` installs the constructor's `name`/`length`
            // (`DataView.name === "DataView"`, `.length === 1`), each
            // `{ writable: false, enumerable: false, configurable: true }`.
            let f = self.new_named_native(name, id);
            self.reserve_ctor_prototype(f);
            // `ArrayBuffer.isView(x)` — true for a typed array or a DataView.
            if id == N_ARRAY_BUFFER {
                let isview = self.realm.new_native(N_ARRAY_BUFFER_IS_VIEW);
                self.install_fn_name_length(isview, "isView", 1);
                self.realm
                    .set_hidden_property(f, "isView", NanBox::handle(isview.to_raw()));
            }
            self.current.declare(name, NanBox::handle(f.to_raw()));
        }
        // `SharedArrayBuffer` — installed additively (its byte store, typed-array
        // and `Atomics` integration reuse the `ArrayBuffer` machinery; only the
        // prototype's accessor names + `[Symbol.toStringTag]` differ).
        {
            let sab_ctor = self.new_named_native("SharedArrayBuffer", N_SHARED_ARRAY_BUFFER);
            self.current
                .declare("SharedArrayBuffer", NanBox::handle(sab_ctor.to_raw()));
            let proto = self.realm.new_object_with_proto(self.object_prototype());
            self.realm
                .set_hidden_property(proto, "constructor", NanBox::handle(sab_ctor.to_raw()));
            // The `byteLength` / `maxByteLength` / `growable` accessors share the
            // ArrayBuffer getter (`N_AB_ACCESSOR`), which validates the receiver via
            // its `ARRAY_BUFFER_BYTES` slot — so a read on `SharedArrayBuffer
            // .prototype` itself throws, but an instance read works.
            for accessor in ["byteLength", "maxByteLength", "growable"] {
                let name_h = self.realm.new_string(accessor);
                let getter = self.realm.new_bound_native(N_SAB_ACCESSOR, name_h);
                self.install_fn_name_length(getter, &alloc::format!("get {accessor}"), 0);
                self.realm.define_accessor(
                    proto,
                    accessor,
                    NanBox::handle(getter.to_raw()),
                    NanBox::undefined(),
                );
                self.realm.mark_hidden(proto, accessor);
            }
            // `grow` (growable SABs) and `slice` (returns a new SAB) — bound natives
            // re-dispatched through `call_method`, like the ArrayBuffer methods.
            for m in ["grow", "slice"] {
                let f = self.readable_buffer_method(m, N_SAB_PROTO_FN);
                self.realm.set_property(proto, m, f);
                self.realm.mark_hidden(proto, m);
            }
            let tag_sym = self.well_known_symbol("toStringTag");
            let tag_key = self.member_key(tag_sym);
            let tag_val = self.new_str("SharedArrayBuffer");
            self.realm.set_property(proto, &tag_key, tag_val);
            self.realm.mark_hidden(proto, &tag_key);
            self.realm.set_readonly_property(proto, &tag_key);
            self.realm
                .set_property(sab_ctor, "prototype", NanBox::handle(proto.to_raw()));
            self.realm.mark_hidden(sab_ctor, "prototype");
            self.realm.set_readonly_property(sab_ctor, "prototype");
            self.realm
                .set_non_configurable_property(sab_ctor, "prototype");
        }
        // The `Iterator` global — the `%Iterator%` abstract constructor. Direct
        // `new Iterator()` / `Iterator()` throw (abstract); `Iterator.from(x)`
        // wraps any iterable for the ES2025 helper methods. Its `prototype`
        // (`%IteratorPrototype%`) carries `[Symbol.iterator]()` returning `this`,
        // so an object inheriting it is itself iterable.
        let iterator_ctor = self.new_named_native("Iterator", N_ITERATOR);
        self.reserve_ctor_prototype(iterator_ctor);
        let from_fn = self.new_named_native("from", N_ITERATOR_FROM);
        self.realm
            .set_hidden_property(iterator_ctor, "from", NanBox::handle(from_fn.to_raw()));
        let iter_proto = self.realm.new_object();
        // `%IteratorPrototype%.constructor` (its first own key) is a get/set accessor (get → %Iterator%;
        // set = SetterThatIgnoresPrototypeProperties), enumerable: false,
        // configurable: true — not a plain data property.
        let ctor_get = self.realm.new_native(N_ITERATOR_CTOR_GET);
        self.install_fn_name_length(ctor_get, "get constructor", 0);
        let ctor_set = self.realm.new_native(N_ITERATOR_CTOR_SET);
        self.install_fn_name_length(ctor_set, "set constructor", 1);
        self.realm.define_accessor(
            iter_proto,
            "constructor",
            NanBox::handle(ctor_get.to_raw()),
            NanBox::handle(ctor_set.to_raw()),
        );
        self.realm.mark_hidden(iter_proto, "constructor");
        // `%IteratorPrototype%[Symbol.iterator]` returns `this` (a native bound to
        // the receiver at call time).
        let self_iter = self.realm.new_native(N_ITERATOR_PROTO_SELF);
        self.install_fn_name_length(self_iter, "[Symbol.iterator]", 0);
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        self.realm
            .set_hidden_property(iter_proto, &iter_key, NanBox::handle(self_iter.to_raw()));
        // `%IteratorPrototype%[Symbol.dispose]()` — invokes the iterator's `return`.
        let dispose_native = self.realm.new_native(N_ITERATOR_DISPOSE);
        self.install_fn_name_length(dispose_native, "[Symbol.dispose]", 0);
        let dispose_sym = self.well_known_symbol("dispose");
        let dispose_key = self.member_key(dispose_sym);
        self.realm.set_property(
            iter_proto,
            &dispose_key,
            NanBox::handle(dispose_native.to_raw()),
        );
        self.realm.mark_hidden(iter_proto, &dispose_key);
        // `%IteratorPrototype%[Symbol.toStringTag]` is a get/set accessor
        // (`get` → "Iterator"; `set` = SetterThatIgnoresPrototypeProperties),
        // enumerable: false, configurable: true — so `Object.prototype.toString`
        // on a bare iterator yields `[object Iterator]`.
        let tag_get = self.realm.new_native(N_ITERATOR_TAG_GET);
        self.install_fn_name_length(tag_get, "get [Symbol.toStringTag]", 0);
        let tag_set = self.realm.new_native(N_ITERATOR_TAG_SET);
        self.install_fn_name_length(tag_set, "set [Symbol.toStringTag]", 1);
        let tag_sym = self.well_known_symbol("toStringTag");
        let tag_key = self.member_key(tag_sym);
        self.realm.define_accessor(
            iter_proto,
            &tag_key,
            NanBox::handle(tag_get.to_raw()),
            NanBox::handle(tag_set.to_raw()),
        );
        self.realm.mark_hidden(iter_proto, &tag_key);
        // The ES2025 helper methods as first-class functions on `%IteratorPrototype%`
        // (so `Iterator.prototype.map`, `it.map(...)` resolve through the chain).
        for &name in ITERATOR_PROTO_METHODS {
            let name_h = self.realm.new_string(name);
            let f = self.realm.new_bound_native(N_ITERATOR_PROTO_FN, name_h);
            self.install_fn_name_length_value(
                f,
                NanBox::handle(name_h.to_raw()),
                builtin_method_arity(name),
            );
            self.realm
                .set_property(iter_proto, name, NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(iter_proto, name);
        }
        self.realm.set_hidden_property(
            iterator_ctor,
            "prototype",
            NanBox::handle(iter_proto.to_raw()),
        );
        self.realm.mark_hidden(iterator_ctor, "prototype");
        self.realm.set_readonly_property(iterator_ctor, "prototype");
        self.realm
            .set_non_configurable_property(iterator_ctor, "prototype");
        // `Iterator.concat` — the `iterator-sequencing` static (lazy concatenation).
        let concat_fn = self.realm.new_native(N_ITERATOR_CONCAT);
        self.install_fn_name_length(concat_fn, "concat", 0);
        self.realm
            .set_property(iterator_ctor, "concat", NanBox::handle(concat_fn.to_raw()));
        self.realm.mark_hidden(iterator_ctor, "concat");
        // `Iterator.zip` / `Iterator.zipKeyed` — the `joint-iteration` statics.
        let zip_fn = self.realm.new_native(N_ITERATOR_ZIP);
        self.install_fn_name_length(zip_fn, "zip", 1);
        self.realm
            .set_property(iterator_ctor, "zip", NanBox::handle(zip_fn.to_raw()));
        self.realm.mark_hidden(iterator_ctor, "zip");
        let zipk_fn = self.realm.new_native(N_ITERATOR_ZIP_KEYED);
        self.install_fn_name_length(zipk_fn, "zipKeyed", 1);
        self.realm
            .set_property(iterator_ctor, "zipKeyed", NanBox::handle(zipk_fn.to_raw()));
        self.realm.mark_hidden(iterator_ctor, "zipKeyed");
        // `%IteratorHelperPrototype%` — the prototype of every lazy helper
        // (`map`/`filter`/`take`/`drop`/`flatMap` results). Inherits
        // `%IteratorPrototype%`; carries `next`/`return` and a `Symbol.toStringTag`.
        let helper_proto = self.realm.new_object_with_proto(Some(iter_proto));
        let hn = self.realm.new_native(N_ITER_HELPER_NEXT);
        self.install_fn_name_length(hn, "next", 0);
        self.realm
            .set_property(helper_proto, "next", NanBox::handle(hn.to_raw()));
        self.realm.mark_hidden(helper_proto, "next");
        let hr = self.realm.new_native(N_ITER_HELPER_RETURN);
        self.install_fn_name_length(hr, "return", 0);
        self.realm
            .set_property(helper_proto, "return", NanBox::handle(hr.to_raw()));
        self.realm.mark_hidden(helper_proto, "return");
        let tag = self.new_str("Iterator Helper");
        let tt_sym = self.well_known_symbol("toStringTag");
        let tt_key = self.member_key(tt_sym);
        self.realm.set_property(helper_proto, &tt_key, tag);
        self.realm.mark_hidden(helper_proto, &tt_key);
        self.realm.set_readonly_property(helper_proto, &tt_key);
        // `%WrapForValidIteratorPrototype%` — the prototype of the `Iterator.from`
        // wrapper. Inherits `%IteratorPrototype%`; carries `next`/`return`.
        let wrap_proto = self.realm.new_object_with_proto(Some(iter_proto));
        let wn = self.realm.new_native(N_ITER_WRAP_NEXT);
        self.install_fn_name_length(wn, "next", 0);
        self.realm
            .set_property(wrap_proto, "next", NanBox::handle(wn.to_raw()));
        self.realm.mark_hidden(wrap_proto, "next");
        let wr = self.realm.new_native(N_ITER_WRAP_RETURN);
        self.install_fn_name_length(wr, "return", 0);
        self.realm
            .set_property(wrap_proto, "return", NanBox::handle(wr.to_raw()));
        self.realm.mark_hidden(wrap_proto, "return");
        // `%ConcatIteratorPrototype%` — the prototype of an `Iterator.concat` result.
        let concat_proto = self.realm.new_object_with_proto(Some(iter_proto));
        let cn = self.realm.new_native(N_ITER_CONCAT_NEXT);
        self.install_fn_name_length(cn, "next", 0);
        self.realm
            .set_property(concat_proto, "next", NanBox::handle(cn.to_raw()));
        self.realm.mark_hidden(concat_proto, "next");
        let cr = self.realm.new_native(N_ITER_CONCAT_RETURN);
        self.install_fn_name_length(cr, "return", 0);
        self.realm
            .set_property(concat_proto, "return", NanBox::handle(cr.to_raw()));
        self.realm.mark_hidden(concat_proto, "return");
        let ctag = self.new_str("Iterator Helper");
        self.realm.set_property(concat_proto, &tt_key, ctag);
        self.realm.mark_hidden(concat_proto, &tt_key);
        self.realm.set_readonly_property(concat_proto, &tt_key);
        // `%ZipIteratorPrototype%` — the prototype of an `Iterator.zip`/`zipKeyed`
        // result.
        let zip_proto = self.realm.new_object_with_proto(Some(iter_proto));
        let zn = self.realm.new_native(N_ITER_ZIP_NEXT);
        self.install_fn_name_length(zn, "next", 0);
        self.realm
            .set_property(zip_proto, "next", NanBox::handle(zn.to_raw()));
        self.realm.mark_hidden(zip_proto, "next");
        let zr = self.realm.new_native(N_ITER_ZIP_RETURN);
        self.install_fn_name_length(zr, "return", 0);
        self.realm
            .set_property(zip_proto, "return", NanBox::handle(zr.to_raw()));
        self.realm.mark_hidden(zip_proto, "return");
        let ztag = self.new_str("Iterator Helper");
        self.realm.set_property(zip_proto, &tt_key, ztag);
        self.realm.mark_hidden(zip_proto, &tt_key);
        self.realm.set_readonly_property(zip_proto, &tt_key);
        self.realm.set_hidden_property(
            iterator_ctor,
            ITER_ZIP_PROTO_SLOT,
            NanBox::handle(zip_proto.to_raw()),
        );
        // Stash the three helper prototypes as hidden slots on the Iterator
        // constructor so the helper-building code can retrieve them.
        self.realm.set_hidden_property(
            iterator_ctor,
            ITER_HELPER_PROTO_SLOT,
            NanBox::handle(helper_proto.to_raw()),
        );
        self.realm.set_hidden_property(
            iterator_ctor,
            ITER_WRAP_PROTO_SLOT,
            NanBox::handle(wrap_proto.to_raw()),
        );
        self.realm.set_hidden_property(
            iterator_ctor,
            ITER_CONCAT_PROTO_SLOT,
            NanBox::handle(concat_proto.to_raw()),
        );
        self.current
            .declare("Iterator", NanBox::handle(iterator_ctor.to_raw()));
        // The `WebAssembly` namespace, backed by the in-house WASM engine
        // (`wasm_rt`). `validate(bytes)` decodes a module and reports whether it
        // is well-formed.
        install_namespace(
            self,
            "WebAssembly",
            &[
                ("validate", N_WASM_VALIDATE),
                ("instantiate", N_WASM_INSTANTIATE),
                ("Module", N_WASM_MODULE),
                ("Instance", N_WASM_INSTANCE),
                ("compile", N_WASM_COMPILE),
                ("compileStreaming", N_WASM_COMPILE_STREAMING),
                ("instantiateStreaming", N_WASM_INSTANTIATE_STREAMING),
                ("Global", N_WASM_GLOBAL),
                ("Memory", N_WASM_MEMORY),
                ("Table", N_WASM_TABLE),
                ("Tag", N_WASM_TAG),
                ("Exception", N_WASM_EXCEPTION),
                ("CompileError", N_WASM_COMPILE_ERROR),
                ("LinkError", N_WASM_LINK_ERROR),
                ("RuntimeError", N_WASM_RUNTIME_ERROR),
                ("SuspendError", N_WASM_SUSPEND_ERROR),
                ("promising", N_WASM_PROMISING),
                ("Suspending", N_WASM_SUSPENDING),
                ("Function", N_WASM_FUNCTION),
            ],
        );
        // A minimal `Object.prototype` carrying the methods commonly invoked via
        // `Object.prototype.<m>.call(x)`. The receiver arrives as `this`.
        let obj_proto = self.realm.new_object();
        // `%Object.prototype%.[[Prototype]]` is **null** (20.1.3). `new_object`
        // links `default_object_proto`, which in a `$262.createRealm()` realm still
        // points at the *parent* realm's `Object.prototype` at this point — leaving
        // it would chain the child realm's whole object graph onto the parent's.
        self.realm.set_object_proto(obj_proto, None);
        // `constructor` is the first own key (filled below, once `Object`'s
        // `prototype` is linked).
        self.realm
            .set_hidden_property(obj_proto, "constructor", NanBox::undefined());
        for (name, id, arity) in [
            ("toString", N_OBJ_PROTO_TOSTRING, 0u32),
            ("toLocaleString", N_OBJ_PROTO_TOLOCALESTRING, 0),
            ("valueOf", N_OBJ_PROTO_VALUEOF, 0),
            ("hasOwnProperty", N_OBJ_PROTO_HASOWN, 1),
            ("isPrototypeOf", N_OBJ_PROTO_ISPROTOTYPEOF, 1),
            ("propertyIsEnumerable", N_OBJ_PROTO_PROPISENUM, 1),
            // Annex B legacy accessor-manipulation methods.
            ("__defineGetter__", N_OBJ_DEFINE_GETTER, 2),
            ("__defineSetter__", N_OBJ_DEFINE_SETTER, 2),
            ("__lookupGetter__", N_OBJ_LOOKUP_GETTER, 1),
            ("__lookupSetter__", N_OBJ_LOOKUP_SETTER, 1),
        ] {
            let f = self.realm.new_native(id);
            self.install_fn_name_length(f, name, arity);
            self.realm
                .set_property(obj_proto, name, NanBox::handle(f.to_raw()));
            // Non-enumerable, so inheriting objects don't surface them in for-in /
            // Object.keys.
            self.realm.mark_hidden(obj_proto, name);
        }
        // `Object.prototype.__proto__` (Annex B): an accessor pair
        // `{ enumerable: false, configurable: true }` whose getter is the object's
        // `[[GetPrototypeOf]]` and whose setter is `[[SetPrototypeOf]]`.
        {
            let getter = self.realm.new_native(N_OBJ_PROTO_GET);
            self.install_fn_name_length(getter, "get __proto__", 0);
            let setter = self.realm.new_native(N_OBJ_PROTO_SET);
            self.install_fn_name_length(setter, "set __proto__", 1);
            self.realm.define_accessor(
                obj_proto,
                "__proto__",
                NanBox::handle(getter.to_raw()),
                NanBox::handle(setter.to_raw()),
            );
            self.realm.mark_hidden(obj_proto, "__proto__");
        }
        if let Some(obj_ns) = self
            .current
            .get("Object")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            self.realm
                .set_property(obj_ns, "prototype", NanBox::handle(obj_proto.to_raw()));
            // `Object.prototype` is `{ writable:false, enumerable:false,
            // configurable:false }` like every built-in constructor's `prototype`.
            self.realm.mark_hidden(obj_ns, "prototype");
            self.realm.set_readonly_property(obj_ns, "prototype");
            self.realm
                .set_non_configurable_property(obj_ns, "prototype");
            // `({}).constructor === Object` (non-enumerable, inherited via the
            // default object prototype), and `Object.name === "Object"`.
            self.realm.set_hidden_property(
                obj_proto,
                "constructor",
                NanBox::handle(obj_ns.to_raw()),
            );
            let name = self.new_str("Object");
            self.realm.set_hidden_property(obj_ns, "name", name);
            self.realm.set_readonly_property(obj_ns, "name");
        }
        // `<Ctor>.prototype` as a real object whose methods are first-class values
        // that dispatch on their `this`, so the classic `Array.prototype.slice.call`
        // / `String.prototype.X.call` / `Function.prototype.bind.call` idioms work.
        self.setup_first_class_prototype("Array", ARRAY_PROTO_METHODS);
        // Record `%Array.prototype%` as the default `[[Prototype]]` of every dense
        // array (so `Object.getPrototypeOf([])`, `[] instanceof Array`, and
        // `"push" in []` resolve through the chain).
        if let Some(arr_proto) = self
            .current
            .get("Array")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_array_proto_intrinsic(arr_proto);
            // `Array.prototype[Symbol.iterator]` is the *same* function object as
            // `Array.prototype.values` (per spec), so `[][Symbol.iterator] ===
            // [].values` and the `arguments` object's iterator matches
            // `[][Symbol.iterator]`. Installed as a non-enumerable own property.
            if let Some(values) = self.realm.get_property(arr_proto, "values") {
                let iter_sym = self.well_known_symbol("iterator");
                let iter_key = self.member_key(iter_sym);
                self.realm.set_hidden_property(arr_proto, &iter_key, values);
                self.realm
                    .set_hidden_property(arr_proto, ARRAY_VALUES_INTRINSIC, values);
                // Recorded for the bytecode VM's by-index array iteration.
                if let Some(vh) = values.as_handle().map(Handle::from_raw) {
                    let ai = self.realm.vm_array_iter_mut();
                    ai.values_fns.push(vh);
                    ai.iter_key = Some(iter_key.into());
                }
            }
        }
        // `Array.prototype[Symbol.unscopables]` — a null-prototype object whose
        // own enumerable data properties (all `true`) name the methods excluded
        // from `with` statement scope. The property itself is non-enumerable,
        // non-writable, configurable.
        if let Some(arr_proto) = self
            .current
            .get("Array")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            let unscopables = self.realm.new_object_with_proto(None);
            for name in [
                "at",
                "copyWithin",
                "entries",
                "fill",
                "find",
                "findIndex",
                "findLast",
                "findLastIndex",
                "flat",
                "flatMap",
                "includes",
                "keys",
                "toReversed",
                "toSorted",
                "toSpliced",
                "values",
            ] {
                self.realm
                    .set_property(unscopables, name, NanBox::boolean(true));
            }
            let sym = self.well_known_symbol("unscopables");
            let key = self.member_key(sym);
            self.realm
                .set_property(arr_proto, &key, NanBox::handle(unscopables.to_raw()));
            self.realm.mark_hidden(arr_proto, &key);
            self.realm.set_readonly_property(arr_proto, &key);
        }
        self.setup_first_class_prototype_id("String", STRING_PROTO_METHODS, N_STRING_PROTO_FN);
        // Annex B.2.3: `String.prototype.trimLeft`/`trimRight` are the *same*
        // function objects as `trimStart`/`trimEnd` (`===`-identical, and their
        // `name` is "trimStart"/"trimEnd"). Install the shared handles as
        // additional writable/configurable, non-enumerable data properties.
        if let Some(str_proto) = self
            .current
            .get("String")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|s| self.realm.get_property(s, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            for (alias, original) in [("trimLeft", "trimStart"), ("trimRight", "trimEnd")] {
                if let Some(f) = self.realm.get_property(str_proto, original) {
                    self.realm.set_property(str_proto, alias, f);
                    self.realm.mark_hidden(str_proto, alias);
                }
            }
            // `String.prototype[Symbol.iterator]` — a real own function property
            // (writable, non-enumerable, configurable) so it is observable to
            // `getOwnPropertyDescriptor`/`verifyProperty`, has `length` 0 and
            // `name` "[Symbol.iterator]", and is not a constructor.
            let str_iter = self.realm.new_native(N_STRING_PROTO_ITER);
            self.install_fn_name_length(str_iter, "[Symbol.iterator]", 0);
            let iter_sym = self.well_known_symbol("iterator");
            let iter_key = self.member_key(iter_sym);
            self.realm
                .set_property(str_proto, &iter_key, NanBox::handle(str_iter.to_raw()));
            self.realm.mark_hidden(str_proto, &iter_key);
            // Register as the intrinsic `[[Prototype]]` of String primitives, so a
            // user-added `String.prototype` property/accessor is reachable from a
            // primitive receiver (`"s".foo`).
            self.realm.set_string_proto_intrinsic(str_proto);
        }
        self.setup_first_class_prototype_id("Number", NUMBER_PROTO_METHODS, N_NUMBER_PROTO_FN);
        // `Number.prototype.toString ( [ radix ] )` has `length` 1 (the generic
        // `builtin_method_arity` maps "toString" to 0, which is right for
        // Object/Array/Date but not Number). Override just this method's length.
        if let Some(num_proto) = self
            .current
            .get("Number")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
            && let Some(ts) = self
                .realm
                .get_property(num_proto, "toString")
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
        {
            self.install_fn_name_length(ts, "toString", 1);
        }
        // The `Number` numeric constants are own data properties of the
        // constructor with the built-in attributes `{ writable: false,
        // enumerable: false, configurable: false }` (so `hasOwnProperty` and
        // `verifyProperty` see them).
        if let Some(num_ctor) = self
            .current
            .get("Number")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            let consts: &[(&str, f64)] = &[
                ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
                ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
                ("MAX_VALUE", f64::MAX),
                ("MIN_VALUE", f64::from_bits(1)),
                ("EPSILON", f64::EPSILON),
                ("POSITIVE_INFINITY", f64::INFINITY),
                ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
                ("NaN", f64::NAN),
            ];
            for &(name, value) in consts {
                self.realm
                    .set_property(num_ctor, name, NanBox::number(value));
                self.realm.mark_hidden(num_ctor, name);
                self.realm.set_readonly_property(num_ctor, name);
                self.realm.set_non_configurable_property(num_ctor, name);
            }
        }
        self.setup_first_class_prototype_id("Boolean", BOOLEAN_PROTO_METHODS, N_BOOLEAN_PROTO_FN);
        let proto_of = |this: &Self, ctor: &str| {
            this.current
                .get(ctor)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
                .and_then(|c| this.realm.get_property(c, "prototype"))
                .and_then(|p| p.as_handle())
                .map(Handle::from_raw)
        };
        let (num_proto, bool_proto) = (proto_of(self, "Number"), proto_of(self, "Boolean"));
        self.realm
            .set_number_boolean_proto_intrinsics(num_proto, bool_proto);
        // `Number.prototype`/`Boolean.prototype`/`String.prototype` are themselves
        // wrapper objects with a default `[[NumberData]]`/`[[BooleanData]]`/
        // `[[StringData]]` (`+0`, `false`, `""`). They carry the matching
        // `PRIM_WRAP` so `Number.prototype.valueOf()` is `0` and
        // `Object.prototype.toString.call(Number.prototype)` is `"[object Number]"`.
        for (ctor, prim, id) in [
            ("Number", NanBox::number(0.0), N_NUMBER),
            ("Boolean", NanBox::boolean(false), N_BOOLEAN),
            // `String.prototype` is itself a String exotic object with
            // `[[StringData]] = ""` — so `String.prototype.valueOf()` /
            // `.toString()` return `""` (thisStringValue succeeds) and
            // `Object.prototype.toString.call(String.prototype)` is
            // `"[object String]"`. The boxed value is the empty string.
            ("String", NanBox::undefined(), N_STRING),
        ] {
            if let Some(proto) = self
                .current
                .get(ctor)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
                .and_then(|c| self.realm.get_property(c, "prototype"))
                .and_then(|p| p.as_handle())
                .map(Handle::from_raw)
            {
                // The empty-string box must be a real String cell (not the
                // `undefined` placeholder used to name the arm) so `string_value`
                // recovers `""`.
                let prim = if id == N_STRING {
                    NanBox::handle(self.realm.new_string("").to_raw())
                } else {
                    prim
                };
                self.realm.set_hidden_property(proto, PRIM_WRAP, prim);
                self.realm.set_hidden_property(
                    proto,
                    PRIM_WRAP_TYPE,
                    NanBox::number(f64::from(id)),
                );
            }
        }
        self.setup_first_class_prototype_id("BigInt", BIGINT_PROTO_METHODS, N_BIGINT_PROTO_FN);
        self.setup_first_class_prototype_id("Date", DATE_PROTO_METHODS, N_DATE_PROTO_FN);
        // Annex B.2.4: `Date.prototype.toGMTString` is the *same* function object
        // as `toUTCString` (`===`-identical), installed as a writable,
        // configurable, non-enumerable data property.
        if let Some(date_proto) = self
            .current
            .get("Date")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|d| self.realm.get_property(d, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
            && let Some(f) = self.realm.get_property(date_proto, "toUTCString")
        {
            self.realm.set_property(date_proto, "toGMTString", f);
            self.realm.mark_hidden(date_proto, "toGMTString");
        }
        // `Date.prototype[Symbol.toPrimitive]` — a method (length 1) keyed by the
        // well-known symbol, `{ writable: false, enumerable: false,
        // configurable: true }`.
        if let Some(date_proto) = self
            .current
            .get("Date")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            let f = self.new_named_native("[Symbol.toPrimitive]", N_DATE_TO_PRIMITIVE);
            self.install_fn_name_length(f, "[Symbol.toPrimitive]", 1);
            let sym = self.well_known_symbol("toPrimitive");
            let key = self.member_key(sym);
            self.realm
                .set_property(date_proto, &key, NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(date_proto, &key);
            self.realm.set_readonly_property(date_proto, &key);
            // `Date.prototype.toJSON` is a *generic* method (callable on any
            // object), so it is a plain named native rather than a Date-validating
            // first-class prototype method.
            let to_json = self.new_named_native("toJSON", N_DATE_TO_JSON);
            self.install_fn_name_length(to_json, "toJSON", 1);
            self.realm
                .set_property(date_proto, "toJSON", NanBox::handle(to_json.to_raw()));
            self.realm.mark_hidden(date_proto, "toJSON");
        }
        // `BigInt.prototype[Symbol.toStringTag]` is the string "BigInt", an own data
        // property `{writable:false, enumerable:false, configurable:true}`. Being
        // configurable, it can be redefined (e.g. tests overwrite it with a non-string
        // to verify `Object.prototype.toString` ignores non-string tags).
        if let Some(bi_proto) = self
            .current
            .get("BigInt")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|f| self.realm.get_property(f, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            let tag_sym = self.well_known_symbol("toStringTag");
            let tag_key = self.member_key(tag_sym);
            let tag_val = self.new_str("BigInt");
            self.realm.set_property(bi_proto, &tag_key, tag_val);
            self.realm.mark_hidden(bi_proto, &tag_key);
            self.realm.set_readonly_property(bi_proto, &tag_key);
            // Record `%BigInt.prototype%` as the `[[Prototype]]` of every BigInt
            // primitive, so a property read on `1n` (e.g. `@@toStringTag`,
            // `toString`, `valueOf`) resolves through the chain.
            self.realm.set_bigint_proto_intrinsic(bi_proto);
        }
        self.setup_regexp_prototype();
        self.setup_first_class_prototype("Function", FUNCTION_PROTO_METHODS);
        // Replace `Function.prototype.toString` with a *dedicated*-id native so it
        // is not confused with `Array.prototype.toString` when invoked indirectly
        // (both otherwise share `N_ARRAY_PROTO_FN`). Direct `fn.toString()` is
        // intercepted by the method-name shortcut; this value is what a `.call` /
        // `.apply` / ToPrimitive / `String(fn)` reaches.
        if let Some(func_proto) = self
            .current
            .get("Function")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|f| self.realm.get_property(f, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            let ts = self.new_named_native("toString", N_FUNCTION_TO_STRING);
            self.install_fn_name_length(ts, "toString", 0);
            self.realm
                .set_property(func_proto, "toString", NanBox::handle(ts.to_raw()));
            self.realm.mark_hidden(func_proto, "toString");
        }
        // Record `%Function.prototype%` as the default `[[Prototype]]` of every
        // ordinary/native callable (so `Object.getPrototypeOf(fn)` resolves to it
        // instead of `null`).
        if let Some(func_proto) = self
            .current
            .get("Function")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|f| self.realm.get_property(f, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_function_proto_intrinsic(func_proto);
            // (Its `name`/`length` were installed with the prototype, by
            // `setup_first_class_prototype_id`.)
            self.install_poisoned_caller_arguments(func_proto);
            // `Function.prototype[Symbol.hasInstance]` — OrdinaryHasInstance,
            // non-writable, non-enumerable, non-configurable (a first-class
            // native so `instanceof` and explicit `.call` both work).
            let hi_handle = self.realm.new_native(N_FN_HAS_INSTANCE);
            self.install_fn_name_length(hi_handle, "[Symbol.hasInstance]", 1);
            let has_instance = NanBox::handle(hi_handle.to_raw());
            let sym = self.well_known_symbol("hasInstance");
            let key = self.member_key(sym);
            self.realm
                .set_hidden_property(func_proto, &key, has_instance);
            self.realm.set_readonly_property(func_proto, &key);
            self.realm.set_non_configurable_property(func_proto, &key);
            self.realm.set_has_instance_key(&key);
            let tp = self.well_known_symbol("toPrimitive");
            let tp_key = self.member_key(tp);
            self.realm.set_to_primitive_key(&tp_key);
        }
        self.setup_first_class_prototype_id("Set", SET_PROTO_METHODS, N_SET_PROTO_FN);
        self.setup_first_class_prototype_id("Map", MAP_PROTO_METHODS, N_MAP_PROTO_FN);
        self.setup_first_class_prototype_id("WeakMap", WEAKMAP_PROTO_METHODS, N_WEAKMAP_PROTO_FN);
        self.setup_first_class_prototype_id("WeakSet", WEAKSET_PROTO_METHODS, N_WEAKSET_PROTO_FN);
        // Per spec, `Set.prototype.keys` is the *same* function object as
        // `Set.prototype.values`, and `Set.prototype[Symbol.iterator]` is also
        // that same object. Likewise `Map.prototype[Symbol.iterator]` is the
        // same object as `Map.prototype.entries`. Install the shared handles so
        // the `===` identity holds (writable, configurable, non-enumerable).
        if let Some(set_proto) = self
            .current
            .get("Set")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
            && let Some(values) = self.realm.get_property(set_proto, "values")
        {
            self.realm.set_property(set_proto, "keys", values);
            self.realm.mark_hidden(set_proto, "keys");
            let iter_sym = self.well_known_symbol("iterator");
            let iter_key = self.member_key(iter_sym);
            self.realm.set_hidden_property(set_proto, &iter_key, values);
        }
        if let Some(map_proto) = self
            .current
            .get("Map")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
            && let Some(entries) = self.realm.get_property(map_proto, "entries")
        {
            let iter_sym = self.well_known_symbol("iterator");
            let iter_key = self.member_key(iter_sym);
            self.realm
                .set_hidden_property(map_proto, &iter_key, entries);
        }
        // `WeakRef.prototype.deref` and `FinalizationRegistry.prototype.{register,
        // unregister}` — direct-id, brand-checking natives. Instances link to these
        // prototypes (see the `construct` arms).
        self.setup_direct_prototype("WeakRef", &[("deref", N_WEAKREF_DEREF)]);
        self.setup_direct_prototype(
            "FinalizationRegistry",
            &[
                ("register", N_FINREG_REGISTER),
                ("unregister", N_FINREG_UNREGISTER),
            ],
        );
        // `Promise.prototype` (then/catch/finally) — so `Promise.prototype.then`
        // is readable / detachable and `Promise.prototype[Symbol.toStringTag]`
        // exists. Promise instances link to it below.
        self.setup_first_class_prototype("Promise", PROMISE_PROTO_METHODS);
        // Capture `%Promise.prototype%` now, while the `Promise` binding is still
        // the intrinsic: every engine-created promise links to *this*, so
        // overwriting the global `Promise` cannot change what `import()`, an async
        // function, or a reaction job hands back.
        if let Some(proto) = self.intrinsic_proto("Promise") {
            self.realm.set_promise_proto_intrinsic(proto);
        }
        // `Ctor.prototype[Symbol.toStringTag]` — a non-enumerable, non-writable,
        // configurable string. (`Object.prototype.toString` reads it.)
        self.install_proto_to_string_tag("Set", "Set");
        self.install_proto_to_string_tag("Map", "Map");
        // `Map.prototype.size`/`Set.prototype.size` accessors + `[Symbol.species]`.
        self.install_collection_accessors("Map", N_MAP_SIZE);
        self.install_collection_accessors("Set", N_SET_SIZE);
        // `get Array[Symbol.species]` — the shared species getter returns `this`
        // (the receiver constructor). `{ get, set: undefined, enumerable: false,
        // configurable: true }` per ECMA-262 23.1.2.5.
        self.install_ctor_species("Array");
        // `get Promise[Symbol.species]` → `this`, so `Promise[Symbol.species]` is
        // `Promise` and a subclass inherits it (`class P extends Promise {}` →
        // `P[Symbol.species] === P`), which is what `then`/combinators use as the
        // dependent-promise constructor (SpeciesConstructor).
        self.install_ctor_species("Promise");
        self.capture_promise_intrinsics();
        // `get ArrayBuffer[Symbol.species]` → `this`, used by
        // `ArrayBuffer.prototype.slice` (SpeciesConstructor). TypedArrays inherit
        // theirs from the shared `%TypedArray%` intrinsic.
        self.install_ctor_species("ArrayBuffer");
        // …and `get SharedArrayBuffer[Symbol.species]` (25.2.4.2), likewise.
        self.install_ctor_species("SharedArrayBuffer");
        // `SharedArrayBuffer.prototype` was made before `Object.prototype`
        // existed: link it now (its `[[Prototype]]` is %Object.prototype%).
        if let Some(sab_proto) = self
            .current
            .get("SharedArrayBuffer")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
            && self.realm.object_proto(sab_proto).is_none()
        {
            let op = self.object_prototype();
            self.realm.set_object_proto(sab_proto, op);
        }
        self.install_temporal();
        self.install_proto_to_string_tag("WeakMap", "WeakMap");
        self.install_proto_to_string_tag("WeakSet", "WeakSet");
        self.install_proto_to_string_tag("Promise", "Promise");
        self.install_proto_to_string_tag("WeakRef", "WeakRef");
        self.install_proto_to_string_tag("FinalizationRegistry", "FinalizationRegistry");
        // `Symbol.prototype` — a real object carrying brand-checking methods.
        // Symbol PRIMITIVE behavior (`.description`/`.toString()`/`typeof`/keys)
        // keeps flowing through the existing fast paths in `read_member` /
        // `call_method`; this prototype makes `Symbol.prototype`,
        // `Object.getPrototypeOf(Symbol())`, and detached-method `.call(sym)` work.
        if let Some(sym_ctor) = self
            .current
            .get("Symbol")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            // `prototype` is the constructor's third own key (filled below).
            self.reserve_ctor_prototype(sym_ctor);
            // The well-known symbols are own data properties of `%Symbol%` with
            // attributes { writable:false, enumerable:false, configurable:false }.
            for name in [
                "iterator",
                "asyncIterator",
                "match",
                "matchAll",
                "replace",
                "search",
                "split",
                "hasInstance",
                "isConcatSpreadable",
                "species",
                "toPrimitive",
                "toStringTag",
                "unscopables",
                "dispose",
                "asyncDispose",
                "metadata",
            ] {
                let sym = self.well_known_symbol(name);
                self.realm.set_property(sym_ctor, name, sym);
                self.realm.mark_hidden(sym_ctor, name);
                self.realm.set_readonly_property(sym_ctor, name);
                self.realm.set_non_configurable_property(sym_ctor, name);
            }
            let proto = self.realm.new_object_with_proto(Some(obj_proto));
            // `constructor` — { writable:true, enumerable:false, configurable:true },
            // the first own key.
            self.realm
                .set_hidden_property(proto, "constructor", NanBox::handle(sym_ctor.to_raw()));
            // `toString` / `valueOf` — { writable:true, enumerable:false, configurable:true }.
            for (name, nid) in [
                ("toString", N_SYMBOL_PROTO_TOSTRING),
                ("valueOf", N_SYMBOL_PROTO_VALUEOF),
            ] {
                let f = self.new_named_native(name, nid);
                self.realm
                    .set_property(proto, name, NanBox::handle(f.to_raw()));
                self.realm.mark_hidden(proto, name);
            }
            // `get description` — accessor, { enumerable:false, configurable:true }, no setter.
            let desc_get = self.new_named_native("get description", N_SYMBOL_PROTO_DESC_GET);
            self.realm.define_accessor(
                proto,
                "description",
                NanBox::handle(desc_get.to_raw()),
                NanBox::undefined(),
            );
            self.realm.mark_hidden(proto, "description");
            // `[Symbol.toPrimitive]` — { writable:false, enumerable:false, configurable:true }.
            let to_prim = self.new_named_native("[Symbol.toPrimitive]", N_SYMBOL_PROTO_TOPRIMITIVE);
            let to_prim_sym = self.well_known_symbol("toPrimitive");
            let to_prim_key = self.member_key(to_prim_sym);
            self.realm
                .set_property(proto, &to_prim_key, NanBox::handle(to_prim.to_raw()));
            self.realm.mark_hidden(proto, &to_prim_key);
            self.realm.set_readonly_property(proto, &to_prim_key);
            // `[Symbol.toStringTag]` === "Symbol".
            self.install_to_string_tag(proto, "Symbol");
            // Install on the constructor (read-only, non-enumerable, non-configurable)
            // and register as the intrinsic `[[Prototype]]` of Symbol primitives.
            self.realm
                .set_property(sym_ctor, "prototype", NanBox::handle(proto.to_raw()));
            self.realm.mark_hidden(sym_ctor, "prototype");
            self.realm.set_readonly_property(sym_ctor, "prototype");
            self.realm
                .set_non_configurable_property(sym_ctor, "prototype");
            self.realm.set_symbol_proto_intrinsic(proto);
        }
        // Namespace objects carry their own `[Symbol.toStringTag]` value (not on a
        // prototype): `Reflect`/`JSON`/`Math` → `[object Reflect|JSON|Math]`.
        for (ns_name, tag) in [
            ("Reflect", "Reflect"),
            ("JSON", "JSON"),
            ("Math", "Math"),
            ("Atomics", "Atomics"),
            ("Intl", "Intl"),
        ] {
            if let Some(ns) = self
                .current
                .get(ns_name)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            {
                self.install_to_string_tag(ns, tag);
                // These namespace objects were created (via `install_namespace`)
                // before `Object.prototype` existed, so link them now — their
                // `[[Prototype]]` is `%Object.prototype%` (an ordinary object).
                self.realm.set_object_proto(ns, Some(obj_proto));
            }
        }
        // `console` is V8's namespace: `[object console]`, whose
        // `[[Prototype]]` is an empty object inheriting `%Object.prototype%`.
        if let Some(c) = self
            .current
            .get("console")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            self.install_to_string_tag(c, "console");
            let base = self.realm.new_object_with_proto(Some(obj_proto));
            self.realm.set_object_proto(c, Some(base));
        }
        // The `WebAssembly` namespace's interface objects: prototypes, accessors,
        // methods and statics (see `wasm.rs`).
        self.wasm_install_js_api(obj_proto);
        // `<ErrorCtor>.prototype` as a real object so `Error.prototype` /
        // `TypeError.prototype` are introspectable (e.g.
        // `Object.create(Error.prototype)`). `Error.prototype` inherits
        // `Object.prototype`; each subclass prototype inherits `Error.prototype`.
        // Each carries non-enumerable `constructor`/`name`/`message` defaults
        // (`Error.prototype.name === "Error"`, `…message === ""`).
        if let Some(error_proto) = self
            .current
            .get("Error")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .map(|ctor| {
                let proto = self.realm.new_object_with_proto(Some(obj_proto));
                self.realm
                    .set_hidden_property(proto, "constructor", NanBox::handle(ctor.to_raw()));
                let nm = self.new_str("Error");
                self.realm.set_property(proto, "name", nm);
                self.realm.mark_hidden(proto, "name");
                let msg = self.new_str("");
                self.realm.set_property(proto, "message", msg);
                self.realm.mark_hidden(proto, "message");
                // `Error.prototype.toString` — its own (non-enumerable) method,
                // distinct from `Object.prototype.toString`: it requires an Object
                // receiver and renders `"name: message"`. Subclass prototypes
                // inherit it through `Error.prototype`.
                let ts = self.new_named_native("toString", N_ERROR_PROTO_TOSTRING);
                self.install_fn_name_length(ts, "toString", 0);
                self.realm
                    .set_property(proto, "toString", NanBox::handle(ts.to_raw()));
                self.realm.mark_hidden(proto, "toString");
                // `Error.prototype.stack` — the error-stack-accessor proposal: an
                // accessor property (`{ enumerable: false, configurable: true }`)
                // with both a getter and a setter. The getter returns an
                // implementation string for a `[[ErrorData]]`-branded receiver,
                // `undefined` for any other object, and throws for a non-object;
                // the setter shadows the accessor with an own data property. The
                // accessor lives only on `Error.prototype`; subclass prototypes
                // (e.g. `TypeError.prototype`) inherit it.
                // `new_named_native` installs `name`/`length` from
                // `builtin_native_arity` (getter 0, setter 1).
                let stack_get = self.new_named_native("get stack", N_ERROR_PROTO_STACK_GET);
                let stack_set = self.new_named_native("set stack", N_ERROR_PROTO_STACK_SET);
                self.realm.define_accessor(
                    proto,
                    "stack",
                    NanBox::handle(stack_get.to_raw()),
                    NanBox::handle(stack_set.to_raw()),
                );
                self.realm.mark_hidden(proto, "stack");
                self.realm
                    .set_property(ctor, "prototype", NanBox::handle(proto.to_raw()));
                self.realm.mark_hidden(ctor, "prototype");
                // A constructor's `.prototype` is { writable:false, configurable:false }.
                self.realm.set_readonly_property(ctor, "prototype");
                self.realm.set_non_configurable_property(ctor, "prototype");
                proto
            })
        {
            // Every standard error subclass that is exposed as a JS global:
            // `Error`'s direct globals (`TypeError`…`AggregateError`) and the
            // separately-registered `URIError`/`EvalError`. Each gets a
            // `.prototype` inheriting `Error.prototype` with a `constructor`
            // back-link and a non-enumerable `name`.
            let mut subclass_names: Vec<&str> = ERROR_NAMES[1..N_GLOBAL_ERROR_COUNT].to_vec();
            subclass_names.push("URIError");
            subclass_names.push("EvalError");
            // The `WebAssembly.*` error subclasses are namespaced rather than global,
            // but they are error constructors like any other and need the same
            // `.prototype` — `instanceof` is the `[[Prototype]]`-chain walk, so
            // without one a `CompileError` would be an instance of nothing.
            subclass_names.push("CompileError");
            subclass_names.push("LinkError");
            subclass_names.push("RuntimeError");
            subclass_names.push("SuspendError");
            for name in subclass_names {
                if let Some(ctor) = self
                    .error_ctor_by_name(name)
                    .and_then(|v| v.as_handle())
                    .map(Handle::from_raw)
                {
                    let proto = self.realm.new_object_with_proto(Some(error_proto));
                    self.realm.set_hidden_property(
                        proto,
                        "constructor",
                        NanBox::handle(ctor.to_raw()),
                    );
                    let nm = self.new_str(name);
                    self.realm.set_property(proto, "name", nm);
                    self.realm.mark_hidden(proto, "name");
                    let msg = self.new_str("");
                    self.realm.set_property(proto, "message", msg);
                    self.realm.mark_hidden(proto, "message");
                    self.realm
                        .set_property(ctor, "prototype", NanBox::handle(proto.to_raw()));
                    self.realm.mark_hidden(ctor, "prototype");
                    self.realm.set_readonly_property(ctor, "prototype");
                    self.realm.set_non_configurable_property(ctor, "prototype");
                    // `AggregateError(errors, message)` has `length` 2; the other
                    // error constructors take just `message` (`length` 1).
                    if name == "AggregateError" {
                        self.install_fn_name_length(ctor, "AggregateError", 2);
                    }
                    // `Object.getPrototypeOf(TypeError) === Error` (the subclass
                    // constructor inherits `Error`'s static side).
                    if let Some(error_ctor) = self
                        .current
                        .get("Error")
                        .and_then(|v| v.as_handle())
                        .map(Handle::from_raw)
                    {
                        self.realm.set_native_proto(ctor, error_ctor);
                    }
                }
            }
        }
        // The shared abstract `%TypedArray%` intrinsic constructor and the
        // constructor-side hierarchy that hangs the concrete TA constructors off
        // it (so `Object.getPrototypeOf(Int8Array) === %TypedArray%`).
        self.setup_typed_array_intrinsic(obj_proto);
        // The ES2025 `uint8array-base64` proposal: six `Uint8Array`-specific
        // methods (not on `%TypedArray%.prototype`).
        self.install_uint8array_base64();
        // Static methods that are otherwise call-only (readable for feature detection).
        self.setup_static_methods(
            "Promise",
            &[
                "resolve",
                "reject",
                "all",
                "race",
                "allSettled",
                "any",
                "allKeyed",
                "allSettledKeyed",
                "withResolvers",
                "try",
            ],
        );
        self.setup_static_methods("Map", &["groupBy"]);
        self.setup_static_methods(
            "Number",
            &[
                "isInteger",
                "isFinite",
                "isNaN",
                "isSafeInteger",
                "parseFloat",
                "parseInt",
            ],
        );
        // `Number.parseFloat`/`Number.parseInt` are the *same* function objects
        // as the global `parseFloat`/`parseInt` (ECMA-262 21.1.2.12/13), so
        // `Number.parseFloat === parseFloat`. Overwrite the freshly-installed
        // static-method wrappers with the shared global handles.
        if let Some(num) = self
            .current
            .get("Number")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            for name in ["parseFloat", "parseInt"] {
                if let Some(g) = self.current.get(name) {
                    self.realm.set_property(num, name, g);
                    self.realm.mark_hidden(num, name);
                }
            }
        }
        self.setup_static_methods("String", &["fromCharCode", "fromCodePoint", "raw"]);
        self.setup_static_methods("Symbol", &["for", "keyFor"]);
        self.setup_static_methods("Date", &["now", "parse", "UTC"]);
        self.setup_static_methods("BigInt", &["asIntN", "asUintN"]);
        // `Proxy.revocable` is a readable own function property (name "revocable",
        // length 2, non-constructor) that routes back through `call_method`.
        self.setup_static_methods("Proxy", &["revocable"]);
        // `Object`/`Array`/`Reflect` are modeled as namespace objects (their call
        // behavior is special-cased) rather than native-function cells, so they
        // miss the function `name`/`length` synthesis. Install those own data
        // properties explicitly with the built-in attributes
        // `{ writable: false, enumerable: false, configurable: true }` so
        // `verifyProperty` on e.g. `Object.length`/`Array.name` matches the spec.
        // (`Object.name` was already installed above.) `Object.length === 1`,
        // `Array.length === 1`.
        // `Reflect` is NOT in this list: it is an ordinary (non-callable) namespace
        // object whose only own properties are the 13 methods and `@@toStringTag` —
        // it has no `name` and no `length`.
        if let Some(h) = self.current.get("Array").and_then(NanBox::as_handle) {
            let h = Handle::from_raw(h);
            let nv = self.new_str("Array");
            self.realm.set_hidden_property(h, "name", nv);
            self.realm.set_readonly_property(h, "name");
        }
        // The callable namespace constructors `Object` and `Array` declare a
        // single parameter; `Reflect` is a non-callable namespace (no `length`).
        for ctor in ["Object", "Array"] {
            if let Some(h) = self.current.get(ctor).and_then(NanBox::as_handle) {
                let h = Handle::from_raw(h);
                self.realm
                    .set_hidden_property(h, "length", NanBox::number(1.0));
                self.realm.set_readonly_property(h, "length");
            }
        }
        // Newly-created plain objects now inherit from `Object.prototype`.
        self.realm.set_default_object_proto(obj_proto);
        // `%IteratorPrototype%` was created before *this realm's* `Object.prototype`
        // existed, so its `[[Prototype]]` is either null (main realm) or — in a
        // `$262.createRealm()` realm built while `default_object_proto` still points
        // at the *previous* realm — that other realm's `Object.prototype`. Per spec
        // it is *this* realm's `%Object.prototype%` (25.1.2.1) — link it now
        // (unconditionally, so a created realm's iterator chain does not leak the
        // parent realm's `Object.prototype`) so every iterator (array/string/map/set/
        // regexp/generator, and any object inheriting `%IteratorPrototype%`) inherits
        // this realm's `toString`/`valueOf`. Without this, ToPrimitive on an iterator
        // (e.g. a generator object used as a computed property key) throws "Cannot
        // convert object to primitive value" instead of yielding "[object <Tag>]",
        // and a cross-realm `iter instanceof otherRealm.Object` is wrong.
        if let Some(iter_proto) = self
            .current
            .get("Iterator")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_object_proto(iter_proto, Some(obj_proto));
        }
        // Build the real `.prototype` objects (with branded methods/accessors,
        // `constructor`, and `[Symbol.toStringTag]`) for every `Intl` service
        // constructor — `Object.prototype` now exists, so the prototypes inherit it.
        self.install_intl_prototypes();
        // The ES2025 explicit-resource-management classes (`DisposableStack`,
        // `AsyncDisposableStack`) and the `ShadowRealm` constructor — each a real
        // branded constructor with a `.prototype` (so they appear on `globalThis`
        // and inherit `Object.prototype`).
        self.install_resource_management();
        // `globalThis`: an object mirroring the global bindings, referencing
        // itself. Reads like `globalThis.Math` and `globalThis.globalThis` work.
        // Every standard global (constructors, namespaces, functions) is a
        // *non-enumerable*, writable, configurable own property of the global
        // object (per spec — `Object.getOwnPropertyDescriptor(globalThis, "Array")`
        // is `{ writable, configurable, enumerable: false }`), so the mirror is
        // built from the live root-scope bindings and each is marked hidden.
        let global = self.realm.new_object();
        // Writes to a global object also reach the global bindings: never
        // inline; and its own keys decide how a global write behaves, which the
        // compiled tier's global binding cache tracks.
        self.realm.add_jit_flags(
            global,
            crate::object::JIT_FLAG_NO_INLINE_SET | crate::object::JIT_FLAG_GLOBAL,
        );
        let bindings = self.global_scope.local_bindings();
        // Each binding, and each object's intrinsic copy: some 150
        // non-enumerable keys, past the dictionary threshold, so the object
        // is built as the dictionary it would become.
        let intrinsic: Vec<(String, NanBox)> = bindings
            .iter()
            .filter(|(_, value, _)| self.is_object_value(*value))
            .map(|(name, value, _)| {
                // (Not `format!`: some 150 of these per realm boot.)
                let mut key = String::with_capacity(INTRINSIC_GLOBAL_PREFIX.len() + name.len());
                key.push_str(INTRINSIC_GLOBAL_PREFIX);
                key.push_str(name);
                (key, *value)
            })
            .collect();
        let mut entries: Vec<(&str, NanBox)> = Vec::with_capacity(bindings.len() + intrinsic.len());
        let mut copies = intrinsic.iter();
        for (name, value, _is_const) in &bindings {
            entries.push((name, *value));
            if self.is_object_value(*value)
                && let Some((key, v)) = copies.next()
            {
                entries.push((key, *v));
            }
        }
        if !self.realm.init_hidden_dictionary(global, &entries) {
            for (key, value) in entries {
                self.realm.set_property(global, key, value);
                self.realm.mark_hidden(global, key);
            }
        }
        // `NaN`, `Infinity`, `undefined` are `{ writable: false, enumerable: false,
        // configurable: false }` value properties of the global object.
        for (name, value) in [
            ("NaN", NanBox::number(f64::NAN)),
            ("Infinity", NanBox::number(f64::INFINITY)),
            ("undefined", NanBox::undefined()),
        ] {
            self.realm.set_property(global, name, value);
            self.realm.mark_hidden(global, name);
            self.realm.set_readonly_property(global, name);
            self.realm.set_non_configurable_property(global, name);
        }
        let gbox = NanBox::handle(global.to_raw());
        self.realm.set_property(global, "globalThis", gbox);
        self.realm.mark_hidden(global, "globalThis");
        self.current.declare("globalThis", gbox);
        // The realm's own record of its global object, which (unlike the
        // writable `globalThis` binding) no script can rebind: it tells
        // `intrinsic_global` the captured intrinsics are this realm's.
        self.current.declare(INTRINSIC_GLOBAL_OWNER, gbox);
        self.global_this = gbox;
        // `%ArrayIteratorPrototype%` up front, not on the first array
        // iteration: the bytecode VM's by-index `for-of` needs its `next`
        // to recognize an array iterator, so a program's first loop over an
        // array (often its longest) otherwise ran the generic protocol, with
        // a result object per step, to the end.
        self.builtin_iterator_proto("Array Iterator");
        // `%StringIteratorPrototype%` too, for the by-index string `for-of`.
        self.builtin_iterator_proto("String Iterator");
    }

    /// The running realm's intrinsic global `name` (`"Map"`, `"TypeError"`,
    /// …) as captured when the realm's globals were installed — unaffected by
    /// a script rebinding or deleting that global. Before the capture (while a
    /// realm is still being installed, when `global_this` may still be the
    /// creating realm's) it is the realm's own global binding.
    pub(crate) fn intrinsic_global(&self, name: &str) -> Option<NanBox> {
        self.captured_global(name)
            .or_else(|| self.global_scope.get(name))
    }

    /// The running realm's own (captured) value of the global `name`, which
    /// no script can rebind ([`intrinsic_global`](Self::intrinsic_global)
    /// without its fallback).
    fn captured_global(&self, name: &str) -> Option<NanBox> {
        if let Some(gt) = self.global_this.as_handle().map(Handle::from_raw)
            && self
                .global_scope
                .get(INTRINSIC_GLOBAL_OWNER)
                .and_then(|v| v.as_handle())
                == Some(gt.to_raw())
            && let Some(v) = {
                // The captured key, built on the stack for the usual short name.
                let mut buf = [0u8; 48];
                let (p, n) = (INTRINSIC_GLOBAL_PREFIX.as_bytes(), name.as_bytes());
                match buf.get_mut(..p.len() + n.len()) {
                    Some(key) => {
                        key[..p.len()].copy_from_slice(p);
                        key[p.len()..].copy_from_slice(n);
                        core::str::from_utf8(key)
                            .ok()
                            .and_then(|k| self.realm.get_property(gt, k))
                    }
                    None => self
                        .realm
                        .get_property(gt, &alloc::format!("{INTRINSIC_GLOBAL_PREFIX}{name}")),
                }
            }
        {
            return Some(v);
        }
        None
    }

    /// The running realm's intrinsic constructor of `ERROR_NAMES[idx]` when
    /// it is a captured global (see [`captured_global`](Self::captured_global)),
    /// kept per realm (by its global object) so making an error looks it up
    /// once.
    pub(crate) fn error_ctor_cached(&mut self, idx: usize) -> Option<NanBox> {
        let gt = self.global_this;
        // (The realm's global object is held, so no other takes its place.)
        let same = self
            .error_ctor_cache
            .first()
            .copied()
            .flatten()
            .and_then(|g| self.realm.persistent(g))
            == Some(gt);
        if same
            && let Some(v) = self
                .error_ctor_cache
                .get(idx + 1)
                .copied()
                .flatten()
                .and_then(|slot| self.realm.persistent(slot))
        {
            return Some(v);
        }
        let v = self.captured_global(ERROR_NAMES.get(idx)?)?;
        if !same {
            for slot in self.error_ctor_cache.drain(..).flatten() {
                self.realm.release_persistent(slot);
            }
            let g = self.realm.persist(gt);
            self.error_ctor_cache.resize(ERROR_NAMES.len() + 1, None);
            self.error_ctor_cache[0] = Some(g);
        }
        self.error_ctor_cache[idx + 1] = Some(self.realm.persist(v));
        Some(v)
    }

    /// The global object (`globalThis`) handle, if the realm is initialized.
    pub(crate) fn global_object(&self) -> Option<Handle> {
        self.global_this.as_handle().map(Handle::from_raw)
    }

    /// `HasBinding(name)` for the global environment record's **object** record:
    /// `HasProperty(globalObject, name)`, which walks the prototype chain. So the
    /// members the global object inherits from `%Object.prototype%` — `toString`,
    /// `valueOf`, `hasOwnProperty`, `constructor`, … — are resolvable as bare
    /// identifiers (`typeof toString === "function"`), exactly as in a host engine.
    /// An own-property-only test would report them unresolvable and throw a
    /// ReferenceError.
    ///
    /// Read-side only: it can add resolutions where the engine previously threw,
    /// never divert a name that the lexical scope chain already binds — so a
    /// tampered global cannot displace an intrinsic the engine resolves by name.
    pub(crate) fn global_object_provides(&mut self, name: &str) -> bool {
        match self.global_object() {
            Some(g) => self.has_property(g, name),
            None => false,
        }
    }

    /// Runs `f` with the global environment as the running lexical scope: how
    /// the VM's global-environment references (`LoadGlobal`, `StoreGlobal`,
    /// `TypeofGlobal`, …) resolve. Such a reference belongs to code whose
    /// `[[Environment]]` chain reaches the global environment with nothing in
    /// between, so it must never see the scope that happens to be running
    /// when it is evaluated — a direct eval's or a `with` body's in a caller.
    fn at_global_env<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        if self.current.ptr_eq(&self.global_scope) {
            return f(self);
        }
        let g = self.global_scope.clone();
        let saved = core::mem::replace(&mut self.current, g);
        let r = f(self);
        self.current = saved;
        r
    }

    /// `typeof name` resolved from the running scope: `"undefined"` for an
    /// unresolvable reference (never a `ReferenceError`), else the value's
    /// type.
    pub(crate) fn typeof_ident(
        &mut self,
        name: &str,
    ) -> Result<&'static str, crate::nbvm::HostError> {
        if self.current.get(name).is_none()
            && self.with_binding(name).is_none()
            && !matches!(name, "undefined" | "NaN" | "Infinity")
            && !self.global_object_provides(name)
        {
            return Ok("undefined");
        }
        let v = self.read_ident_ref(name).map_err(exec_to_host)?;
        let t = self.unary(UnaryOp::Typeof, v).map_err(exec_to_host)?;
        let t = self.realm.to_display_string(t);
        Ok(TYPEOF_NAMES
            .iter()
            .copied()
            .find(|n| *n == t)
            .unwrap_or("object"))
    }

    /// Whether the identifier reference `name` resolves from the running scope.
    pub(crate) fn ident_resolves(&mut self, name: &str) -> bool {
        self.current.get(name).is_some()
            || self.with_binding(name).is_some()
            || self.global_object_provides(name)
    }

    /// The underlying realm (e.g. to render a result with `to_display_string`).
    #[must_use]
    pub fn realm(&self) -> &Realm {
        &self.realm
    }

    /// The underlying realm, mutably (e.g. for an embedder to read/write a byte
    /// store via `bytes_at`/`bytes_at_mut` or build views with `new_typed_array`).
    pub fn realm_mut(&mut self) -> &mut Realm {
        &mut self.realm
    }

    /// Binds `value` as a global named `name` — declaring it in the global scope
    /// and installing it on `globalThis` — so subsequently-`run` script can read
    /// it (e.g. an embedder-built `ArrayBuffer`). Existing bindings of the same
    /// name are shadowed.
    pub fn declare_global(&mut self, name: &str, value: NanBox) {
        self.current.declare(name, value);
        if let Some(g) = self.global_this.as_handle().map(Handle::from_raw) {
            self.realm.set_property(g, name, value);
        }
    }

    /// Registers a Rust closure as a **host native function** and returns it as a
    /// callable JS value (`ROADMAP.md` §4.0 — the embedding foundation).
    ///
    /// The returned value is a first-class function: it can be bound to a global
    /// (see [`register_global_fn`](Self::register_global_fn)), installed as an
    /// object property, passed to JS, or called via `.call`/`.apply`. Reading its
    /// `name` yields `name`, its `length` yields `length` (the declared arity),
    /// and `typeof` it is `"function"`.
    ///
    /// The closure receives a [`Ctx`] (to build values, read/write properties,
    /// throw, and re-enter JS), the call's `this`, and the arguments. Returning
    /// `Ok(v)` resolves the call to `v`; returning `Err(v)` raises `v` as a JS
    /// exception the script can `catch`. A host function is **not re-entrant onto
    /// itself**: if it (directly or transitively) calls back into the *same*
    /// registered function while a call is in flight, that inner call throws a
    /// `TypeError` rather than aliasing the `FnMut` — distinct host functions may
    /// freely call one another ([`register_reentrant_fn`](Self::register_reentrant_fn)
    /// registers one that may re-enter itself).
    ///
    /// Note (§6 "two engines, one truth"): the bytecode VM (`nbvm`) has no host
    /// registry of its own; a program that calls a host function faults to this
    /// interpreter, exactly as it does for any native.
    pub fn register_fn<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        self.register_host_fn(name, length, false, f)
    }

    /// [`register_fn`](Self::register_fn) for a closure that may be
    /// re-entered: a call that (directly or transitively) calls the same
    /// function runs it again, nested, instead of throwing. The closure is an
    /// `Fn`, shared by the calls in flight, so it keeps no `&mut` state.
    pub fn register_reentrant_fn<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: Fn(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        self.register_host_call(name, length, false, HostCall::Shared(alloc::rc::Rc::new(f)))
    }

    /// Registers a host **constructor** — like [`register_fn`](Self::register_fn),
    /// but `new f(...args)` is allowed: the closure runs with a fresh object as
    /// `this` (its `[[Prototype]]` is `f.prototype`) and, per the constructor
    /// return rule, the result is that object unless the closure returns another
    /// object. The function object gets a writable own `prototype` whose
    /// `constructor` points back at it, so `instanceof` and inherited methods work.
    /// A plain call `f(...)` (no `new`) still runs the closure normally.
    pub fn register_constructor<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        let ctor = self.register_host_fn(name, length, true, f);
        self.give_host_ctor_prototype(ctor);
        ctor
    }

    /// Gives the host constructor `ctor` a `prototype` object with a
    /// back-reference `constructor`.
    fn give_host_ctor_prototype(&mut self, ctor: NanBox) {
        if let Some(ch) = ctor.as_handle().map(Handle::from_raw) {
            let proto = self.realm.new_object();
            self.realm.set_hidden_property(proto, "constructor", ctor);
            self.realm
                .set_property(ch, "prototype", NanBox::handle(proto.to_raw()));
        }
    }

    /// [`register_constructor`](Self::register_constructor) plus
    /// [`declare_global`](Self::declare_global): registers the host constructor and
    /// binds it as a global named `name`.
    pub fn register_global_constructor<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        let v = self.register_constructor(name, length, f);
        self.declare_global(name, v);
        v
    }

    fn register_host_fn<F>(&mut self, name: &str, length: u32, is_constructor: bool, f: F) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        self.register_host_call(
            name,
            length,
            is_constructor,
            HostCall::Raw(alloc::boxed::Box::new(f)),
        )
    }

    fn register_host_call(
        &mut self,
        name: &str,
        length: u32,
        is_constructor: bool,
        call: HostCall,
    ) -> NanBox {
        let id = self.host_fns.len() as u32;
        self.host_fns.push(Some(HostFn {
            name: String::from(name),
            length,
            call,
            is_constructor,
        }));
        let h = self.realm.new_host_fn(id);
        NanBox::handle(h.to_raw())
    }

    /// Reads a persistent handle pinned by [`Ctx::persist`] (or [`persist`](Self::persist)),
    /// reflecting any relocation the collector has applied. `None` if released.
    #[must_use]
    pub fn persistent(&self, idx: u32) -> Option<NanBox> {
        self.realm.persistent(idx)
    }

    /// Pins `value` as a persistent handle from outside a host call (host-side
    /// setup), returning its index. See [`Ctx::persist`].
    pub fn persist(&mut self, value: NanBox) -> u32 {
        self.realm.persist(value)
    }

    /// Releases a persistent handle so its value is no longer a GC root.
    pub fn release_persistent(&mut self, idx: u32) {
        self.realm.release_persistent(idx);
    }

    /// The host's **async context**: an opaque value the engine carries
    /// across promise jobs, for a host's `AsyncLocalStorage`. Every promise
    /// reaction (`then`, `await`, a thenable's adoption, `queueMicrotask`)
    /// captures the value current when it is registered, and its job runs
    /// with that value current, the one around it coming back after. The
    /// engine never looks inside it; `undefined` (the default) is "none".
    /// Rooted while current or captured.
    ///
    /// A host scheduling callbacks of its own (timers, I/O) captures and
    /// restores it the same way.
    #[must_use]
    pub fn async_context(&self) -> NanBox {
        self.async_context
    }

    /// Makes `ctx` the current async context (see
    /// [`async_context`](Self::async_context)).
    pub fn set_async_context(&mut self, ctx: NanBox) {
        self.async_context = ctx;
    }

    /// Turns the engine's HostPromiseRejectionTracker on or off. While on, a
    /// promise rejected with no handler, and a handler added later to such a
    /// rejected promise, are recorded for [`take_promise_rejections`]
    /// (Node's `unhandledRejection` / `rejectionHandled`). Off by default.
    ///
    /// [`take_promise_rejections`]: Self::take_promise_rejections
    pub fn track_promise_rejections(&mut self, on: bool) {
        if on {
            if self.rejection_tracker.is_none() {
                self.rejection_tracker = Some(Vec::new());
            }
        } else if let Some(events) = self.rejection_tracker.take() {
            for (idx, _, ctx) in events {
                self.realm.release_persistent(idx);
                if let Some(c) = ctx {
                    self.realm.release_persistent(c);
                }
            }
        }
    }

    /// The rejection-tracker events since the last call, in order: each a
    /// persistent handle on the promise (the caller releases it with
    /// [`release_persistent`](Self::release_persistent)) and `true` for a
    /// handler added to an already rejected promise, `false` for a rejection
    /// with no handler.
    pub fn take_promise_rejections(&mut self) -> Vec<(u32, bool)> {
        let events = self.take_promise_rejections_in_context();
        events
            .into_iter()
            .map(|(idx, handled, ctx)| {
                if let Some(c) = ctx {
                    self.realm.release_persistent(c);
                }
                (idx, handled)
            })
            .collect()
    }

    /// [`take_promise_rejections`](Self::take_promise_rejections) with, for
    /// each rejection with no handler, the async context
    /// ([`async_context`](Self::async_context)) current when the promise was
    /// rejected, as a persistent handle the caller releases (`None` when
    /// there was none) — where Node's `domain` takes its rejections from.
    pub fn take_promise_rejections_in_context(&mut self) -> Vec<(u32, bool, Option<u32>)> {
        match self.rejection_tracker.as_mut() {
            Some(t) => core::mem::take(t),
            None => Vec::new(),
        }
    }

    /// A promise's state: `Some((fulfilled, value))` once settled, `None`
    /// while pending or for a non-promise.
    #[must_use]
    pub fn promise_result(&self, promise: NanBox) -> Option<(bool, NanBox)> {
        let h = Handle::from_raw(promise.as_handle()?);
        let s = self.realm.promise_state(h)?;
        match s.status {
            crate::cell::PromiseStatus::Pending => None,
            st => Some((st == crate::cell::PromiseStatus::Fulfilled, s.value)),
        }
    }

    /// Resolves a deferred promise (from [`Ctx::deferred`]) with `value`, then
    /// drains the microtask queue so its `then` reactions run. Releases the token;
    /// an unknown/already-settled token is a no-op.
    ///
    /// # Errors
    /// A thrown value from a reaction that escapes to the top level.
    pub fn resolve_deferred(&mut self, token: u32, value: NanBox) -> Result<(), NanBox> {
        self.settle_deferred(token, value, true)
    }

    /// Rejects a deferred promise (from [`Ctx::deferred`]) with `reason`, then
    /// drains the microtask queue. Releases the token.
    ///
    /// # Errors
    /// A thrown value from a reaction that escapes to the top level.
    pub fn reject_deferred(&mut self, token: u32, reason: NanBox) -> Result<(), NanBox> {
        self.settle_deferred(token, reason, false)
    }

    fn settle_deferred(&mut self, token: u32, value: NanBox, fulfill: bool) -> Result<(), NanBox> {
        let Some(cap) = self.realm.persistent(token) else {
            return Ok(());
        };
        // The token pins a `[resolve, reject]` array; pick the matching function.
        let f = cap
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.array_elements(h).map(<[_]>::to_vec))
            .and_then(|e| e.get(usize::from(!fulfill)).copied());
        self.realm.release_persistent(token);
        if let Some(f) = f {
            self.call_with_this(f, NanBox::undefined(), &[value])
                .map_err(|e| self.exec_error_value(e))?;
        }
        self.drain_microtasks()
            .map_err(|e| self.exec_error_value(e))
    }

    /// Runs `f` with a [`Ctx`] over this interpreter **outside** any host call —
    /// the same value-building / property / call surface a registered closure
    /// gets, for host-side setup and for driving the engine between runs (the
    /// C ABI's top-level `kt_ctx` operations go through it). Values `f` obtains
    /// are bare handles valid until the next allocation-triggered collection;
    /// [`Ctx::persist`] any that must outlive `f`.
    pub fn with_ctx<R>(&mut self, f: impl FnOnce(&mut Ctx<'_>) -> R) -> R {
        f(&mut Ctx { interp: self })
    }

    /// Whether the host function with registry index `id` was registered as a
    /// constructor (`register_constructor`).
    pub(crate) fn host_fn_is_constructor(&self, id: u32) -> bool {
        self.host_fns
            .get(id as usize)
            .and_then(|s| s.as_ref())
            .is_some_and(|hf| hf.is_constructor)
    }

    /// [`register_fn`](Self::register_fn) plus [`declare_global`](Self::declare_global):
    /// registers the closure and binds it as a global named `name`, so a
    /// subsequently-`run` script can call it directly.
    pub fn register_global_fn<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        let v = self.register_fn(name, length, f);
        self.declare_global(name, v);
        v
    }

    /// Invokes the host function with registry index `id` (a
    /// [`Cell::HostFn`](crate::cell::Cell::HostFn)), passing `this` and `args`.
    ///
    /// The closure is *taken out* of its slot for the duration of the call so a
    /// re-entrant call onto the same function is a clean `TypeError` (see
    /// [`register_fn`](Self::register_fn)) rather than a double `&mut` borrow, and
    /// restored when the call returns (including on a thrown error).
    pub(crate) fn call_host_fn(
        &mut self,
        id: u32,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let taken = self.host_fns.get_mut(id as usize).and_then(Option::take);
        let Some(mut hf) = taken else {
            // Either an unknown id (should not happen for a live cell) or a
            // re-entrant call onto a host function already on the stack.
            return Err(self.type_error("host function is not re-entrant"));
        };
        // A shared closure stays in its slot for the calls it re-enters.
        if let HostCall::Shared(f) = &hf.call {
            self.host_fns[id as usize] = Some(HostFn {
                name: hf.name.clone(),
                length: hf.length,
                call: HostCall::Shared(f.clone()),
                is_constructor: hf.is_constructor,
            });
        }
        // Trap a panic from host code at the boundary so it becomes a catchable JS
        // `Error` instead of unwinding across engine frames (and leaving the
        // registry slot empty). `AssertUnwindSafe`: the `&mut` state is ours and we
        // restore invariants (the slot) before re-entering the engine. The `ctx`
        // (which holds the `&mut self` borrow) is scoped to this block so the borrow
        // is released before the slot is restored below.
        // The closure runs under a call number of its own, one past the one
        // `call_with_this` gave this call: then no root scope opened on its
        // behalf (by a built-in it reaches without a numbered call) can count
        // as "the first host call since the crossing", so nothing between it
        // and the code it re-enters is ever armed to collect — the values a
        // bare closure's Rust frame holds (`this`, `args`, its locals) need no
        // rooting (see "Host functions" in `gc`) — but for a script it runs
        // through `run_rooted`, which vouches for them. A scoped closure holds
        // nothing but rooted locals: when its own call (numbered before the
        // bump) is the first since a linked crossing, it runs in an active
        // scope over it, and the VM functions it calls may collect.
        // (A raw closure's activation opens no scope: it only says whether a
        // script the closure runs through `run_rooted` may collect.)
        let activation = self.realm.host_roots.activation(self.call_serial);
        let active = match hf.call {
            HostCall::Scoped(_) => activation,
            HostCall::Raw(_) | HostCall::Shared(_) => 0,
        };
        let outer_serial = self.call_serial;
        let outer_run_gc = self.run_gc;
        let hr = &mut self.realm.host_roots;
        hr.serial = hr.serial.wrapping_add(1);
        self.call_serial = hr.serial;
        self.run_gc = (hr.serial, activation);
        let outer_calls = hr.host_calls;
        hr.host_calls = outer_calls.saturating_add(1);
        let saved = self.scoped_saved();
        let caught = {
            let interp = &mut *self;
            #[cfg_attr(feature = "std", allow(unused_mut))]
            let mut run = || match &mut hf.call {
                HostCall::Raw(f) => f(&mut Ctx { interp }, this, args),
                HostCall::Shared(f) => f(&mut Ctx { interp }, this, args),
                HostCall::Scoped(f) => interp.run_scoped_host_fn(f, active, this, args),
            };
            #[cfg(feature = "std")]
            {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
            }
            #[cfg(not(feature = "std"))]
            {
                Ok::<Result<NanBox, NanBox>, ()>(run())
            }
        };
        if caught.is_err() {
            self.unwind_scoped_host_fn(saved);
        }
        // The `&mut self` borrow is free; restore the closure to its slot.
        self.realm.host_roots.host_calls = outer_calls;
        self.call_serial = outer_serial;
        self.run_gc = outer_run_gc;
        self.host_fns[id as usize] = Some(hf);
        match caught {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(v)) => Err(ExecError::Throw(v)),
            Err(_panic) => {
                let m = self.new_str("host function panicked");
                Err(ExecError::Throw(self.make_error(N_ERROR_BASE, Some(m))))
            }
        }
    }

    /// The declared `(name, length)` of the host function at registry index `id`,
    /// used to synthesize its `name`/`length` own properties on read. Available
    /// even while the closure is taken out for an in-flight call.
    pub(crate) fn host_fn_meta(&self, id: u32) -> Option<(&str, u32)> {
        self.host_fns
            .get(id as usize)
            .and_then(Option::as_ref)
            .map(|hf| (hf.name.as_str(), hf.length))
    }

    /// Converts an [`ExecError`] into the JS value it represents, for the host
    /// boundary (which speaks `Result<NanBox, NanBox>`): a `Throw` carries its
    /// value directly; the internal variants are materialized as the error object
    /// a script would observe.
    pub(crate) fn exec_error_value(&mut self, e: ExecError) -> NanBox {
        match e {
            ExecError::Throw(v) => v,
            ExecError::Unsupported(s) => {
                let m = self.new_str(s);
                self.make_error(N_ERROR_BASE, Some(m))
            }
            // An interrupt should never reach the host boundary as a *value* —
            // the entry points surface it as a distinct outcome. Materialize a
            // plain Error defensively rather than silently yielding `undefined`,
            // which would read as a normal completion.
            ExecError::Interrupted => {
                let m = self.new_str("execution interrupted by the host");
                self.make_error(N_ERROR_BASE, Some(m))
            }
        }
    }

    /// Sloppy-mode assignment to an unresolvable reference (`x = 1` with no
    /// binding for `x`): creates a property on the *global* object and a binding
    /// in the global scope — never in the current (function/block) scope, so the
    /// new global outlives the enclosing frame. (Strict mode throws instead.)
    pub(crate) fn declare_sloppy_global(
        &mut self,
        name: &str,
        value: NanBox,
    ) -> Result<(), ExecError> {
        // A sloppy assignment to an *unresolvable* reference (`x = 1` with no `x`
        // binding) creates an ordinary, **configurable** data property on the
        // global object — *not* a binding in the global environment record's
        // declarative part. This matters for `delete x`: a property created this
        // way is deletable (returns `true`, then the name is unresolvable again),
        // whereas a declared `var`/`let`/`function` binding is not. Reads resolve
        // via `read_ident_ref`'s global-object fallback, so no declarative binding
        // is needed.
        if let Some(g) = self.global_this.as_handle().map(Handle::from_raw) {
            // PutValue on such a reference is `Set(globalObj, N, V, false)`, an
            // OrdinarySet over the global object's whole prototype chain: an
            // *inherited* accessor's setter runs, and an inherited non-writable
            // data property makes the write a silent no-op — neither creates an
            // own property. Only when nothing on the chain owns the name does the
            // write fall through to a fresh own data property (the common case,
            // kept on the cheap path).
            if !self.realm.has_own(g, name) && self.has_property(g, name) {
                let recv = NanBox::handle(g.to_raw());
                self.proxy_set_bool(g, name, value, recv)?;
                return Ok(());
            }
            self.realm.set_property(g, name, value);
        } else {
            // No global object (an unusual embedding): fall back to a declarative
            // binding so the write is not simply lost.
            self.global_scope.declare(name, value);
        }
        Ok(())
    }

    /// Mirrors an assignment to a global `var` binding onto the global object.
    ///
    /// The spec has one storage location: a global `var` *is* a property of the
    /// global object. This engine keeps the binding in the global scope frame and
    /// publishes a same-named property (see
    /// [`publish_global_var`](Self::publish_global_var)), so every later write
    /// through the identifier must refresh the property too — otherwise
    /// `var b; b = 1;` leaves `globalThis.b` at its declaration-time value.
    /// Restricted to names the global scope itself binds *and* the global object
    /// already carries, so a local/`let`/`const` write never touches the object.
    pub(crate) fn sync_global_var(&mut self, name: &str, value: NanBox) {
        // A global `let`/`const`/`class` lives apart from the global object: a
        // like-named property is not its binding.
        if !self.global_scope.has_local(name) || self.global_scope.has_lexical(name) {
            return;
        }
        let Some(g) = self.global_this.as_handle().map(Handle::from_raw) else {
            return;
        };
        if !self.realm.has_own(g, name) {
            return;
        }
        // An inner frame may shadow the global binding — then the write did not
        // land on the global one.
        if !self
            .current
            .owner_frame(name)
            .is_some_and(|f| f.ptr_eq(&self.global_scope))
        {
            return;
        }
        self.realm.set_property(g, name, value);
    }

    /// Runs a whole program as a Script, returning its completion value (the
    /// value of its last value-producing statement, or `undefined`), then runs
    /// the event loop (promise jobs, timers) to quiescence.
    ///
    /// The program runs on the **bytecode VM** hosted by this interpreter
    /// (`ROADMAP.md` §2.0): it is compiled into the interpreter's persistent
    /// function table, so consecutive `run` calls on one interpreter (a REPL, an
    /// embedder feeding scripts) share the global environment *and* the closures
    /// earlier runs created. Compilation happens before any user code runs.
    ///
    /// # Errors
    /// An early error of the script (a conflicting global declaration, or
    /// `import`/`export` outside a module), an uncaught throw
    /// ([`ExecError::Throw`]), a host interrupt, or
    /// [`ExecError::Unsupported`] for a program the bytecode compiler refuses.
    pub fn run(&mut self, program: &Program) -> Result<NanBox, ExecError> {
        self.run_script(program, false)
    }

    /// [`run`](Self::run) of a script a host function runs from inside its
    /// call (a lazily installed global's prelude, a bundled module), letting
    /// it collect garbage — which a script run from inside a call otherwise
    /// never does (see `nbvm::run_program_hosted`) — when that is sound:
    /// the call is in an active root-scope position
    /// (`crate::realm::host_roots`): made by a VM call site of a fully
    /// published context (or relayed to by an active scope, or the
    /// collecting event loop's job), so every VM frame, register file,
    /// pending job and suspended async or generator frame below it is
    /// rooted, as for an armed nested entry. Elsewhere it is the plain
    /// [`run`](Self::run) — which, run from no host call at all (an
    /// installer called straight from Rust), is the outermost run and
    /// collects: `keep` is rooted for it too.
    ///
    /// The caller's contract: across the call, its own Rust frame holds no
    /// heap value but those in `keep` (its `this` and arguments included,
    /// if it uses them afterwards), persistent handles and a scoped
    /// function's locals. The values `keep` lists are rooted for the run.
    ///
    /// # Errors
    /// As [`run`](Self::run).
    pub(crate) fn run_rooted(
        &mut self,
        program: &Program,
        keep: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        self.with_rooted_run(keep, |interp, collect| interp.run_script(program, collect))
    }

    /// [`run_rooted`](Self::run_rooted)'s gate and rooting around `run`,
    /// which starts exactly one script run (`run_script` /
    /// `run_compiled_with`), passing it whether that run may collect: when
    /// it may, `keep` (and this call's `this` / `new.target`) are rooted
    /// for it and an active scope covers its compile and start. Under the
    /// same contract as `run_rooted`.
    pub(crate) fn with_rooted_run<R>(
        &mut self,
        keep: &[NanBox],
        run: impl FnOnce(&mut Self, bool) -> R,
    ) -> R {
        let (serial, at) = self.run_gc;
        let hr = &self.realm.host_roots;
        if at == 0 || serial != self.call_serial || hr.host_calls == 0 || !hr.current(at) {
            // Not a collecting *nested* run. It may still be the outermost
            // run (no host call or VM activation below it: an installer run
            // straight from Rust, as a worker thread's `install_all` is),
            // which collects as any outermost run does: `keep` is rooted for
            // it all the same.
            let mark = self.realm.host_roots.vals.len();
            self.realm.host_roots.vals.extend_from_slice(keep);
            let r = run(self, false);
            self.realm.host_roots.vals.truncate(mark);
            return r;
        }
        let (this, nt) = (self.this_val, self.new_target);
        let hr = &mut self.realm.host_roots;
        let mark = hr.vals.len();
        let prev_scope = hr.scope;
        hr.vals.push(this);
        hr.vals.push(nt);
        hr.vals.extend_from_slice(keep);
        // (Its segment holds an active scope while the script compiles and
        // starts: what the run's entry finds below it is rooted.)
        hr.scope = at;
        let r = run(self, true);
        let hr = &mut self.realm.host_roots;
        hr.vals.truncate(mark);
        hr.scope = prev_scope;
        hr.armed = 0;
        hr.run_collect = false;
        r
    }

    /// [`run`](Self::run), its run collecting when `collect` (see
    /// [`run_rooted`](Self::run_rooted)).
    pub(crate) fn run_script(
        &mut self,
        program: &Program,
        collect: bool,
    ) -> Result<NanBox, ExecError> {
        // A unit with a top-level `import`/`export` is a Module; this entry runs
        // Scripts (modules go through the module loader).
        if program.source_type == crate::ast::SourceType::Module {
            let m = self.new_str("`import`/`export` may only appear at the top level of a module");
            return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
        }
        let old = self.vm_newest_table().unwrap_or_default();
        let mut tail = crate::nbvm::ProtoVec::after(old.len());
        let main = crate::nbvm::compile_program_tail(program, true, &mut tail)
            .map_err(|e| self.compile_error(&e, "the bytecode compiler refused this program"))?;
        let mut tail = tail.into_tail();
        let origin = self.script_origin.take();
        let node_main =
            origin.as_deref().map(|o| o.kind) == Some(crate::nbvm::srcpos::OriginKind::NodeScript);
        if origin.is_some() {
            for p in &mut tail {
                p.origin.clone_from(&origin);
            }
        }
        let table = old.extended(tail);
        // Installed for good, not just for this run: closures the script leaves
        // behind (in globals, timers, promise reactions) stay callable after it.
        self.install_vm_table(table.clone());
        self.mark_node_main(node_main, main as usize);
        self.prepare_script_for_vm(program)?;
        // (Taken by the entry first thing: no other run sees it.)
        self.realm.host_roots.run_collect = collect;
        crate::nbvm::run_program_hosted(self, &table, main as usize, &[]).map_err(vm_to_exec)
    }

    /// Notes function `main` as the top level of a
    /// [`NodeScript`](crate::nbvm::srcpos::OriginKind::NodeScript) script
    /// when `on` (its frame is then `Object.<anonymous>`).
    fn mark_node_main(&mut self, on: bool, main: usize) {
        if on && let Some(d) = self.realm.vm_fn_pos.get_mut(main) {
            d.node_main = true;
        }
    }

    /// Names the script the next [`run`](Self::run) compiles (a path): the
    /// location its stack frames show (`at f (path:line:col)`).
    pub fn set_script_name(&mut self, name: &str) {
        self.set_script_origin(name, crate::nbvm::srcpos::OriginKind::Script);
    }

    /// [`set_script_name`](Self::set_script_name) with the origin's kind (a
    /// host's own prelude is [`OriginKind::Internal`](crate::nbvm::srcpos::OriginKind::Internal)).
    pub fn set_script_origin(&mut self, name: &str, kind: crate::nbvm::srcpos::OriginKind) {
        self.script_origin = Some(alloc::rc::Rc::new(crate::nbvm::srcpos::ScriptOrigin {
            name: String::from(name),
            line_offset: 0,
            kind,
            eval_origin: None,
        }));
    }

    /// The length of this interpreter's function table: where the next unit
    /// compiled or loaded into it ([`crate::artifact::script`]) starts.
    #[must_use]
    pub fn vm_table_len(&self) -> u32 {
        self.vm_newest_table().map_or(0, |t| t.len() as u32)
    }

    /// Runs a Script compiled for the hosted tier
    /// ([`crate::artifact::script`]) — what [`run`](Self::run) does for a
    /// parsed program, with the compile already done: the script's functions
    /// are relocated to the end of the function table and join it, its global
    /// declarations are instantiated from its declaration lists, and its body
    /// runs. A compiled unit loads whatever the table held before.
    ///
    /// # Errors
    /// A `TypeError` for a unit that is not a Script; else what the script
    /// throws, as [`run`](Self::run).
    pub fn run_compiled(
        &mut self,
        script: crate::artifact::script::CompiledScript,
    ) -> Result<NanBox, ExecError> {
        self.run_compiled_with(script, false)
    }

    /// [`run_compiled`](Self::run_compiled), its run collecting when
    /// `collect` (see [`with_rooted_run`](Self::with_rooted_run)).
    pub(crate) fn run_compiled_with(
        &mut self,
        script: crate::artifact::script::CompiledScript,
        collect: bool,
    ) -> Result<NanBox, ExecError> {
        if script.kind != crate::artifact::script::UnitKind::Script {
            return Err(self.type_error("compiled unit: not a script"));
        }
        let old = self.vm_newest_table().unwrap_or_default();
        let mut script = script;
        script.relocate(old.len() as u32, None);
        let main = script.base + script.main;
        let mut protos = script.protos;
        let node_main = self.script_origin.as_deref().map(|o| o.kind)
            == Some(crate::nbvm::srcpos::OriginKind::NodeScript);
        // As `run`: the named script's location goes on its functions — those
        // the artifact carries no origin for (a code-cache entry is keyed by
        // content, so it names whichever path runs it now).
        if let Some(origin) = self.script_origin.take() {
            for p in &mut protos {
                if p.origin.is_none() {
                    p.origin = Some(origin.clone());
                }
            }
        }
        let table = old.extended(protos);
        self.install_vm_table(table.clone());
        self.mark_node_main(node_main, main as usize);
        self.prepare_script_decls(&script.decls)?;
        // (Taken by the entry first thing: no other run sees it.)
        self.realm.host_roots.run_collect = collect;
        crate::nbvm::run_program_hosted(self, &table, main as usize, &[]).map_err(vm_to_exec)
    }

    /// Installs `table` (the newest table extended with new code) as this
    /// interpreter's VM function table, for the running code and later runs.
    /// The one growth chain every VM compilation into this interpreter extends
    /// — scripts (`run`), eval code / `Function` bodies and dynamically
    /// imported modules — so each table is a prefix of the next.
    pub(crate) fn install_vm_table(&mut self, table: crate::nbvm::FnTable) {
        self.vm_ext_table = Some(table.clone());
        #[cfg(all(feature = "module", feature = "std"))]
        self.install_module_vm_table(table);
        #[cfg(not(all(feature = "module", feature = "std")))]
        {
            self.realm.register_vm_fn_meta(&table);
            self.vm_table = Some(table);
        }
    }

    // --- dynamic code (`eval` / `Function`) ---

    /// Parses `source` as a Script and returns a `&'a` reference to the resulting
    /// `Program`. A parse failure throws a `SyntaxError` (catchable). The parsed
    /// program is owned by the interpreter for the rest of the run: it is boxed,
    /// leaked once to a `&'static Program` (which coerces to `&'a`), and cached by
    /// source so repeated `eval`/`Function` of the same string parse only once.
    #[allow(clippy::too_many_arguments)]
    fn parse_eval_program(
        &mut self,
        source: &[u8],
        allow_super_property: bool,
        allow_super_call: bool,
        allow_new_target: bool,
        inherited_strict: bool,
        // Private names visible at the (direct-)eval call site — seed the
        // validator's private scope so the eval body may reference the enclosing
        // class's `#names`. Empty for an indirect eval or outside any class.
        outer_private_names: &[alloc::boxed::Box<str>],
        // Whether the direct eval runs inside a class field initializer / static
        // block (activates the ContainsArguments early error for `arguments`).
        in_field_initializer: bool,
    ) -> Result<&'static Program, ExecError> {
        // The cache is keyed by source *and* the inherited `super`/`new.target`
        // context *and* inherited strictness *and* the visible private names /
        // field-initializer flag: the same text `"super.x"` / `"new.target"` /
        // `"public = 1"` / `"this.#x"` / `"arguments"` is a SyntaxError in one
        // caller and valid in another, so they must not share a cached AST. A
        // flag prefix (outside the JS source grammar) keeps it unambiguous.
        // Keyed on the raw *bytes*: two sources that differ only in a lone
        // surrogate (vs. U+FFFD) are different programs and must not share an AST.
        let mut key = alloc::format!(
            "{}{}{}{}{}{}\0",
            u8::from(allow_super_property),
            u8::from(allow_super_call),
            u8::from(allow_new_target),
            u8::from(inherited_strict),
            u8::from(in_field_initializer),
            outer_private_names.join(","),
        )
        .into_bytes();
        key.extend_from_slice(source);
        if let Some(p) = self.eval_programs.get(&key) {
            return Ok(p);
        }
        match crate::parser::Parser::parse_eval_program(
            source,
            allow_super_property,
            allow_super_call,
            allow_new_target,
            inherited_strict,
            outer_private_names,
            in_field_initializer,
        ) {
            Ok(program) => {
                // The AST is fully owned (no borrow of `source`); leaking the box
                // yields a `'static` reference that coerces to `'a`.
                let leaked: &'static Program =
                    alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
                self.eval_programs.insert(key, leaked);
                Ok(leaked)
            }
            Err(e) => {
                let m = self.new_str(&e.js_message(source));
                Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))))
            }
        }
    }

    /// CanDeclareGlobalVar: a global `var` binding may be created for `name`
    /// unless the global object is non-extensible and does not already have it as
    /// an own property.
    fn can_declare_global_var(&self, g: Handle, name: &str) -> bool {
        self.realm.has_own(g, name) || self.realm.is_extensible(g)
    }

    /// CanDeclareGlobalFunction: a global `function` binding may be created for
    /// `name` when there is no colliding own property (subject to extensibility),
    /// or the existing own property is configurable, or it is a writable +
    /// enumerable data property. A non-configurable accessor / non-writable /
    /// non-enumerable property (e.g. `NaN`, `undefined`, `Infinity`) blocks it.
    fn can_declare_global_function(&self, g: Handle, name: &str) -> bool {
        // NB: `has_own` only reports *data* properties, so an accessor installed
        // with `Object.defineProperty(globalThis, name, {get…})` must be probed
        // separately — it is an own property too, and a non-configurable one
        // blocks the declaration.
        let is_accessor = self.realm.accessor(g, name).is_some();
        if !is_accessor && !self.realm.has_own(g, name) {
            return self.realm.is_extensible(g);
        }
        if !self.realm.property_is_non_configurable(g, name) {
            return true;
        }
        !is_accessor
            && !self.realm.property_is_readonly(g, name)
            && self.realm.property_is_enumerable(g, name)
    }

    /// EvalDeclarationInstantiation static validation for a *sloppy* eval (the
    /// spec steps that throw before any binding is instantiated). `lex_env` is the
    /// caller's lexical environment (the eval's own fresh lexEnv is a child of
    /// it); `var_env` is the variable environment the eval hoists `var`/function
    /// declarations into.
    ///
    /// Throws:
    /// - **SyntaxError** when a `var`/function name collides with a lexical
    ///   (`let`/`const`/`class`) binding in a scope between `lex_env` and
    ///   `var_env`, or with a *global* lexical binding when `var_env` is the
    ///   global environment (a global lexical lives in the global scope frame but,
    ///   unlike a `var`/function, is not an own property of the global object).
    /// - **TypeError** when, at the global variable environment, a `var` fails
    ///   CanDeclareGlobalVar (non-extensible global) or a function fails
    ///   CanDeclareGlobalFunction.
    fn eval_declaration_checks(
        &mut self,
        program: &Program,
        lex_env: &Scope,
        var_env: &Scope,
    ) -> Result<(), ExecError> {
        let mut var_names: Vec<&str> = Vec::new();
        collect_var_names(&program.body, &mut var_names);
        let mut fn_names: Vec<&str> = Vec::new();
        for stmt in &program.body {
            let stmt = unwrap_exported_function(stmt);
            if let Stmt::Function(func) = stmt
                && let Some(id) = &func.id
            {
                fn_names.push(&id.name);
            }
        }
        // Annex B block-level function names are not checked here: a
        // collision makes B.3.2.3 skip the hoisting (`bindingExists` /
        // `fnDefinable`), never an error (`annexb_block_fn_hoists`).
        let all_var_names: Vec<&str> = var_names.iter().chain(fn_names.iter()).copied().collect();

        // Walk lexical environments from the caller's lexical env up to (but not
        // including) the variable environment: a `var` may not hoist over a
        // like-named lexical binding in a lower scope.
        let mut lex = Some(lex_env.clone());
        while let Some(env) = lex {
            if env.ptr_eq(var_env) {
                // Reached the variable environment. In the spec the function
                // body's lexical Environment Record is a *distinct* child of the
                // variable environment; this engine merges them into one frame, so
                // a top-level `let`/`const`/`class` of the body lives here rather
                // than in a separate frame the walk above would have visited.
                // Reject a `var`/function whose name collides with one (the global
                // case is handled separately below via the own-property check, so
                // skip the global frame here).
                if !env.ptr_eq(&self.global_scope) {
                    for name in &all_var_names {
                        if env.has_lexical(name) {
                            let m = self.new_str(&alloc::format!(
                                "Identifier '{name}' has already been declared"
                            ));
                            return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
                        }
                    }
                }
                break;
            }
            // A `catch (param)` frame is exempt: Annex B.3.4 permits a sloppy
            // `var`/function to redeclare a catch parameter.
            if !env.is_catch() {
                for name in &all_var_names {
                    if env.has_local(name) {
                        let m = self.new_str(&alloc::format!(
                            "Identifier '{name}' has already been declared"
                        ));
                        return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
                    }
                }
            }
            lex = env.parent();
        }

        let at_global = var_env.ptr_eq(&self.global_scope);
        if !at_global {
            return Ok(());
        }
        let Some(g) = self.global_this.as_handle().map(Handle::from_raw) else {
            return Ok(());
        };

        // A `var` may not collide with a global lexical declaration.
        for name in &all_var_names {
            if var_env.has_local(name) && !self.realm.has_own(g, name) {
                let m = self.new_str(&alloc::format!(
                    "Identifier '{name}' has already been declared"
                ));
                return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
            }
        }
        // CanDeclareGlobalFunction for each function name, then CanDeclareGlobalVar
        // for each pure `var` name — all validated before any is created.
        for name in fn_names.iter().copied() {
            if !self.can_declare_global_function(g, name) {
                let m = self.new_str(&alloc::format!("Cannot declare global function '{name}'"));
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
        }
        for name in &var_names {
            if !self.can_declare_global_var(g, name) {
                let m = self.new_str(&alloc::format!("Cannot declare global variable '{name}'"));
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
        }
        Ok(())
    }

    /// GlobalDeclarationInstantiation static validation for a *Script* running in
    /// the global environment (an `$262.evalScript` body). Runs BEFORE any binding
    /// is created, so a rejected declaration leaves the global environment
    /// untouched (the test's "no bindings created" assertions).
    ///
    /// Throws:
    /// - **SyntaxError** when a lexical (`let`/`const`/`class`) name collides with
    ///   an existing global lexical binding, a global var/function binding, or a
    ///   restricted (non-configurable) global property; or when a `var`/function
    ///   name collides with an existing global lexical binding.
    /// - **TypeError** when a function name fails CanDeclareGlobalFunction or a
    ///   `var` name fails CanDeclareGlobalVar (non-extensible / non-configurable
    ///   colliding global property).
    fn global_declaration_checks(&mut self, program: &Program) -> Result<(), ExecError> {
        let lists = script_decls::DeclLists::of_script(&program.body, false);
        self.global_declaration_checks_of(&lists)
    }

    /// [`global_declaration_checks`](Self::global_declaration_checks) over a
    /// script's declaration lists (from its AST, or a compiled script
    /// artifact's [`ScriptDecls`]).
    pub(crate) fn global_declaration_checks_of(
        &mut self,
        lists: &script_decls::DeclLists<'_>,
    ) -> Result<(), ExecError> {
        let Some(g) = self.global_this.as_handle().map(Handle::from_raw) else {
            return Ok(());
        };
        let lex_names = &lists.lexical;
        let var_names = &lists.vars;
        let fn_names = &lists.check_fns;
        // Annex B block-level function names are not checked: B.3.2.2 skips
        // the hoisting of one that collides (`annexb_block_fn_hoists`).

        // A global lexical binding lives in the global scope frame but, unlike a
        // `var`/function, is not an own property of the global object.
        let has_global_lexical = |g: Handle, name: &str, this: &Self| {
            this.global_scope.has_local(name) && !this.realm.has_own(g, name)
        };

        let syntax_err = |this: &mut Self, name: &str| {
            let m = this.new_str(&alloc::format!(
                "Identifier '{name}' has already been declared"
            ));
            ExecError::Throw(this.make_error(N_SYNTAX_ERROR, Some(m)))
        };

        // Lexical names: reject a collision with a global lexical (HasLexicalDeclaration),
        // or with a global var/function or restricted global — both of which appear
        // as a *non-configurable* own property of the global object
        // (HasVarDeclaration / HasRestrictedGlobalProperty).
        for name in lex_names {
            if has_global_lexical(g, name, self)
                || (self.realm.has_own(g, name) && self.realm.property_is_non_configurable(g, name))
            {
                return Err(syntax_err(self, name));
            }
        }

        // Var/function names must not collide with a global lexical binding.
        for name in var_names.iter().chain(fn_names.iter()).copied() {
            if has_global_lexical(g, name, self) {
                return Err(syntax_err(self, name));
            }
        }

        // CanDeclareGlobalFunction / CanDeclareGlobalVar — validated before any
        // binding is created.
        for name in fn_names.iter().copied() {
            if !self.can_declare_global_function(g, name) {
                let m = self.new_str(&alloc::format!("Cannot declare global function '{name}'"));
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
        }
        for name in var_names {
            if !self.can_declare_global_var(g, name) {
                let m = self.new_str(&alloc::format!("Cannot declare global variable '{name}'"));
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
        }
        Ok(())
    }

    /// The `eval(source)` operation. `direct` is true for a direct eval call
    /// (`eval(s)` by that exact name), false for an indirect one (`(0,eval)(s)`,
    /// `var e = eval; e(s)`, `globalThis.eval(s)`).
    ///
    /// Scoping:
    /// - **Indirect** eval runs in a fresh child of the GLOBAL scope, sloppy
    ///   unless the eval code self-declares `"use strict"`.
    /// - **Direct sloppy** eval (caller not strict and code not strict) runs in
    ///   the CURRENT scope, so its `var`/function declarations hoist into the
    ///   surrounding variable environment and it can read/modify locals.
    /// - **Direct strict** eval (caller strict OR code `"use strict"`) gets its
    ///   own child scope for its lexical + var declarations, but still reads the
    ///   surrounding scope.
    fn eval_string(&mut self, source: &[u8], direct: bool) -> Result<NanBox, ExecError> {
        self.ensure_can_compile_strings()?;
        // A direct eval inherits the caller's `super` context: `super.prop` is
        // legal in the eval code when the calling code has a home object (a
        // method / accessor / constructor / class field initializer / static
        // block). An indirect eval always runs in the global scope, where
        // `super` is never permitted. (`super(…)` needs a derived-constructor
        // context that is not tracked separately, so it stays disallowed.)
        let allow_super_property = direct && self.current_home_object.is_some();
        // `new.target` is syntactically valid in a *direct* eval that is contained
        // in function code (the eval inherits the caller's `[[NewTarget]]`).
        // `new_target_in_scope` tracks this lexically — true inside a non-arrow
        // function/constructor/field-initializer/static-block, transparently
        // inherited by arrows — so a direct eval inside a top-level arrow (no
        // `new.target` in scope) and any indirect eval keep `new.target` disallowed.
        let allow_new_target = direct && self.new_target_in_scope;
        // `super(...)` is syntactically valid in a *direct* eval contained in a
        // derived class constructor (the eval inherits the caller's this-binding
        // and super-constructor). Tracked lexically like `new.target`.
        let allow_super_call = direct && self.super_call_in_scope;
        // A direct eval inside strict code is strict even without its own
        // directive; an indirect eval starts sloppy (its strictness comes only
        // from a `"use strict"` in the code itself).
        let inherited_strict = direct && self.strict;
        // Private names visible at a *direct* eval call site: the union of all
        // `#names` declared by the lexically-enclosing class chain. Seeding the
        // parser with these lets the eval body reference `this.#x` (which resolves
        // at runtime against the unchanged `current_lexical_home`). An indirect
        // eval runs in the global scope and sees none.
        let outer_private_names = if direct {
            self.vm_eval_privates
                .iter()
                .map(|(n, _)| alloc::boxed::Box::from(n.as_str()))
                .collect()
        } else {
            Vec::new()
        };
        // A direct eval inside a class field initializer / static block inherits
        // the ContainsArguments early error (an `arguments` reference in the eval
        // body is a SyntaxError).
        let in_field_initializer = direct && self.in_field_initializer;
        let program = self.parse_eval_program(
            source,
            allow_super_property,
            allow_super_call,
            allow_new_target,
            inherited_strict,
            &outer_private_names,
            in_field_initializer,
        )?;
        let code_strict = has_use_strict(&program.body);

        // EvalDeclarationInstantiation early error: a *sloppy direct* eval being
        // run while a parameter default is evaluated may not introduce a `var`
        // (or function) binding that collides with a formal parameter name or
        // `arguments` — the function's separate parameter environment already
        // binds those (`function f(a = eval("var a")) {}` is a SyntaxError, and
        // the body must not run). Strict eval gets its own var scope, so it is
        // exempt; an indirect eval never runs in the parameter scope.
        if direct
            && !self.strict
            && !code_strict
            && let Some(param_names) = self.eval_param_names.take()
        {
            let mut var_names: Vec<&str> = Vec::new();
            collect_var_names(&program.body, &mut var_names);
            let mut block_fns: Vec<(&str, Span)> = Vec::new();
            collect_block_function_names(&program.body, &mut block_fns);
            if var_names
                .iter()
                .chain(block_fns.iter().map(|(n, _)| n))
                .any(|n| param_names.iter().any(|p| p == n))
            {
                let m =
                    self.new_str("Identifier declared by `var` in eval conflicts with a parameter");
                return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
            }
            // Not a conflict: keep the parameter set live for any further nested
            // direct eval within the same parameter default.
            self.eval_param_names = Some(param_names);
        }

        // Nested-eval guard.
        if self.eval_depth >= self.realm.limits.max_eval_depth {
            let msg = self.new_str("Maximum call stack size exceeded");
            return Err(ExecError::Throw(
                self.make_error(N_ERROR_BASE + 2, Some(msg)),
            ));
        }

        let saved_strict = self.strict;
        let saved_scope = self.current.clone();
        let saved_var_scope = self.var_scope.clone();
        let saved_annexb = core::mem::take(&mut self.annexb_block_fns);
        let (saved_this, saved_new_target) = (self.this_val, self.new_target);

        // Final strictness of the eval code: a direct eval inherits the caller's,
        // and either kind may add its own `"use strict"`.
        let eval_strict = if direct {
            saved_strict || code_strict
        } else {
            code_strict
        };
        // The variable environment the eval hoists `var`/function declarations
        // into (spec `varEnv`): the caller's for a direct eval, the realm's global
        // env for an indirect one.
        let var_env = if direct {
            saved_var_scope.clone()
        } else {
            self.global_scope.clone()
        };

        // EvalDeclarationInstantiation validation for a *sloppy* eval — runs
        // BEFORE any binding is created, so a rejected declaration leaves the
        // surrounding environment untouched (no partial hoisting). A strict eval
        // declares into its own fresh var env, so these collisions can't arise.
        if !eval_strict {
            // The lexical-collision walk starts at the eval's lexical env: the
            // caller's scope for a direct eval, the global env for an indirect one
            // (an indirect eval never sees the caller's scope chain).
            let lex_env = if direct {
                saved_scope.clone()
            } else {
                self.global_scope.clone()
            };
            // A rejected declaration must leave the caller's Annex B
            // block-function list in place too.
            if let Err(e) = self.eval_declaration_checks(program, &lex_env, &var_env) {
                self.annexb_block_fns = saved_annexb;
                return Err(e);
            }
        }

        // Both kinds get a fresh declarative *lexical* environment (child of the
        // caller's env for direct, of the global env for indirect) so their
        // `let`/`const`/`class` declarations never leak into the surrounding
        // scope. A sloppy eval additionally hoists its `var`/function declarations
        // OUT into `var_env` (recorded in `eval_var_scope`, consumed by the body's
        // hoisting pass); a strict eval keeps them in this fresh env.
        self.strict = eval_strict;
        if direct {
            self.current = saved_scope.child();
            // `this`/`new.target` are inherited from the caller (unchanged).
        } else {
            self.current = self.global_scope.child();
            self.this_val = self.global_this_value();
            self.new_target = NanBox::undefined();
        }
        if !eval_strict {
            self.eval_var_scope = Some(var_env);
        }

        self.eval_depth += 1;
        // While hosting a bytecode-VM run, eval code runs on the VM too.
        let nt = allow_new_target.then_some(saved_new_target);
        let result = self.vm_eval_program(program, eval_strict, nt, false);
        self.eval_depth -= 1;

        self.current = saved_scope;
        self.var_scope = saved_var_scope;
        self.eval_var_scope = None;
        self.annexb_block_fns = saved_annexb;
        self.strict = saved_strict;
        // A *direct* eval shares the caller's this-binding: `eval("super()")` in a
        // derived constructor performs BindThisValue for that constructor, so a
        // `this` that went from uninitialized (TDZ) to bound during the eval must
        // keep its new value rather than be restored away.
        if !(saved_this.is_tdz() && !self.this_val.is_tdz()) {
            self.this_val = saved_this;
        }
        self.new_target = saved_new_target;
        result
    }

    /// The dynamic `Function(p1, p2, …, body)` / `new Function(…)` constructor.
    /// The trailing argument is the function body; all preceding arguments form
    /// the (comma-joined) formal parameter list. The pieces are assembled into
    /// `(function anonymous(<params>\n) {\n<body>\n})`, parsed, and the resulting
    /// function object is returned. The function is created in the GLOBAL scope
    /// (so it closes over globals only), sloppy unless the body self-declares
    /// `"use strict"`. A parse failure (bad params or body) throws a SyntaxError.
    fn build_function_constructor(
        &mut self,
        args: &[NanBox],
        new_target: NanBox,
        callee: NanBox,
    ) -> Result<NanBox, ExecError> {
        self.build_function_constructor_kw(args, "function", new_target, callee)
    }

    /// As `build_function_constructor`, but with an explicit function keyword so the
    /// `GeneratorFunction` ("function*") and `AsyncGeneratorFunction`
    /// ("async function*") intrinsics can reuse the same dynamic-source machinery.
    ///
    /// `new_target` / `callee` drive the `GetPrototypeFromConstructor` /
    /// `GetFunctionRealm` half: a cross-realm `new other.Function()` (or
    /// `Reflect.construct(Function, …, crossRealmTarget)`) links the built function
    /// to the appropriate realm's `%Function.prototype%` and tags it with that
    /// realm. Both are `undefined` for a plain-call `Function(…)` (no realm
    /// remapping — the current realm's default applies).
    fn build_function_constructor_kw(
        &mut self,
        args: &[NanBox],
        keyword: &str,
        new_target: NanBox,
        callee: NanBox,
    ) -> Result<NanBox, ExecError> {
        // Coerce arguments to strings (ToString). Last is the body; the rest are
        // the parameter-list pieces, joined with commas.
        let (params, body) = match args.split_last() {
            Some((last, rest)) => {
                // `ToString` each argument in order (spec CreateDynamicFunction):
                // a custom `toString`/`valueOf` runs and a thrown value propagates
                // — `new Function({toString(){throw 1}}, "")` throws `1`, it does
                // not stringify to `"[object Object]"` and fail to parse. Parameter
                // pieces are ToString'd before the body.
                //
                // Kept as WTF-8 bytes so a lone surrogate in a parameter piece or
                // in the body survives into the assembled program text, exactly as
                // it does for `eval`.
                let mut parts: Vec<alloc::vec::Vec<u8>> = Vec::with_capacity(rest.len());
                for a in rest {
                    parts.push(self.coerce_to_string_bytes(*a)?);
                }
                let body = self.coerce_to_string_bytes(*last)?;
                (parts.join(&b','), body)
            }
            // `Function()` with no arguments → an empty-body anonymous function.
            None => (alloc::vec::Vec::new(), alloc::vec::Vec::new()),
        };
        self.ensure_can_compile_strings()?;
        let mut source = alloc::format!("({keyword} anonymous(").into_bytes();
        source.extend_from_slice(&params);
        source.extend_from_slice(b"\n) {\n");
        source.extend_from_slice(&body);
        source.extend_from_slice(b"\n})");

        // CreateDynamicFunction steps 15-18: the parameter text and the body text
        // must each parse **on their own**, before the assembled source is parsed.
        // Without that, a parameter list that escapes into the body reassembles into
        // a perfectly legal program — `new Function("/*", "*/) {")` becomes
        // `function anonymous() {}` — instead of the required SyntaxError.
        let mut params_only = alloc::format!("({keyword} anonymous(").into_bytes();
        params_only.extend_from_slice(&params);
        params_only.extend_from_slice(b"\n) {\n\n})");
        self.parse_eval_program(&params_only, false, false, false, false, &[], false)?;
        let mut body_only = alloc::format!("({keyword} anonymous(\n) {{\n").into_bytes();
        body_only.extend_from_slice(&body);
        body_only.extend_from_slice(b"\n})");
        self.parse_eval_program(&body_only, false, false, false, false, &[], false)?;

        // A `Function(…)` body is global-scoped — no inherited `super`. (Its body
        // is wrapped in a function expression, so `new.target` inside is enabled by
        // the parser's own function-boundary handling, not this top-level flag.)
        let program = self.parse_eval_program(&source, false, false, false, false, &[], false)?;
        // The wrapper parses to a single parenthesized function-expression
        // statement; pull the `Function` node back out.
        let func = program.body.iter().find_map(|s| match s {
            Stmt::Expr { expression, .. } => match &**expression {
                Expr::Function(f) => Some(f),
                _ => None,
            },
            _ => None,
        });
        let Some(func) = func else {
            let m = self.new_str("Function constructor produced invalid source");
            return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
        };

        // Build the closure in the GLOBAL scope (not the caller's), sloppy unless
        // the body opts into strict mode.
        let saved_scope = core::mem::replace(&mut self.current, self.global_scope.clone());
        let saved_strict = self.strict;
        self.strict = has_use_strict(&func.body);
        // The function is a VM function, built in its constructor's realm.
        let strict = self.strict;
        let fn_realm = callee
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|ch| self.get_function_realm(ch))
            .or(self.cur_realm);
        let f = self.vm_dynamic_function(program, strict, fn_realm);
        let f = match f {
            Ok(f) => f,
            Err(e) => {
                self.strict = saved_strict;
                self.current = saved_scope;
                return Err(e);
            }
        };
        self.strict = saved_strict;
        self.current = saved_scope;
        // CreateDynamicFunction step 20 sets `[[SourceText]]` to the *assembled*
        // text, so `toString` reproduces `function anonymous(a,b\n) {\nbody\n}`.
        // Slice it off the parsed program rather than the extracted `func` span:
        // the wrapper's `async` / `*` prefix sits outside that span, and dropping
        // it would yield text that no longer round-trips through `eval`.
        // `program.source` is the wrapper `(<sourceText>)`; strip the parens.
        if let Some(text) = program
            .source
            .strip_prefix('(')
            .and_then(|t| t.strip_suffix(')'))
            && let Some(h) = f.as_handle().map(Handle::from_raw)
        {
            self.realm.set_fn_source(h, alloc::rc::Rc::from(text));
        }

        // `Function`-created functions are named "anonymous".
        if let Some(h) = f.as_handle().map(Handle::from_raw) {
            // Tag it so the `%ThrowTypeError%` poison stays conservative for a
            // dynamically-built function (a dynamic generator must still throw).
            self.realm
                .set_hidden_property(h, DYN_FN_MARKER, NanBox::boolean(true));
            // Surface `name`/`length` as own data properties with the spec
            // attributes, matching other built-in functions.
            let len = func
                .params
                .iter()
                .take_while(|p| !p.rest && p.default.is_none())
                .count();
            self.install_fn_name_length(h, "anonymous", len as u32);
            // `GetPrototypeFromConstructor(newTarget, fallbackProto)`
            // (CreateDynamicFunction step 22/18): the built function's
            // `[[Prototype]]` derives from `newTarget`'s realm. The VM already
            // set the function's realm's kind-appropriate fallback
            // (`%Function.prototype%` / `%GeneratorFunction.prototype%` / …); a
            // cross-realm `newTarget` (`Reflect.construct(Function, …, otherRealmC)`)
            // whose `.prototype` is a non-Object re-links to *its* realm's
            // `%Function.prototype%` (via `realm_default_proto`, keyed on the
            // fallback's `constructor.name`). A same-realm / plain-call `newTarget`
            // (`== callee` or absent) leaves the fallback untouched. The
            // `GeneratorFunction`/`AsyncFunction`/`AsyncGeneratorFunction` families
            // are NOT bare globals, so their cross-realm intrinsic cannot be
            // re-resolved this way — those `*/proto-from-ctor-realm` cases remain
            // deferred (and are also gated on cross-realm `eval` running in the
            // target realm, which it does not yet).
            let default = self.realm.object_proto(h);
            // For the non-bare-global families (`function*` / `async function` /
            // `async function*`), a cross-realm `newTarget` with a non-object
            // `.prototype` must derive *its* realm's `%…Function.prototype%`, which
            // the generic remap (keyed on `constructor.name` as a global) cannot
            // resolve — route those through the family-aware helper. A plain
            // `function` (whose `%Function.prototype%` IS a bare global) and every
            // same-realm case go through the generic `instance_proto_checked`.
            let is_family = matches!(keyword, "function*" | "async function*" | "async function");
            let remapped = if is_family
                && new_target.as_handle().is_some()
                && new_target.as_handle() != callee.as_handle()
                && let Some(nt) = new_target.as_handle().map(Handle::from_raw)
            {
                let ntp = self.read_constructor_prototype(nt)?;
                if self.is_object_value(ntp) {
                    ntp.as_handle().map(Handle::from_raw)
                } else {
                    // Step 4 goes through `GetFunctionRealm(newTarget)`, which
                    // throws when the chain reaches a revoked proxy.
                    self.guard_function_realm(nt)?;
                    self.realm_family_fn_proto(nt, keyword, default)
                }
            } else {
                self.instance_proto_checked(new_target, callee, default)?
            };
            if let Some(proto) = remapped {
                self.realm.set_native_proto(h, proto);
            }
            // `GetFunctionRealm` tagging: a dynamic function belongs to the realm of
            // the `Function`/`GeneratorFunction`/… whose `[[Construct]]` built it
            // (`callee`), so a subsequent `new other.Function()` used as a
            // cross-realm `newTarget` is recognized by `GetPrototypeFromConstructor`.
            if let Some(idx) = callee
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|ch| self.get_function_realm(ch))
            {
                self.note_fn_realm(h.to_raw(), idx);
            }
        }
        Ok(f)
    }

    // --- functions ---

    /// Declaration instantiation for a Script (GlobalDeclarationInstantiation)
    /// or eval code (`eval_code`, EvalDeclarationInstantiation) about to run on
    /// the VM: `var` and Annex B block-function names bind as `undefined` in the
    /// variable environment (the global object's properties too, at global
    /// scope), top-level function declarations bind as `undefined` (the VM code
    /// stores each function's closure before any user code runs — eval code
    /// declares them itself, `hoist_skip_fns`), and the top-level lexical names
    /// enter their temporal dead zone. The Annex B.3.3.3 rule differs for eval
    /// code (B.3.3.2): a block function whose name matches an enclosing
    /// parameter still updates that binding in eval code.
    fn declaration_instantiation(
        &mut self,
        stmts: &[Stmt],
        eval_code: bool,
    ) -> Result<(), ExecError> {
        let lists = script_decls::DeclLists::of_script(stmts, self.strict);
        self.declaration_instantiation_of(&lists, eval_code)
    }

    /// [`declaration_instantiation`](Self::declaration_instantiation) over a
    /// body's declaration lists ([`script_decls::DeclLists`]: from its AST, or
    /// a compiled script artifact's [`ScriptDecls`]).
    pub(crate) fn declaration_instantiation_of(
        &mut self,
        lists: &script_decls::DeclLists<'_>,
        eval_code: bool,
    ) -> Result<(), ExecError> {
        // `var` names hoist to the function/program scope as `undefined` (so a
        // read before the declaration yields `undefined`, not a ReferenceError).
        // Done first; a same-named function declaration then overwrites it.
        // This is a function/program/eval variable-environment boundary: the
        // variable scope is where `var`/top-level functions hoist, and where
        // the Annex B.3.3 runtime update for a block function writes. For an
        // eval body this may be an OUTER environment (the spec `varEnv`,
        // supplied via `eval_var_scope`) distinct from the fresh lexical
        // `self.current`; otherwise it is `self.current` itself.
        self.var_scope = self
            .eval_var_scope
            .take()
            .unwrap_or_else(|| self.current.clone());
        self.annexb_block_fns = Vec::new();
        let mut var_names: Vec<&str> = lists.vars.clone();
        // Annex B: a function declared inside a block also var-hoists its name
        // to the enclosing function scope (initially `undefined`).
        //
        // B.3.3 is a **sloppy-mode** web-compatibility extension only. In
        // strict code a block-level function declaration is an ordinary
        // lexical declaration of that block, so its name must not appear in
        // the variable environment at all and a reference outside the block is
        // a ReferenceError.
        let mut block_fn_names: Vec<(&str, Span)> = Vec::new();
        if !self.strict {
            block_fn_names.extend(lists.block_fns.iter().copied());
            block_fn_names.retain(|(name, _)| self.annexb_block_fn_hoists(name, eval_code));
        }
        // A block-function name qualifies for the B.3.3 runtime update unless
        // it collides with a parameter or other binding already present in the
        // variable environment (where the function-code extension B.3.3.2 does
        // not apply). In eval code (B.3.3.3) such a collision is permitted, so
        // the binding is still updated.
        // NB: `arguments` is deliberately *not* special-cased here.
        // FunctionDeclarationInstantiation step 22.f appends "arguments" to
        // `parameterNames` whenever an arguments object is created, and
        // B.3.2.1 applies only when `F` is not in `parameterNames` — so
        // `(function(){ { function arguments(){} } })` must leave `arguments`
        // bound to the arguments object. (`annexB/language/function-code/
        // block-decl-func-skip-arguments.js` is normative here;
        // `staging/sm/lexical-environment/block-scoped-functions-annex-b-\
        // arguments.js` encodes the older SpiderMonkey behaviour and
        // contradicts it — V8 still fails that test262 test.) The `has_local`
        // test below covers this: the arguments object already occupies the
        // binding.
        for (name, span) in &block_fn_names {
            if eval_code || !self.var_scope.has_local(name) {
                self.annexb_block_fns.push((String::from(*name), *span));
            }
        }
        // The spec's binding-creation order, observable at global scope as
        // the global object's own-property order (GlobalDeclarationInstantiation
        // and EvalDeclarationInstantiation, with Annex B.3.2.2 / B.3.2.3):
        // first the Annex B block-function names that are neither a top-level
        // function nor a `var` name, then the top-level functions (each placed
        // by its *last* declaration: `functionsToInitialize` is built walking
        // the declarations in reverse), then the `var` names.
        let fn_names = lists.fns.clone();
        let mut early_seen: alloc::collections::BTreeSet<&str> =
            var_names.iter().copied().collect();
        early_seen.extend(fn_names.iter().copied());
        for (name, _) in &block_fn_names {
            if early_seen.insert(name) {
                self.instantiate_var_name(name, eval_code);
            }
        }
        for name in fn_names {
            self.instantiate_function_name(name, eval_code);
        }
        var_names.extend(block_fn_names.iter().map(|(n, _)| *n));
        for name in var_names {
            self.instantiate_var_name(name, eval_code);
        }
        // Record this body's top-level lexical (`let`/`const`/`class`) names on
        // the (shared) variable-environment frame. In the spec a non-strict
        // function body keeps a lexical Environment Record distinct from its
        // variable Environment Record; this engine merges them into one frame,
        // so the recorded set is what EvalDeclarationInstantiation consults to
        // reject a sloppy direct `eval("var x")` that collides with a top-level
        // `let`/`const`/`class` of the enclosing body. Marked on `self.current`
        // (where those declarations bind: the function body scope, or an eval's
        // fresh lexical env), not on `var_scope` (which, for an eval, is the
        // outer variable environment).
        for &name in &lists.lexical {
            self.current.mark_lexical(name);
        }
        // Lexical declaration instantiation (script / function body / eval /
        // module / block scope): `let`/`const`/`class` names bound directly in
        // this statement list (not in a nested block — those instantiate at their
        // own scope entry) are pre-declared in their Temporal Dead Zone at scope
        // entry, before any statement runs. A reference before the declaration's
        // initializer executes then throws a ReferenceError — a read via
        // `read_ident_ref` (which checks `is_tdz`) and a write via the assign path
        // (which checks it too). The initializer later clears the sentinel with
        // `declare`/`declare_const`. `has_local` guards against re-declaring a
        // name already bound here (e.g. a top-level function declaration; a true
        // let/const-vs-function collision is an early SyntaxError caught earlier).
        for &name in &lists.lexical {
            if !self.current.has_local(name) {
                self.current.declare(name, NanBox::tdz());
            }
        }
        Ok(())
    }

    /// Annex B.3.2.2 / B.3.2.3 (with B.3.4's catch-parameter exemption):
    /// whether the block-level function `name` of a sloppy Script or eval body
    /// var-hoists. It does not when, for eval code, a lexical binding of that
    /// name sits between the eval's lexical environment and its variable
    /// environment (`bindingExists`), nor, at global scope, when a global
    /// lexical declaration has that name or CanDeclareGlobalVar fails
    /// (`fnDefinable` is false). Neither case is an error: the declaration
    /// just stays block-scoped.
    fn annexb_block_fn_hoists(&self, name: &str, eval_code: bool) -> bool {
        if eval_code {
            let mut env = Some(self.current.clone());
            while let Some(e) = env {
                if e.ptr_eq(&self.var_scope) {
                    // A function body's top-level lexical names share its
                    // variable-environment frame (see `mark_lexical`).
                    if !e.ptr_eq(&self.global_scope) && e.has_lexical(name) {
                        return false;
                    }
                    break;
                }
                if !e.is_catch() && e.has_local(name) {
                    return false;
                }
                env = e.parent();
            }
        }
        if self.var_scope.ptr_eq(&self.global_scope)
            && let Some(g) = self.global_this.as_handle().map(Handle::from_raw)
        {
            let own = self.realm.has_own(g, name) || self.realm.accessor(g, name).is_some();
            // A global lexical binding lives in the global scope frame but is
            // no own property of the global object.
            if !own && (self.global_scope.has_local(name) || !self.realm.is_extensible(g)) {
                return false;
            }
        }
        true
    }

    /// One `var` (or Annex B block-function) name of
    /// [`declaration_instantiation`](Self::declaration_instantiation): binds it
    /// as `undefined` in the variable environment and, at global scope,
    /// reserves its global-object property (CreateGlobalVarBinding).
    fn instantiate_var_name(&mut self, name: &str, eval_code: bool) {
        let at_global = self.var_scope.ptr_eq(&self.global_scope);
        let global_obj = self.global_this.as_handle().map(Handle::from_raw);
        // At global scope a `var`/Annex-B name that *already* exists as a
        // global-object own property IS that binding: don't shadow it with
        // a fresh `undefined` scope binding (it must keep its current value
        // and the property's attributes; an identifier read falls back to
        // the global-object property — see `read_ident_ref`). This is the
        // EvalDeclarationInstantiation "binding is not reinitialized" rule.
        // An existing *accessor* property counts as the binding too (it
        // is an own property of the global object), so a `var` of that
        // name must neither shadow nor overwrite it.
        let global_has = at_global
            && global_obj.is_some_and(|g| {
                self.realm.has_own(g, name) || self.realm.accessor(g, name).is_some()
            });
        if !self.var_scope.has_local(name) && !global_has {
            // A sloppy `eval`'s `var` in a *non-global* variable
            // environment is a deletable binding (`delete` removes it);
            // ordinary and global `var` bindings are not.
            if eval_code && !at_global {
                self.var_scope.declare_deletable(name, NanBox::undefined());
            } else {
                self.var_scope.declare(name, NanBox::undefined());
            }
        }
        // A global `var` reserves an own property on the global object
        // (initially `undefined` until the declaration's initializer runs),
        // so `typeof x` / `this.x` see the hoisted binding. Don't clobber a
        // pre-existing global property (e.g. a built-in of the same name).
        if at_global
            && !global_has
            && let Some(g) = global_obj
        {
            self.realm.set_property(g, name, NanBox::undefined());
            // A global `var`/function binding created by *script* code is
            // non-configurable (CreateGlobalVarBinding with deletable
            // false). Bindings created by global *eval* code are deletable
            // (configurable), so only lock script-scope ones — a
            // `$262.evalScript` body is a Script, so it locks too.
            // (A `node:vm` context's sandbox keeps them configurable, as
            // Node's contextified global does.)
            if (!eval_code || self.script_eval_globals) && !self.vm_running_contextified() {
                self.realm.set_non_configurable_property(g, name);
            }
        }
    }

    /// One top-level function declaration `name` of
    /// [`declaration_instantiation`](Self::declaration_instantiation)
    /// (CreateGlobalFunctionBinding at global scope). Eval code binds its
    /// functions itself (`hoist_skip_fns`): then only a missing global-object
    /// property is created here, so that the property order is the spec's.
    fn instantiate_function_name(&mut self, name: &str, eval_code: bool) {
        // The binding is created holding `undefined`: the VM code
        // stores the function's closure before any user code runs.
        let value = NanBox::undefined();
        let at_global_var = self.var_scope.ptr_eq(&self.global_scope);
        let global_obj = self.global_this.as_handle().map(Handle::from_raw);
        // A function/program top-level declaration binds in the
        // variable environment (for an eval body, the outer `varEnv`).
        // A sloppy `eval`'s function declaration in a non-global
        // variable environment is a deletable binding.
        let skip = self.hoist_skip_fns;
        if skip {
            // The VM code binds the declaration in the variable environment.
        } else if eval_code && !at_global_var {
            self.var_scope.declare_deletable(name, value);
        } else {
            self.var_scope.declare(name, value);
        }
        // A global function declaration also publishes on the global
        // object (`function f(){}; this.f === f`).
        if at_global_var && let Some(g) = global_obj {
            // CreateGlobalFunctionBinding. When there is no existing own
            // property, or it is configurable, (re)define with full data
            // attributes: writable, enumerable, and configurable set to
            // the binding's *deletable* flag. A binding created by
            // *script* code (top-level program or `$262.evalScript`) is
            // non-configurable (deletable = false); one created by global
            // `eval` code is configurable (deletable = true). When the
            // existing property is non-configurable (but declarable —
            // validated by CanDeclareGlobalFunction above), update only
            // the value and preserve its attributes.
            let deletable =
                (eval_code && !self.script_eval_globals) || self.vm_running_contextified();
            let has_own = self.realm.has_own(g, name) || self.realm.accessor(g, name).is_some();
            if skip && has_own {
                return;
            }
            let redefine_attrs = !has_own || !self.realm.property_is_non_configurable(g, name);
            if redefine_attrs {
                // A configurable *accessor* is fully replaced by the
                // function's data property (its getter/setter must not
                // survive, and must not run).
                self.realm.clear_accessor(g, name);
            }
            self.realm.force_set_property(g, name, value);
            if redefine_attrs {
                self.realm.clear_readonly_property(g, name);
                self.realm.clear_hidden_property(g, name);
                if deletable {
                    self.realm.clear_non_configurable_property(g, name);
                } else {
                    self.realm.set_non_configurable_property(g, name);
                }
            }
            self.sync_global_binding_attrs(g, name);
        }
    }

    /// Calls `callee` with `args`.
    fn call(&mut self, callee: NanBox, args: &[NanBox]) -> Result<NanBox, ExecError> {
        self.call_with_this(callee, NanBox::undefined(), args)
    }

    /// Interns `s` to a `&'static str` (leak-once, deduped), for the `intl` number options
    /// whose `currency`/`unit` fields are `'static`.
    #[cfg(feature = "intl")]
    fn intern_static(&mut self, s: &str) -> &'static str {
        if let Some(&v) = self.intl_intern.get(s) {
            return v;
        }
        let leaked: &'static str = alloc::boxed::Box::leak(String::from(s).into_boxed_str());
        self.intl_intern.insert(String::from(s), leaked);
        leaked
    }

    /// A `TypeError` throw with `message`, ready to bubble out of `read_member`
    /// etc. as `Err(ExecError::Throw(..))`.
    fn type_error(&mut self, message: &str) -> ExecError {
        let m = self.new_str(message);
        ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m)))
    }

    /// The `TypeError` of iterating `v`, which has no `@@iterator` method
    /// (`Realm::not_iterable_message`).
    pub(crate) fn not_iterable(&mut self, v: NanBox) -> ExecError {
        let m = self.realm.not_iterable_message(v);
        self.type_error(&m)
    }

    /// The constructor for an [`ERROR_NAMES`] entry. Most are global bindings;
    /// `CompileError`/`LinkError`/`RuntimeError` are reachable only through the
    /// `WebAssembly` namespace object, so a plain scope lookup misses them.
    ///
    /// The global binding is read from `global_scope` first so a *local* shadow
    /// (`function TypeError() {}` inside a function body) cannot divert an
    /// engine-created error onto the user function's `prototype`; `current` is the
    /// fallback for early bootstrap, before the constructors are bound.
    fn error_ctor_by_name(&mut self, name: &str) -> Option<NanBox> {
        if let Some(v) = self
            .intrinsic_global(name)
            .or_else(|| self.current.get(name))
        {
            return Some(v);
        }
        self.intrinsic_global("WebAssembly")
            .or_else(|| self.current.get("WebAssembly"))
            .and_then(|ns| ns.as_handle())
            .map(Handle::from_raw)
            .and_then(|ns| self.realm.get_property(ns, name))
    }

    /// The `RangeError` a recursion that ran out of native stack throws.
    #[cold]
    #[inline(never)]
    pub(crate) fn stack_exhausted(&mut self) -> ExecError {
        let m = self.new_str(crate::nbvm::STACK_EXHAUSTED);
        ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m)))
    }

    /// A compile failure as an interpreter completion: a program nested too
    /// deep for the native stack, or one needing more registers than a frame
    /// has (`f(f(f(…)))` some 14,000 deep), is a thrown `RangeError`; any
    /// other refusal is the engine limitation `refused`.
    pub(crate) fn compile_error(
        &mut self,
        e: &crate::nbvm::CompileError,
        refused: &'static str,
    ) -> ExecError {
        match e {
            crate::nbvm::CompileError::TooDeep => self.stack_exhausted(),
            crate::nbvm::CompileError::Unsupported(
                message @ (crate::nbvm::TOO_MANY_REGISTERS | crate::nbvm::FUNCTION_TOO_LARGE),
            ) => {
                let m = self.new_str(message);
                ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m)))
            }
            _ => ExecError::Unsupported(refused),
        }
    }

    fn make_error(&mut self, id: u16, message: Option<NanBox>) -> NanBox {
        let name = ERROR_NAMES[(id - N_ERROR_BASE) as usize];
        let obj = self.realm.new_object();
        // Link the error object to its constructor's `.prototype` (so
        // `Object.getPrototypeOf(new TypeError) === TypeError.prototype`,
        // `Object.prototype.toString` reports `[object Error]`, and the inherited
        // `Error.prototype.toString`/`constructor` resolve).
        // Resolve the *intrinsic* error constructor from the global scope, not the
        // current lexical scope: a local shadow (`(function(){ function TypeError(){}
        // … })()`) must not divert an engine-created `TypeError` onto the user
        // function's `prototype`. (User functions now carry a real own `prototype`,
        // so a `get_property` on a shadowing binding would otherwise resolve to it
        // instead of falling through.) Fall back to `current` only if the global
        // binding is absent (early bootstrap, before the constructors are bound).
        // When a *cross-realm* intrinsic is executing (`cur_realm` is set — e.g.
        // `otherRealm.String.prototype.valueOf` called on a bad `this`, or a class
        // method from a class evaluated in another realm hitting a brand-check
        // failure), the thrown error must be that realm's `%TypeError%` — resolve
        // the constructor from *that realm's* global object, not the main realm's.
        let realm_global = self
            .cur_realm
            .filter(|i| *i < self.created_realms.len())
            .and_then(|i| self.created_realms[i].global_this.as_handle())
            .map(Handle::from_raw);
        // The `WebAssembly.*` error subclasses are namespaced, not global, in every
        // realm — hence the second lookup through the namespace object.
        let realm_ctor = realm_global.and_then(|gt| {
            let captured = alloc::format!("{INTRINSIC_GLOBAL_PREFIX}{name}");
            self.realm.get_property(gt, &captured).or_else(|| {
                self.realm
                    .get_property(gt, &alloc::format!("{INTRINSIC_GLOBAL_PREFIX}WebAssembly"))
                    .and_then(|ns| ns.as_handle())
                    .map(Handle::from_raw)
                    .and_then(|ns| self.realm.get_property(ns, name))
            })
        });
        let ctor = match realm_ctor {
            Some(c) => Some(c),
            None => match self.error_ctor_cached((id - N_ERROR_BASE) as usize) {
                Some(c) => Some(c),
                None => self.error_ctor_by_name(name),
            },
        };
        let linked = if let Some(proto) = ctor
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_object_proto(obj, Some(proto));
            true
        } else {
            false
        };
        // An error instance has no own `name`: it inherits `<Error>.prototype.name`
        // (so `Object.getOwnPropertyNames(new TypeError("m"))` is `["message"]`,
        // and reassigning `TypeError.prototype.name` renames engine-thrown errors
        // too). Only an error made before its constructor exists (early
        // bootstrap) carries the name itself.
        if !linked {
            let name_v = self.new_str(name);
            self.realm.set_property(obj, "name", name_v);
            self.realm.mark_hidden(obj, "name");
        }
        // Only when `message` is present (not undefined) is an own, non-enumerable
        // `message` data property created (ECMA-262 20.5.8.1 InstallErrorCause /
        // the Error constructor step: `If message is not undefined …`). Otherwise
        // the instance inherits `Error.prototype.message` (the empty string), and
        // `err.hasOwnProperty("message")` is `false`.
        // The stack first (nothing here can observe the order). Per the
        // error-stack-accessor proposal, `stack` is an inherited accessor on
        // `Error.prototype` (see `N_ERROR_PROTO_STACK_GET`/`_SET`) driven by
        // the `[[ErrorData]]` brand, not an own property of each instance;
        // in V8's shape (`own_stack`, a Node host) it is an own accessor,
        // the first own key.
        let data = match self.error_ctor_skip.take() {
            Some(skip) => self.capture_error_stack_ctor(skip),
            None => self.capture_error_stack(obj, false),
        };
        if self.own_stack {
            self.install_own_stack(obj, data != NanBox::boolean(false));
        }
        if let Some(m) = message
            && !matches!(m.unpack(), Unpacked::Undefined)
        {
            let msg_str = self.realm.to_display_string(m);
            let msg = self.new_str(&msg_str);
            self.realm.set_property(obj, "message", msg);
            self.realm.mark_hidden(obj, "message");
        }
        // Stamp the `[[ErrorData]]` brand (hidden; see `ERROR_DATA`) so
        // `Error.isError` recognizes this as a genuine Error instance.
        self.realm.set_hidden_property(obj, ERROR_DATA, data);
        NanBox::handle(obj.to_raw())
    }

    /// [`make_error`](Self::make_error) for an `Error` constructor's call:
    /// its stack starts at the call (noted by the calling op) rather than at
    /// an op that throws — or, for `super(…)` from a subclass constructor
    /// (`new_target` a VM function), below that constructor's frames, as V8
    /// leaves them out.
    pub(crate) fn make_error_ctor(
        &mut self,
        id: u16,
        message: Option<NanBox>,
        new_target: Option<NanBox>,
    ) -> NanBox {
        let skip = new_target
            .and_then(|v| v.as_handle())
            .and_then(|f| self.realm.vm_function(Handle::from_raw(f)))
            .map(|(id, _)| id);
        self.error_ctor_skip = Some(skip);
        let err = self.make_error(id, message);
        self.error_ctor_skip = None;
        err
    }

    /// Notes the native error class of the error `obj` whose prototype is
    /// about to change from `current` (see [`ERROR_CLASS`]): the class whose
    /// intrinsic prototype `current` is, other than `Error`'s — a subclass's
    /// instance stays an `Error`, as in V8. (Kept here rather than at
    /// creation, which no error then pays for.)
    pub(crate) fn note_error_class(&mut self, obj: Handle, current: Option<Handle>) {
        let Some(current) = current else {
            return;
        };
        if !self.realm.has_own(obj, ERROR_DATA) || self.realm.has_own(obj, ERROR_CLASS) {
            return;
        }
        for i in 1..ERROR_NAMES.len() {
            let proto = self
                .error_ctor_cached(i)
                .and_then(|c| c.as_handle())
                .and_then(|c| self.realm.get_property(Handle::from_raw(c), "prototype"))
                .and_then(|p| p.as_handle());
            if proto == Some(current.to_raw()) {
                self.realm
                    .set_hidden_property(obj, ERROR_CLASS, NanBox::number(i as f64));
                return;
            }
        }
    }

    /// The native error class V8 names the error `v` by past its prototype
    /// (see `ERROR_CLASS`): `None` for no error.
    #[must_use]
    pub fn error_class_name(&self, v: NanBox) -> Option<&'static str> {
        let h = v.as_handle().map(Handle::from_raw)?;
        if !self.realm.has_own(h, ERROR_DATA) {
            return None;
        }
        let i = self
            .realm
            .get_property(h, ERROR_CLASS)
            .and_then(|n| n.as_number())
            .map_or(0, |n| n as usize);
        Some(ERROR_NAMES.get(i).copied().unwrap_or("Error"))
    }

    /// Allocates a heap string and returns its boxed handle.
    fn new_str(&mut self, s: &str) -> NanBox {
        NanBox::handle(self.realm.new_string(s).to_raw())
    }

    /// A String of the JavaScript text of non-internal storage key `key` (see
    /// [`crate::realm::key_wtf8`]: lossless, a lone surrogate included).
    fn new_key_str(&mut self, key: &str) -> NanBox {
        NanBox::handle(self.realm.key_string(key).to_raw())
    }

    /// Allocates a heap string from raw **WTF-8 bytes** (lone surrogates
    /// preserved) and returns its boxed handle.
    fn new_str_bytes(&mut self, bytes: alloc::vec::Vec<u8>) -> NanBox {
        NanBox::handle(self.realm.new_string_wtf8(bytes).to_raw())
    }

    /// `Ok` while a string being built has `len` bytes at most the string
    /// length cap (`realm.limits.max_string_len`, the cap `+` enforces), and the
    /// `RangeError("Invalid string length")` to throw once it is past it. A
    /// builder checks as it grows, so an over-long result throws before the
    /// buffer reaches gigabytes.
    #[inline]
    pub(crate) fn check_str_len(&mut self, len: usize) -> Result<(), ExecError> {
        if len > self.realm.limits.max_string_len {
            return Err(self.string_length_error());
        }
        Ok(())
    }

    /// The `RangeError("Invalid string length")` a string past the length cap throws.
    #[cold]
    pub(crate) fn string_length_error(&mut self) -> ExecError {
        let m = self.new_str("Invalid string length");
        ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m)))
    }

    /// The UTF-16 units `[a, b)` of the string `rope` (whose bytes, flat or
    /// materialized, are `bytes`) as a new string value, sharing a flat
    /// rope's buffer when the result is long (see [`Rope::slice_units`](crate::rope::Rope::slice_units)).
    /// `TrimString` of the flat string `rope` (its bytes `bytes`), the kept
    /// part sharing its buffer rather than copied.
    fn trimmed_str(
        &mut self,
        rope: &crate::rope::Rope,
        bytes: &[u8],
        start: bool,
        end: bool,
    ) -> NanBox {
        match str_rope::trim_rope(rope, start, end) {
            Some(out) => NanBox::handle(self.realm.new_string_from_rope(out).to_raw()),
            None => self.new_str_bytes(trim_wtf8(bytes, start, end).to_vec()),
        }
    }

    fn new_str_slice(
        &mut self,
        rope: &crate::rope::Rope,
        bytes: &[u8],
        a: usize,
        b: usize,
    ) -> NanBox {
        if let Some(h) = self.realm.new_string_slice(rope, a, b) {
            return NanBox::handle(h.to_raw());
        }
        let out = crate::wtf8::slice_utf16_ascii(bytes, a, b, rope.is_ascii());
        self.new_str_bytes(out)
    }

    /// `ToString(v)` as WTF-8 bytes, fallibly: an object runs ToPrimitive(string)
    /// (its `@@toPrimitive`/`toString`/`valueOf`, which may throw); a Symbol is a
    /// TypeError. A surrogate-bearing string value is preserved losslessly.
    fn arg_string_bytes_fallible(&mut self, v: NanBox) -> Result<alloc::vec::Vec<u8>, ExecError> {
        // `coerce_primitive` returns some exotic objects (a RegExp, for one)
        // as-is, whose display string is not their `toString`, so the full
        // ToString runs here.
        self.coerce_to_string_bytes(v)
    }
}

/// Collects `var`-declared identifier names in `stmts`, recursing through nested
/// statements but NOT into nested function bodies (which have their own scope) —
/// for hoisting `var` bindings to the enclosing function/program scope.
/// If `stmt` is an `export <decl>` / `export default <decl>` wrapper around a
/// function/var/class declaration, returns the inner declaration; otherwise
/// returns `stmt` unchanged. Lets the shared hoisting machinery treat an
/// exported declaration exactly like a bare one.
#[cfg(all(feature = "module", feature = "std"))]
fn unwrap_exported_function(stmt: &Stmt) -> &Stmt {
    use crate::ast::ExportDecl;
    match stmt {
        Stmt::Export(ExportDecl::Decl { declaration, .. })
        | Stmt::Export(ExportDecl::Default { declaration, .. }) => declaration,
        _ => stmt,
    }
}

#[cfg(not(all(feature = "module", feature = "std")))]
fn unwrap_exported_function(stmt: &Stmt) -> &Stmt {
    stmt
}

/// Peels any `LabelledStatement` wrappers off `stmt`. A labelled function
/// declaration (`l: function f(){}`, `l0: l: function f(){}`) is a
/// `LabelledItem : FunctionDeclaration`, so it is a var-scoped declaration at a
/// function/script top level and a lexically-scoped declaration of an enclosing
/// Block — in both cases it must be instantiated like the bare form.
fn unwrap_labelled(stmt: &Stmt) -> &Stmt {
    let mut cur = stmt;
    while let Stmt::Labeled { body, .. } = cur {
        cur = body;
    }
    cur
}

pub(crate) fn collect_var_names<'a>(stmts: &'a [Stmt], out: &mut Vec<&'a str>) {
    use crate::ast::VarDeclKind;
    fn from_decl<'a>(decl: &'a crate::ast::VarDecl, out: &mut Vec<&'a str>) {
        if matches!(decl.kind, VarDeclKind::Var) {
            for d in &decl.declarations {
                // Every name bound by the target hoists, including the ones
                // inside a destructuring pattern (`var { a, b: [c] } = o;`
                // var-declares `a`, `c`) — BoundNames of a BindingPattern.
                collect_binding_idents(&d.target, out);
            }
        }
    }
    for stmt in stmts {
        match stmt {
            Stmt::Var(decl) => from_decl(decl, out),
            // `export var x = …` var-hoists `x` like a bare `var`.
            Stmt::Export(crate::ast::ExportDecl::Decl { declaration, .. }) => {
                if let Stmt::Var(decl) = &**declaration {
                    from_decl(decl, out);
                }
            }
            Stmt::Block { body, .. } => collect_var_names(body, out),
            Stmt::If {
                consequent,
                alternate,
                ..
            } => {
                collect_var_names(core::slice::from_ref(consequent), out);
                if let Some(alt) = alternate {
                    collect_var_names(core::slice::from_ref(alt), out);
                }
            }
            Stmt::While { body, .. }
            | Stmt::DoWhile { body, .. }
            | Stmt::Labeled { body, .. }
            | Stmt::With { body, .. } => {
                collect_var_names(core::slice::from_ref(body), out);
            }
            Stmt::For { init, body, .. } => {
                if let Some(crate::ast::ForInit::Var(decl)) = init {
                    from_decl(decl, out);
                }
                collect_var_names(core::slice::from_ref(body), out);
            }
            Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
                if let crate::ast::ForLeft::Decl {
                    kind: VarDeclKind::Var,
                    target,
                    ..
                } = left
                {
                    collect_binding_idents(target, out);
                }
                collect_var_names(core::slice::from_ref(body), out);
            }
            Stmt::Switch { cases, .. } => {
                for c in cases {
                    collect_var_names(&c.body, out);
                }
            }
            Stmt::Try {
                block,
                handler,
                finalizer,
                ..
            } => {
                collect_var_names(block, out);
                if let Some(h) = handler {
                    collect_var_names(&h.body, out);
                }
                if let Some(f) = finalizer {
                    collect_var_names(f, out);
                }
            }
            // `Stmt::Function` bodies have their own scope — not traversed.
            _ => {}
        }
    }
}

/// Whether a body's directive prologue contains `"use strict"` — a leading run
/// of string-literal expression statements, one of which is exactly `use strict`.
fn has_use_strict(stmts: &[Stmt]) -> bool {
    for stmt in stmts {
        match stmt {
            Stmt::Expr { expression, .. } => match &**expression {
                Expr::Str { value, span, .. } => {
                    // A Use Strict Directive's *source text* must be exactly
                    // `use strict` — no escape sequence or line continuation. The
                    // 10-character directive inside two quotes is 12 source bytes;
                    // an escaped form (`'use strict'`, `'use str\<LF>ict'`)
                    // cooks to the same value but is longer, so it is not a
                    // directive and does not trigger strict mode.
                    if &**value == b"use strict" && span.end.saturating_sub(span.start) == 12 {
                        return true;
                    }
                }
                _ => return false,
            },
            _ => return false,
        }
    }
    false
}

/// Collects the lexically-declared names (`let`/`const`/`class`) directly in a
/// statement list — i.e. the names that form the block's lexical environment.
/// Does not recurse into nested blocks or function bodies. Used for the Annex
/// B.3.3 early-error check.
fn collect_lexical_names<'a>(stmts: &'a [Stmt], out: &mut Vec<&'a str>) {
    use crate::ast::VarDeclKind;
    for stmt in stmts {
        match stmt {
            Stmt::Var(decl) if matches!(decl.kind, VarDeclKind::Let | VarDeclKind::Const) => {
                for d in &decl.declarations {
                    collect_binding_idents(&d.target, out);
                }
            }
            Stmt::Class(c) => {
                if let Some(id) = &c.id {
                    out.push(&id.name);
                }
            }
            // `export let/const/class X …` binds `X` lexically at the module top
            // level (its inner declaration is a `let`/`const`/`class`). Recurse so
            // the name is pre-declared in its TDZ like a bare lexical declaration.
            // (An `export var`/function declaration is *not* lexical, so the
            // recursion — which only collects `let`/`const`/`class` — skips it.)
            #[cfg(feature = "module")]
            Stmt::Export(crate::ast::ExportDecl::Decl { declaration, .. }) => {
                collect_lexical_names(core::slice::from_ref(declaration), out);
            }
            _ => {}
        }
    }
}

/// Pushes every identifier bound by a (possibly destructuring) binding target.
fn collect_binding_idents<'a>(target: &'a BindingTarget, out: &mut Vec<&'a str>) {
    use crate::ast::ArrayPatternElement;
    match target {
        BindingTarget::Ident(id) => out.push(&id.name),
        BindingTarget::Array(arr) => {
            for el in &arr.elements {
                match el {
                    ArrayPatternElement::Item { target, .. }
                    | ArrayPatternElement::Rest { target, .. } => {
                        collect_binding_idents(target, out)
                    }
                    ArrayPatternElement::Hole => {}
                }
            }
        }
        BindingTarget::Object(obj) => {
            for p in &obj.properties {
                collect_binding_idents(&p.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_idents(rest, out);
            }
        }
    }
}

/// Collects the names of function declarations that appear **inside a block** (at
/// any nesting depth below the immediate statement list). Per Annex B.3.3, such a
/// name is var-hoisted to the enclosing function scope — *unless* doing so would
/// create an early error, i.e. the name is also lexically bound (`let`/`const`/
/// `class`) in one of the block scopes enclosing the function declaration (up to
/// and including the function/eval top-level lexical scope). In that case the
/// legacy var-hoisting extension is skipped. The immediate top-level functions
/// are excluded — they are bound directly by the hoisting loop.
pub(crate) fn collect_block_function_names<'a>(stmts: &'a [Stmt], out: &mut Vec<(&'a str, Span)>) {
    use core::slice::from_ref;
    // `blocked` is the set of names lexically declared in any enclosing block on
    // the current path; a block function with such a name is not var-hoisted.
    fn walk<'a>(
        stmts: &'a [Stmt],
        out: &mut Vec<(&'a str, Span)>,
        in_block: bool,
        blocked: &[&'a str],
    ) {
        // Lexical names declared directly in this statement list shadow a
        // same-named block function nested deeper (Annex B early-error guard).
        let mut blocked_here: Vec<&str> = blocked.to_vec();
        collect_lexical_names(stmts, &mut blocked_here);
        // A *block's* own function declarations are lexical declarations of that
        // block, so they block a same-named declaration nested deeper: replacing
        // the inner one with `var f` would collide with the outer block's lexical
        // `f` and be an early error, which is exactly what B.3.3.1's "would not
        // produce any Early Errors" test rejects. (At a function/eval/program top
        // level — `in_block` false — function declarations are *var*-scoped, so
        // they block nothing.) The block's own declarations are still applicable:
        // the per-statement test below reads the enclosing `blocked`, and the
        // hypothetical replacement removes the very declaration being tested.
        if in_block {
            for stmt in stmts {
                if let Stmt::Function(f) = stmt
                    && let Some(id) = &f.id
                {
                    blocked_here.push(&id.name);
                }
            }
        }

        for stmt in stmts {
            match stmt {
                // Annex B.3.3 var-hoists only a *plain* FunctionDeclaration; a
                // generator / async / async-generator declaration is purely
                // lexical (block-scoped) and never gains an outer `var` binding.
                Stmt::Function(f) if in_block && !f.is_generator && !f.is_async => {
                    if let Some(id) = &f.id
                        && !blocked.contains(&&*id.name)
                    {
                        // The declaration's own span, not just its name: a *nested*
                        // block may redeclare the same name without qualifying (the
                        // outer block's lexical `f` blocks it), and the runtime
                        // update must fire only for the qualifying declaration.
                        out.push((&id.name, f.span));
                    }
                }
                Stmt::Block { body, .. } => walk(body, out, true, &blocked_here),
                Stmt::If {
                    consequent,
                    alternate,
                    ..
                } => {
                    walk(from_ref(consequent), out, true, &blocked_here);
                    if let Some(a) = alternate {
                        walk(from_ref(a), out, true, &blocked_here);
                    }
                }
                // A `with` body is an ordinary nested Statement for B.3.3: a
                // function declared in `with (o) { function f(){} }` still gains
                // the outer `var` binding (the object environment record is not a
                // variable environment).
                Stmt::While { body, .. }
                | Stmt::DoWhile { body, .. }
                | Stmt::With { body, .. }
                | Stmt::Labeled { body, .. } => walk(from_ref(body), out, true, &blocked_here),
                Stmt::For { init, body, .. } => {
                    // A `for (let/const …; …)` head introduces a lexical scope
                    // enclosing the body; its names block the extension.
                    let mut for_lex: Vec<&str> = blocked_here.clone();
                    if let Some(crate::ast::ForInit::Var(decl)) = init
                        && matches!(
                            decl.kind,
                            crate::ast::VarDeclKind::Let | crate::ast::VarDeclKind::Const
                        )
                    {
                        for d in &decl.declarations {
                            collect_binding_idents(&d.target, &mut for_lex);
                        }
                    }
                    walk(from_ref(body), out, true, &for_lex);
                }
                Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
                    let mut for_lex: Vec<&str> = blocked_here.clone();
                    if let crate::ast::ForLeft::Decl {
                        kind: crate::ast::VarDeclKind::Let | crate::ast::VarDeclKind::Const,
                        target,
                        ..
                    } = left
                    {
                        collect_binding_idents(target, &mut for_lex);
                    }
                    walk(from_ref(body), out, true, &for_lex);
                }
                Stmt::Try {
                    block,
                    handler,
                    finalizer,
                    ..
                } => {
                    walk(block, out, true, &blocked_here);
                    if let Some(h) = handler {
                        // Annex B.3.5: a *simple* (BindingIdentifier) catch
                        // parameter does NOT block a same-named block function
                        // from var-hoisting (`catch (f) { { function f(){} } }`
                        // still hoists `f`). A *destructuring* catch parameter's
                        // names are lexical and do block (a `var` of the same
                        // name there would be an early error).
                        let mut catch_blocked: Vec<&str> = blocked_here.clone();
                        if let Some(p @ (BindingTarget::Object(_) | BindingTarget::Array(_))) =
                            &h.param
                        {
                            collect_binding_idents(p, &mut catch_blocked);
                        }
                        walk(&h.body, out, true, &catch_blocked);
                    }
                    if let Some(f) = finalizer {
                        walk(f, out, true, &blocked_here);
                    }
                }
                Stmt::Switch { cases, .. } => {
                    // A switch body is a single lexical (block) scope shared by
                    // all cases.
                    let mut switch_lex: Vec<&str> = blocked_here.clone();
                    for case in cases {
                        collect_lexical_names(&case.body, &mut switch_lex);
                    }
                    for case in cases {
                        walk(&case.body, out, true, &switch_lex);
                    }
                }
                _ => {}
            }
        }
    }
    // The function/eval/program top-level lexical scope: its `let`/`const`/`class`
    // names also block the extension for a same-named nested block function.
    let mut top_lex: Vec<&str> = Vec::new();
    collect_lexical_names(stmts, &mut top_lex);
    walk(stmts, out, false, &top_lex);
}

/// The byte offset in WTF-8 `bytes` immediately after the first `unit` UTF-16
/// code units (clamped to `bytes.len()`). A `unit` landing inside an astral
/// surrogate pair rounds *up* to the end of that character.
pub(crate) fn unit_to_byte(bytes: &[u8], unit: usize) -> usize {
    let mut units = 0;
    for (cp, off, len) in wtf8_code_point_iter(bytes) {
        if units >= unit {
            return off;
        }
        units += if cp >= 0x1_0000 { 2 } else { 1 };
        let _ = len;
    }
    bytes.len()
}

/// The byte offset of UTF-16 unit `unit` in WTF-8 `bytes` (clamped to the
/// end), or `None` when the unit is the second half of a surrogate pair.
fn unit_byte_exact(bytes: &[u8], unit: usize) -> Option<usize> {
    let mut units = 0;
    for (cp, off, _) in wtf8_code_point_iter(bytes) {
        if units >= unit {
            return (units == unit).then_some(off);
        }
        units += if cp >= 0x1_0000 { 2 } else { 1 };
    }
    (units <= unit).then_some(bytes.len())
}

/// Whether a match of the WTF-8 `needle` can start or end inside a
/// surrogate pair of the haystack: it begins with a lone low surrogate or
/// ends with a lone high one, so byte comparison would miss it.
pub(crate) fn split_sensitive(needle: &[u8]) -> bool {
    crate::wtf8::leading_low_surrogate(needle).is_some()
        || crate::wtf8::trailing_high_surrogate(needle).is_some()
}

/// The UTF-16 code units of WTF-8 `bytes`.
fn to_units(bytes: &[u8]) -> Vec<u16> {
    crate::wtf8::utf16_units(bytes).collect()
}

/// `String.prototype.startsWith` at UTF-16 unit `pos` (already clamped to
/// the length) over WTF-8 `hay`.
pub(crate) fn starts_with_at_units(hay: &[u8], needle: &[u8], pos: usize, ascii: bool) -> bool {
    if ascii {
        return hay.len() - pos >= needle.len() && hay[pos..pos + needle.len()] == *needle;
    }
    match unit_byte_exact(hay, pos) {
        Some(b) if !split_sensitive(needle) => {
            hay.len() - b >= needle.len() && hay[b..b + needle.len()] == *needle
        }
        _ => {
            let (h, n) = (to_units(hay), to_units(needle));
            h.get(pos..pos + n.len()).is_some_and(|w| w == n.as_slice())
        }
    }
}

/// `String.prototype.endsWith` ending at UTF-16 unit `end` (already clamped
/// to the length) over WTF-8 `hay`.
pub(crate) fn ends_with_at_units(hay: &[u8], needle: &[u8], end: usize, ascii: bool) -> bool {
    if ascii {
        return end >= needle.len() && hay[end - needle.len()..end] == *needle;
    }
    match unit_byte_exact(hay, end) {
        Some(b) if !split_sensitive(needle) => {
            b >= needle.len() && hay[b - needle.len()..b] == *needle
        }
        _ => {
            let (h, n) = (to_units(hay), to_units(needle));
            end >= n.len() && h[end - n.len()..end] == n[..]
        }
    }
}

/// The number of UTF-16 code units in `bytes[..byte_off]`.
fn byte_to_unit(bytes: &[u8], byte_off: usize) -> usize {
    crate::wtf8::utf16_len(&bytes[..byte_off.min(bytes.len())])
}

/// Iterates `(code_point, byte_offset, byte_len)` over WTF-8 `bytes`. A thin
/// shim over [`crate::wtf8::code_points`] that also tracks the byte offset, for
/// the unit↔byte conversions the search/slice ops need.
fn wtf8_code_point_iter(bytes: &[u8]) -> impl Iterator<Item = (u32, usize, usize)> + '_ {
    let mut off = 0usize;
    core::iter::from_fn(move || {
        if off >= bytes.len() {
            return None;
        }
        let start = off;
        // Re-decode a single code point's byte length from the lead byte.
        let b0 = bytes[off];
        let len = if b0 < 0x80 {
            1
        } else if b0 < 0xE0 {
            2
        } else if b0 < 0xF0 {
            3
        } else {
            4
        }
        .min(bytes.len() - off);
        let cp = crate::wtf8::code_points(&bytes[off..off + len])
            .next()
            .unwrap_or(0xFFFD);
        off += len;
        Some((cp, start, len))
    })
}

/// `String.prototype.indexOf` over UTF-16 units: searches the WTF-8 `hay` for
/// the WTF-8 `needle` starting at UTF-16 unit `from`, returning the unit index
/// of the match (or `-1`). Mirrors JS: an empty needle matches at `from`.
pub(crate) fn index_of_units(hay: &[u8], needle: &[u8], from: usize, ascii: bool) -> f64 {
    // The empty string matches at the (already clamped) start position itself,
    // even one between the halves of a surrogate pair, which the byte
    // conversions below would round to a character boundary.
    if needle.is_empty() {
        return from as f64;
    }
    // A needle with a lone surrogate at an edge can match half of a pair,
    // which a WTF-8 byte search cannot see.
    if !ascii && split_sensitive(needle) {
        let (h, n) = (to_units(hay), to_units(needle));
        let from = from.min(h.len());
        return h
            .get(from..)
            .and_then(|t| t.windows(n.len()).position(|w| w == n.as_slice()))
            .map_or(-1.0, |i| (from + i) as f64);
    }
    // For an all-ASCII haystack a unit index *is* a byte index, so both
    // conversions are the identity. Walking them made `s.indexOf(x, i)` O(i),
    // and a loop over the string quadratic.
    let start_byte = if ascii {
        from.min(hay.len())
    } else {
        unit_to_byte(hay, from)
    };
    let to_unit = |b: usize| -> usize { if ascii { b } else { byte_to_unit(hay, b) } };
    find_bytes(hay, needle, start_byte).map_or(-1.0, |i| to_unit(i) as f64)
}

/// The first byte offset at or after `from` where `needle` (non-empty)
/// occurs in `hay`. A long haystack is scanned with a bad-character skip
/// table (Horspool): at each alignment the haystack byte under the needle's
/// last position decides how far the needle can slide without passing a
/// match, so most bytes are never looked at.
pub(crate) fn find_bytes(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let n = needle.len();
    let end = hay.len().checked_sub(n)?;
    if from > end {
        return None;
    }
    let first = needle[0];
    if n == 1 {
        return hay[from..]
            .iter()
            .position(|&b| b == first)
            .map(|i| from + i);
    }
    if end - from < 64 || n < 3 {
        return (from..=end).find(|&i| hay[i] == first && &hay[i..i + n] == needle);
    }
    let mut skip = [n; 256];
    for (k, &b) in needle[..n - 1].iter().enumerate() {
        skip[usize::from(b)] = n - 1 - k;
    }
    let last = needle[n - 1];
    let head = &needle[..n - 1];
    let mut i = from;
    while i <= end {
        let c = hay[i + n - 1];
        if c == last && &hay[i..i + n - 1] == head {
            return Some(i);
        }
        i += skip[usize::from(c)];
    }
    None
}

/// `String.prototype.lastIndexOf` over UTF-16 units: the last match of `needle`
/// in `hay` at or before unit `from` (`usize::MAX` for "anywhere"), as a unit
/// index, or `-1`.
fn last_index_of_units(hay: &[u8], needle: &[u8], from: usize, ascii: bool) -> f64 {
    // A limit between the halves of a pair, or a needle with a lone surrogate
    // at an edge: search the UTF-16 units themselves.
    if !ascii
        && (split_sensitive(needle) || (from != usize::MAX && unit_byte_exact(hay, from).is_none()))
    {
        let (h, n) = (to_units(hay), to_units(needle));
        if n.len() > h.len() {
            return -1.0;
        }
        let upper = from.min(h.len() - n.len());
        return (0..=upper)
            .rev()
            .find(|&i| h[i..i + n.len()] == n[..])
            .map_or(-1.0, |i| i as f64);
    }
    // See `index_of_units`: for an all-ASCII haystack, unit and byte indices
    // coincide, so neither conversion needs a walk.
    let limit_byte = if from == usize::MAX {
        hay.len()
    } else if ascii {
        from.min(hay.len())
    } else {
        unit_to_byte(hay, from)
    };
    let to_unit = |b: usize| -> usize { if ascii { b } else { byte_to_unit(hay, b) } };
    if needle.is_empty() {
        return to_unit(limit_byte.min(hay.len())) as f64;
    }
    // A needle longer than the haystack can never match.
    if needle.len() > hay.len() {
        return -1.0;
    }
    let max_start = hay.len() - needle.len();
    // The last start byte allowed is min(limit, max_start); scan downward.
    let upper = limit_byte.min(max_start);
    for i in (0..=upper).rev() {
        if &hay[i..i + needle.len()] == needle {
            return to_unit(i) as f64;
        }
    }
    -1.0
}

/// `TrimString` over WTF-8 `bytes`: the sub-slice without the leading
/// (`start`) and/or trailing (`end`) white space and line terminators. Works on
/// code points, so a lone surrogate (never white space) is kept intact.
pub(crate) fn trim_wtf8(bytes: &[u8], start: bool, end: bool) -> &[u8] {
    let is_ws = |cp: u32| char::from_u32(cp).is_some_and(crate::realm::is_js_whitespace);
    let mut lo = 0;
    if start {
        for (cp, off, len) in wtf8_code_point_iter(bytes) {
            if !is_ws(cp) {
                break;
            }
            lo = off + len;
        }
    }
    let mut hi = bytes.len();
    if end {
        while hi > lo {
            // Step back to the lead byte of the last code point.
            let mut i = hi - 1;
            while i > lo && (bytes[i] & 0xC0) == 0x80 {
                i -= 1;
            }
            let cp = crate::wtf8::code_points(&bytes[i..hi]).next().unwrap_or(0);
            if !is_ws(cp) {
                break;
            }
            hi = i;
        }
    }
    &bytes[lo..hi]
}

/// Splits WTF-8 `hay` on the non-empty WTF-8 `sep`, returning the segments as
/// WTF-8 byte buffers (the byte-level split is exact, as matches land on code-point
/// boundaries, unless `sep` can split a surrogate pair).
pub(crate) fn split_units(hay: &[u8], sep: &[u8]) -> Vec<Vec<u8>> {
    // A separator with a lone surrogate at an edge can split a pair: compare
    // the UTF-16 units themselves.
    if split_sensitive(sep) {
        let (h, n) = (to_units(hay), to_units(sep));
        let mut out = Vec::new();
        let (mut start, mut i) = (0, 0);
        while i + n.len() <= h.len() {
            if h[i..i + n.len()] == n[..] {
                out.push(crate::wtf8::from_utf16(&h[start..i]));
                i += n.len();
                start = i;
            } else {
                i += 1;
            }
        }
        out.push(crate::wtf8::from_utf16(&h[start..]));
        return out;
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i + sep.len() <= hay.len() {
        if &hay[i..i + sep.len()] == sep {
            out.push(hay[start..i].to_vec());
            i += sep.len();
            start = i;
        } else {
            i += 1;
        }
    }
    out.push(hay[start..].to_vec());
    out
}

/// Computes `[start, end)` char indices for `slice`, handling negative indices
/// (from the end) and an `undefined` end (to the length), clamped to `[0, len]`.
fn slice_bounds(start: f64, end: Option<f64>, len: usize) -> (usize, usize) {
    let clamp = |n: f64| -> usize {
        if n < 0.0 {
            (len as f64 + n).max(0.0) as usize
        } else {
            (n as usize).min(len)
        }
    };
    let a = clamp(start);
    let b = end.map_or(len, clamp);
    (a, b.max(a))
}

/// `padStart`/`padEnd` over UTF-16 units, on WTF-8 bytes: pads `s` with `pad`
/// (repeated, then truncated to a unit boundary) so the result is `target` units
/// long. `at_start == true` prepends the filler (padStart); otherwise appends
/// (padEnd). A `target` no greater than `s`'s length, or an empty `pad`, returns
/// `s` unchanged. Unit-length aware so an astral pad character counts as two.
pub(crate) fn pad_units(s: &[u8], target: usize, pad: &[u8], at_start: bool) -> Vec<u8> {
    let len = crate::wtf8::utf16_len(s);
    if len >= target || pad.is_empty() {
        return s.to_vec();
    }
    let need = target - len;
    let pad_unit_count = crate::wtf8::utf16_len(pad);
    // Build the filler from exactly `need` UTF-16 code units (per spec the fill is
    // truncated by *code unit*, which may leave a lone surrogate — not by whole
    // code point). Collect the pad's units and repeat them unit-by-unit.
    let pad_units: Vec<u16> = crate::wtf8::utf16_units(pad).collect();
    let mut units: Vec<u16> = Vec::with_capacity(need);
    let mut idx = 0usize;
    while units.len() < need {
        units.push(pad_units[idx % pad_unit_count]);
        idx += 1;
    }
    let filler = crate::wtf8::from_utf16(&units);
    // `wtf8::append` joins a lone high surrogate at the seam with a lone low
    // one into a single code point, as string concatenation does.
    let (first, second) = if at_start {
        (&filler[..], s)
    } else {
        (s, &filler[..])
    };
    let mut out = Vec::with_capacity(filler.len() + s.len());
    out.extend_from_slice(first);
    crate::wtf8::append(&mut out, second);
    out
}

/// `Number.prototype.toExponential` with `frac` fractional digits (`None` =
/// "as many digits as needed to represent the value uniquely", the
/// `Number::toString` digits). Never emits a `-0` sign; the exponent carries
/// an explicit sign (`1.23e+4`, `5e-3`).
fn format_exponential(n: f64, frac: Option<usize>) -> String {
    debug_assert!(n.is_finite());
    let neg = n.is_sign_negative() && n != 0.0;
    let abs = n.abs();
    let (digits, exp) = match frac {
        _ if abs == 0.0 => (alloc::vec![b'0'; frac.unwrap_or(0) + 1], 0),
        Some(f) => round_significant_half_up(abs, f + 1),
        None => {
            let (d, e) = crate::realm::shortest_decimal_digits(abs);
            (d.into_bytes(), e - 1)
        }
    };
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push(char::from(digits[0]));
    if digits.len() > 1 {
        out.push('.');
        out.extend(digits[1..].iter().map(|&b| char::from(b)));
    }
    out.push_str(if exp < 0 { "e-" } else { "e+" });
    out.push_str(&alloc::format!("{}", exp.abs()));
    out
}

/// The `sig` leading decimal digits of a finite `abs > 0`, rounded to nearest
/// with an exact tie going *up* (toExponential/toPrecision: "if there are two
/// such sets of e and n, pick the e and n for which n × 10^(e–f) is larger"),
/// and the decimal exponent of the first digit. Rust's correctly rounded
/// formatter breaks ties to even, so it only supplies digits: `sig + 3` of
/// them decide the rounding, unless the dropped tail reads exactly `500`,
/// which rounding inside those guard digits could fake. Then the exact
/// expansion (a double has at most 767 significant digits) settles it.
/// (Any other correctly rounded tail is below `500` exactly when the exact
/// remainder is below one half — `500` itself is a 3-digit value — so three
/// guard digits are as exact as thirty; more only make the formatting, which
/// dominates the cost, slower.)
fn round_significant_half_up(abs: f64, sig: usize) -> (Vec<u8>, i32) {
    fn split(s: &str) -> (Vec<u8>, i32) {
        let (mant, exp) = s.split_once('e').unwrap_or((s, "0"));
        (
            mant.bytes().filter(u8::is_ascii_digit).collect(),
            exp.parse().unwrap_or(0),
        )
    }
    let (mut digits, mut exp) = split(&alloc::format!("{:.*e}", sig + 2, abs));
    let tail = &digits[sig..];
    let up = if tail[0] != b'5' || tail[1..].iter().any(|&d| d != b'0') {
        tail[0] >= b'5'
    } else {
        let (exact, _) = split(&alloc::format!("{:.*e}", 780, abs));
        exact[sig] >= b'5'
    };
    digits.truncate(sig);
    if up {
        let mut i = sig;
        loop {
            if i == 0 {
                // Carry past the leading digit: `9.99 → 10.0`, one more decade.
                digits.insert(0, b'1');
                digits.truncate(sig);
                exp += 1;
                break;
            }
            i -= 1;
            if digits[i] == b'9' {
                digits[i] = b'0';
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    (digits, exp)
}

/// `Number.prototype.toPrecision(p)`: render `n` with `p` significant digits
/// (ties rounding up), in fixed notation unless the exponent is below -6 or
/// at least `p`.
pub(crate) fn format_precision(n: f64, p: usize) -> String {
    if !n.is_finite() {
        return crate::realm::js_number_string(n);
    }
    let (digits, e) = if n == 0.0 {
        (alloc::vec![b'0'; p], 0)
    } else {
        round_significant_half_up(n.abs(), p)
    };
    let mut out = String::new();
    if n < 0.0 {
        out.push('-');
    }
    let push_digits = |out: &mut String, d: &[u8]| out.extend(d.iter().map(|&b| char::from(b)));
    if e < -6 || e >= p as i32 {
        push_digits(&mut out, &digits[..1]);
        if p > 1 {
            out.push('.');
            push_digits(&mut out, &digits[1..]);
        }
        out.push_str(if e < 0 { "e-" } else { "e+" });
        out.push_str(&alloc::format!("{}", e.abs()));
    } else if e >= 0 {
        let int_len = e as usize + 1;
        push_digits(&mut out, &digits[..int_len]);
        if p > int_len {
            out.push('.');
            push_digits(&mut out, &digits[int_len..]);
        }
    } else {
        out.push_str("0.");
        out.extend(core::iter::repeat_n('0', (-e - 1) as usize));
        push_digits(&mut out, &digits);
    }
    out
}

use crate::realm::json_fast::json_quote_wtf8_into;

/// Reads exactly four hex digits from the char slice `c` starting at `at`,
/// returning the `u16` code unit. `None` if fewer than four hex digits are
/// present (a malformed `\u` escape).
fn json_hex4(c: &[char], at: usize) -> Option<u16> {
    let hex: String = c.get(at..at + 4)?.iter().collect();
    u16::from_str_radix(&hex, 16).ok()
}

/// Renders the integer part of `n` in `radix` (2–36), with a leading `-` for
/// negatives (matching `Number.prototype.toString(radix)` for integers).
/// A minimal `Number.prototype.toLocaleString` — groups the integer part with
/// `,` thousands separators (no locale data, so this is the en-US-ish default).
/// Coerces `n` to a typed-array element of the given kind index (see
/// [`TYPED_ARRAY_KINDS`]): integer kinds truncate then wrap (or clamp, for
/// `Uint8Clamped`); float kinds narrow precision.
/// Parses a `DataView` accessor name (`getInt32`, `setFloat64`, …) into
/// `(is_set, byte_size, signed, is_float)`, or `None` if it isn't one.
fn dataview_method(method: &str) -> Option<(bool, usize, bool, bool, bool)> {
    let (is_set, t) = if let Some(t) = method.strip_prefix("get") {
        (false, t)
    } else {
        let t = method.strip_prefix("set")?;
        (true, t)
    };
    // (size, signed, is_float, is_bigint)
    let (size, signed, is_float, is_bigint) = match t {
        "Int8" => (1, true, false, false),
        "Uint8" => (1, false, false, false),
        "Int16" => (2, true, false, false),
        "Uint16" => (2, false, false, false),
        "Int32" => (4, true, false, false),
        "Uint32" => (4, false, false, false),
        "Float16" => (2, false, true, false),
        "Float32" => (4, false, true, false),
        "Float64" => (8, false, true, false),
        "BigInt64" => (8, true, false, true),
        "BigUint64" => (8, false, false, true),
        _ => return None,
    };
    Some((is_set, size, signed, is_float, is_bigint))
}

pub(crate) fn coerce_typed(kind: u16, n: f64) -> f64 {
    match kind {
        7 => f64::from(n as f32),             // Float32
        8 => n,                               // Float64
        11 => f16_to_f64(f64_to_f16_bits(n)), // Float16 (round to nearest f16)
        2 => {
            // Uint8Clamped: clamp to 0..=255 with round-half-to-even (core only).
            if n.is_nan() || n <= 0.0 {
                0.0
            } else if n >= 255.0 {
                255.0
            } else {
                let fl = n as i64;
                let frac = n - fl as f64;
                let r = if frac < 0.5 {
                    fl
                } else if frac > 0.5 || fl % 2 != 0 {
                    fl + 1
                } else {
                    fl
                };
                r as f64
            }
        }
        _ => {
            if !n.is_finite() {
                return 0.0;
            }
            // Truncate toward zero, then reduce into range with integer math (no
            // std float methods, for the `alloc`-only build). Reducing modulo 2^32
            // first (exact) keeps `as i64` from saturating at |n| >= 2^63, where
            // e.g. `1e300` must store 0, not -1.
            let i = (crate::common::FloatExt::trunc(n) % 4_294_967_296.0) as i64;
            let (bits, signed) = match kind {
                0 => (8u32, true), // Int8
                1 => (8, false),   // Uint8
                3 => (16, true),   // Int16
                4 => (16, false),  // Uint16
                5 => (32, true),   // Int32
                _ => (32, false),  // Uint32
            };
            let modulus = 1i64 << bits;
            let mut u = i.rem_euclid(modulus);
            if signed && u >= modulus / 2 {
                u -= modulus;
            }
            u as f64
        }
    }
}

/// Segments a WTF-8 `input` per an `Intl.Segmenter` granularity, returning
/// `(index, segment, isWordLike)` triples where `index` is a **UTF-16 code-unit**
/// offset (the spec's string index — `segment.containing(i)` and `.index` are
/// defined over `String.prototype.length`, so an astral character advances by 2).
///
/// A JS string may hold **lone surrogates**, which no `&str`-based segmenter can
/// accept. The input is therefore cut into maximal valid-UTF-8 runs separated by
/// lone surrogate code points: each run is segmented normally, and each lone
/// surrogate becomes a segment of its own. That matches UAX-29, where a
/// surrogate is `Grapheme_Cluster_Break=Control` (and word-break `Other`), so it
/// always breaks on both sides — the boundaries are the same ones a
/// surrogate-aware segmenter would find.
fn segment_text(
    input: &[u8],
    granularity: &str,
) -> Vec<(usize, alloc::vec::Vec<u8>, Option<bool>)> {
    let mut out: Vec<(usize, alloc::vec::Vec<u8>, Option<bool>)> = Vec::new();
    let mut index = 0usize;
    let mut push = |seg: &[u8], is_word_like: Option<bool>| {
        let units = crate::wtf8::utf16_len(seg);
        out.push((index, seg.to_vec(), is_word_like));
        index += units;
    };
    // Walk the WTF-8 bytes, flushing each maximal UTF-8 run through the
    // granularity segmenter and emitting every lone surrogate on its own.
    let mut run_start = 0usize;
    let mut i = 0usize;
    while i <= input.len() {
        // A lone surrogate is stored as the 3-byte form `ED A0..BF 80..BF`.
        let surrogate = i + 3 <= input.len() && input[i] == 0xED && input[i + 1] >= 0xA0;
        if i == input.len() || surrogate {
            if run_start < i
                && let Some(run) = crate::wtf8::as_str(&input[run_start..i])
            {
                for (seg, wl) in segment_str(run, granularity) {
                    push(seg.as_bytes(), wl);
                }
            }
            if i == input.len() {
                break;
            }
            let wl = (granularity == "word").then_some(false);
            push(&input[i..i + 3], wl);
            i += 3;
            run_start = i;
        } else {
            i += 1;
        }
    }
    out
}

/// Segments a valid-UTF-8 run into `(segment, isWordLike)` pairs. `grapheme` is
/// per extended grapheme cluster; `word` alternates alphanumeric "word-like" runs
/// with separators; `sentence` splits after terminating punctuation.
#[cfg(feature = "intl")]
fn segment_str(input: &str, granularity: &str) -> Vec<(alloc::string::String, Option<bool>)> {
    use intl::unicode::segment;
    match granularity {
        "word" => segment::words(input)
            .map(|w| {
                let wl = Some(
                    w.chars()
                        .any(|c| intl::unicode::is_alphabetic(c) || intl::unicode::is_numeric(c)),
                );
                (alloc::string::String::from(w), wl)
            })
            .collect(),
        "sentence" => segment::sentences(input)
            .map(|s| (alloc::string::String::from(s), None))
            .collect(),
        // "grapheme" (default): UAX-29 extended grapheme clusters.
        _ => segment::graphemes(input)
            .map(|g| (alloc::string::String::from(g), None))
            .collect(),
    }
}

/// Hand-rolled en-US fallback used when the `intl` crate is unavailable.
#[cfg(not(feature = "intl"))]
fn segment_str(input: &str, granularity: &str) -> Vec<(alloc::string::String, Option<bool>)> {
    segment_text_fallback(input, granularity)
}

/// Hand-rolled en-US fallback used when the `intl` crate is unavailable: per-code-point
/// graphemes, alphanumeric word runs, and `.`/`!`/`?`-plus-space sentence splits.
#[cfg(not(feature = "intl"))]
fn segment_text_fallback(
    input: &str,
    granularity: &str,
) -> Vec<(alloc::string::String, Option<bool>)> {
    let chars: Vec<char> = input.chars().collect();
    let mut out: Vec<(alloc::string::String, Option<bool>)> = Vec::new();
    // Approximate UAX-29 word boundaries: group runs of one class — alphanumeric (word-like),
    // whitespace, or other — so punctuation and spaces become distinct segments (matching the
    // `intl` crate, e.g. `","` and `" "` split apart).
    let class = |c: char| -> u8 {
        if crate::unicode::is_alphanumeric(c) {
            0
        } else if crate::unicode::is_white_space(c) {
            1
        } else {
            2
        }
    };
    match granularity {
        "word" => {
            let mut i = 0;
            while i < chars.len() {
                let cls = class(chars[i]);
                let start = i;
                while i < chars.len() && class(chars[i]) == cls {
                    i += 1;
                }
                out.push((chars[start..i].iter().collect(), Some(cls == 0)));
            }
        }
        "sentence" => {
            let mut start = 0;
            let mut i = 0;
            while i < chars.len() {
                let c = chars[i];
                i += 1;
                // End a sentence after `.`/`!`/`?` followed by whitespace (or end).
                if matches!(c, '.' | '!' | '?') {
                    while i < chars.len() && crate::unicode::is_white_space(chars[i]) {
                        i += 1;
                    }
                    out.push((chars[start..i].iter().collect(), None));
                    start = i;
                }
            }
            if start < chars.len() {
                out.push((chars[start..].iter().collect(), None));
            }
        }
        // "grapheme" (default): one code point per segment.
        _ => {
            for c in &chars {
                out.push((alloc::string::String::from(*c), None));
            }
        }
    }
    out
}

/// `Intl.DisplayNames.prototype.of(code)` for the `language`/`region`/`currency`/`script`
/// types (a common en subset). An unrecognized code falls back to itself.
fn display_name(ty: &str, code: &str) -> alloc::string::String {
    let owned;
    let name: &str = match ty {
        "language" => {
            // The primary language subtag, lowercased.
            let primary = code.split(['-', '_']).next().unwrap_or(code);
            owned = primary.to_ascii_lowercase();
            match owned.as_str() {
                "en" => "English",
                "fr" => "French",
                "de" => "German",
                "es" => "Spanish",
                "it" => "Italian",
                "pt" => "Portuguese",
                "nl" => "Dutch",
                "ru" => "Russian",
                "ja" => "Japanese",
                "zh" => "Chinese",
                "ko" => "Korean",
                "ar" => "Arabic",
                "hi" => "Hindi",
                "tr" => "Turkish",
                "pl" => "Polish",
                "sv" => "Swedish",
                "el" => "Greek",
                "he" => "Hebrew",
                "th" => "Thai",
                "vi" => "Vietnamese",
                _ => code,
            }
        }
        "region" => {
            owned = code.to_ascii_uppercase();
            match owned.as_str() {
                "US" => "United States",
                "GB" => "United Kingdom",
                "FR" => "France",
                "DE" => "Germany",
                "ES" => "Spain",
                "IT" => "Italy",
                "PT" => "Portugal",
                "NL" => "Netherlands",
                "RU" => "Russia",
                "JP" => "Japan",
                "CN" => "China",
                "KR" => "South Korea",
                "IN" => "India",
                "BR" => "Brazil",
                "CA" => "Canada",
                "AU" => "Australia",
                "MX" => "Mexico",
                "CH" => "Switzerland",
                "SE" => "Sweden",
                "GR" => "Greece",
                _ => code,
            }
        }
        "currency" => {
            owned = code.to_ascii_uppercase();
            match owned.as_str() {
                "USD" => "US Dollar",
                "EUR" => "Euro",
                "GBP" => "British Pound",
                "JPY" => "Japanese Yen",
                "CNY" => "Chinese Yuan",
                "CHF" => "Swiss Franc",
                "CAD" => "Canadian Dollar",
                "AUD" => "Australian Dollar",
                "INR" => "Indian Rupee",
                "BRL" => "Brazilian Real",
                "RUB" => "Russian Ruble",
                "KRW" => "South Korean Won",
                "MXN" => "Mexican Peso",
                _ => code,
            }
        }
        _ => code,
    };
    alloc::string::String::from(name)
}

/// The CLDR "short" symbol for an `Intl.NumberFormat` `style: "unit"` measurement unit
/// (a common subset, English only). An unrecognized unit renders by its own name.
/// Only the no-`intl` build needs it: with the crate, `style: "unit"` is rendered from
/// CLDR's own unit patterns (all 45 sanctioned units × 3 widths × every locale).
#[cfg(not(feature = "intl"))]
fn unit_symbol(unit: &str) -> &str {
    match unit {
        "kilometer" => "km",
        "meter" => "m",
        "centimeter" => "cm",
        "millimeter" => "mm",
        "mile" => "mi",
        "foot" => "ft",
        "inch" => "in",
        "yard" => "yd",
        "kilogram" => "kg",
        "gram" => "g",
        "milligram" => "mg",
        "pound" => "lb",
        "ounce" => "oz",
        "liter" => "L",
        "milliliter" => "mL",
        "gallon" => "gal",
        "second" => "s",
        "millisecond" => "ms",
        "minute" => "min",
        "hour" => "h",
        "day" => "d",
        "week" => "wk",
        "month" => "mth",
        "year" => "yr",
        "celsius" => "°C",
        "fahrenheit" => "°F",
        "byte" => "byte",
        "kilobyte" => "kB",
        "megabyte" => "MB",
        "gigabyte" => "GB",
        "terabyte" => "TB",
        "bit" => "bit",
        "percent" => "%",
        "degree" => "deg",
        "liter-per-100-kilometer" => "L/100km",
        other => other,
    }
}

/// `trunc(v)` modulo 2^32 (0 for NaN/±Infinity): the shared core of ToInt32,
/// ToUint32 and the narrower ToInt8/ToUint16/… (2^8 and 2^16 divide 2^32).
fn wrap_u32(v: f64) -> u32 {
    if !v.is_finite() {
        return 0;
    }
    const TWO32: f64 = 4_294_967_296.0;
    let m = crate::common::FloatExt::trunc(v) % TWO32;
    (if m < 0.0 { m + TWO32 } else { m }) as u32
}

/// Little-endian encode of one already-coerced typed-array element value of `kind`
/// (index into [`TYPED_ARRAY_KINDS`]) — the inverse of [`decode_typed_element`].
/// Writes into a fixed `[u8; 8]` (no per-element heap allocation) and returns the
/// buffer alongside the number of bytes actually written (`0` for an unknown kind).
/// Callers use `&buf[..n]` as the encoded element.
pub(crate) fn encode_typed_element(kind: u8, v: f64) -> ([u8; 8], usize) {
    let mut out = [0u8; 8];
    // The integer kinds take `v` modulo 2^32 (ToInt8 .. ToUint32 are all
    // modular): a plain `as i64` cast saturates past 2^63, so `1e100` would
    // store -1 instead of 0.
    let w = wrap_u32(v);
    let n = match kind {
        0 => {
            out[0] = w as u8; // Int8
            1
        }
        1 => {
            out[0] = w as u8; // Uint8
            1
        }
        2 => {
            out[0] = v.clamp(0.0, 255.0) as u8; // Uint8Clamped (already integral)
            1
        }
        3 => {
            out[..2].copy_from_slice(&(w as u16 as i16).to_le_bytes()); // Int16
            2
        }
        4 => {
            out[..2].copy_from_slice(&(w as u16).to_le_bytes()); // Uint16
            2
        }
        5 => {
            out[..4].copy_from_slice(&(w as i32).to_le_bytes()); // Int32
            4
        }
        6 => {
            out[..4].copy_from_slice(&w.to_le_bytes()); // Uint32
            4
        }
        7 => {
            out[..4].copy_from_slice(&(v as f32).to_le_bytes()); // Float32
            4
        }
        8 => {
            out.copy_from_slice(&v.to_le_bytes()); // Float64
            8
        }
        11 => {
            out[..2].copy_from_slice(&f64_to_f16_bits(v).to_le_bytes()); // Float16
            2
        }
        _ => 0,
    };
    (out, n)
}

/// `Math.hypot` over already-converted Numbers (see
/// [`crate::common::fmath::hypot`]).
pub(crate) fn hypot_of(nums: &[f64]) -> f64 {
    crate::common::fmath::hypot(nums)
}

/// Little-endian decode of one typed-array element of `kind` (index into
/// [`TYPED_ARRAY_KINDS`]) from `bytes` (short/empty slices read as zero).
pub(crate) fn decode_typed_element(kind: u8, bytes: &[u8]) -> f64 {
    let b = |i: usize| bytes.get(i).copied().unwrap_or(0);
    match kind {
        0 => f64::from(b(0) as i8),                                   // Int8
        1 | 2 => f64::from(b(0)),                                     // Uint8 / Clamped
        3 => f64::from(i16::from_le_bytes([b(0), b(1)])),             // Int16
        4 => f64::from(u16::from_le_bytes([b(0), b(1)])),             // Uint16
        5 => f64::from(i32::from_le_bytes([b(0), b(1), b(2), b(3)])), // Int32
        6 => f64::from(u32::from_le_bytes([b(0), b(1), b(2), b(3)])), // Uint32
        7 => f64::from(f32::from_le_bytes([b(0), b(1), b(2), b(3)])), // Float32
        8 => f64::from_le_bytes([b(0), b(1), b(2), b(3), b(4), b(5), b(6), b(7)]), // Float64
        11 => f16_to_f64(u16::from_le_bytes([b(0), b(1)])),           // Float16
        // BigInt kinds (9/10) do not decode to an f64 — use `decode_bigint_element`.
        _ => 0.0,
    }
}

/// Little-endian decode of one **BigInt** typed-array element of `kind`
/// (9 = `BigInt64Array`, signed i64; 10 = `BigUint64Array`, unsigned u64) from
/// `bytes` (short/empty slices read as zero), as an arbitrary-precision
/// [`BigInt`](crate::bignum::BigInt).
pub(crate) fn decode_bigint_element(kind: u8, bytes: &[u8]) -> crate::bignum::BigInt {
    use crate::bignum::BigInt;
    let b = |i: usize| bytes.get(i).copied().unwrap_or(0);
    let raw = u64::from_le_bytes([b(0), b(1), b(2), b(3), b(4), b(5), b(6), b(7)]);
    if kind == 9 {
        BigInt::from_i128(i128::from(raw as i64)) // signed reinterpretation
    } else {
        BigInt::from_i128(i128::from(raw)) // unsigned
    }
}

/// Little-endian encode of the low 64 bits of a [`BigInt`](crate::bignum::BigInt)
/// into an 8-byte buffer — the element encoding shared by `BigInt64Array` and
/// `BigUint64Array` (`ToBigInt64` / `ToBigUint64` keep only the low 64 bits).
pub(crate) fn encode_bigint_element(value: &crate::bignum::BigInt) -> [u8; 8] {
    value.to_u64_wrapping().to_le_bytes()
}

/// Maps an ISO-4217 currency code to its symbol for `style: "currency"` (a small
/// common set; an unknown code is rendered as `CODE\u{00a0}`, like Intl's fallback).
fn currency_symbol(code: &str) -> String {
    let sym = match code {
        "USD" | "AUD" | "CAD" | "NZD" | "HKD" | "SGD" | "MXN" => "$",
        "EUR" => "€",
        "GBP" => "£",
        "JPY" | "CNY" => "¥",
        "INR" => "₹",
        "KRW" => "₩",
        "RUB" => "₽",
        "BRL" => "R$",
        "CHF" => "CHF\u{00a0}",
        "" => "",
        other => return alloc::format!("{other}\u{00a0}"),
    };
    String::from(sym)
}

fn group_thousands(n: f64) -> String {
    if n.is_nan() {
        return String::from("NaN");
    }
    if n.is_infinite() {
        return String::from(if n > 0.0 { "∞" } else { "-∞" });
    }
    let neg = n.is_sign_negative() && n != 0.0;
    // `n.abs()` maps -0 to +0 so it renders as "0", not "-0".
    let base = alloc::format!("{}", n.abs());
    let grouped = group_thousands_str(&base);
    if neg {
        alloc::format!("-{grouped}")
    } else {
        grouped
    }
}

/// Groups the integer part of a decimal digit string (optional leading `-` and
/// fractional `.NNN`) with `,` thousands separators — shared by `Number`/`BigInt`
/// `toLocaleString`.
fn group_thousands_str(s: &str) -> String {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let bytes = int_part.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    if let Some(f) = frac_part {
        out.push('.');
        out.push_str(f);
    }
    out
}

/// Case-maps a WTF-8 string (`String.prototype.toUpperCase`/`toLowerCase`):
/// the locale-independent full mappings plus `Final_Sigma`, from the pinned
/// in-house Unicode tables ([`crate::unicode::case_map_wtf8`]), so the result
/// does not depend on the toolchain's Unicode version. Lone surrogates pass
/// through unchanged (a surrogate code point has no case).
pub(crate) fn case_map_wtf8(bytes: &[u8], upper: bool) -> alloc::vec::Vec<u8> {
    crate::unicode::case_map_wtf8(bytes, upper)
}

/// Unicode-normalizes a WTF-8 string (`form` is one of `NFC`/`NFD`/`NFKC`/
/// `NFKD`, validated by the caller), preserving lone surrogates in place.
/// Normalization is the identity on a surrogate code point, so a surrogate-free
/// string takes the `&str` fast path (byte-identical to the scalar normalizer),
/// while a surrogate-bearing string normalizes each maximal run of scalars and
/// re-emits each lone surrogate unchanged. The result is WTF-8.
#[cfg(feature = "intl")]
pub(crate) fn normalize_wtf8(bytes: &[u8], form: &str) -> alloc::vec::Vec<u8> {
    use intl::unicode::normalize;
    // Already in the form (the quick check's `Yes`: every character stable
    // and the combining classes in order): the text itself.
    if let Some(s) = crate::wtf8::as_str(bytes)
        && already_normalized(s, form)
    {
        return bytes.to_vec();
    }
    let norm = |chars: core::str::Chars<'_>| -> String {
        match form {
            "NFC" => normalize::nfc(chars).collect(),
            "NFD" => normalize::nfd(chars).collect(),
            "NFKC" => normalize::nfkc(chars).collect(),
            // The caller validated `form`, so the remaining case is `NFKD`.
            _ => normalize::nfkd(chars).collect(),
        }
    };
    // Fast path: no surrogates → one scalar run.
    if let Some(s) = crate::wtf8::as_str(bytes) {
        return norm(s.chars()).into_bytes();
    }
    let mut out: alloc::vec::Vec<u8> = alloc::vec::Vec::with_capacity(bytes.len());
    // A buffer of consecutive scalar code points, flushed (normalized) whenever a
    // lone surrogate interrupts the run.
    let mut run = String::new();
    for cp in crate::wtf8::code_points(bytes) {
        match char::from_u32(cp) {
            Some(c) => run.push(c),
            None => {
                if !run.is_empty() {
                    out.extend_from_slice(norm(run.chars()).as_bytes());
                    run.clear();
                }
                crate::wtf8::encode_code_point(cp, &mut out);
            }
        }
    }
    if !run.is_empty() {
        out.extend_from_slice(norm(run.chars()).as_bytes());
    }
    out
}

/// The longest text (in bytes) [`already_normalized`] quick-checks.
#[cfg(feature = "intl")]
const QUICK_CHECK_MAX: usize = 256;

/// Whether `s` is certainly in the normalization `form` (one of the four
/// names): all ASCII (every form fixes it), or — for a text of at most
/// [`QUICK_CHECK_MAX`] bytes — the form's quick check says `Yes`. `false`
/// means "normalize to find out".
#[cfg(feature = "intl")]
pub(crate) fn already_normalized(s: &str, form: &str) -> bool {
    use intl::unicode::normalize::{self, IsNormalized};
    if s.is_ascii() {
        return true;
    }
    // (The quick check reads every character even after a `Maybe`, so on a
    // long text that then needs normalizing it is pure overhead.)
    if s.len() > QUICK_CHECK_MAX {
        return false;
    }
    let qc = match form {
        "NFC" => normalize::quick_check_nfc(s.chars()),
        "NFD" => normalize::quick_check_nfd(s.chars()),
        "NFKC" => normalize::quick_check_nfkc(s.chars()),
        _ => normalize::quick_check_nfkd(s.chars()),
    };
    matches!(qc, IsNormalized::Yes)
}

/// Slices a pre-collected `&[u16]` subject over the **code-unit** range
/// `[st, en)` and re-encodes it to WTF-8 bytes (lone surrogates preserved). The
/// native regex subject model is UTF-16 code units, so match/capture spans index
/// this buffer directly (RE-7: the subject is collected once per operation). Also
/// used by the spec-string-method (`@@split`/`@@replace`) builders.
#[cfg_attr(not(feature = "regex"), allow(dead_code))]
fn u16_slice(units: &[u16], st: usize, en: usize) -> alloc::vec::Vec<u8> {
    let st = st.min(units.len());
    let en = en.min(units.len()).max(st);
    crate::wtf8::from_utf16(&units[st..en])
}

/// Advances a code-unit position past a just-consumed empty match. Per spec
/// `AdvanceStringIndex`, a `u`-flag regex steps a whole code point (skipping the
/// low half of a surrogate pair), while a non-`u` regex steps one code unit.
fn advance_index_u16(units: &[u16], i: usize, unicode: bool) -> usize {
    if unicode
        && i + 1 < units.len()
        && (0xD800..=0xDBFF).contains(&units[i])
        && (0xDC00..=0xDFFF).contains(&units[i + 1])
    {
        i + 2
    } else {
        i + 1
    }
}

/// Rounds an `f64` to the nearest IEEE-754 binary16 value, returning its 16-bit
/// pattern. Uses round-to-nearest-ties-to-even, with correct subnormal and
/// overflow-to-infinity handling. (Rust has no stable `f16`.) Pure bit math, so
/// it is `core`-friendly (no `std` float intrinsics).
fn f64_to_f16_bits(value: f64) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 48) & 0x8000) as u16;
    if value.is_nan() {
        return sign | 0x7E00; // a quiet NaN
    }
    // `abs` via clearing the sign bit (std `f64::abs` is unavailable under no_std).
    let abs = f64::from_bits(bits & 0x7FFF_FFFF_FFFF_FFFF);
    if abs.is_infinite() {
        return sign | 0x7C00;
    }
    if abs == 0.0 {
        return sign;
    }
    // f64 unbiased exponent and 52-bit mantissa, with the implicit leading 1 made
    // explicit to form a 53-bit significand whose binary point sits after bit 52.
    let exp = ((bits >> 52) & 0x7FF) as i64 - 1023;
    let signif = 0x0010_0000_0000_0000u64 | (bits & 0x000F_FFFF_FFFF_FFFF);
    // We want a 11-bit half significand (implicit 1 + 10 fraction). The number is
    // signif * 2^(exp - 52). To express it as (half-significand) * 2^(half-exp),
    // we shift the 53-bit significand right so that bit 10 holds the leading 1 for
    // a normal result, or further for a subnormal one. `drop` is how many low bits
    // are discarded (and rounded on).
    // For a normal binary16 the exponent field is `exp + 15` in `[1, 30]`.
    if exp + 15 >= 0x1F {
        return sign | 0x7C00; // overflow → ±Infinity
    }
    // `drop` bits are removed from the 53-bit significand. In the normal range the
    // leading 1 must land at bit 10, i.e. drop = 52 - 10 = 42. Each step the half
    // exponent decreases below 1 (into the subnormal range) drops one more bit.
    let drop: i64 = if exp + 15 >= 1 {
        42
    } else {
        // Subnormal: shift extra by (1 - (exp + 15)) = -14 - exp.
        42 + (1 - (exp + 15))
    };
    if drop >= 64 {
        return sign; // underflow to ±0
    }
    let drop = drop as u32;
    let q = signif >> drop;
    let rem = signif & ((1u64 << drop) - 1);
    let half = 1u64 << (drop - 1);
    let mut out = q;
    // Round to nearest, ties to even.
    if rem > half || (rem == half && (q & 1) == 1) {
        out += 1;
    }
    // For a normal result `out` now holds the implicit-1 significand at bit 10; the
    // exponent field must be added in. A rounding carry that pushes `out` to
    // 0x800 (bit 11) correctly bumps the exponent. For a subnormal result the
    // exponent field is 0 and `out` is the fraction (a carry to 0x400 promotes it
    // to the smallest normal, which is also correct).
    if exp + 15 >= 1 {
        // Re-add the biased exponent, subtracting the implicit-1 bit already in
        // `out` (bit 10) by masking it off and combining with the exponent field.
        let exp_field = (exp + 15) as u64;
        // `out` includes the implicit leading 1 at bit 10; the half format stores
        // exponent in bits 14..10 and fraction in bits 9..0, with the leading 1
        // implicit — so combine (exp_field << 10) with the low 10 fraction bits,
        // accounting for any carry already folded into `out`.
        let combined = (exp_field << 10) + (out - 0x400);
        sign | combined as u16
    } else {
        sign | out as u16
    }
}

/// Expands a binary16 bit pattern to the `f64` it represents. `core`-friendly:
/// powers of two are built directly from the IEEE-754 exponent field rather than
/// via the std-only `f64::powi`.
fn f16_to_f64(h: u16) -> f64 {
    // 2^n for n in the binary16 range, by constructing the f64 exponent field.
    fn pow2(n: i32) -> f64 {
        f64::from_bits(((1023 + n) as u64) << 52)
    }
    let sign = if (h & 0x8000) != 0 { -1.0 } else { 1.0 };
    let exp = (h >> 10) & 0x1F;
    let mant = (h & 0x03FF) as f64;
    match exp {
        0 => sign * mant * pow2(-24), // subnormal (and ±0 when mant == 0)
        0x1F => {
            if mant == 0.0 {
                sign * f64::INFINITY
            } else {
                f64::NAN
            }
        }
        _ => sign * (1.0 + mant / 1024.0) * pow2(exp as i32 - 15),
    }
}

/// Formats a calendar year for `toDateString`/`toUTCString`/`toString`: a
/// non-negative year is zero-padded to at least 4 digits (`0020`, `2020`); a
/// negative year prints a `-` then its magnitude zero-padded to at least 4
/// digits (`-0001`, `-123456`).
fn format_date_year(y: i64) -> String {
    if y < 0 {
        alloc::format!("-{:04}", -y)
    } else {
        alloc::format!("{y:04}")
    }
}

/// Truncates `n` toward zero without the std-only `f64::trunc` intrinsic (kept
/// available in `no_std`). `NaN`/`±Infinity` and magnitudes beyond `i64` range
/// (already integral) pass through unchanged.
fn trunc_toward_zero(n: f64) -> f64 {
    if !n.is_finite() || n.abs() >= 9_223_372_036_854_775_808.0 {
        n
    } else {
        n as i64 as f64
    }
}

/// `TimeClip(t)`: `NaN` for a non-finite value or a magnitude beyond the maximum
/// representable time (8.64e15 ms ≈ ±100,000,000 days), otherwise the integer
/// part (truncated toward zero, normalizing `-0` to `+0`).
fn time_clip(t: f64) -> f64 {
    if !t.is_finite() || t.abs() > 8.64e15 {
        return f64::NAN;
    }
    let truncated = trunc_toward_zero(t);
    if truncated == 0.0 { 0.0 } else { truncated }
}

/// `TimeClip(MakeDate(MakeDay(year, month, day), MakeTime(h, min, s, milli)))`
/// (§21.4.1.11–.13), for `Date.UTC` and the `new Date(y, m, …)` multi-argument
/// form. Every component is first `ToIntegerOrInfinity`-truncated, then the
/// combination is carried out in IEEE-754 `f64` **exactly as the ECMAScript `*`
/// and `+` operators** — not as exact integers. This matters once magnitudes
/// exceed 2^53: integer arithmetic (or an `i64` intermediate) would round
/// differently, or overflow. Every argument must already be finite (callers
/// reject NaN/∞ before calling). A two-digit `year` (0..=99) → `1900 + year`.
pub(crate) fn make_date_ms(
    year_n: f64,
    month: f64,
    day: f64,
    hours: f64,
    mins: f64,
    secs: f64,
    millis: f64,
) -> f64 {
    // MakeFullYear: a two-digit year maps to 1900 + year, else the year as-is.
    let yr_full = {
        let yi = trunc_toward_zero(year_n);
        if (0.0..=99.0).contains(&yi) {
            1900.0 + yi
        } else {
            year_n
        }
    };
    // ToIntegerOrInfinity each component (all finite here).
    let y = trunc_toward_zero(yr_full);
    let m = trunc_toward_zero(month);
    let dt = trunc_toward_zero(day);
    let h = trunc_toward_zero(hours);
    let mi = trunc_toward_zero(mins);
    let s = trunc_toward_zero(secs);
    let milli = trunc_toward_zero(millis);
    // MakeDay: ym = y + floor(m / 12); mn = m modulo 12; Day(ym, mn, 1) + dt - 1.
    let m_floor = crate::common::FloatExt::floor(m / 12.0);
    let ym = y + m_floor;
    let mn = m - m_floor * 12.0; // 0.0..=11.0
    // MakeDay step 5: "if ym is not finite, return NaN". Adding two finite but
    // huge components (`Date.UTC(Number.MAX_VALUE, Number.MAX_VALUE)`) overflows
    // to ±∞ here, and `∞ as i64` saturates to `i64::MAX` — which would silently
    // produce a bogus finite timestamp. Anything past ±1e6 is likewise far outside
    // the representable year range (±275760), so it can never survive TimeClip.
    if !ym.is_finite() || !mn.is_finite() || !(-1.0e6..=1.0e6).contains(&ym) {
        return f64::NAN;
    }
    let day_base = crate::realm::days_from_civil(ym as i64, mn as u32 + 1, 1) as f64;
    let day_number = day_base + (dt - 1.0);
    // MakeTime: ((h·msPerHour + m·msPerMinute) + s·msPerSecond) + milli.
    let time = ((h * 3_600_000.0 + mi * 60_000.0) + s * 1_000.0) + milli;
    // MakeDate: day · msPerDay + time.
    time_clip(day_number * 86_400_000.0 + time)
}

pub(crate) fn int_to_radix(n: f64, radix: u32) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let neg = n < 0.0;
    let abs = if neg { -n } else { n };
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    // An integer below 2^53 is exact in any radix: plain repeated division.
    if abs < 9_007_199_254_740_992.0 && abs == (abs as u64) as f64 {
        let mut v = abs as u64;
        let mut ibuf = Vec::new();
        if v == 0 {
            ibuf.push(b'0');
        }
        while v > 0 {
            ibuf.push(DIGITS[(v % radix as u64) as usize]);
            v /= radix as u64;
        }
        out.extend(ibuf.iter().rev().map(|&b| char::from(b)));
        return out;
    }
    out.push_str(&float_to_radix(abs, radix));
    out
}

/// `Number::toString(x, radix)` for a finite `abs > 0` that is not a small
/// integer: the generalization of the radix-10 algorithm the spec asks for.
/// The result is the *shortest* positional radix-`radix` numeral that still
/// reads back as `abs`: the coarsest digit position `p` (units of
/// `radix^p`, negative for fraction digits) at which `abs`, rounded to a
/// multiple of `radix^p`, stays strictly inside `abs`'s rounding interval
/// (half the gap to each neighbouring double, inclusive when the
/// significand is even). Integer digits below that
/// position are zeros, as in radix 10 (`1e21.toString(36)` ends in zeros).
/// Exact arithmetic: `abs = m·2^q` is held as a big-integer ratio.
fn float_to_radix(abs: f64, radix: u32) -> String {
    use crate::bignum::BigInt;
    let big = |v: i128| BigInt::from_i128(v);
    let bits = abs.to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (m, q) = if biased == 0 {
        (frac, -1074)
    } else {
        (frac | (1u64 << 52), biased - 1075)
    };
    // The gap below a power of two is half the gap above it.
    let tight_below = biased > 1 && frac == 0;
    // Numerators over the common denominator `den`, everything times 4 so the
    // half-gaps (2^(q-1) above; 2^(q-1), or 2^(q-2) when tight, below) are
    // integers too.
    let scale = big(2).pow(q.max(0) as u64);
    let den = big(4).mul(&big(2).pow((-q).max(0) as u64));
    let mut v = big(4 * i128::from(m)).mul(&scale);
    let mut above = big(2).mul(&scale);
    let mut below = big(if tight_below { 1 } else { 2 }).mul(&scale);
    let rb = big(i128::from(radix));
    let one = big(1);
    let int_part = v.divmod(&den).map(|(i, _)| i).unwrap_or_default();
    // Start one position above the leading digit (`radix^p > abs`).
    let mut p: i32 = if int_part.is_zero() {
        0
    } else {
        int_part.to_str_radix(radix).len() as i32
    };
    loop {
        // Below position 0 the numerators carry the extra `radix^-p` factor
        // instead of the unit shrinking.
        let unit = if p > 0 {
            den.mul(&rb.pow(p as u64))
        } else {
            den.clone()
        };
        let (quot, rem) = v.divmod(&unit).unwrap_or_default();
        // A candidate exactly half a gap away still reads back as `abs` when
        // `m` is even (reading rounds ties to even).
        let within =
            |dist: BigInt, half_gap: &BigInt| dist < *half_gap || (dist == *half_gap && m % 2 == 0);
        // The multiples of the unit on either side of `abs`, the nearer first
        // (a tie goes up). At a power of two the interval is lopsided, so the
        // farther one can be inside when the nearer is not.
        let down = quot.clone();
        let up = quot.add(&one);
        let (first, second) = if rem.add(&rem) >= unit {
            (up, down)
        } else {
            (down, up)
        };
        let fits = |r: &BigInt| {
            let cand = r.mul(&unit);
            !r.is_zero()
                && if cand >= v {
                    within(cand.sub(&v), &above)
                } else {
                    within(v.sub(&cand), &below)
                }
        };
        let r = if fits(&first) {
            Some(first)
        } else if fits(&second) {
            Some(second)
        } else {
            None
        };
        if let Some(r) = r {
            let digits = r.to_str_radix(radix);
            if p >= 0 {
                let mut s = digits;
                s.extend(core::iter::repeat_n('0', p as usize));
                return s;
            }
            let fd = (-p) as usize;
            let mut s = String::new();
            s.extend(core::iter::repeat_n(
                '0',
                (fd + 1).saturating_sub(digits.len()),
            ));
            s.push_str(&digits);
            let (int, fr) = s.split_at(s.len() - fd);
            let fr = fr.trim_end_matches('0');
            return if fr.is_empty() {
                String::from(int)
            } else {
                alloc::format!("{int}.{fr}")
            };
        }
        p -= 1;
        if p < 0 {
            v = v.mul(&rb);
            above = above.mul(&rb);
            below = below.mul(&rb);
        }
    }
}

/// Parses the longest leading decimal-float prefix of `s` (à la `parseFloat`),
/// returning `NaN` if none.
const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `bytes` to a standard (`+`/`/`, `=`-padded) base64 string.
fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[(n >> 18 & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[(n >> 12 & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[(n >> 6 & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHABET[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decodes a base64 string (ASCII whitespace ignored), returning `None` on an
/// invalid character or length.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let cleaned: Vec<u8> = s
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    for chunk in cleaned.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let mut n = 0u32;
        for &c in chunk {
            n = (n << 6) | val(c)?;
        }
        // Left-align the partial group, then take the available bytes.
        n <<= 6 * (4 - chunk.len());
        out.push((n >> 16 & 0xff) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8 & 0xff) as u8);
        }
        if chunk.len() > 3 {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}

/// `Encode` abstract operation (spec 19.2.6.5). Percent-encodes the UTF-16 code
/// units of WTF-8 `bytes`. The unreserved set (`A-Za-z0-9-_.!~*'()`) is always
/// kept; `extra` adds the characters preserved by `encodeURI` (the reserved set).
/// Returns `None` (→ `URIError`) on an unpaired surrogate.
///
/// The encoding stops as soon as the output passes `cap` bytes, returning
/// that over-long prefix: the caller turns it into the string-length
/// RangeError without the buffer growing any further.
fn uri_encode(bytes: &[u8], extra: &str, cap: usize) -> Option<Vec<u8>> {
    fn hex(n: u32) -> u8 {
        char::from_digit(n, 16).unwrap().to_ascii_uppercase() as u8
    }
    let units: alloc::vec::Vec<u16> = crate::wtf8::utf16_units(bytes).collect();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut buf = [0u8; 4];
    let mut i = 0;
    while i < units.len() {
        if out.len() > cap {
            return Some(out);
        }
        let u = units[i];
        let cp: u32 = if (0xD800..=0xDBFF).contains(&u) {
            // A high surrogate must be followed by a low surrogate.
            if i + 1 < units.len() && (0xDC00..=0xDFFF).contains(&units[i + 1]) {
                let c = 0x10000 + (((u as u32 - 0xD800) << 10) | (units[i + 1] as u32 - 0xDC00));
                i += 2;
                c
            } else {
                return None;
            }
        } else if (0xDC00..=0xDFFF).contains(&u) {
            // A lone low surrogate is unpaired.
            return None;
        } else {
            i += 1;
            u as u32
        };
        // `cp` is now a valid scalar value.
        let ch = char::from_u32(cp).unwrap();
        let keep = ch.is_ascii_alphanumeric() || "-_.!~*'()".contains(ch) || extra.contains(ch);
        if keep {
            out.push(cp as u8);
        } else {
            for b in ch.encode_utf8(&mut buf).bytes() {
                out.push(b'%');
                out.push(hex((b as u32) >> 4));
                out.push(hex((b as u32) & 0xf));
            }
        }
    }
    Some(out)
}

/// `Decode` abstract operation (spec 19.2.6.4). Decodes `%XX` percent-escapes in
/// WTF-8 `bytes`, assembling multi-byte UTF-8 sequences into scalar values.
/// When `preserve_reserved` is set (`decodeURI`), an escape whose octet is an
/// ASCII char in the reserved set `;/?:@&=+$,#` is kept verbatim. Returns `None`
/// (→ `URIError`) on any malformed escape or invalid/overlong UTF-8. Non-escape
/// bytes (including WTF-8 lone surrogates) are copied through unchanged.
fn uri_decode(bytes: &[u8], preserve_reserved: bool) -> Option<Vec<u8>> {
    const RESERVED: &[u8] = b";/?:@&=+$,#";
    fn hexbyte(bytes: &[u8], i: usize) -> Option<u8> {
        let hi = (*bytes.get(i + 1)? as char).to_digit(16)?;
        let lo = (*bytes.get(i + 2)? as char).to_digit(16)?;
        Some((hi * 16 + lo) as u8)
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let start = i;
        let b0 = hexbyte(bytes, i)?;
        i += 3;
        if b0 < 0x80 {
            if preserve_reserved && RESERVED.contains(&b0) {
                out.extend_from_slice(&bytes[start..start + 3]);
            } else {
                out.push(b0);
            }
            continue;
        }
        // Multi-byte lead octet: 110xxxxx→2, 1110xxxx→3, 11110xxx→4 octets.
        let n = if b0 & 0xE0 == 0xC0 {
            2
        } else if b0 & 0xF0 == 0xE0 {
            3
        } else if b0 & 0xF8 == 0xF0 {
            4
        } else {
            return None;
        };
        let mut seq: [u8; 4] = [b0, 0, 0, 0];
        for slot in seq.iter_mut().take(n).skip(1) {
            if bytes.get(i) != Some(&b'%') {
                return None;
            }
            let bx = hexbyte(bytes, i)?;
            i += 3;
            if bx & 0xC0 != 0x80 {
                return None;
            }
            *slot = bx;
        }
        // Strict UTF-8 validation (rejects overlong forms, surrogates, and
        // out-of-range code points, matching RFC 3629 / the spec's UTF8 rules).
        let s = core::str::from_utf8(&seq[..n]).ok()?;
        out.extend_from_slice(s.as_bytes());
    }
    Some(out)
}

/// `escape(string)` (Annex B.2.1.1). Operates on the UTF-16 code units of the
/// WTF-8 `bytes`: a unit in the unescaped set (`A-Za-z0-9` plus `@*_+-./`) is
/// kept; a unit `< 256` becomes `%XX`; any larger unit becomes `%uXXXX`. The
/// result is pure ASCII, so its WTF-8 form is its UTF-8 form.
///
/// Like [`uri_encode`], stops once the output passes `cap` bytes.
fn legacy_escape(bytes: &[u8], cap: usize) -> Vec<u8> {
    fn hex(n: u32) -> u8 {
        char::from_digit(n, 16).unwrap().to_ascii_uppercase() as u8
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    for u in crate::wtf8::utf16_units(bytes) {
        if out.len() > cap {
            break;
        }
        let keep = matches!(u, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A)
            || matches!(u as u8 as char, '@' | '*' | '_' | '+' | '-' | '.' | '/') && u < 0x80;
        if keep {
            out.push(u as u8);
        } else if u < 256 {
            out.push(b'%');
            out.push(hex((u as u32) >> 4));
            out.push(hex((u as u32) & 0xF));
        } else {
            out.push(b'%');
            out.push(b'u');
            out.push(hex((u as u32) >> 12));
            out.push(hex(((u as u32) >> 8) & 0xF));
            out.push(hex(((u as u32) >> 4) & 0xF));
            out.push(hex((u as u32) & 0xF));
        }
    }
    out
}

/// `unescape(string)` (Annex B.2.2.1). The inverse of [`legacy_escape`], over the
/// UTF-16 code units of `bytes`: `%uXXXX` decodes to a single unit, `%XX` to a
/// unit `< 256`; an incomplete or non-hex escape is left verbatim. The rebuilt
/// units are re-encoded to WTF-8 (so a decoded surrogate is preserved).
fn legacy_unescape(bytes: &[u8]) -> Vec<u8> {
    let units: Vec<u16> = crate::wtf8::utf16_units(bytes).collect();
    let hex4 = |s: &[u16]| -> Option<u16> {
        let mut v: u32 = 0;
        for &u in s {
            let d = char::from_u32(u32::from(u)).and_then(|c| c.to_digit(16))?;
            v = v * 16 + d;
        }
        Some(v as u16)
    };
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        if units[i] == u16::from(b'%') {
            if i + 5 < units.len()
                && units[i + 1] == u16::from(b'u')
                && let Some(v) = hex4(&units[i + 2..i + 6])
            {
                out.push(v);
                i += 6;
                continue;
            }
            if i + 2 < units.len()
                && let Some(v) = hex4(&units[i + 1..i + 3])
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(units[i]);
        i += 1;
    }
    crate::wtf8::from_utf16(&out)
}

pub(crate) fn parse_float_prefix(s: &str) -> f64 {
    // A leading (optionally signed) `Infinity`.
    let (sign, rest) = match s.strip_prefix('-') {
        Some(r) => (-1.0, r),
        None => (1.0, s.strip_prefix('+').unwrap_or(s)),
    };
    if rest.starts_with("Infinity") {
        return sign * f64::INFINITY;
    }
    let bytes = s.as_bytes();
    let mut end = 0;
    let mut seen_dot = false;
    let mut seen_e = false;
    while end < bytes.len() {
        let ch = bytes[end] as char;
        let ok = match ch {
            '0'..='9' => true,
            '+' | '-' if end == 0 || matches!(bytes[end - 1] as char, 'e' | 'E') => true,
            '.' if !seen_dot && !seen_e => {
                seen_dot = true;
                true
            }
            'e' | 'E' if !seen_e && end > 0 => {
                seen_e = true;
                true
            }
            _ => false,
        };
        if !ok {
            break;
        }
        end += 1;
    }
    // The greedy scan above accepts characters that *could* continue a decimal
    // literal, so it can overshoot: `"1ex"` consumes `1e`, which is not a valid
    // literal. `StrDecimalLiteral` is the longest **valid** prefix, so give back
    // the trailing characters until what remains parses (`1e` -> `1`). At most a
    // few, since only a dangling exponent (`e`, `e+`, `e-`) or `.` can overshoot.
    while end > 0 {
        if let Ok(v) = s[..end].parse::<f64>() {
            return v;
        }
        end -= 1;
    }
    f64::NAN
}

/// Advances `pos` past JSON whitespace.
fn skip_ws(c: &[char], pos: &mut usize) {
    while c
        .get(*pos)
        .is_some_and(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r'))
    {
        *pos += 1;
    }
}

/// Parses and runs `source` as a Script on a fresh interpreter
/// ([`Interp::run`]), returning the captured `console` output and the
/// program's completion value (as a display string). Backs
/// [`crate::nbvm::execute_with_limits`].
///
/// # Errors
/// Returns a parse or execution error message on failure.
#[cfg(feature = "std")]
pub(crate) fn eval_source_on(
    source: &str,
    limits: crate::limits::Limits,
) -> Result<(String, String), String> {
    let program =
        crate::parser::Parser::parse_program(source).map_err(|e| alloc::format!("{e}"))?;
    let mut interp = Interp::new_with_limits(limits);
    let value = match interp.run(&program) {
        Ok(v) => v,
        // Render an uncaught throw readably: an error object as `name: message`,
        // any other thrown value via its display string.
        Err(ExecError::Throw(thrown)) => return Err(format_thrown(&interp, thrown)),
        Err(other) => return Err(alloc::format!("{other:?}")),
    };
    let completion = interp.display(value);
    Ok((String::from(interp.output()), completion))
}

/// Like [`eval_source_on`], but the captured output is returned on the error
/// path too: an uncaught throw does not un-print what the script already
/// printed. Backs [`crate::nbvm::execute_capturing`].
#[cfg(feature = "std")]
pub(crate) fn eval_source_capturing_on(
    source: &str,
    limits: crate::limits::Limits,
    at_exit: bool,
    import_base: Option<&str>,
) -> (String, Result<String, String>) {
    let program = match crate::parser::Parser::parse_program(source) {
        Ok(program) => program,
        Err(e) => return (String::new(), Err(alloc::format!("{e}"))),
    };
    let mut interp = Interp::new_with_limits(limits);
    // A script run from a file resolves its dynamic `import()` specifiers
    // relative to that file, not to the process working directory.
    #[cfg(feature = "module")]
    interp.set_script_import_base(import_base.map(String::from));
    #[cfg(not(feature = "module"))]
    let _ = import_base;
    let outcome = match interp.run(&program) {
        Ok(value) => Ok(interp.display(value)),
        Err(ExecError::Throw(thrown)) => Err(format_thrown(&interp, thrown)),
        Err(other) => Err(alloc::format!("{other:?}")),
    };
    let output = String::from(interp.output());
    if at_exit {
        // The process is about to exit, which frees everything at once: skip
        // freeing the heap and shape tree cell by cell. Agent workers are
        // still stopped and joined, as dropping the interpreter does.
        drop(core::mem::take(&mut interp.agent));
        core::mem::forget(interp);
    }
    (output, outcome)
}

/// Formats an uncaught thrown value for an error message: `name: message` for an
/// error-shaped object, otherwise the value's display string.
#[cfg(feature = "std")]
fn format_thrown(interp: &Interp, thrown: NanBox) -> String {
    if let Some((name, message)) = error_name_message(interp, thrown) {
        return if message.is_empty() {
            name
        } else {
            alloc::format!("{name}: {message}")
        };
    }
    // An error-shaped throw lacking a `name` property (e.g. Test262Error, which
    // carries only `message` and a custom `toString`): surface its `message` so
    // uncaught throws remain diagnosable rather than rendering `[object Object]`.
    if let Some(raw) = thrown.as_handle() {
        let h = Handle::from_raw(raw);
        if let Some(m) = interp.realm().get_property(h, "message") {
            let s = interp.realm().to_display_string(m);
            if !s.is_empty() {
                return alloc::format!("Test262Error: {s}");
            }
        }
    }
    interp.display(thrown)
}

/// Extracts `(name, message)` from an error-shaped thrown object — the basis for
/// both the human-readable [`format_thrown`] and the structured [`Thrown`] the
/// conformance runner uses to verify a negative test's declared error *type*.
/// Returns `None` for a non-error thrown value (e.g. `throw 42`).
pub(crate) fn error_name_message(interp: &Interp, thrown: NanBox) -> Option<(String, String)> {
    let raw = thrown.as_handle()?;
    let h = Handle::from_raw(raw);
    let realm = interp.realm();
    // `realm.get_property` reads *own* properties only, so walk the prototype
    // chain by hand to find the first `key` (like an ordinary `[[Get]]`).
    let inherited = |key: &str| -> Option<NanBox> {
        let mut cur = Some(h);
        while let Some(c) = cur {
            if let Some(v) = realm.get_property(c, key) {
                return Some(v);
            }
            cur = realm.object_proto(c);
        }
        None
    };
    let message = inherited("message")
        .map(|m| realm.to_display_string(m))
        .unwrap_or_default();
    // The error's `name` — usually inherited from `Error.prototype.name`.
    if let Some(name) = inherited("name") {
        return Some((realm.to_display_string(name), message));
    }
    // A user-defined error class that omits `name` (notably the Test262 harness's
    // `Test262Error`, which defines only `message` + a custom `toString`): fall
    // back to its constructor's name, so a negative test can still verify the
    // thrown *type* (and an uncaught throw renders as `Name: message`, not the
    // opaque `[object Object]`). A throw whose object has neither is not
    // error-shaped → `None`. The constructor's own `name` is usually stored; a
    // function/class `name` computed on read is synthesized from its definition.
    let ctor = inherited("constructor")
        .and_then(|c| c.as_handle())
        .map(Handle::from_raw)?;
    let ctor_name = realm
        .get_property(ctor, "name")
        .map(|n| realm.to_display_string(n))
        .unwrap_or_default();
    if ctor_name.is_empty() {
        return None;
    }
    Some((ctor_name, message))
}

/// The phase at which a program failed: parsing, or runtime execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorPhase {
    /// The program failed to parse (always a `SyntaxError`).
    Parse,
    /// The program threw during execution.
    Runtime,
}

/// A thrown error surfaced to the host with its JS *type*, so a conformance
/// runner can check a Test262 `negative: { phase, type }` expectation. For an
/// error-shaped throw `name` is the constructor name (`"TypeError"`, …); for a
/// non-error throw (`throw 42`) it is the value's display string.
#[derive(Debug, Clone)]
pub struct Thrown {
    /// Whether the failure occurred at parse time or runtime.
    pub phase: ErrorPhase,
    /// The error's `name` (its JS type), e.g. `"TypeError"` or `"SyntaxError"`.
    pub name: String,
    /// The error's `message` (empty when absent).
    pub message: String,
}

/// Converts an [`ExecError`] into the structured [`Thrown`] the typed entry
/// points report, attributing it to `phase`.
///
/// A thrown value with no `name` property gets special handling: Test262's own
/// `Test262Error` carries only `message`, and reporting it as the bare
/// `[object Object]` makes every assertion failure in the corpus
/// indistinguishable. Surface the message instead.
/// The interpreter as the host of a bytecode-VM run (`ROADMAP.md` §2.0): the VM
/// borrows its realm, reads its globals, and delegates errors and console output
/// to it so both tiers share one runtime.
impl crate::nbvm::VmHost for Interp {
    fn realm_slot(&mut self) -> &mut alloc::boxed::Box<crate::realm::Realm> {
        &mut self.realm
    }

    fn take_realm(&mut self) -> alloc::boxed::Box<crate::realm::Realm> {
        let spare = self
            .realm_spares
            .pop()
            .unwrap_or_else(|| alloc::boxed::Box::new(Realm::new()));
        core::mem::replace(&mut self.realm, spare)
    }

    fn restore_realm(&mut self, mut realm: alloc::boxed::Box<crate::realm::Realm>) {
        // The host never sees a VM closure that owes its `prototype` (see
        // `Realm::defer_vm_fn_prototype`).
        if realm.has_owed_fn_protos() {
            realm.materialize_owed_fn_protos();
        }
        let spare = core::mem::replace(&mut self.realm, realm);
        self.realm_spares.push(spare);
    }

    fn global_scope(&self) -> &Scope {
        &self.global_scope
    }

    fn global_env(&self) -> Option<(&Scope, NanBox)> {
        Some((&self.global_scope, self.global_this))
    }

    fn module_scope(&self, index: u32) -> Option<&Scope> {
        #[cfg(all(feature = "module", feature = "std"))]
        {
            self.vm_module_own_scope(index)
        }
        #[cfg(not(all(feature = "module", feature = "std")))]
        {
            let _ = index;
            None
        }
    }

    fn global_object_record(&self) -> Option<(&Scope, NanBox)> {
        #[cfg(all(feature = "module", feature = "std"))]
        if !self.module_imports.is_empty() {
            return None;
        }
        self.global_env()
    }

    fn global(&self, name: &str) -> Option<NanBox> {
        self.global_scope.get(name)
    }

    fn make_error(&mut self, name: &str, message: &str) -> NanBox {
        let idx = ERROR_NAMES.iter().position(|n| *n == name).unwrap_or(0);
        let m = self.new_str(message);
        self.make_error(N_ERROR_BASE + idx as u16, Some(m))
    }

    fn console_log(&mut self, args: &[NanBox]) -> Result<(), crate::nbvm::HostError> {
        use crate::nbvm::HostError;
        let console = self
            .global_scope
            .get("console")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .ok_or(HostError::Fault)?;
        let to_host = |e: ExecError| match e {
            ExecError::Throw(v) => HostError::Thrown(v),
            _ => HostError::Fault,
        };
        let log = self.read_member(console, "log").map_err(to_host)?;
        self.call_with_this(log, NanBox::handle(console.to_raw()), args)
            .map(|_| ())
            .map_err(to_host)
    }

    fn global_this(&self) -> NanBox {
        self.global_this
    }

    fn global_this_value(&self) -> NanBox {
        Interp::global_this_value(self)
    }

    fn read_global(&mut self, name: &str) -> Result<NanBox, crate::nbvm::HostError> {
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some((m, n)) = crate::nbvm::split_module_name(name) {
            return self.vm_module_read(m, n).map_err(exec_to_host);
        }
        // Running at the global scope itself (no other scope saved aside), an
        // audited operation (see `host_roots`): the resolution holds nothing
        // but the global object across the global accessor (or the global
        // object's proxy trap) it may run — a lazily installed global's
        // trigger, which then collects as through `globalThis.name`.
        if self.current.ptr_eq(&self.global_scope) {
            return self
                .audited_op(&[], |i| i.read_ident_ref(name))
                .map_err(exec_to_host);
        }
        self.at_global_env(|this| this.read_ident_ref(name))
            .map_err(exec_to_host)
    }

    fn typeof_global(&mut self, name: &str) -> Result<&'static str, crate::nbvm::HostError> {
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some((m, n)) = crate::nbvm::split_module_name(name) {
            return self.vm_module_typeof(m, n);
        }
        self.at_global_env(|this| this.typeof_ident(name))
    }

    fn write_global(
        &mut self,
        name: &str,
        value: NanBox,
        strict: bool,
    ) -> Result<(), crate::nbvm::HostError> {
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some((m, n)) = crate::nbvm::split_module_name(name) {
            return self.vm_module_write(m, n, value).map_err(exec_to_host);
        }
        self.at_global_env(|this| {
            // Strict: a name the global object provides only through its
            // prototype chain (an inherited property, a proxy's `has` trap) is
            // a resolvable reference — `[[Set]]` on the global object.
            if strict
                && this.current.get(name).is_none()
                && let Some(g) = this.global_this.as_handle().map(Handle::from_raw)
                && !this.realm.has_own(g, name)
                && this.global_object_provides(name)
            {
                let key = this.new_str(name);
                let saved = core::mem::replace(&mut this.strict, true);
                let r = this.assign_member_value(g, key, value);
                this.strict = saved;
                return r;
            }
            let saved = core::mem::replace(&mut this.strict, strict);
            let r = this.assign_to_name(name, value);
            this.strict = saved;
            r
        })
        .map_err(exec_to_host)
    }

    fn init_global_lexical(
        &mut self,
        name: &str,
        value: NanBox,
        konst: bool,
    ) -> Result<(), crate::nbvm::HostError> {
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some((m, n)) = crate::nbvm::split_module_name(name) {
            return self
                .vm_module_init(m, n, value, konst)
                .map_err(exec_to_host);
        }
        if konst {
            self.global_scope.declare_const(name, value);
        } else {
            self.global_scope.declare(name, value);
        }
        // A global lexical is no property of the global object: recorded, so a
        // `globalThis.name = v` write is not mirrored into it.
        self.global_scope.mark_lexical(name);
        Ok(())
    }

    fn call(
        &mut self,
        callee: NanBox,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, crate::nbvm::HostError> {
        // (The callee is the first host call: vouched, see `host_roots`.)
        self.realm.host_roots.vouch();
        self.call_with_this(callee, this, args)
            .map_err(exec_to_host)
    }

    fn call_regexp_method(
        &mut self,
        method: NanBox,
        this: NanBox,
        args: &[NanBox],
        exec_proved: bool,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        // A method of the running realm has no realm to enter, and the
        // general call would reach this same dispatch through its by-id
        // chain.
        // (The method by its cell's entry code: one read of the cell.)
        if self.running_realm_settled()
            && let Some(m) = method.as_handle().map(Handle::from_raw)
            && self.realm.is_running_realm_fn(m)
            && let Some(rx) = self
                .realm
                .bound_entry_at(m)
                .filter(|&(id, _)| id == N_REGEXP_PROTO_FN)
                .and_then(|(_, e)| native_entry::RxMethod::of_entry(e))
        {
            // (Dispatched without a numbered call of its own: not vouched,
            // so the user code it runs — a host `exec`, a replacer, a
            // coercion — never collects with its matches unrooted.)
            return self
                .regexp_proto_dispatch(Some(rx), this, args, exec_proved)
                .map_err(exec_to_host);
        }
        self.realm.host_roots.vouch();
        self.call_with_this(method, this, args)
            .map_err(exec_to_host)
    }

    fn replace_plan(
        &mut self,
        recv: NanBox,
        search: NanBox,
        replace: NanBox,
        all: bool,
    ) -> Option<Result<crate::nbvm::ReplaceStep, crate::nbvm::HostError>> {
        // (The running realm's `replace`, its RegExp protocol proved on
        // its own intrinsics.)
        #[cfg(feature = "regex")]
        if self.running_realm_settled() {
            return Some(
                self.string_replace_planned(recv, search, replace, all)
                    .map_err(exec_to_host),
            );
        }
        let _ = (recv, search, replace, all);
        None
    }

    fn replace_lean(
        &mut self,
        recv: NanBox,
        search: NanBox,
        replace: NanBox,
        func: bool,
    ) -> Option<Result<crate::nbvm::ReplaceStep, crate::nbvm::HostError>> {
        #[cfg(feature = "regex")]
        if self.running_realm_settled() {
            let h = Handle::from_raw(search.as_handle()?);
            if !self.regexp_pristine(h, regexp::NEED_EXEC | regexp::NEED_REPLACE) {
                return None;
            }
            return self
                .regexp_replace_pristine_as(h, recv, replace, false, func)
                .map_err(exec_to_host)
                .transpose();
        }
        let _ = (recv, search, replace, func);
        None
    }

    fn string_match(
        &mut self,
        recv: NanBox,
        rx: NanBox,
    ) -> Option<Result<NanBox, crate::nbvm::HostError>> {
        #[cfg(feature = "regex")]
        {
            let h = Handle::from_raw(rx.as_handle()?);
            if !self.regexp_pristine(h, regexp::NEED_EXEC | regexp::NEED_MATCH) {
                return None;
            }
            self.regexp_match_pristine(h, recv)
                .map_err(exec_to_host)
                .transpose()
        }
        #[cfg(not(feature = "regex"))]
        {
            let _ = (recv, rx);
            None
        }
    }

    fn string_search(
        &mut self,
        recv: NanBox,
        rx: NanBox,
    ) -> Option<Result<NanBox, crate::nbvm::HostError>> {
        #[cfg(feature = "regex")]
        {
            let h = Handle::from_raw(rx.as_handle()?);
            if !self.regexp_pristine(h, regexp::NEED_EXEC | regexp::NEED_SEARCH) {
                return None;
            }
            Some(self.regexp_symbol_search(rx, recv).map_err(exec_to_host))
        }
        #[cfg(not(feature = "regex"))]
        {
            let _ = (recv, rx);
            None
        }
    }

    fn string_split(
        &mut self,
        recv: NanBox,
        rx: NanBox,
        limit: NanBox,
    ) -> Option<Result<NanBox, crate::nbvm::HostError>> {
        #[cfg(feature = "regex")]
        {
            let h = Handle::from_raw(rx.as_handle()?);
            if !self.regexp_pristine(
                h,
                regexp::NEED_EXEC | regexp::NEED_MATCH | regexp::NEED_SPLIT,
            ) {
                return None;
            }
            self.regexp_split_pristine(h, recv, limit)
                .map_err(exec_to_host)
                .transpose()
        }
        #[cfg(not(feature = "regex"))]
        {
            let _ = (recv, rx, limit);
            None
        }
    }

    fn construct(
        &mut self,
        ctor: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, crate::nbvm::HostError> {
        // (The constructor is the first host call: vouched.)
        self.realm.host_roots.vouch();
        self.construct(ctor, args).map_err(exec_to_host)
    }

    fn construct_with_target(
        &mut self,
        ctor: NanBox,
        args: &[NanBox],
        new_target: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        self.reflect_new_target = Some(new_target);
        self.realm.host_roots.vouch();
        let r = self.construct(ctor, args).map_err(exec_to_host);
        self.reflect_new_target = None;
        r
    }

    fn call_method(
        &mut self,
        recv: NanBox,
        name: &str,
        args: &[NanBox],
    ) -> Result<NanBox, crate::nbvm::HostError> {
        // (Vouched: the first host call is the method's getter, holding
        // only the frame's receiver and arguments, or the method itself.)
        self.realm.host_roots.vouch();
        self.call_member_named(recv, name, args)
            .map_err(exec_to_host)
    }

    fn call_got_method(
        &mut self,
        method: NanBox,
        recv: NanBox,
        name: &str,
        args: &[NanBox],
    ) -> Result<NanBox, crate::nbvm::HostError> {
        // (Vouched: the method is the first host call.)
        self.realm.host_roots.vouch();
        self.call_got_named(method, recv, name, args)
            .map_err(exec_to_host)
    }

    fn relational(
        &mut self,
        instanceof: bool,
        a: NanBox,
        b: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let op = if instanceof {
            crate::ast::BinaryOp::Instanceof
        } else {
            crate::ast::BinaryOp::In
        };
        crate::nbvm::VmHost::binary(self, op, a, b)
    }

    fn binary(
        &mut self,
        op: crate::ast::BinaryOp,
        a: NanBox,
        b: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        // Not lent the frame (two primitives — BigInts, a Symbol — which run
        // no user code, or a caller that cannot lend): no segment to audit.
        if !self.realm.host_roots.crossing_linked() {
            return Interp::binary(self, op, a, b).map_err(exec_to_host);
        }
        // An audited operation (see `host_roots`): the operands are the
        // frame's (and rooted here), what the coercions return is rooted by
        // `call_audited`, and nothing else is held across them.
        self.audited_op(&[a, b], |i| Interp::binary(i, op, a, b))
            .map_err(exec_to_host)
    }

    fn unary(&mut self, op: UnaryOp, v: NanBox) -> Result<NanBox, crate::nbvm::HostError> {
        if !self.realm.host_roots.crossing_linked() {
            return Interp::unary(self, op, v).map_err(exec_to_host);
        }
        // (Audited: one coercion of `v`.)
        self.audited_op(&[v], |i| Interp::unary(i, op, v))
            .map_err(exec_to_host)
    }

    fn global_exists(&mut self, name: &str) -> bool {
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some((m, n)) = crate::nbvm::split_module_name(name) {
            return self.vm_module_exists(m, n);
        }
        self.at_global_env(|this| this.ident_resolves(name))
    }

    fn run_jobs(&mut self) -> Result<(), crate::nbvm::HostError> {
        self.run_event_loop().map_err(exec_to_host)
    }

    fn run_jobs_collecting(&mut self, keep: NanBox) -> Result<(), crate::nbvm::HostError> {
        self.run_event_loop_collecting(&[keep])
            .map_err(exec_to_host)
    }

    fn get_member(&mut self, recv: NanBox, key: NanBox) -> Result<NanBox, crate::nbvm::HostError> {
        // An audited operation (see `host_roots`): the key's coercion, then a
        // getter or proxy trap, the primitive's wrapper rooted between them.
        self.audited_op(&[recv, key], |i| i.vm_get_member(recv, key))
    }

    fn collect_garbage(&mut self, vm_roots: &[Handle]) {
        self.collect_with_roots(vm_roots);
    }

    fn collect_garbage_in_job(&mut self, vm_roots: &[Handle]) {
        self.collect_with_roots_in_job(vm_roots);
    }

    fn get_iterator(&mut self, v: NanBox) -> Result<(NanBox, NanBox), crate::nbvm::HostError> {
        // An array's `@@iterator` is looked up once (GetMethod) and called; the
        // general path below would look it up twice (the "is it callable"
        // check, then the call).
        let it = if let Some(h) = v.as_handle().map(Handle::from_raw)
            && self.realm.array_elements(h).is_some()
        {
            let f = self.find_iterator_fn(h).map_err(exec_to_host)?.filter(|f| {
                f.as_handle()
                    .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
            });
            let Some(f) = f else {
                return Err(exec_to_host(self.not_iterable(v)));
            };
            let it = self.call_with_this(f, v, &[]).map_err(exec_to_host)?;
            match it.as_handle().map(Handle::from_raw) {
                Some(ih) => ih,
                None => {
                    let e = self.type_error("[Symbol.iterator] did not return an object");
                    return Err(exec_to_host(e));
                }
            }
        } else {
            self.require_iterator_method(v).map_err(exec_to_host)?;
            self.get_iter_object(v).map_err(exec_to_host)?
        };
        // GetIteratorFromMethod: the iterator must be an Object (a string or
        // symbol `@@iterator` result is a TypeError).
        if !self.is_object_value(NanBox::handle(it.to_raw())) {
            let e = self.type_error("[Symbol.iterator] did not return an object");
            return Err(exec_to_host(e));
        }
        let next = self.read_member(it, "next").map_err(exec_to_host)?;
        Ok((NanBox::handle(it.to_raw()), next))
    }

    fn iter_step(
        &mut self,
        iter: NanBox,
        next: NanBox,
    ) -> Result<Option<NanBox>, crate::nbvm::HostError> {
        let it = iter
            .as_handle()
            .map(Handle::from_raw)
            .ok_or(crate::nbvm::HostError::Fault)?;
        // Vouched when `next` is the first host call; not for a built-in
        // array iterator's `next`, stepped without a call of its own (a
        // hole's or an array-like's getter would be first).
        if next
            .as_handle()
            .is_none_or(|nh| self.realm.native_at(Handle::from_raw(nh)) != Some(N_GEN_ITER_NEXT))
        {
            self.realm.host_roots.vouch();
        }
        Interp::iter_step(self, it, next).map_err(exec_to_host)
    }

    fn rsi_step(
        &mut self,
        iter: NanBox,
        next: NanBox,
        state: [NanBox; 3],
    ) -> Result<Option<NanBox>, crate::nbvm::HostError> {
        // (The running realm's `next`, not vouched: as `iter_step`'s.)
        if let Some(it) = iter.as_handle().map(Handle::from_raw)
            && let Some(nh) = next.as_handle().map(Handle::from_raw)
            && self.get_function_realm(nh) == self.cur_realm
        {
            let [m, s, f] = state;
            return self
                .regexp_string_iter_value(it, m, s, f)
                .map_err(exec_to_host);
        }
        crate::nbvm::VmHost::iter_step(self, iter, next)
    }

    fn array_iterator_at(&mut self, arr: NanBox, index: usize) -> NanBox {
        let Some(h) = arr.as_handle().map(Handle::from_raw) else {
            return NanBox::undefined();
        };
        // A by-index string iteration (a flat string, `index` its byte
        // cursor): the String Iterator it stood in for.
        if self.realm.is_string_handle(h) {
            let it = self.make_string_iterator(arr);
            if let Some(ih) = it.as_handle().map(Handle::from_raw) {
                self.realm
                    .set_hidden_property(ih, GEN_IDX, NanBox::number(index as f64));
            }
            return it;
        }
        let it = self.make_live_array_iterator(h, 1);
        if let Some(ih) = it.as_handle().map(Handle::from_raw) {
            self.realm
                .set_hidden_property(ih, GEN_IDX, NanBox::number(index as f64));
        }
        it
    }

    fn iter_close(&mut self, iter: NanBox) -> Result<(), crate::nbvm::HostError> {
        let it = iter
            .as_handle()
            .map(Handle::from_raw)
            .ok_or(crate::nbvm::HostError::Fault)?;
        self.iterator_close(it).map_err(exec_to_host)
    }

    fn delete_member(
        &mut self,
        obj: NanBox,
        key: NanBox,
        strict: bool,
    ) -> Result<bool, crate::nbvm::HostError> {
        if matches!(obj.unpack(), Unpacked::Undefined | Unpacked::Null) {
            let m = self.new_str("Cannot convert undefined or null to object");
            return Err(crate::nbvm::HostError::Thrown(
                self.make_error(N_TYPE_ERROR, Some(m)),
            ));
        }
        let Some(h) = obj.as_handle().map(Handle::from_raw) else {
            // A property of a number/boolean primitive: nothing own to delete.
            return Ok(true);
        };
        // (Audited: the key's coercion, then a proxy's `deleteProperty`
        // trap; the object and key are the frame's.)
        let result = self
            .audited_op(&[obj, key], |i| {
                let name = i.coerce_property_key(key)?;
                i.delete_named_on_handle(h, &name)
            })
            .map_err(exec_to_host)?;
        if strict && !result {
            let m = alloc::format!(
                "Cannot delete property '{}' of {}",
                self.realm.message_key_text(key).unwrap_or_default(),
                self.realm.message_object_text(obj)
            );
            let m = self.new_str(&m);
            return Err(crate::nbvm::HostError::Thrown(
                self.make_error(N_TYPE_ERROR, Some(m)),
            ));
        }
        Ok(result)
    }

    fn define_method(
        &mut self,
        obj: NanBox,
        key: NanBox,
        func: NanBox,
        kind: u8,
    ) -> Result<(), crate::nbvm::HostError> {
        let (Some(o), Some(f)) = (
            obj.as_handle().map(Handle::from_raw),
            func.as_handle().map(Handle::from_raw),
        ) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        // Bit 4: an object literal's (enumerable) definition.
        let enumerable = kind & 4 != 0;
        // Bit 8: a decorated method, defined as it is (no SetFunctionName).
        let keep_name = kind & crate::nbvm::DEFINE_KEEP_NAME != 0;
        let kind = kind & 3;
        // The property key and (SetFunctionName: a symbol key names the
        // function `[description]`) the function's name, each evaluation of
        // a literal's definition under the same key String alike.
        let (name, fname) = match self.realm.method_names(key, kind) {
            Some(names) => names,
            None => {
                let name = self.member_key(key);
                let prefix = match kind {
                    1 => "get",
                    2 => "set",
                    _ => "",
                };
                let fname = self.realm.function_name_for_key(key, prefix);
                self.realm.note_method_names(key, kind, &name, &fname)
            }
        };
        let (name, fname): (&str, &[u8]) = (&name, &fname);
        // A closure whose synthesized `name` already reads `fname` (a
        // method compiled under its static key's name) keeps it as it is.
        let named = keep_name
            || self
                .realm
                .vm_fn_meta_value(f, "name")
                .and_then(|m| m.as_handle())
                .and_then(|m| self.realm.string_leaf_bytes(Handle::from_raw(m)))
                .is_some_and(|b| b == fname);
        let nv = if named {
            None
        } else {
            Some(self.new_str_bytes(fname.to_vec()))
        };
        if self.define_method_fast(o, f, name, nv, kind, enumerable) {
            return Ok(());
        }
        if !keep_name {
            let nv = match nv {
                Some(v) => v,
                None => self.new_str_bytes(fname.to_vec()),
            };
            let nd = self.realm.new_object();
            self.realm.set_property(nd, "value", nv);
            self.realm
                .set_property(nd, "writable", NanBox::boolean(false));
            self.realm
                .set_property(nd, "enumerable", NanBox::boolean(false));
            self.realm
                .set_property(nd, "configurable", NanBox::boolean(true));
            self.apply_descriptor(f, "name", nd, true)
                .map_err(exec_to_host)?;
        }
        let desc = self.realm.new_object();
        match kind {
            1 => {
                self.realm.set_property(desc, "get", func);
            }
            2 => {
                self.realm.set_property(desc, "set", func);
            }
            _ => {
                self.realm.set_property(desc, "value", func);
                self.realm
                    .set_property(desc, "writable", NanBox::boolean(true));
            }
        }
        self.realm
            .set_property(desc, "enumerable", NanBox::boolean(enumerable));
        self.realm
            .set_property(desc, "configurable", NanBox::boolean(true));
        if !self
            .apply_descriptor(o, name, desc, true)
            .map_err(exec_to_host)?
        {
            let base = crate::wtf8::to_string_lossy(&self.realm.function_name_for_key(key, ""));
            let e = self.type_error(&alloc::format!("Cannot redefine property: {base}"));
            return Err(exec_to_host(e));
        }
        Ok(())
    }

    fn decorator_op(
        &mut self,
        mode: u8,
        flags: u8,
        args: &[NanBox],
    ) -> Result<NanBox, crate::nbvm::HostError> {
        self.decorator_step(mode, flags, args).map_err(exec_to_host)
    }

    fn define_data(
        &mut self,
        obj: NanBox,
        key: NanBox,
        value: NanBox,
        attrs: u8,
    ) -> Result<(), crate::nbvm::HostError> {
        let Some(o) = obj.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        let name = self.member_key(key);
        // A field defined on a Deferred Module Namespace (a base constructor
        // returned one) forces its evaluation.
        #[cfg(all(feature = "module", feature = "std"))]
        self.trigger_deferred_namespace(o, &name)
            .map_err(exec_to_host)?;
        let desc = self.realm.new_object();
        self.realm.set_property(desc, "value", value);
        for (bit, f) in [(1, "writable"), (2, "enumerable"), (4, "configurable")] {
            self.realm
                .set_property(desc, f, NanBox::boolean(attrs & bit != 0));
        }
        if !self
            .apply_descriptor(o, &name, desc, true)
            .map_err(exec_to_host)?
        {
            let e = self.type_error(&alloc::format!("Cannot define property {name}"));
            return Err(exec_to_host(e));
        }
        Ok(())
    }

    fn is_constructor(&mut self, v: NanBox) -> bool {
        self.is_constructor_value(v)
    }

    fn is_callable_value(&mut self, v: NanBox) -> bool {
        Interp::is_callable_value(self, v)
    }

    fn new_promise(&mut self) -> NanBox {
        NanBox::handle(self.fresh_promise().to_raw())
    }

    fn settle_promise(&mut self, p: NanBox, v: NanBox, fulfilled: bool) {
        if let Some(h) = p.as_handle().map(Handle::from_raw) {
            if fulfilled {
                self.resolve_with(h, v);
            } else {
                self.settle(h, v, false);
            }
        }
    }

    fn await_value(&mut self, v: NanBox, controller: NanBox) -> Result<(), crate::nbvm::HostError> {
        if controller.as_handle().is_none() {
            return Err(crate::nbvm::HostError::Fault);
        }
        let fns = self.async_resume_fns(controller);
        self.await_resume(v, fns)
    }

    fn async_resume_fns(&mut self, controller: NanBox) -> (NanBox, NanBox) {
        let Some(c) = controller.as_handle().map(Handle::from_raw) else {
            return (NanBox::undefined(), NanBox::undefined());
        };
        // A direct resumption needs no functions: the pair is the holder
        // twice (see `await_resume`).
        if crate::nbexec::promise::await_direct_on() {
            return (controller, controller);
        }
        let on_f = self.realm.new_bound_native(N_ASYNC_RESUME_FULFILL, c);
        let on_r = self.realm.new_bound_native(N_ASYNC_RESUME_REJECT, c);
        (NanBox::handle(on_f.to_raw()), NanBox::handle(on_r.to_raw()))
    }

    fn peek_batch_job(
        &self,
        table: &crate::nbvm::FnTable,
    ) -> Option<(NanBox, NanBox, Option<bool>)> {
        if !self.async_batch
            || !self
                .vm_table
                .as_ref()
                .is_some_and(|t| crate::nbvm::FnTable::ptr_eq(t, table))
        {
            return None;
        }
        let job = self.microtasks.front()?;
        (job.thenable.is_none() && !job.finally && job.cap.is_none()).then_some((
            job.handler,
            job.value,
            job.resume.then_some(job.fulfilled),
        ))
    }

    fn batch_yields_to_gc(&self) -> bool {
        self.async_batch_gc
    }

    fn pop_job(&mut self) {
        // (The job runs now, in its context: the drain restores the outer
        // one after the job that ran this batch.)
        if let Some(job) = self.microtasks.pop_front() {
            self.async_context = job.ctx;
        }
    }

    fn batch_queue_empty(&self, table: &crate::nbvm::FnTable) -> bool {
        self.async_batch
            && self.microtasks.is_empty()
            && self
                .vm_table
                .as_ref()
                .is_some_and(|t| crate::nbvm::FnTable::ptr_eq(t, table))
    }

    fn await_resume(
        &mut self,
        v: NanBox,
        (on_f, on_r): (NanBox, NanBox),
    ) -> Result<(), crate::nbvm::HostError> {
        let Some(sink) = on_f.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        // The holder of the frame twice (`async_resume_fns`'s direct pair):
        // the reaction resumes it directly. (Two resume functions are always
        // distinct cells.)
        let resume = on_f.to_bits() == on_r.to_bits();
        // A primitive: PromiseResolve makes a promise already fulfilled with
        // it, so PerformPromiseThen queues the reaction job at once.
        if v.as_handle().is_none() {
            self.microtasks.push_back(Job {
                handler: on_f,
                value: v,
                result: sink,
                fulfilled: true,
                finally: false,
                resume,
                thenable: None,
                cap: None,
                ctx: self.async_context,
            });
            return Ok(());
        }
        let inner = self.promise_resolve_checked(v).map_err(exec_to_host)?;
        self.register_await_reaction(inner, on_f, on_r, sink, resume);
        Ok(())
    }

    fn get_async_iterator(
        &mut self,
        v: NanBox,
    ) -> Result<(NanBox, NanBox, bool), crate::nbvm::HostError> {
        // GetMethod(v, @@asyncIterator), read once: absent → the sync
        // protocol; present but not callable → a TypeError.
        if matches!(v.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Err(exec_to_host(self.type_error("value is not async iterable")));
        }
        let sym = self.well_known_symbol("asyncIterator");
        let key = self.member_key(sym);
        let obj = self.coerce_to_object(v);
        let m = match obj.as_handle().map(Handle::from_raw) {
            Some(h) => self.get_with_receiver(h, &key, v).map_err(exec_to_host)?,
            None => NanBox::undefined(),
        };
        if !matches!(m.unpack(), Unpacked::Undefined | Unpacked::Null) {
            if !m
                .as_handle()
                .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
            {
                return Err(exec_to_host(
                    self.type_error("Symbol.asyncIterator is not a function"),
                ));
            }
            let it = self.call_with_this(m, v, &[]).map_err(exec_to_host)?;
            let Some(ih) = it.as_handle().map(Handle::from_raw) else {
                return Err(exec_to_host(
                    self.type_error("async iterator is not an object"),
                ));
            };
            let next = self.read_member(ih, "next").map_err(exec_to_host)?;
            return Ok((it, next, false));
        }
        self.require_iterator_method(v).map_err(exec_to_host)?;
        let it = self.get_iter_object(v).map_err(exec_to_host)?;
        let next = self.read_member(it, "next").map_err(exec_to_host)?;
        Ok((NanBox::handle(it.to_raw()), next, true))
    }

    fn async_from_sync_next(
        &mut self,
        iter: NanBox,
        next: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let Some(ih) = iter.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        // (Vouched: run as a built-in's numbered call.)
        self.realm.host_roots.vouch();
        let p = self
            .as_host_call(|i| i.async_from_sync_next_pub(ih, next))
            .map_err(exec_to_host)?;
        Ok(NanBox::handle(p.to_raw()))
    }

    fn direct_eval(
        &mut self,
        callee: NanBox,
        args: &[NanBox],
        strict: bool,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let is_eval = callee.as_handle().map(Handle::from_raw).is_some_and(|h| {
            self.realm.native_at(h) == Some(N_EVAL) && self.get_function_realm(h) == self.cur_realm
        });
        if !is_eval {
            return self.call(callee, args).map_err(exec_to_host);
        }
        let arg0 = args.first().copied().unwrap_or(NanBox::undefined());
        let Some(source) = arg0
            .as_handle()
            .and_then(|raw| self.realm.string_bytes(Handle::from_raw(raw)))
        else {
            return Ok(arg0);
        };
        let saved = core::mem::replace(&mut self.strict, strict);
        let r = self.eval_string(&source, true);
        self.strict = saved;
        r.map_err(exec_to_host)
    }

    fn async_from_sync_next_with(
        &mut self,
        iter: NanBox,
        next: NanBox,
        v: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let Some(ih) = iter.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        self.realm.host_roots.vouch();
        let p = self
            .as_host_call(|i| i.async_from_sync_next_args(ih, next, &[v]))
            .map_err(exec_to_host)?;
        Ok(NanBox::handle(p.to_raw()))
    }

    fn for_in_enumerate(
        &mut self,
        obj: NanBox,
    ) -> Result<(NanBox, NanBox), crate::nbvm::HostError> {
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some(raw) = obj.as_handle() {
            self.namespace_enumeration_tdz(Handle::from_raw(raw))
                .map_err(exec_to_host)?;
        }
        // The key list memoized for this receiver's shape and chain
        // (`realm::forin_cache`): no proxy, no exotic object on the chain.
        if let Some(raw) = obj.as_handle()
            && let Some(keys) = self.realm.for_in_cached(Handle::from_raw(raw))
        {
            let keys = keys.to_vec();
            return Ok((NanBox::handle(self.realm.new_array(keys).to_raw()), obj));
        }
        // An ordinary object whose keys its shape does not decide (a
        // dictionary-mode one), memoized by identity and key epoch.
        // (Its array is the entry's own, shared as the layout-keyed
        // entries' is: only the loop's element reads see it.)
        if let Some(raw) = obj.as_handle()
            && let Some(a) = self.realm.for_in_cached_dict_array(Handle::from_raw(raw))
        {
            return Ok((a, obj));
        }
        // A plain dense array over a chain that adds no key: its present
        // indices, without walking the chain's (non-enumerable) methods.
        if let Some(raw) = obj.as_handle()
            && let Some(indices) = self.realm.for_in_plain_array(Handle::from_raw(raw))
        {
            let keys: Vec<NanBox> = indices
                .into_iter()
                .map(|i| {
                    // (The index's decimal text, without a formatter.)
                    let mut b = [0u8; 20];
                    let (mut n, mut p) = (i, b.len());
                    loop {
                        p -= 1;
                        b[p] = b'0' + (n % 10) as u8;
                        n /= 10;
                        if n == 0 {
                            break;
                        }
                    }
                    self.new_str(core::str::from_utf8(&b[p..]).unwrap_or("0"))
                })
                .collect();
            return Ok((NanBox::handle(self.realm.new_array(keys).to_raw()), obj));
        }
        // A Proxy anywhere on the chain is walked through its traps (including
        // `getPrototypeOf`, so the keys it inherits are enumerated too): an
        // audited operation (see `host_roots`), `obj` rooted, the walk holding
        // the rest. (Its keys are used after the segment closes only by what
        // runs no code: the liveness proxy's and the key array's allocation.)
        let trap_keys = match obj.as_handle().map(Handle::from_raw) {
            Some(h) if self.chain_has_proxy(h) => self
                .audited_op(&[obj], |i| i.for_in_keys_through_proxies(h))
                .map_err(exec_to_host)?,
            _ => None,
        };
        let (keys, live) = match trap_keys {
            // The per-key liveness check must not be a real `key in obj`, which
            // would fire the `has` trap of a proxy on the chain.
            Some(ks) => {
                let live = match obj.as_handle().filter(|_| self.is_object_value(obj)) {
                    Some(raw) => self.for_in_liveness(Handle::from_raw(raw)),
                    None => NanBox::undefined(),
                };
                (ks, live)
            }
            None => {
                let live = if self.is_object_value(obj) {
                    obj
                } else {
                    NanBox::undefined()
                };
                let keys = self.iterate_keys(obj);
                if let Some(raw) = obj.as_handle() {
                    self.realm.for_in_remember(Handle::from_raw(raw), &keys);
                    self.realm
                        .for_in_remember_dict(Handle::from_raw(raw), &keys);
                }
                (keys, live)
            }
        };
        Ok((NanBox::handle(self.realm.new_array(keys).to_raw()), live))
    }

    fn async_from_sync_throw_return(
        &mut self,
        iter: NanBox,
        is_throw: bool,
        v: Option<NanBox>,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let Some(ih) = iter.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        let p = self
            .async_from_sync_resume(ih, is_throw, v)
            .map_err(exec_to_host)?;
        Ok(NanBox::handle(p.to_raw()))
    }

    fn annexb_global(
        &mut self,
        name: &str,
        start: u32,
        end: u32,
        value: NanBox,
    ) -> Result<(), crate::nbvm::HostError> {
        let span = Span { start, end };
        if self
            .annexb_block_fns
            .iter()
            .any(|(n, sp)| n.as_str() == name && *sp == span)
        {
            self.annexb_update_var(name, value).map_err(exec_to_host)?;
        }
        Ok(())
    }

    fn using_resource(&mut self, value: NanBox) -> Result<NanBox, crate::nbvm::HostError> {
        // `null`/`undefined` record a no-op disposer; any other non-object is a
        // TypeError; an object's `@@dispose` must be callable.
        if matches!(value.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Ok(NanBox::undefined());
        }
        if !self.is_object_value(value) {
            let e = self.type_error("using declaration value is not an object");
            return Err(exec_to_host(e));
        }
        self.using_dispose_method(value, false)
            .map_err(exec_to_host)
    }

    fn dispose_using(
        &mut self,
        resources: &[(NanBox, NanBox)],
        pending: Option<NanBox>,
    ) -> Result<(), crate::nbvm::HostError> {
        let disposers = resources.iter().map(|(v, m)| (*v, *m, false)).collect();
        let completion = match pending {
            Some(e) => Err(ExecError::Throw(e)),
            None => Ok(NanBox::undefined()),
        };
        self.dispose_resources(disposers, completion)
            .map(|_| ())
            .map_err(exec_to_host)
    }

    fn using_resource_async(&mut self, value: NanBox) -> Result<NanBox, crate::nbvm::HostError> {
        if matches!(value.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Ok(NanBox::undefined());
        }
        if !self.is_object_value(value) {
            let e = self.type_error("using declaration value is not an object");
            return Err(exec_to_host(e));
        }
        self.using_dispose_method(value, true).map_err(exec_to_host)
    }

    fn async_dispose_step(
        &mut self,
        state: NanBox,
    ) -> Result<Option<NanBox>, crate::nbvm::HostError> {
        // State slots: 0 stack, 1 has_error, 2 error, 3 await_failed,
        // 4 await_error, then (appended here) 5 cursor, 6 needsAwait,
        // 7 hasAwaited — DisposeResources (7.5.5) as a resumable loop.
        let Some(sh) = state.as_handle().map(Handle::from_raw) else {
            return Ok(None);
        };
        let mut st = self
            .realm
            .array_elements(sh)
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        if st.len() < 5 {
            return Ok(None);
        }
        let stack: Vec<NanBox> = st[0]
            .as_handle()
            .and_then(|h| self.realm.array_elements(Handle::from_raw(h)))
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        if st.len() < 8 {
            st.truncate(5);
            st.push(NanBox::number(stack.len() as f64));
            st.push(NanBox::boolean(false));
            st.push(NanBox::boolean(false));
        }
        let truthy = |v: NanBox| matches!(v.unpack(), Unpacked::Bool(true));
        let mut pending = truthy(st[1]).then_some(st[2]);
        if truthy(st[3]) {
            let e = st[4];
            pending = Some(match pending {
                None => e,
                Some(prev) => self.make_suppressed_error(e, prev),
            });
            st[3] = NanBox::boolean(false);
        }
        let mut idx = st[5].as_number().unwrap_or(0.0) as usize;
        let mut needs_await = truthy(st[6]);
        let mut has_awaited = truthy(st[7]);
        let mut owed: Option<NanBox> = None;
        while idx > 0 {
            let entry: Vec<NanBox> = stack[idx - 1]
                .as_handle()
                .and_then(|h| self.realm.array_elements(Handle::from_raw(h)))
                .map(<[_]>::to_vec)
                .unwrap_or_default();
            let (value, method) = (
                entry.first().copied().unwrap_or(NanBox::undefined()),
                entry.get(1).copied().unwrap_or(NanBox::undefined()),
            );
            let is_async = entry.get(2).copied().is_some_and(truthy);
            if !is_async && needs_await && !has_awaited {
                needs_await = false;
                owed = Some(NanBox::undefined());
                break;
            }
            idx -= 1;
            if matches!(method.unpack(), Unpacked::Undefined | Unpacked::Null) {
                if is_async {
                    needs_await = true;
                }
                continue;
            }
            match self.call_with_this(method, value, &[]) {
                Ok(r) if is_async => {
                    has_awaited = true;
                    owed = Some(r);
                    break;
                }
                Ok(_) => {}
                Err(ExecError::Throw(e)) => {
                    pending = Some(match pending {
                        None => e,
                        Some(prev) => self.make_suppressed_error(e, prev),
                    });
                }
                Err(other) => return Err(exec_to_host(other)),
            }
        }
        if owed.is_none() && idx == 0 && needs_await && !has_awaited {
            needs_await = false;
            has_awaited = true;
            owed = Some(NanBox::undefined());
        }
        st[1] = NanBox::boolean(pending.is_some());
        st[2] = pending.unwrap_or(NanBox::undefined());
        st[5] = NanBox::number(idx as f64);
        st[6] = NanBox::boolean(needs_await);
        st[7] = NanBox::boolean(has_awaited);
        self.realm.array_set_all(sh, st);
        if let Some(v) = owed {
            return Ok(Some(v));
        }
        match pending {
            Some(e) => Err(exec_to_host(ExecError::Throw(e))),
            None => Ok(None),
        }
    }

    fn generator_intrinsics(&mut self, is_async: bool) -> Option<(NanBox, NanBox)> {
        let (gf, g) = if is_async {
            (
                self.async_generator_function_prototype()?,
                self.async_generator_prototype()?,
            )
        } else {
            (
                self.generator_function_prototype()?,
                self.generator_prototype()?,
            )
        };
        Some((NanBox::handle(gf.to_raw()), NanBox::handle(g.to_raw())))
    }

    fn agent_tick(&mut self) -> bool {
        Interp::agent_tick(self).is_err()
    }

    fn proto_from_constructor(
        &mut self,
        new_target: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let Some(nt) = new_target.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        let default = self.realm.intrinsics_snapshot().default_object_proto;
        let p = self
            .get_proto_from_constructor(nt, default)
            .map_err(exec_to_host)?;
        Ok(p.map_or(NanBox::null(), |h| NanBox::handle(h.to_raw())))
    }

    fn global_this_of(&mut self, callee: NanBox) -> NanBox {
        callee
            .as_handle()
            .and_then(|h| self.get_function_realm(Handle::from_raw(h)))
            .filter(|i| *i < self.created_realms.len())
            .map_or(self.global_this, |i| {
                let r = &self.created_realms[i];
                r.this_value.unwrap_or(r.global_this)
            })
    }

    fn realm_index(&self) -> Option<usize> {
        self.cur_realm
    }

    fn enter_fn_realm(&mut self, callee: NanBox) -> bool {
        let realm = callee
            .as_handle()
            .and_then(|h| self.get_function_realm(Handle::from_raw(h)));
        if realm == self.cur_realm {
            return false;
        }
        let guard = self.enter_realm(realm);
        self.vm_realm_guards.push(guard);
        true
    }

    fn enter_realm_no(&mut self, realm: u32) -> bool {
        let realm = match realm {
            0 => None,
            n if (n as usize) <= self.created_realms.len() => Some(n as usize - 1),
            _ => return false,
        };
        if realm == self.cur_realm {
            return false;
        }
        let guard = self.enter_realm(realm);
        self.vm_realm_guards.push(guard);
        true
    }

    fn leave_fn_realm(&mut self) {
        if let Some(guard) = self.vm_realm_guards.pop() {
            self.leave_realm(guard);
        }
    }

    fn tag_fn_realm(&mut self, f: NanBox, idx: usize) {
        // (Called while the VM holds the realm: the caller notes the
        // function in the realm's `created_fns`, the record of a realm
        // numbered below `FN_REALM_FAR`.)
        if let Some(raw) = f.as_handle()
            && crate::realm::Realm::fn_realm_byte(idx) == crate::realm::Realm::FN_REALM_FAR
        {
            self.fn_realm.insert(raw, idx);
        }
    }

    fn fn_realm_index(&self, f: NanBox) -> Option<usize> {
        // (Only the realms past the per-slot table: the VM holds the realm,
        // whose table it reads itself.)
        f.as_handle()
            .and_then(|raw| self.fn_realm.get(&raw).copied())
    }

    fn adopt_fn_realm(&mut self, f: NanBox, idx: usize) {
        let Some(h) = f.as_handle().map(Handle::from_raw) else {
            return;
        };
        self.note_fn_realm(h.to_raw(), idx);
        let cur = self.realm_function_prototype(self.cur_realm);
        if self.realm.object_proto(h) == cur
            && let Some(p) = self.realm_function_prototype(Some(idx))
        {
            self.realm.set_object_proto(h, Some(p));
        }
    }

    fn make_error_in(&mut self, name: &str, message: &str, callee: NanBox) -> NanBox {
        let realm = callee
            .as_handle()
            .and_then(|h| self.get_function_realm(Handle::from_raw(h)));
        let saved = core::mem::replace(&mut self.cur_realm, realm);
        let e = crate::nbvm::VmHost::make_error(self, name, message);
        self.cur_realm = saved;
        e
    }

    fn async_function_proto(&mut self) -> Option<NanBox> {
        self.async_function_prototype()
            .map(|h| NanBox::handle(h.to_raw()))
    }

    fn get_with_receiver(
        &mut self,
        obj: NanBox,
        key: NanBox,
        receiver: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let Some(o) = obj.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        // (Audited: the key's coercion, then a getter or trap; `super`'s
        // base rooted with the frame's key and receiver.)
        self.audited_op(&[obj, key, receiver], |i| {
            let key = i.vm_object_key(key)?;
            let name = i.member_key(key);
            i.get_with_receiver(o, &name, receiver)
        })
        .map_err(exec_to_host)
    }

    fn set_with_receiver(
        &mut self,
        obj: NanBox,
        key: NanBox,
        value: NanBox,
        receiver: NanBox,
        strict: bool,
    ) -> Result<(), crate::nbvm::HostError> {
        let Some(o) = obj.as_handle().map(Handle::from_raw) else {
            return Err(crate::nbvm::HostError::Fault);
        };
        // (Audited: the key's coercion, then a setter or trap.)
        let (name, ok) = self
            .audited_op(&[obj, key, value, receiver], |i| {
                let key = i.vm_object_key(key)?;
                let name = i.member_key(key);
                #[cfg(all(feature = "module", feature = "std"))]
                i.vm_super_set_namespace(o, &name, receiver)?;
                let ok = i.proxy_set_bool(o, &name, value, receiver)?;
                Ok((name, ok))
            })
            .map_err(exec_to_host)?;
        if !ok && strict {
            let e = self.type_error(&alloc::format!(
                "Cannot assign to read only property '{}' of super",
                crate::realm::key_display(&name)
            ));
            return Err(exec_to_host(e));
        }
        Ok(())
    }

    fn copy_data_properties(
        &mut self,
        target: NanBox,
        source: NanBox,
        excluded: &[String],
    ) -> Result<(), crate::nbvm::HostError> {
        if matches!(source.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Ok(());
        }
        // An audited operation (see `host_roots`): getters and proxy traps of
        // the source, the target and source rooted, a primitive source's
        // wrapper pinned and the keys held (`copy_data_properties`).
        self.audited_op(&[target, source], |i| {
            let (Some(t), Some(src)) = (
                target.as_handle().map(Handle::from_raw),
                i.coerce_to_object(source).as_handle().map(Handle::from_raw),
            ) else {
                return Err(ExecError::Unsupported("copy_data_properties"));
            };
            i.copy_data_properties(t, src, excluded)
        })
        .map_err(exec_to_host)
    }

    fn template_object(&mut self, site: u64, cooked: &[Option<Vec<u8>>], raw: &[String]) -> NanBox {
        self.template_object_for_site(site, cooked, raw)
    }

    fn to_string(&mut self, v: NanBox) -> Result<NanBox, crate::nbvm::HostError> {
        // (Audited: one coercion of `v`, the frame's.)
        let b = self
            .audited_op(&[v], |i| i.coerce_to_string_bytes(v))
            .map_err(exec_to_host)?;
        Ok(self.new_str_bytes(b))
    }

    fn delete_global(&mut self, name: &str) -> bool {
        // Module code is strict: `delete identifier` is an early error there.
        self.at_global_env(|this| this.delete_identifier(name).0)
    }

    fn to_property_key(&mut self, v: NanBox) -> Result<NanBox, crate::nbvm::HostError> {
        // (Audited: one coercion of `v`, the frame's.)
        let k = self
            .audited_op(&[v], |i| i.coerce_property_key(v))
            .map_err(exec_to_host)?;
        Ok(self.key_to_value(&k))
    }

    fn to_object(&mut self, v: NanBox) -> NanBox {
        if self.is_object_value(v) {
            v
        } else {
            self.coerce_to_object(v)
        }
    }

    fn set_member(
        &mut self,
        recv: NanBox,
        key: NanBox,
        value: NanBox,
        strict: bool,
    ) -> Result<(), crate::nbvm::HostError> {
        let saved = core::mem::replace(&mut self.strict, strict);
        // An audited operation (see `host_roots`): the key's coercion, then a
        // setter, proxy trap or a typed array's value coercion; the coerced
        // key (and a primitive's wrapper) rooted between them.
        let r = self.audited_op(&[recv, key, value], |i| i.vm_set_member(recv, key, value));
        self.strict = saved;
        r.map_err(exec_to_host)
    }

    fn make_arguments(&mut self, args: &[NanBox], callee: NanBox, mapped: bool) -> NanBox {
        // The object (its `%ThrowTypeError%` `callee`) is of the function's realm.
        let realm = if self.created_realms.is_empty() {
            self.cur_realm
        } else {
            callee
                .as_handle()
                .map(Handle::from_raw)
                .filter(|&h| !self.realm.is_vm_function(h) || self.realm.is_created_fn(h))
                .and_then(|h| self.get_function_realm(h))
        };
        let guard = self.enter_realm(realm);
        let g = self.global_scope.clone();
        let saved = core::mem::replace(&mut self.current, g);
        let r = self.make_arguments_object(args, callee, mapped.then_some(&[][..]));
        self.current = saved;
        self.leave_realm(guard);
        r
    }

    fn new_regexp(&mut self, source: &[u8], flags: &str) -> NanBox {
        NanBox::handle(self.new_regexp_instance(source, flags).to_raw())
    }

    fn env_op(
        &mut self,
        req: crate::nbvm::EnvReq<'_>,
    ) -> Result<(NanBox, NanBox), crate::nbvm::HostError> {
        self.vm_env_op(req).map_err(exec_to_host)
    }

    fn vm_table_now(&mut self) -> Option<crate::nbvm::FnTable> {
        self.vm_newest_table()
    }

    fn is_global_object(&self, v: NanBox) -> bool {
        let Some(raw) = v.as_handle() else {
            return false;
        };
        self.global_this.as_handle() == Some(raw)
            || self.main_global_this.as_handle() == Some(raw)
            || self
                .created_realms
                .iter()
                .any(|r| r.global_this.as_handle() == Some(raw))
    }

    fn ordinary_object_proto_for(
        &mut self,
        new_target: NanBox,
    ) -> Result<Option<NanBox>, crate::nbvm::HostError> {
        let Some(nt) = new_target.as_handle().map(Handle::from_raw) else {
            return Ok(None);
        };
        self.guard_function_realm(nt).map_err(exec_to_host)?;
        let default = self.realm.default_object_proto();
        Ok(self
            .realm_default_proto(default, nt)
            .map(|h| NanBox::handle(h.to_raw())))
    }

    fn set_vm_table(
        &mut self,
        table: Option<crate::nbvm::FnTable>,
    ) -> Option<crate::nbvm::FnTable> {
        // Code compiled mid-run (eval, `Function`, a dynamic `import()`)
        // extends the table; the newest one serves every later call.
        let table = table.map(|t| match self.vm_newest_table() {
            Some(n) if n.len() > t.len() => n,
            _ => t,
        });
        core::mem::replace(&mut self.vm_table, table)
    }

    #[cfg(all(feature = "module", feature = "std"))]
    fn for_in_keys(&mut self, obj: NanBox) -> Result<NanBox, crate::nbvm::HostError> {
        self.vm_for_in_keys(obj).map_err(exec_to_host)
    }

    #[cfg(all(feature = "module", feature = "std"))]
    fn import_meta(&mut self, module: u32) -> Result<NanBox, crate::nbvm::HostError> {
        self.vm_import_meta(module)
            .ok_or(crate::nbvm::HostError::Fault)
    }

    #[cfg(all(feature = "module", feature = "std"))]
    fn dynamic_import(
        &mut self,
        module: u32,
        spec: NanBox,
        opts: Option<NanBox>,
        phase: u8,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        // From a frame that lent its registers (`Op::DynImport`): numbered as
        // a built-in's call, vouched for (its first numbered call), so the
        // graph it evaluates in place may collect
        // (`Interp::with_entered_module_body_gc`). What runs before that —
        // the specifier's coercion, the options' getters — collects nothing.
        if self.realm.host_roots.crossing_linked() {
            self.realm.host_roots.vouch();
            return self
                .as_host_call(|i| i.vm_dynamic_import(module, spec, opts, phase))
                .map_err(exec_to_host);
        }
        self.vm_dynamic_import(module, spec, opts, phase)
            .map_err(exec_to_host)
    }
}

/// A bytecode-VM completion as an interpreter one: a VM throw is a JS throw,
/// an interrupt stays an interrupt, and any other VM fault surfaces as
/// [`ExecError::Unsupported`], which unwinds to the VM run that delegated here
/// and faults it (reported as an `InternalError`).
pub(crate) fn vm_to_exec(e: crate::nbvm::VmError) -> ExecError {
    match e {
        crate::nbvm::VmError::Thrown(v) => ExecError::Throw(v),
        crate::nbvm::VmError::Interrupted => ExecError::Interrupted,
        _ => ExecError::Unsupported("bytecode VM fault"),
    }
}

/// Every string `typeof` can produce, so a host reply can be a `&'static str`.
const TYPEOF_NAMES: [&str; 8] = [
    "undefined",
    "object",
    "boolean",
    "number",
    "bigint",
    "string",
    "symbol",
    "function",
];

/// An interpreter completion as a VM host error: a JS throw keeps its value,
/// anything else (an internal fault, a control-flow signal) faults the VM run.
fn exec_to_host(e: ExecError) -> crate::nbvm::HostError {
    match e {
        ExecError::Throw(v) => crate::nbvm::HostError::Thrown(v),
        _ => crate::nbvm::HostError::Fault,
    }
}

impl Interp {
    /// Prepares the interpreter to host a bytecode-VM run of `program`
    /// (`ROADMAP.md` §2.0): the script's `GlobalDeclarationInstantiation` —
    /// early redeclaration errors, `var`/function bindings on the global object,
    /// lexical bindings in their temporal dead zone — done by the interpreter
    /// itself. Top-level function bindings are created holding `undefined`; the
    /// VM's script body stores each function's closure before any user code
    /// runs.
    ///
    /// # Errors
    /// The script's early errors (a `SyntaxError` for a conflicting global
    /// declaration).
    pub(crate) fn prepare_script_for_vm(&mut self, program: &Program) -> Result<(), ExecError> {
        let strict = has_use_strict(&program.body);
        let lists = script_decls::DeclLists::of_script(&program.body, strict);
        self.prepare_script_lists(&lists, strict)
    }

    /// [`prepare_script_for_vm`](Self::prepare_script_for_vm) from a compiled
    /// script's declaration lists instead of its AST (a hosted script
    /// artifact, [`ScriptDecls`]).
    ///
    /// # Errors
    /// As [`prepare_script_for_vm`](Self::prepare_script_for_vm).
    pub(crate) fn prepare_script_decls(&mut self, decls: &ScriptDecls) -> Result<(), ExecError> {
        self.prepare_script_lists(&decls.lists(), decls.strict)
    }

    fn prepare_script_lists(
        &mut self,
        lists: &script_decls::DeclLists<'_>,
        strict: bool,
    ) -> Result<(), ExecError> {
        if matches!(self.this_val.unpack(), Unpacked::Undefined) {
            self.this_val = self.global_this_value();
        }
        let saved_strict = core::mem::replace(&mut self.strict, strict);
        let r = (|| {
            if self.current.ptr_eq(&self.global_scope) {
                self.global_declaration_checks_of(lists)?;
            }
            self.declaration_instantiation_of(lists, false)
        })();
        self.strict = saved_strict;
        r
    }
}

pub(crate) fn thrown_from_exec_error(interp: &Interp, e: ExecError, phase: ErrorPhase) -> Thrown {
    match e {
        ExecError::Throw(thrown) => {
            let (name, message) = error_name_message(interp, thrown).unwrap_or_else(|| {
                if let Some(raw) = thrown.as_handle()
                    && let Some(m) = interp
                        .realm()
                        .get_property(Handle::from_raw(raw), "message")
                {
                    let s = interp.realm().to_display_string(m);
                    if !s.is_empty() {
                        return (String::from("Test262Error"), s);
                    }
                }
                (interp.display(thrown), String::new())
            });
            Thrown {
                phase,
                name,
                message,
            }
        }
        other => Thrown {
            phase,
            name: String::from("Error"),
            message: alloc::format!("{other:?}"),
        },
    }
}

/// The current time in milliseconds since the Unix epoch, or `0.0` on a target
/// with no clock — `no_std`, and `wasm32-unknown-unknown`, where `std` exists
/// but `SystemTime::now` *panics* because the bare-wasm platform has no time
/// source. (`wasm32-wasip1` and the browser-with-JS-glue targets do have one, so
/// the exclusion is deliberately narrow.)
fn now_ms() -> f64 {
    #[cfg(all(
        feature = "std",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0)
    }
    #[cfg(any(
        not(feature = "std"),
        all(target_arch = "wasm32", target_os = "unknown")
    ))]
    {
        0.0
    }
}

/// A minimal `parseInt`: skips leading whitespace, reads an optional sign and
/// the leading decimal digits, and returns `NaN` if there are none.
pub(crate) fn parse_int(s: &str, radix: u32) -> f64 {
    let mut t = s.trim_start_matches(crate::realm::is_js_whitespace);
    let mut neg = false;
    if let Some(rest) = t.strip_prefix('-') {
        neg = true;
        t = rest;
    } else if let Some(rest) = t.strip_prefix('+') {
        t = rest;
    }
    // Radix 0 means infer: `0x` → 16, else 10. A `0x` prefix is also honored
    // when radix is explicitly 16.
    let mut radix = radix;
    if (radix == 0 || radix == 16)
        && let Some(rest) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))
    {
        t = rest;
        radix = 16;
    }
    if radix == 0 {
        radix = 10;
    }
    if !(2..=36).contains(&radix) {
        return f64::NAN;
    }
    // The leading digits valid in this radix.
    let end = t
        .char_indices()
        .find(|&(_, c)| c.to_digit(radix).is_none())
        .map_or(t.len(), |(i, _)| i);
    if end == 0 {
        return f64::NAN;
    }
    let value = int_digits_value(&t[..end], radix);
    if neg { -value } else { value }
}

/// The Number nearest the integer the digits `digits` (all valid in `radix`,
/// at least one) name, as `parseInt` returns it (19.2.5): correctly rounded
/// for radix 10 and the powers of two, which the spec requires exactly (a
/// digit-by-digit `value * radix + d` rounds at every step once past 2^53,
/// so `parseInt("68826266662840068")` came out one unit off). The spec lets the
/// other radixes approximate, but they round once too.
pub(crate) fn int_digits_value(digits: &str, radix: u32) -> f64 {
    let mut value: f64 = 0.0;
    for c in digits.chars() {
        value = value * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0));
    }
    // Exact while below 2^53 (every step was then exact).
    if value < 9_007_199_254_740_992.0 {
        return value;
    }
    if radix == 10 {
        return digits.parse::<f64>().unwrap_or(value);
    }
    // Past 1100 significant bits the value is `Infinity` (each digit but the
    // first is worth at least the radix's whole bits); below, the exact integer
    // rounds once.
    let sig = digits.trim_start_matches('0');
    if (sig.len() as u64 - 1) * u64::from(radix.ilog2()) > 1100 {
        return f64::INFINITY;
    }
    crate::bignum::BigInt::from_str_radix(sig, radix).map_or(value, |b| b.to_f64())
}

/// Renders a `BigInt` in the given radix (2..=36), base 10 by default.
fn bigint_to_radix(n: &crate::bignum::BigInt, radix: u32) -> String {
    let radix = if (2..=36).contains(&radix) { radix } else { 10 };
    n.to_str_radix(radix)
}

/// Parses a normalized `BigInt` digit string (decimal, or `0x`/`0o`/`0b`
/// prefixed) into the arbitrary-precision representation.
pub(crate) fn parse_bigint(digits: &str) -> crate::bignum::BigInt {
    let (radix, body) = match digits.get(0..2) {
        Some("0x" | "0X") => (16, &digits[2..]),
        Some("0o" | "0O") => (8, &digits[2..]),
        Some("0b" | "0B") => (2, &digits[2..]),
        _ => (10, digits),
    };
    crate::bignum::BigInt::from_str_radix(body, radix).unwrap_or_else(crate::bignum::BigInt::zero)
}

/// Normalizes an optional `fromIndex` for `indexOf`/`includes`: undefined → 0,
/// negatives count from the end, clamped to `[0, len]`.
/// `ToInteger` for a string index argument: `NaN` (and no-arg) → `Some(0)`, a
/// non-negative integer → `Some(i)`, and a negative index → `None` (out of range,
/// so `charAt` yields `""` and `charCodeAt`/`codePointAt` yield `NaN`/`undefined`).
fn str_char_index(n: f64) -> Option<usize> {
    let n = if n.is_nan() { 0.0 } else { n };
    (n >= 0.0).then_some(n as usize)
}

/// A non-negative integer array index, if `n` is one.
fn as_index(n: f64) -> Option<usize> {
    if n >= 0.0 && n <= u32::MAX as f64 && (n as u64) as f64 == n {
        Some(n as usize)
    } else {
        None
    }
}

/// `CanonicalNumericIndexString(key)` — the Number a string property key denotes
/// when it is a *canonical* numeric index, else `None`. `"-0"` maps to `-0.0`; any
/// other string is canonical only if `ToString(ToNumber(key)) === key` (so `"1"`,
/// `"-1"`, `"1.5"`, `"Infinity"`, `"NaN"` are canonical, but `"01"`, `"1.0"`,
/// `"0x1"`, `" 1"` are not — those are ordinary named properties). This selects the
/// keys the integer-indexed-exotic `[[Get]]/[[Set]]/[[Has]]/[[DefineOwnProperty]]/
/// [[Delete]]` short-circuit on (never consulting the prototype chain).
fn canonical_numeric_index(key: &str) -> Option<f64> {
    if key == "-0" {
        return Some(-0.0);
    }
    // ToNumber over a string with no radix/whitespace leniency that would survive
    // the round-trip: a leading-zero / hex / padded form will not re-`ToString` to
    // `key`, so a plain `f64` parse (plus the `Infinity` / `NaN` literals) suffices.
    let n = match key {
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        "NaN" => f64::NAN,
        _ => key.parse::<f64>().ok()?,
    };
    // `ToString(n) === key` is the canonicality test; reuse the engine's own
    // Number→String (`js_number_string`) so the round-trip matches JS exactly.
    (crate::realm::js_number_string(n) == key).then_some(n)
}

/// GetSubstitution for a string pattern (no capture groups, so `$1`…`$99`
/// and `$<` stay literal), on UTF-16 units: `$&` is the match, `` $` `` the
/// text before `pos`, `$'` the text after the match, `$$` a `$`.
fn get_substitution_units(template: &[u16], s: &[u16], pos: usize, match_len: usize) -> Vec<u16> {
    const DOLLAR: u16 = b'$' as u16;
    let end = (pos + match_len).min(s.len());
    let mut out = Vec::with_capacity(template.len());
    let mut i = 0;
    while i < template.len() {
        if template[i] == DOLLAR && i + 1 < template.len() {
            let rep: Option<&[u16]> = match template[i + 1] {
                0x24 => Some(&[DOLLAR]),
                0x26 => Some(&s[pos..end]),
                0x60 => Some(&s[..pos]),
                0x27 => Some(&s[end..]),
                _ => None,
            };
            if let Some(rep) = rep {
                out.extend_from_slice(rep);
                i += 2;
                continue;
            }
        }
        out.push(template[i]);
        i += 1;
    }
    out
}

/// The first index `>= from` at which `needle` occurs in `hay` (StringIndexOf
/// over UTF-16 units; an empty needle matches at `from` itself).
fn units_index_of(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= hay.len()).then_some(from);
    }
    if needle.len() > hay.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

impl Interp {
    /// `String.prototype.replace` / `replaceAll` with a non-RegExp pattern on
    /// the string `bytes`: ToString(searchValue), then the replacer (called
    /// with the search string, the UTF-16 position and the whole string, its
    /// result ToString'd) or the ToString'd template's GetSubstitution. It
    /// works on UTF-16 units throughout, so lone surrogates in the subject,
    /// pattern or replacement survive (and a lone low surrogate can match the
    /// second half of a pair), and the pieces rejoin into well-formed pairs.
    /// `replaceAll` collects every match first (advancing by at least one
    /// unit past an empty pattern), as the spec does.
    pub(crate) fn string_replace_by_string(
        &mut self,
        bytes: &[u8],
        search: NanBox,
        repl: NanBox,
        all: bool,
    ) -> Result<NanBox, ExecError> {
        let search_b = self.arg_string_bytes_fallible(search)?;
        let is_fn = repl
            .as_handle()
            .is_some_and(|r| self.is_callable(Handle::from_raw(r)));
        let template: Vec<u16> = if is_fn {
            Vec::new()
        } else {
            crate::wtf8::utf16_units(&self.arg_string_bytes_fallible(repl)?).collect()
        };
        let s: Vec<u16> = crate::wtf8::utf16_units(bytes).collect();
        let pat: Vec<u16> = crate::wtf8::utf16_units(&search_b).collect();
        let mut positions = Vec::new();
        let mut at = units_index_of(&s, &pat, 0);
        while let Some(p) = at {
            positions.push(p);
            if !all {
                break;
            }
            at = units_index_of(&s, &pat, p + pat.len().max(1));
        }
        if positions.is_empty() {
            return Ok(self.new_str_bytes(bytes.to_vec()));
        }
        let (whole, matched) = if is_fn {
            (
                self.new_str_bytes(bytes.to_vec()),
                self.new_str_bytes(search_b.clone()),
            )
        } else {
            (NanBox::undefined(), NanBox::undefined())
        };
        // The replacer and the strings passed to every call are rooted across
        // them (`call_cb`): an allocating replacer may collect (see
        // `host_roots`).
        let mut sc = self.root_scope(&[search, repl, whole, matched]);
        let this = &mut *sc;
        let mut out: Vec<u16> = Vec::with_capacity(s.len());
        let mut end_of_last = 0;
        // A `$`-free template substitutes as itself, so its length is known
        // before it is appended (the string length cap is checked first).
        let plain_template = !is_fn && !template.contains(&u16::from(b'$'));
        for p in positions {
            out.extend_from_slice(&s[end_of_last.min(p)..p]);
            if is_fn {
                let args = [matched, NanBox::number(p as f64), whole];
                let r = this.call_cb(repl, NanBox::undefined(), &args)?;
                let rb = this.arg_string_bytes_fallible(r)?;
                this.check_str_len(out.len() + rb.len())?;
                out.extend(crate::wtf8::utf16_units(&rb));
            } else if plain_template {
                this.check_str_len(out.len() + template.len())?;
                out.extend_from_slice(&template);
            } else {
                out.extend(get_substitution_units(&template, &s, p, pat.len()));
            }
            this.check_str_len(out.len())?;
            end_of_last = p + pat.len();
        }
        if end_of_last < s.len() {
            out.extend_from_slice(&s[end_of_last..]);
        }
        let out = crate::wtf8::from_utf16(&out);
        this.check_str_len(out.len())?;
        Ok(this.new_str_bytes(out))
    }
}

#[cfg(test)]
mod tests;

/// Regression tests for bugs found by differential testing against another
/// engine (programs Test262 does not cover).
#[cfg(test)]
mod difftest_tests;

/// Programs whose loops the compiled tier keeps integer values (and the
/// fields they carry) in registers for, with the results pinned.
#[cfg(test)]
mod smallint_tests;

impl Interp {
    /// A VM-supplied member key: an *object* key runs its full ToPropertyKey
    /// here (once), so the member operation sees the resulting string/symbol
    /// key; any other key is passed through.
    /// [`crate::nbvm::VmHost::get_member`]'s body.
    fn vm_get_member(
        &mut self,
        recv: NanBox,
        key: NanBox,
    ) -> Result<NanBox, crate::nbvm::HostError> {
        let target = match recv.as_handle().map(Handle::from_raw) {
            Some(h) if !self.realm.is_string_handle(h) && self.realm.symbol_at(h).is_none() => h,
            _ => {
                if matches!(recv.unpack(), Unpacked::Undefined | Unpacked::Null) {
                    let k = self.realm.message_key_text(key);
                    let m = Realm::nullish_access_message(recv, k.as_deref(), false);
                    let m = self.new_str(&m);
                    return Err(crate::nbvm::HostError::Thrown(
                        self.make_error(N_TYPE_ERROR, Some(m)),
                    ));
                }
                let wrapper = match self.coerce_to_object(recv).as_handle() {
                    Some(b) => Handle::from_raw(b),
                    None => return Err(crate::nbvm::HostError::Fault),
                };
                // (Held across the key's coercion and a getter.)
                self.audit_hold(NanBox::handle(wrapper.to_raw()));
                // A primitive: `[[Get]]` on its wrapper with the primitive
                // itself as the receiver (a getter's `this`) — except a
                // string's own `length` / index properties.
                let key = self.vm_object_key(key).map_err(exec_to_host)?;
                let name = self.member_key(key);
                let string_own = recv
                    .as_handle()
                    .is_some_and(|h| self.realm.is_string_handle(Handle::from_raw(h)))
                    && (name == "length"
                        || name
                            .parse::<u32>()
                            .is_ok_and(|n| alloc::format!("{n}") == name));
                if !string_own {
                    return self
                        .get_with_receiver(wrapper, &name, recv)
                        .map_err(exec_to_host);
                }
                wrapper
            }
        };
        let key = self.vm_object_key(key).map_err(exec_to_host)?;
        self.read_member_value(target, key).map_err(exec_to_host)
    }

    /// [`crate::nbvm::VmHost::set_member`]'s body (strictness set).
    fn vm_set_member(&mut self, recv: NanBox, key: NanBox, value: NanBox) -> Result<(), ExecError> {
        match recv.as_handle().map(Handle::from_raw) {
            Some(h) if !self.realm.is_string_handle(h) => {
                let key = self.vm_object_key(key)?;
                // (A key made by the coercion, held across a setter or trap.)
                self.audit_hold(key);
                self.assign_member_value(h, key, value)
            }
            _ if matches!(recv.unpack(), Unpacked::Undefined | Unpacked::Null) => {
                let k = self.realm.message_key_text(key);
                let m = Realm::nullish_access_message(recv, k.as_deref(), true);
                let m = self.new_str(&m);
                Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))))
            }
            _ => self
                .coerce_property_key(key)
                .and_then(|k| self.write_primitive_member_key(recv, &k, value)),
        }
    }

    fn vm_object_key(&mut self, key: NanBox) -> Result<NanBox, ExecError> {
        let is_object_key = key.as_handle().is_some_and(|raw| {
            let h = Handle::from_raw(raw);
            self.realm.symbol_at(h).is_none() && !self.realm.is_string_handle(h)
        });
        if !is_object_key {
            return Ok(key);
        }
        let k = self.coerce_property_key(key)?;
        Ok(self.key_to_value(&k))
    }
}

/// `Number.prototype.toFixed(digits)` of the Number `n`, `digits` already
/// validated to `0..=100`.
#[cfg(feature = "std")]
pub(crate) fn number_to_fixed(n: f64, digits: usize) -> String {
    if fixed_exact_on()
        && let Some(s) = number_to_fixed_exact(n, digits)
    {
        return s;
    }
    number_to_fixed_fmt(n, digits)
}

/// Whether `toFixed` takes [`number_to_fixed_exact`] when it can
/// (`KATAAN_FIXED_EXACT=0`: never; read once per process).
#[cfg(feature = "std")]
fn fixed_exact_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_FIXED_EXACT").is_none_or(|v| v != "0"))
}

/// [`number_to_fixed`] by exact integer arithmetic, for the common case
/// (a finite `n` below `1e21`, at most 20 digits, `n·10^digits` within 128
/// bits): `n` is `m·2^e` exactly, so the `k` whose `k / 10^digits` is
/// nearest it (the larger on a tie, as `Number.prototype.toFixed` picks) is
/// `m·10^digits` shifted by `e`, rounded half up — no float formatting.
/// `None` otherwise.
#[cfg(feature = "std")]
fn number_to_fixed_exact(n: f64, digits: usize) -> Option<String> {
    let bits = n.to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    if biased == 0x7ff || digits > 20 || !(n > -1e21 && n < 1e21) {
        return None;
    }
    let frac = u128::from(bits & ((1u64 << 52) - 1));
    // `|n| = m · 2^e` (a subnormal has no implicit bit and the least exponent).
    let (m, e) = if biased == 0 {
        (frac, -1074)
    } else {
        (frac | (1u128 << 52), biased - 1075)
    };
    let scaled = m.checked_mul(10u128.pow(digits as u32))?;
    let k = if e >= 0 {
        scaled.checked_mul(1u128.checked_shl(e as u32)?)?
    } else if e <= -128 {
        // (`scaled` is below 2^127, so under half of 2^-e: rounds to 0.)
        0
    } else {
        let s = (-e) as u32;
        let q = scaled >> s;
        let rem = scaled & ((1u128 << s) - 1);
        q + u128::from(rem >= 1u128 << (s - 1))
    };
    // The digits of `k`, at least `digits + 1` of them, with the point
    // before the last `digits`.
    let mut buf = [0u8; 48];
    let mut i = buf.len();
    let mut v = k;
    let mut written = 0;
    while v > 0 || written <= digits {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        written += 1;
    }
    let int_len = written - digits;
    let mut out = String::with_capacity(written + 2);
    // (The sign from `n < 0`, so `-0` has none and a tiny negative that
    // rounds to zero keeps it.)
    if n < 0.0 {
        out.push('-');
    }
    let ds = &buf[i..];
    out.push_str(core::str::from_utf8(&ds[..int_len]).ok()?);
    if digits > 0 {
        out.push('.');
        out.push_str(core::str::from_utf8(&ds[int_len..]).ok()?);
    }
    Some(out)
}

/// [`number_to_fixed`] through the float formatter (every case).
#[cfg(feature = "std")]
fn number_to_fixed_fmt(n: f64, digits: usize) -> String {
    if !n.is_finite() {
        // `Infinity`/`-Infinity`/`NaN` use the spec ToString.
        crate::realm::js_number_string(n)
    } else if n.abs() >= 1e21 {
        // Spec: a magnitude ≥ 1e21 uses the regular `ToString`
        // (exponential), not a full decimal expansion.
        crate::realm::js_number_string(n)
    } else {
        // Round the *exact* f64 to `digits` places. Rust's formatter is
        // correctly rounded but ties-to-even; JS ties away from zero.
        // Only an exact half (the dropped tail is precisely "5" then
        // zeros) differs — detect that from the value's decimal
        // expansion and round its magnitude up; everything else takes
        // Rust's already-correct rounding (so e.g. `(2.355).toFixed(2)`
        // is "2.35", since the double is 2.35499…, not "2.36").
        //
        // `|n|·10^digits` is exactly `k + ½` iff `|n|·2^(digits+1)` is an odd
        // integer (a double is a dyadic rational, so the factor `5^digits`
        // must divide its odd numerator); the scaling by a power of two is
        // exact, so this is decided without a long decimal expansion.
        let t = n.abs() * f64::powi(2.0, digits as i32 + 1);
        let exact_half = t < 9_007_199_254_740_992.0 && t.fract() == 0.0 && t % 2.0 == 1.0;
        if exact_half {
            let expanded = alloc::format!("{:.*}", digits + 1, n.abs());
            let dot = expanded.find('.').unwrap_or(expanded.len());
            let kept: String = expanded[..dot]
                .chars()
                .chain(expanded[dot + 1..dot + 1 + digits].chars())
                .collect();
            // `kept + 1` in decimal (it can exceed any machine integer).
            let mut digs = kept.into_bytes();
            let mut i = digs.len();
            loop {
                if i == 0 {
                    digs.insert(0, b'1');
                    break;
                }
                i -= 1;
                if digs[i] == b'9' {
                    digs[i] = b'0';
                } else {
                    digs[i] += 1;
                    break;
                }
            }
            while digs.len() > 1 && digs[0] == b'0' {
                digs.remove(0);
            }
            let mut s = String::from_utf8(digs).unwrap_or_default();
            if digits > 0 {
                while s.len() <= digits {
                    s.insert(0, '0');
                }
                s.insert(s.len() - digits, '.');
            }
            if n < 0.0 {
                s.insert(0, '-');
            }
            s
        } else {
            let mut s = alloc::format!("{n:.digits$}");
            // The spec takes the sign from `x < 0`, *not* from the
            // rounded digits: `(-0).toFixed(2)` is "0.00" (`-0 < 0`
            // is false), while a tiny negative that rounds to zero
            // keeps its sign — `(-Number.MIN_VALUE).toFixed(0)` is
            // "-0". So strip the sign only for an actual ±0.
            if n == 0.0 && s.starts_with('-') {
                s.remove(0);
            }
            s
        }
    }
}
