//! The generic (NanBox) tier on AArch64: a **baseline** body over the frame
//! ABI, `extern "C" fn(ctx, regs, entry) -> u64` (see
//! [`JitFunction::compile_generic`](super::JitFunction::compile_generic) for
//! the contract the interpreter relies on), compiled straight from the
//! function's bytecode.
//!
//! What it lowers natively: constants and moves, the branches (with the
//! back-edge poll on every backward one), `return`, the Number fast paths of
//! `+ - * /`, `%`, the comparisons, `===`, `!`, unary `-`, `++`/`--` and the
//! bitwise operators and shifts (the NaN results made the canonical NaN);
//! and inline over the heap layout the shared probe (`compute_jit_layout`)
//! describes: a property read's monomorphic hit through its site's inline
//! cache, a global binding through a cached address checked against the
//! global binding epoch, a plain array's present element and `.length`, a
//! captured variable's box (made from the heap's free list, read, and
//! written when the write barrier has nothing to do), and a method call's
//! lookup through its site's
//! chain cache (`MethodSite`) followed by the native call sequence, a
//! closure that needs nothing but its cell (from the heap's free list, as
//! the x86-64 tier's `p_alloc_closure`), and a plain array's `push(x, …)`
//! (up to four values) / `pop()` under its site's proof of the built-in
//! (`arr_push`), and `shift()` of an array of at most one element;
//! `Math.f(x)` is computed in place under its site's proof of the
//! built-in (`a64_math`); `v === 'lit'` and `a === b` of strings held in their
//! nodes are compared inline (`a64_str::eq_const`); a
//! `Map`/`Set` method call is served with no call when it can (`a64_coll`:
//! a scan or hash probe, an in-place update or append) and goes to its lean
//! helper (`jit_helper_coll_call`) otherwise; a `String.prototype` method
//! on a plain string goes straight to its built-in (`a64_str`: no call at
//! all for `charCodeAt` on an ASCII string), a string's memoized `.length`
//! is read inline, a string literal is a load of its word in the body's
//! `LitCells`, a `PlainPrims` guard decides its non-string operands
//! inline, and a `DataView` accessor reads or writes the view its site's
//! memo names in place (`a64_dv`); `a.map(f)`, `a.forEach(f)`, … on a
//! plain array under its site's proof of the built-in runs straight
//! through `jit_helper_hof_call` (`array_hof::run`); a static built-in
//! (`Array.isArray`, `Object.hasOwn`, `o.hasOwnProperty`, the `Number`
//! predicates, …) its site proves is computed directly (`a64_direct`); and
//! a `for-in` loop reads its keys from the memoized key list's table, makes
//! its liveness check inline and serves the body's `o[k]` and
//! `o.hasOwnProperty(k)` from that check's memo (`a64_forin`). A call
//! whose method was read before its arguments
//! (`CallWithMethod`) takes the same `Map`/`Set` and string paths when that
//! method is the built-in its site's proof found, and that read itself of
//! `push` / `pop` / `shift` on a plain array is the proved built-in with no
//! call (`arr_push::method_read_enabled`). Their
//! misses and property writes call the x86-64 tier's runtime helpers (each
//! site with its own caches, [`Sites`]); every other op is the interpreter's own, run on the same
//! register file by `jit_helper_exec_op`. So the body has the interpreter's
//! semantics by construction. A body that no `try` region, suspension or
//! early `new.target` keeps from it has a native-call entry, which
//! `jit_tier::call_compiled_with` enters a compiled callee through. `try` regions keep their
//! handlers on the activation's handler stack in the context (as the x86-64
//! body does): a throw anywhere asks `jit_helper_unwind` for the catch pc
//! and continues there. A strict function's proper tail calls compile as
//! on x86-64: the ordinary call while the call depth is shallow, the tail
//! helper's hand-back to the interpreter's trampoline once it is deep. Ops
//! whose meaning is tied to the interpreter's frame (a tail call with an
//! explicit `this`, inlined activations outside a spliced body, direct
//! `eval`) make the function ineligible: [`eligible`] says so before
//! anything is emitted. A generator's or async
//! function's suspensions leave the body through `jit_helper_suspend`, and
//! its resumptions re-enter at the pcs after them ([`resume_pcs`]), as on
//! x86-64.
//!
//! Registers: `x19` = `ctx`, `x20` = the register file, `x21` = the poll
//! countdown, `x22` = the NanBox `QNAN` mask (all callee-saved, so they
//! survive the helpers); `x9..x15`, `d0..d2` are scratch. The native frame
//! holds no values (everything lives in the register file the collector
//! roots), so a collection in any helper is safe at any point.

// Only an aarch64 build runs this tier (the emitter is built and tested
// everywhere).
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use super::Label;
use super::a64::{A64Assembler, Cond, FP, LR, SP, Shift};
use crate::nanbox::NanBox;
use crate::nbvm::Op;
use alloc::vec::Vec;

/// The runtime helpers the baseline body calls, as code addresses.
#[derive(Clone, Copy)]
pub(crate) struct Helpers {
    /// `jit_helper_exec_op(ctx, regs, n_regs, op) -> 0 | throw`.
    pub exec_op: u64,
    /// `jit_helper_truthy(ctx, v) -> 0 | 1`.
    pub truthy: u64,
    /// `jit_helper_backedge(ctx, regs, n_regs, ops, n_ops, header) ->
    /// countdown | throw | exit`.
    pub backedge: u64,
    /// `jit_helper_push_handler(ctx, catch pc, reg) -> 0 | throw`.
    pub push_handler: u64,
    /// `jit_helper_pop_handler(ctx, _) -> 0`.
    pub pop_handler: u64,
    /// `jit_helper_unwind(ctx, regs, n_regs) -> catch pc | NO_HANDLER`.
    pub unwind: u64,
    /// `jit_helper_suspend(ctx, regs, n_regs, op, pc) -> 0 | throw | exit`.
    pub suspend: u64,
    /// `jit_helper_get_prop(ctx, obj, key, key_len, cache) -> value | throw`.
    pub get: u64,
    /// `jit_helper_set_prop(ctx, obj, key, key_len, cache, value)` (sloppy).
    pub set: u64,
    /// `jit_helper_get_prop_site(ctx, obj, site, call) -> value | throw`
    /// and `jit_helper_set_prop_site(ctx, obj, site, value, strict, call)`:
    /// the reads and writes whose sites record the accessors they find, for
    /// an inlined accessor's guard (`a64_inline`).
    pub get_site: u64,
    pub set_site: u64,
    /// [`set`](Self::set) for strict code.
    pub set_strict: u64,
    /// `jit_helper_init_prop`: a literal's property definition (as `set`).
    pub init_prop: u64,
    /// `jit_helper_call_method(ctx, regs, n_regs, op, cache, null) -> 0 | throw`.
    pub call_method: u64,
    /// `jit_helper_global_ref(ctx, op) -> binding address | 0`.
    pub global_ref: u64,
    /// `jit_helper_global_mirror(ctx, op, v) -> 0 | 1`: a global `var`
    /// write's mirror of a heap handle onto the global object.
    pub global_mirror: u64,
    /// `jit_helper_get_elem(ctx, recv, key) -> value | throw`.
    pub get_elem: u64,
    /// `jit_helper_set_elem(ctx, recv, key, value, strict) -> _ | throw`.
    pub set_elem: u64,
    /// `jit_helper_array_len(ctx, recv) -> value | throw`.
    pub array_len: u64,
    /// `jit_helper_get_method_site(ctx, obj, site, call) -> value | throw`.
    pub get_method_site: u64,
    /// `jit_helper_call_with_method(ctx, regs, n_regs, op, cache, null)`.
    pub call_with_method: u64,
    /// `jit_helper_strict_eq(ctx, a, b) -> boolean` (never throws).
    pub strict_eq: u64,
    /// `jit_helper_add(ctx, a, b) -> value | throw` (`+`).
    pub add: u64,
    /// `jit_helper_arith(ctx, a, b, GA_*) -> value | throw` (`- * / %`).
    pub arith: u64,
    /// `jit_helper_value_bin(ctx, a, b, VB_*) -> value | throw`.
    pub value_bin: u64,
    /// `jit_helper_call_value(ctx, regs, n_regs, op, site, _) -> 0 | throw`:
    /// a `CallValue`'s slow path, which also points the site at the callee.
    pub call_value: u64,
    /// `jit_helper_call_this(ctx, regs, n_regs, op, site, method) -> 0 |
    /// throw`: a `CallKey`'s call half (the element read already made),
    /// which also points the site at the callee.
    pub call_this: u64,
    /// `jit_helper_construct(ctx, regs, n_regs, op, site, _) -> 0 | throw`.
    pub construct: u64,
    /// `jit_construct_info(ctx, ctor, new_target, out, site) -> CalleeInfo`.
    pub construct_info: u64,
    /// `jit_helper_construct_result(ctx, result, this) -> value | throw`.
    pub construct_result: u64,
    /// `jit_helper_make_rest(ctx, argc, argv, fixed) -> array` (never
    /// throws): a native-call entry's rest-parameter array.
    pub make_rest: u64,
    /// `jit_helper_make_arguments(ctx, argc, argv, mapped) -> object`
    /// (never throws): a native-call entry's `arguments` object.
    pub make_arguments: u64,
    /// `jit_method_info(ctx, recv, site, out) -> CalleeInfo`: a method
    /// call's callee lookup when the inline chain cache missed (refills it).
    pub method_info: u64,
    /// `jit_helper_owe_fn_proto(ctx, f) -> 0`: lists an inline closure
    /// that owes its `prototype` when the realm's list had no room.
    pub owe_fn_proto: u64,
    /// `jit_helper_str_proof(ctx, recv, site, _) -> 0`: (re)makes a method
    /// site's proof that its key names the built-in (`push`, `pop`).
    pub str_proof: u64,
    /// `jit_helper_coll_call(ctx, regs, n_regs, op, cache, _) -> 0 | 1`: a
    /// `Map`/`Set` method call the site's memo serves (`0`, the result
    /// stored), else `1` (nothing done).
    pub coll_call: u64,
    /// `jit_helper_coll_lookup(ctx, recv, key, op) -> bits | hole` and
    /// `jit_helper_coll_write(ctx, recv, key, val) -> bits | hole`: an
    /// inline `Map`/`Set` call's out-of-line probe and write
    /// (`a64_coll`), which run no code.
    pub coll_lookup: u64,
    pub coll_write: u64,
    /// `jit_helper_str_call(ctx, regs, n_regs, op, site, code) -> 0 | throw
    /// | decline`: a direct `String.prototype` method call (`a64_str`).
    pub str_call: u64,
    /// `jit_helper_lit_string(ctx, regs, n_regs, op, cells, index) -> 0`: a
    /// string literal's first evaluation, which fills its word.
    pub lit_string: u64,
    /// `jit_helper_math_memo(ctx, recv, site, native) -> 0`: (re)fills an
    /// inline `Math.f(x)` site's proof that `recv[key]` is the built-in
    /// `native` (`MethodSite::fill_math`, which runs no code).
    pub math_memo: u64,
    /// `jit_helper_hof_call(ctx, regs, n_regs, op, _, code) -> 0 | 1 |
    /// throw`: an array higher-order built-in's direct run (`array_hof`).
    pub hof_call: u64,
    /// `jit_helper_direct_fill(ctx, recv, site, kind) -> 0`,
    /// `jit_helper_direct_call(ctx, kind, a0, a1) -> bits | throw` and
    /// `jit_helper_direct_has_own(ctx, o, k, site) -> bits | throw`: a
    /// direct static built-in call's memo refill and its pure helpers
    /// (`a64_direct`).
    pub direct_fill: u64,
    pub direct_call: u64,
    pub direct_has_own: u64,
    /// `jit_helper_enum_keys(ctx, regs, n_regs, op, site, _) -> 0 | throw`,
    /// `jit_helper_has_prop(ctx, key, obj) -> bits | undefined` and
    /// `jit_helper_site_fill(ctx, recv, site, _) -> 0`: a compiled
    /// `for-in`'s `EnumKeys`, its liveness check's out-of-line test and
    /// its `hasOwnProperty`'s chain-cache refill (`a64_forin`).
    pub enum_keys: u64,
    pub has_prop: u64,
    pub site_fill: u64,
    /// `jit_helper_tail_call(ctx, regs, n_regs, op, site, deep) -> value |
    /// throw | exit`: a proper tail call's slow and deep paths (the value
    /// the activation returns; from an activation the interpreter entered,
    /// when `deep`, the exit sentinel with the call handed to its
    /// trampoline), and a tail call guard's (the fall-off sentinel when it
    /// declines: the call op after it runs).
    pub tail_call: u64,
    /// `jit_helper_call_spread(ctx, regs, n_regs, op, site, _) -> 0 |
    /// throw`: a `CallSpreadPlain` as the interpreter makes it, which first
    /// fills its site and publishes a plain array's iteration
    /// (`iter_fast::can_open`) to the inline `SpreadInto`.
    pub call_spread: u64,
    /// `jit_helper_super_call(ctx, regs, n_regs, op, site, _) -> 0 |
    /// throw`: a `super(…)` as the interpreter makes it, which first points
    /// its site at the super constructor (`Sites::supers`).
    pub super_call: u64,
    /// `jit_helper_ident_op(ctx, regs, n_regs, op, site, _) -> 0 | throw`:
    /// a `SuperCtor` or `InitFields` as the interpreter runs it, which then
    /// fills the site's identity memo (`Sites::idents`).
    pub ident_op: u64,
    /// `jit_helper_entry_poll(ctx, word) -> 0`: the native-call entry's
    /// recompilation poll, its countdown run out (`a64_tierup`).
    pub entry_poll: u64,
}

/// The heap layout the inline property read walks (every offset from the
/// shared probe, `compute_jit_layout`; never written by hand).
#[derive(Clone, Copy)]
pub(crate) struct Layout {
    /// `Ctx`-relative offset of the `Box<Realm>` pointer.
    pub realm: i32,
    /// `Realm`-relative offsets of the heap arena's slot pointer and length.
    pub heap_ptr: i32,
    pub heap_len: i32,
    /// The arena's slot stride.
    pub stride: i32,
    /// Slot-relative offsets and tags (see `JitLayout`).
    pub off_cell_tag: i32,
    pub cell_object_disc: u8,
    pub off_od_tag: i32,
    pub obj_shaped_disc: u8,
    pub off_jit_flags: i32,
    pub off_shape: i32,
    pub off_slots_len: i32,
    pub off_inline: i32,
    pub off_extra: i32,
    /// `ObjectExtra`-relative offsets of the near spill and of the rare
    /// part's pointer, and the rare-part-relative offset of the far spill's
    /// data pointer.
    pub extra_near: i32,
    pub extra_rare: i32,
    pub rare_far_ptr: i32,
    /// `PropertyCache`-relative offsets of the cached shape and slot.
    pub cache_shape_off: i32,
    pub cache_slot_off: i32,
    /// A `Cell::Array`'s tag, side-state flag byte, inline element count
    /// byte (`ARRAY_ON_HEAP`: the `Vec` holds them), first inline element,
    /// and its `Vec`'s data pointer and length.
    pub cell_array_disc: u8,
    pub off_arr_side: i32,
    pub off_arr_inline_len: i32,
    pub off_arr_inline: i32,
    pub off_arr_ptr: i32,
    pub off_arr_len: i32,
    /// A `Cell::Box`'s tag and value.
    pub box_disc: u8,
    pub off_box_val: i32,
    /// The global binding epoch's address (`env`).
    pub global_epoch: u64,
    /// The flags-byte bits that keep a store out of line
    /// (`props::FLAGS_NO_INLINE_STORE`), and the shape's brand byte (bit 0:
    /// a primitive wrapper), shape-word-relative.
    pub no_inline_store: u8,
    pub shape_brands: i32,
    /// `Realm`-relative: the incremental marker's running byte; slot-
    /// relative: the GC age byte and the dirty-state byte.
    pub marking: i32,
    pub off_slot_age: i32,
    pub off_slot_dirty: i32,
    /// The native call sequence's: `ctx`-relative the `*mut JitStack` and
    /// `call_depth`; `Realm`-relative `vm_total_depth`, the call depth
    /// limit, the realm guard (`CallLayout::calls_off`) and the header's
    /// realm mark word (`vm_mark`).
    pub stack: i32,
    pub call_depth: i32,
    pub total_depth: i32,
    pub max_depth: i32,
    pub multi_realm: i32,
    pub vm_mark: i32,
    /// A `Cell::VmFunction`'s tag, `func: u32`, and its captures: inline
    /// count byte (`ARRAY_ON_HEAP`: in the `Vec`), first inline capture,
    /// and the `Vec`'s data pointer and length.
    pub vmfn_disc: u8,
    pub off_vmfn_func: i32,
    pub off_vmfn_caps_inline_len: i32,
    pub off_vmfn_caps_inline: i32,
    pub off_vmfn_caps_ptr: i32,
    pub off_vmfn_caps_len: i32,
    /// The typed-array element layout (`typed::TypedLayout`), when element
    /// sites read and write typed-array views inline (`None`: the helpers).
    pub typed: Option<super::typed::TypedLayout>,
    /// `ctx`-relative: whether the run is hosted (`bool`), what a method
    /// call's inline lookup requires (as `jit_method_info`).
    pub hosted: i32,
    /// Object-relative: the `[[Prototype]]` handle word.
    pub off_proto: i32,
    /// `ObjectRare`-relative: the accessor list's length word.
    pub rare_acc_len: i32,
    /// The inline closure allocation's (see `X64Assembler::p_alloc_closure`):
    /// `Realm`-relative the "in a created realm" byte, `jit_vmfn_plain`,
    /// `jit_vmfn_realm`, the heap's free list (data pointer, length) and
    /// allocation count, the owing closures list (data pointer, length,
    /// capacity) and the default object prototype word; `ctx`-relative the
    /// "runs in the main realm" byte; slot-relative the generation, the
    /// occupancy byte (and its value), and a VM function's `owes_proto`,
    /// realm byte and captures `Vec` (whose empty words are `empty_vec`).
    pub in_created: i32,
    pub vmfn_plain: i32,
    pub vmfn_realm: i32,
    pub free_ptr: i32,
    pub free_len: i32,
    pub heap_allocs: i32,
    pub owed_ptr: i32,
    pub owed_len: i32,
    pub owed_cap: i32,
    pub default_proto: i32,
    pub main_realm: i32,
    pub off_slot_gen: i32,
    pub off_slot_occ: i32,
    pub slot_occupied: u8,
    pub off_vmfn_owes_proto: i32,
    pub off_vmfn_realm: i32,
    pub off_vmfn_caps_vec: i32,
    pub empty_vec: [u64; 3],
    /// The inline `push` / `pop`'s (`arr_push`): `Realm`-relative the
    /// "no default-prototype records" byte (`jit_tagless`), the running
    /// realm's array tag, the "an array prototype has an index accessor"
    /// byte and `max_array_len`; slot-relative an array's `[[Prototype]]`
    /// record byte and its `Vec`'s capacity.
    pub tagless: i32,
    pub array_tag: i32,
    pub proto_index_dirty: i32,
    pub max_array_len: i32,
    pub off_arr_proto_set: i32,
    pub off_arr_cap: i32,
    /// A `Map`/`Set` cell's tag (`coll::CollLayout`).
    pub coll_disc: u8,
    /// A built-in function cell's tag and the slot-relative offset of its
    /// native id (a `u16`; `a64_direct`'s `o.hasOwnProperty` guard).
    pub native_disc: u8,
    pub off_native_id: i32,
    /// The inline `Map`/`Set` calls' layout (`None`: the helpers).
    pub coll: Option<super::a64_coll::CollA64>,
    /// The string fast paths' layout (`None`: the general paths).
    pub str: Option<super::a64_str::StrA64>,
}

/// The per-site state a body's code points into: one `PropertyCache` per
/// property op ([`cache_sites`]), owned by the `JitProto` alongside the
/// code (the vector is never resized, so the addresses stay put).
pub(crate) struct Sites {
    pub caches: Vec<core::cell::UnsafeCell<crate::ic::PropertyCache>>,
    /// One `[epoch, binding address]` pair per global binding op: the
    /// address `jit_helper_global_ref` gave, good while the global binding
    /// epoch is the one noted.
    pub globals: Vec<core::cell::UnsafeCell<[u64; 2]>>,
    /// Per `GetMethod`: its method site (over its `caches` entry) and the
    /// call site its getter fills.
    pub methods: Vec<(
        core::cell::UnsafeCell<super::MethodSite>,
        core::cell::UnsafeCell<super::CallSite>,
    )>,
    /// Per `CallValue`: its call site (the callees the native call
    /// sequence enters, which its slow path fills).
    pub calls: Vec<core::cell::UnsafeCell<super::CallSite>>,
    /// Per `CallMethod`: its method site (over its `caches` entry), whose
    /// chain cache the inline lookup reads and `jit_method_info` fills.
    pub call_methods: Vec<core::cell::UnsafeCell<super::MethodSite>>,
    /// Per `CallWithMethod`: its method site (over its `caches` entry),
    /// whose proofs its inline `Map`/`Set` and string calls take.
    pub with_methods: Vec<core::cell::UnsafeCell<super::MethodSite>>,
    /// Per `CallMethod`: how many more calls skip the inline lookup (set
    /// when `jit_method_info` found no VM closure to enter: a built-in
    /// method such as `Math.sqrt`, whose lookup would miss every time).
    pub call_skips: Vec<core::cell::UnsafeCell<u8>>,
    /// Per `CallMethod`: how many more calls skip the inline `Math.f(x)`'s
    /// proof (`a64_math`), set when `jit_helper_math_memo` could not make
    /// it (the receiver's method is no such built-in: `v.min(w)` on a
    /// user object).
    pub math_skips: Vec<core::cell::UnsafeCell<u8>>,
    /// One word per literal site (`jit::lit_site`: a string literal, ...),
    /// in op order: the literal's cell once evaluated (`0` before), which
    /// the code loads (`crate::realm::LitCells`, GC roots while the body
    /// lives).
    pub lits: alloc::rc::Rc<crate::realm::LitCells>,
    /// Per op: whether it is a `MakeClosure` whose closure is allocated
    /// inline (a function whose closure needs nothing at creation but its
    /// cell, with at most `CAPTURES_INLINE_CAP` captures; all `false` by
    /// default).
    pub closures: Vec<bool>,
    /// The body's compiled `for-in` loops (`a64_forin`; none by default).
    pub forin: super::a64_forin::Plan,
    /// The body's numeric loop regions (`a64_numtier`; none by default).
    pub num: super::a64_numtier::Plan,
    /// Per property read or write an inlined accessor's guard falls back
    /// to (`a64_inline`), in op order: its method site (over its `caches`
    /// entry), whose entries its slow path fills with the accessors it
    /// finds, and the call site that helper fills with the accessor.
    pub accessors: Vec<(
        core::cell::UnsafeCell<super::MethodSite>,
        core::cell::UnsafeCell<super::CallSite>,
    )>,
    /// Per op: its index in `accessors`, if it has one (every property
    /// write's with the inline adds, every property read's with
    /// [`native_own_reads_enabled`]).
    pub accessor_at: Vec<Option<usize>>,
    /// Per `CallSpreadPlain`, in op order: the call site its slow path
    /// (`jit_helper_call_spread`) fills, which also publishes a plain
    /// array's iteration to an inlined spread's inline test (`SpreadInto`).
    /// No native sequence enters its ways.
    pub spreads: Vec<core::cell::UnsafeCell<super::CallSite>>,
    /// Per `SuperCallArgs`, in op order: the call site its slow path
    /// (`jit_helper_super_call`) points at the super constructor and an
    /// inlined `super(…)`'s guard reads the construct record of
    /// (`jit_construct_info` fills it). No native sequence enters its ways.
    pub supers: Vec<core::cell::UnsafeCell<super::CallSite>>,
    /// The body's recompilation state (`a64_tierup`).
    pub tier: super::a64_tierup::TierUp,
    /// Per `SuperCtor` and `InitFields`, in op order: the call site whose
    /// identity memo (`call_seq::IdentMemo`) its slow path
    /// (`jit_helper_ident_op`) fills: the super constructor of a function
    /// value, or that a constructor's fields initializer does nothing, at a
    /// prototype epoch.
    pub idents: Vec<core::cell::UnsafeCell<super::CallSite>>,
    /// Per op: the layout a property read or in-place write compiles in
    /// ([`Baked`], from the interpreter's warm memo of the site: [`Sites::bake`];
    /// none by default).
    pub baked: Vec<Option<Baked>>,
    /// The polymorphic method sites' ways' memos (`a64_inline::PolyMemo`),
    /// one set per first way's guard that keeps them, in op order.
    pub poly_memos: Vec<core::cell::UnsafeCell<super::a64_inline::PolyMemos>>,
    /// Per op: its index in [`Self::poly_memos`], if it has one.
    pub poly_memo_at: Vec<Option<usize>>,
    /// Per op: the add a property write compiles in (`props::BakedAdd`,
    /// from a warm add memo that settled: [`Sites::bake`]), and its result
    /// shape (which keeps the add's `from`, its parent, alive too).
    pub baked_add: Vec<Option<super::props::BakedAdd>>,
    pub add_memo: Vec<Option<(alloc::rc::Rc<crate::shape::Shape>, u32)>>,
    /// Per op: the layout of [`Self::baked`] itself (keeping its shape
    /// alive while the code that compares with its address is), which the
    /// body reports as settled to a recompile or an inlining caller
    /// ([`super::JitProto::a64_runtime_warm`]).
    pub bake_memo: Vec<Option<(alloc::rc::Rc<crate::shape::Shape>, u32)>>,
}

/// A property site's layout compiled into its code (x86-64's `Baked`): a
/// receiver whose shape word is `shape` has the site's key as a data
/// property in slot `slot`, a fact of that immutable shape (which
/// [`Sites::shapes`] keeps alive, so no other shape takes its address while
/// the code compares with it). Any other receiver takes the site's cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Baked {
    pub shape: u64,
    pub slot: u32,
}

/// Whether property sites compile in the layouts their warm memos settled on
/// ([`Baked`]; `KATAAN_JIT_A64BAKE=0` turns it off; read once per process).
pub(super) fn bake_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64BAKE").is_none_or(|v| v != "0"))
}

impl Sites {
    /// One fresh cache per property op and global op of `ops`.
    pub(crate) fn for_ops(ops: &[Op]) -> Self {
        let n = ops.iter().filter(|op| cache_op(op)).count();
        let g = ops.iter().filter(|op| global_op(op)).count();
        let caches: Vec<core::cell::UnsafeCell<crate::ic::PropertyCache>> =
            (0..n).map(|_| core::cell::UnsafeCell::default()).collect();
        // (The caches are in place for good: the method sites point at them.)
        let methods = ops
            .iter()
            .filter(|op| cache_op(op))
            .zip(caches.iter())
            .filter_map(|(op, c)| match op {
                Op::GetMethod { key, .. } => Some((
                    core::cell::UnsafeCell::new(super::MethodSite::new(key, c.get().cast())),
                    core::cell::UnsafeCell::new(super::CallSite::new()),
                )),
                _ => None,
            })
            .collect();
        let call_methods = ops
            .iter()
            .filter(|op| cache_op(op))
            .zip(caches.iter())
            .filter_map(|(op, c)| match op {
                Op::CallMethod { key, .. } => Some(core::cell::UnsafeCell::new(
                    super::MethodSite::new(key, c.get().cast()),
                )),
                _ => None,
            })
            .collect();
        let with_methods = ops
            .iter()
            .filter(|op| cache_op(op))
            .zip(caches.iter())
            .filter_map(|(op, c)| match op {
                Op::CallWithMethod { key, .. } => Some(core::cell::UnsafeCell::new(
                    super::MethodSite::new(key, c.get().cast()),
                )),
                _ => None,
            })
            .collect();
        let call_skips = ops
            .iter()
            .filter(|op| matches!(op, Op::CallMethod { .. }))
            .map(|_| core::cell::UnsafeCell::new(0))
            .collect();
        let math_skips = ops
            .iter()
            .filter(|op| matches!(op, Op::CallMethod { .. }))
            .map(|_| core::cell::UnsafeCell::new(0))
            .collect();
        let calls = ops
            .iter()
            .filter(|op| call_op(op))
            .map(|_| core::cell::UnsafeCell::new(super::CallSite::new()))
            .collect();
        let n_lits = ops.iter().filter(|op| super::lit_site(op)).count();
        // (The reads and writes inlined accessors' guards fall back to.)
        let fallback: Vec<bool> = {
            let mut f = alloc::vec![false; ops.len()];
            for op in ops {
                if let Op::InlineGuard { call, .. } = op
                    && let Some(x) = f.get_mut(*call)
                {
                    *x = true;
                }
            }
            f
        };
        // (And every write, whose add cache its helper fills and its inline
        // add reads, `a64_obj`.)
        let adds = super::a64_obj::enabled();
        // (And every read, whose slow path fills its `NativeOwn` memo of a
        // built-in function receiver's own data property, which its inline
        // path then reads: `Object.prototype`.)
        let reads = native_own_reads_enabled();
        let mut accessor_at = alloc::vec![None; ops.len()];
        let accessors = ops
            .iter()
            .enumerate()
            .filter(|(_, op)| cache_op(op))
            .zip(caches.iter())
            .filter_map(|((pc, op), c)| match op {
                Op::GetProp { key, .. } if fallback[pc] || reads => Some((pc, key, c)),
                Op::SetProp { key, .. } | Op::SetPropStrict { key, .. } if fallback[pc] || adds => {
                    Some((pc, key, c))
                }
                _ => None,
            })
            .enumerate()
            .map(|(k, (pc, key, c))| {
                accessor_at[pc] = Some(k);
                (
                    core::cell::UnsafeCell::new(super::MethodSite::new(key, c.get().cast())),
                    core::cell::UnsafeCell::new(super::CallSite::new()),
                )
            })
            .collect();
        let mut poly_memo_at = alloc::vec![None; ops.len()];
        let mut poly_memos = Vec::new();
        for (pc, at) in poly_memo_at.iter_mut().enumerate() {
            if super::a64_inline::keeps_poly_memos(ops, pc) {
                *at = Some(poly_memos.len());
                poly_memos.push(core::cell::UnsafeCell::new(
                    super::a64_inline::POLY_MEMOS_EMPTY,
                ));
            }
        }
        Self {
            caches,
            lits: alloc::rc::Rc::new(crate::realm::LitCells::new(n_lits)),
            calls,
            call_methods,
            with_methods,
            call_skips,
            math_skips,
            closures: alloc::vec![false; ops.len()],
            forin: super::a64_forin::Plan::default(),
            num: super::a64_numtier::Plan::default(),
            accessors,
            accessor_at,
            spreads: ops
                .iter()
                .filter(|op| matches!(op, Op::CallSpreadPlain { .. }))
                .map(|_| core::cell::UnsafeCell::new(super::CallSite::new()))
                .collect(),
            supers: ops
                .iter()
                .filter(|op| matches!(op, Op::SuperCallArgs { .. }))
                .map(|_| core::cell::UnsafeCell::new(super::CallSite::new()))
                .collect(),
            idents: ops
                .iter()
                .filter(|op| matches!(op, Op::SuperCtor { .. } | Op::InitFields { .. }))
                .map(|_| core::cell::UnsafeCell::new(super::CallSite::new()))
                .collect(),
            globals: (0..g)
                .map(|_| core::cell::UnsafeCell::new([0; 2]))
                .collect(),
            methods,
            tier: super::a64_tierup::TierUp::for_ops(ops),
            baked: alloc::vec![None; ops.len()],
            bake_memo: alloc::vec![None; ops.len()],
            baked_add: alloc::vec![None; ops.len()],
            add_memo: alloc::vec![None; ops.len()],
            poly_memo_at,
            poly_memos,
        }
    }

    /// Starts the property sites of `ops` from the interpreter's memos of
    /// them (`warm`, by pc: the inline caches seeded, as x86-64's are) and
    /// compiles in the layout a read or an in-place write settled on
    /// ([`Baked`], as x86-64's `poly::choose` picks its primary layout: a
    /// stable monomorphic memo, or the most used of a polymorphic one's).
    pub(crate) fn bake(&mut self, ops: &[Op], warm: &[Option<crate::ic::WarmEntry>]) {
        let on = bake_enabled();
        let mut k = 0;
        for (pc, op) in ops.iter().enumerate() {
            if !cache_op(op) {
                continue;
            }
            k += 1;
            let (key, write) = match op {
                Op::GetProp { key, .. } | Op::GetMethod { key, .. } => (key, false),
                Op::SetProp { key, .. } | Op::SetPropStrict { key, .. } => (key, true),
                _ => continue,
            };
            let (Some(Some(w)), Some(cache)) = (warm.get(pc), self.caches.get_mut(k - 1)) else {
                continue;
            };
            // (A layout's keys and slots never change: the memo is checked
            // against the shape itself.)
            if w.shape.lookup(key) != Some(w.slot) {
                continue;
            }
            cache.get_mut().seed(w);
            if !on {
                continue;
            }
            let legacy = w.is_stable() && !(write && (w.by_add || w.shape.is_wrapper()));
            // (A write site that settled on an add, as x86-64's: each add
            // also counts a miss there, so its hits alone say it settled.
            // `w.shape` is the add's result.)
            if write
                && w.by_add
                && w.hits >= 4
                && let Some(b) = super::props::BakedAdd::of(&w.shape, w.slot)
                && let (Some(x), Some(m)) = (self.baked_add.get_mut(pc), self.add_memo.get_mut(pc))
            {
                *x = Some(b);
                *m = Some((alloc::rc::Rc::clone(&w.shape), w.slot));
                continue;
            }
            let (primary, _) = super::poly::choose(w, key, write, legacy);
            if let Some((shape, slot)) = primary
                && shape.lookup(key) == Some(slot)
                && !shape.is_wrapper()
                && !shape.has_brand(crate::shape::brand_bit(crate::shape::BRAND_KEYS[1]))
                && let (Some(b), Some(m)) = (self.baked.get_mut(pc), self.bake_memo.get_mut(pc))
            {
                *b = Some(Baked {
                    shape: super::props::shape_word(&shape),
                    slot,
                });
                *m = Some((shape, slot));
            }
        }
    }

    /// What property op `pc`'s site learned (its cache `c`), as a warm memo
    /// for a recompile or a caller inlining the body (x86-64's
    /// `tierup::site_memo`): the cache's memo when it settled, else a
    /// compiled-in layout as settled (its compare, not the cache, counts
    /// its hits), else what the cache holds.
    fn memo_of(
        &self,
        pc: usize,
        c: &core::cell::UnsafeCell<crate::ic::PropertyCache>,
    ) -> Option<crate::ic::WarmEntry> {
        use crate::ic::{Seen, WarmEntry};
        // SAFETY: a read of the site's cache while the body is suspended in
        // a call or not running (single-threaded: nothing writes it now).
        #[allow(unsafe_code)]
        let w = unsafe { (*c.get()).warm_entry() };
        let compiled = self
            .bake_memo
            .get(pc)
            .cloned()
            .flatten()
            .map(|m| (m, false))
            .or_else(|| self.add_memo.get(pc).cloned().flatten().map(|m| (m, true)));
        match (w, compiled) {
            (Some(w), _) if w.is_stable() => Some(w),
            (w, Some(((shape, slot), by_add))) => {
                let mut others: Vec<Seen> = Vec::new();
                if let Some(w) = &w
                    && !alloc::rc::Rc::ptr_eq(&w.shape, &shape)
                {
                    others.push(Seen {
                        shape: alloc::rc::Rc::clone(&w.shape),
                        slot: w.slot,
                        hits: w.tally,
                        by_add: w.by_add,
                    });
                    others.extend(w.others.iter().cloned());
                }
                Some(WarmEntry {
                    shape,
                    slot,
                    hits: BAKED_HITS,
                    misses: 0,
                    by_add,
                    tally: BAKED_HITS,
                    others,
                    evictions: w.map_or(0, |w| w.evictions),
                })
            }
            (w, None) => w,
        }
    }
}

/// The hits a compiled-in layout reports as its memo's ([`Sites::memo_of`]).
const BAKED_HITS: u32 = 1 << 16;

impl super::JitProto {
    /// `JitProto::runtime_warm` of an aarch64 baseline body (whose sites are
    /// [`Sites`]): its own property sites' memos ([`Sites::memo_of`]), by
    /// the function's own pc (an inlined body's sites left out). The
    /// interpreter's caches went out with the activation that compiled the
    /// body, so this is what a caller inlining it, or its recompilation,
    /// starts from.
    #[must_use]
    pub(crate) fn a64_runtime_warm(&self) -> Vec<Option<crate::ic::WarmEntry>> {
        let (Some(a), Some(ops)) = (self.a64.as_ref(), self.bytecode.as_deref()) else {
            return Vec::new();
        };
        let mut out: Vec<Option<crate::ic::WarmEntry>> = Vec::new();
        let mut k = 0;
        for (pc, op) in ops.iter().enumerate() {
            if !cache_op(op) {
                continue;
            }
            k += 1;
            let own = self.orig_pc(pc);
            let Some(c) = a.caches.get(k - 1).filter(|_| own != usize::MAX) else {
                continue;
            };
            if !matches!(
                op,
                Op::GetProp { .. }
                    | Op::GetMethod { .. }
                    | Op::SetProp { .. }
                    | Op::SetPropStrict { .. }
            ) {
                continue;
            }
            if out.len() <= own {
                out.resize(own + 1, None);
            }
            out[own] = a.memo_of(pc, c);
        }
        out
    }
}

impl Sites {
    /// The pc in `ops` (the body's bytecode) of the property op whose inline
    /// cache is at address `cache`, if it is one of these (a stack trace
    /// maps a property helper's throw to its op).
    pub(crate) fn cache_site_pc(&self, ops: &[Op], cache: usize) -> Option<usize> {
        let start = self.caches.as_ptr() as usize;
        let size = core::mem::size_of::<core::cell::UnsafeCell<crate::ic::PropertyCache>>();
        let off = cache.checked_sub(start)?;
        let i = off / size;
        if i >= self.caches.len() || !off.is_multiple_of(size) {
            return None;
        }
        ops.iter()
            .enumerate()
            .filter(|(_, op)| cache_op(op))
            .nth(i)
            .map(|(pc, _)| pc)
    }

    /// The pcs in `ops` (the body's bytecode) of the call sites — calls,
    /// constructions, a method load's getter call — whose native call
    /// sequence has entered function `func` (a stack trace places a caller
    /// that entered it with no record of its own there).
    pub(crate) fn call_ways(&self, ops: &[Op]) -> Vec<(usize, Vec<super::call_seq::CallTarget>)> {
        let ways = |c: &core::cell::UnsafeCell<super::CallSite>| {
            // SAFETY: a read of the site's cached callees while the body is
            // suspended in a call (single-threaded: nothing writes it now).
            #[allow(unsafe_code)]
            let c = unsafe { &*c.get() };
            // (A cross-realm way names its callee's entry through its
            // record: its `code` is the trampoline.)
            c.targets
                .iter()
                .filter(|t| t.key != super::CallSite::EMPTY)
                .map(|t| match c.xway_of(t) {
                    Some(r) => super::CallTarget::plain(t.key, r.entry, t.frame_bytes),
                    None => *t,
                })
                .collect::<Vec<_>>()
        };
        let calls = ops.iter().enumerate().filter(|(_, op)| call_op(op));
        let getters = ops
            .iter()
            .enumerate()
            .filter(|(_, op)| matches!(op, Op::GetMethod { .. }));
        calls
            .zip(self.calls.iter())
            .map(|((pc, _), c)| (pc, ways(c)))
            .chain(
                getters
                    .zip(self.methods.iter())
                    .map(|((pc, _), (_, c))| (pc, ways(c))),
            )
            .filter(|(_, ts)| !ts.is_empty())
            .collect()
    }
}

/// Whether a property read whose receiver is no ordinary object reads its
/// site's `NativeOwn` memo (a built-in function's own data property:
/// `Object.prototype`, `Number.MAX_SAFE_INTEGER`), as on x86-64, with no
/// call (`KATAAN_JIT_A64NATIVE=0` turns it off; read once per process).
pub(super) fn native_own_reads_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64NATIVE").is_none_or(|v| v != "0"))
}

/// Whether `op` has a native call sequence over a [`Sites::calls`] site.
pub(super) fn call_op(op: &Op) -> bool {
    matches!(
        op,
        Op::CallValue { .. }
            | Op::CallKey { .. }
            | Op::CallWithMethod { .. }
            | Op::Construct { .. }
            | Op::CallMethod { .. }
            | Op::TailCallValue { .. }
    )
}

/// Whether `op` reads or writes a global binding through a [`Sites`] pair.
pub(super) fn global_op(op: &Op) -> bool {
    matches!(op, Op::LoadGlobal { .. } | Op::StoreGlobal { .. })
}

/// Whether `op` gets an inline cache of its own ([`Sites`]).
pub(super) fn cache_op(op: &Op) -> bool {
    matches!(
        op,
        Op::GetProp { .. }
            | Op::GetMethod { .. }
            | Op::SetProp { .. }
            | Op::SetPropStrict { .. }
            | Op::InitProp { .. }
            | Op::CallMethod { .. }
            | Op::CallWithMethod { .. }
    )
}

/// How many calls a `CallMethod` site whose lookup found no VM closure
/// makes through the interpreter before it tries the lookup again
/// ([`Sites::call_skips`]).
const CALL_SKIP: u8 = 64;

/// `crate::object::INLINE_SLOTS`, and where the far spill begins.
const INLINE: i64 = crate::object::INLINE_SLOTS as i64;
const FAR_FROM: i64 = (crate::object::INLINE_SLOTS + crate::object::SPILL_NEAR) as i64;

/// `ctx`.
pub(super) const CTX: u8 = 19;
/// The register file.
pub(super) const REGS: u8 = 20;
/// The back-edge poll countdown.
pub(super) const COUNT: u8 = 21;
/// `QNAN` (a word is a Number iff `bits & QNAN != QNAN`).
pub(super) const QNAN_R: u8 = 22;

/// The NanBox `QNAN` mask (`nanbox::QNAN`).
const QNAN: u64 = 0x7ffc_0000_0000_0000;
/// The canonical Number NaN (`nanbox::CANONICAL_NAN`): AArch64's default
/// NaN is the positive one, so every FP result that is a NaN is stored as
/// this instead.
const CANONICAL_NAN: u64 = 0xfff8_0000_0000_0000;

/// Why `ops` cannot run in the baseline body, or `None` when they can.
#[must_use]
pub(crate) fn refusal(ops: &[Op], is_async: bool, is_generator: bool) -> Option<&'static str> {
    refusal_with(ops, (is_async, is_generator), false)
}

/// [`refusal`], taking inlined activations when `inline` (a spliced body,
/// `a64_inline`).
fn refusal_with(
    ops: &[Op],
    (is_async, is_generator): (bool, bool),
    inline: bool,
) -> Option<&'static str> {
    for op in ops {
        let why = match op {
            // The suspensions the body leaves at (`suspends`).
            op if suspends(op, is_async, is_generator) => continue,
            Op::Yield { .. }
            | Op::Await { .. }
            | Op::GeneratorStart { .. }
            | Op::YieldDelegate { .. }
            | Op::YieldResume { .. } => "suspension",
            // (A proper tail call with an explicit `this`, as on x86-64.
            // Every other kind compiles: see `Op::TailCallValue`'s arm.)
            Op::TailCallThis { .. } => "tail call",
            Op::InlineGuard { .. } | Op::InlineLeave if inline => continue,
            Op::InlineGuard { .. } | Op::InlineLeave => "inlined activation",
            // (Every other environment op is handed back: see
            // `jit::generic_refuses`.)
            Op::DirectEval { .. } => "direct eval",
            Op::Env { kind, .. } if *kind == crate::nbvm::EK_EVAL => "direct eval",
            Op::Jump { target }
            | Op::JumpIfFalse { target, .. }
            | Op::PushHandler { target, .. }
                if *target > ops.len() =>
            {
                "branch out of range"
            }
            _ => continue,
        };
        return Some(why);
    }
    None
}

/// Whether `op` is a suspension the body of a function of this kind leaves
/// at, through `jit_helper_suspend` (as the x86-64 body does): a sync
/// generator's start, `yield` and `yield*` steps; an async function's
/// `await`; an async generator's start, `yield` and `await`.
fn suspends(op: &Op, is_async: bool, is_generator: bool) -> bool {
    match op {
        Op::GeneratorStart { .. } | Op::YieldResume { .. } => is_generator,
        Op::YieldDelegate { .. } => is_generator && !is_async,
        Op::Await { .. } => is_async,
        _ => false,
    }
}

/// Where a generator's or an async function's body is re-entered on
/// resumption: after each start, `yield` and `await`, and at each sync
/// `yield*` step (which runs again).
#[must_use]
pub(crate) fn resume_pcs(ops: &[Op], is_async: bool, is_generator: bool) -> Vec<usize> {
    ops.iter()
        .enumerate()
        .filter_map(|(pc, op)| match op {
            Op::YieldDelegate { .. } if suspends(op, is_async, is_generator) => Some(pc),
            op if suspends(op, is_async, is_generator) => Some(pc + 1),
            _ => None,
        })
        .filter(|&pc| pc < ops.len())
        .collect()
}

/// Whether the baseline body compiles `ops` (see [`refusal`]).
#[must_use]
pub(crate) fn eligible(ops: &[Op], is_async: bool, is_generator: bool) -> bool {
    refusal(ops, is_async, is_generator).is_none()
}

/// The body's entry points besides pc 0: every loop header (the target of
/// a backward branch), sorted — where on-stack replacement enters.
#[must_use]
pub(crate) fn osr_entries(ops: &[Op]) -> Vec<usize> {
    let mut v: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(pc, op)| match op {
            Op::Jump { target } | Op::JumpIfFalse { target, .. } if *target <= pc => Some(*target),
            _ => None,
        })
        .filter(|&t| t != 0)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The byte offset of register `r` in the register file.
pub(super) fn slot(r: u16) -> i64 {
    i64::from(r) * 8
}

/// Compiles `ops` (an [`eligible`] body over `n_regs` registers of a
/// function that is async / a generator as `kind` says; `ops` must stay at
/// this address while the code lives: the code points into it) to the
/// frame ABI. `entries` are its entry pcs besides 0 ([`osr_entries`] and
/// [`resume_pcs`]). `None` when an operand does not encode.
#[must_use]
/// The register-window layout a body's native-call entry builds (see
/// [`compile`]): its parameter and capture counts, the register it reads
/// `new.target` into, if any, and the objects it makes from the call's
/// arguments, as `call_with_inner` binds them (the x86-64 entry's
/// `call_seq::MadeArgs`): a rest parameter's array (`rest`: the count of
/// fixed parameters before it, which is also its register) and the
/// `arguments` object (`arguments`: its register and whether it is mapped).
#[derive(Clone, Copy)]
pub(crate) struct NativeShape {
    pub n_params: usize,
    pub n_caps: usize,
    pub new_target: Option<usize>,
    pub rest: Option<usize>,
    pub arguments: Option<(usize, bool)>,
}

/// With `native`, the code also gets a **native-call entry** (its offset
/// is returned): `extern "C" fn(ctx, window, argc, argv, caps, this) -> u64`,
/// which `jit_tier::enter_native` calls on a window it reserved on the
/// register stack below the call's header and arguments. It lays the window
/// out as `call_with_inner` does — arguments `0..n_params` (missing ones
/// `undefined`), captures after them, `this` after those, `new.target`
/// (the header word just below `argv`) in its register, every other
/// register `undefined` — then makes the rest parameter's array and the
/// `arguments` object the shape names (from every argument passed and, for
/// the latter, the callee the header names), and runs the body from pc 0.
#[cfg(test)]
pub(crate) fn compile(
    ops: &[Op],
    n_regs: usize,
    kind: (bool, bool),
    entries: &[usize],
    (h, l, sites): (&Helpers, &Layout, &Sites),
    native: Option<NativeShape>,
) -> Option<(Vec<u8>, Option<usize>)> {
    compile_with(ops, n_regs, kind, entries, (h, l, sites), native, None)
}

/// [`compile`] of a spliced body, its inlined calls as `inl` plans them
/// (`a64_inline`; `None`: no inlined call).
pub(crate) fn compile_with(
    ops: &[Op],
    n_regs: usize,
    (is_async, is_generator): (bool, bool),
    entries: &[usize],
    (h, l, sites): (&Helpers, &Layout, &Sites),
    native: Option<NativeShape>,
    inl: Option<&super::a64_inline::Plan>,
) -> Option<(Vec<u8>, Option<usize>)> {
    if n_regs > 0xffff
        || refusal_with(ops, (is_async, is_generator), inl.is_some()).is_some()
        || inl.is_some_and(|p| p.region.len() != ops.len())
    {
        return None;
    }
    // (The function's own pc of a body pc, where one crosses into the
    // interpreter: a handler's catch pc, a suspension's.)
    let own_pc = |pc: usize| inl.map_or(pc, |p| p.own(pc));
    let n = ops.len();
    let mut a = A64Assembler::new();
    // One label per op, plus the end (falling off it).
    let labels: Vec<Label> = (0..=n).map(|_| a.new_label()).collect();
    let epilogue = a.new_label();
    // Where a throw goes (the sentinel in x0): the unwinding stub when the
    // body has `try` regions, else straight out.
    let mut catches: Vec<usize> = ops
        .iter()
        .filter_map(|op| match op {
            Op::PushHandler { target, .. } => Some(*target),
            _ => None,
        })
        .collect();
    catches.sort_unstable();
    catches.dedup();
    let thrown = if catches.is_empty() {
        epilogue
    } else {
        a.new_label()
    };
    // (A body with inlined calls first ends the activation a throw left,
    // `a64_inline`, then goes on there.)
    let (thrown, thrown_on) = match inl {
        Some(_) => (a.new_label(), thrown),
        None => (thrown, thrown),
    };

    // The `Map` lookup memo (`a64_coll`, as the x86-64 tier's
    // `coll::CollMemo`): for a body with a site that uses it, three frame
    // words above the saved registers, the receiver's emptied by the
    // prologue (so at every entry) and after every call.
    let memo_plan = if l.coll.is_some() && super::coll::memo_enabled() {
        super::coll::memo_plan(ops)
    } else {
        Vec::new()
    };
    let has_memo = !memo_plan.is_empty();
    // Then each compiled `for-in` loop's memo (`a64_forin::Memo`), its
    // object word emptied likewise.
    let fi_base: i32 = if has_memo { 80 } else { 48 };
    let n_forin = sites.forin.sites.len();
    let fi_memo = |site: usize| super::a64_forin::Memo::at(i64::from(fi_base), site);
    // Then the receiver cache's ways (`a64_recv`), each key emptied
    // likewise.
    let rc_base = fi_base + super::a64_forin::Memo::BYTES as i32 * n_forin as i32;
    let mut rc = if super::a64_recv::enabled() {
        super::a64_recv::plan(ops, entries, i64::from(rc_base))
    } else {
        super::a64_recv::Plan::default()
    };
    // (The ways whose sites all compile in one layout, emptied after every
    // inline add: `a64_recv::Plan::prove_shapes`.)
    let shape_ways = rc.prove_shapes(ops, &|pc| {
        sites.baked.get(pc).copied().flatten().map(|b| b.shape)
    });
    for &k in &shape_ways {
        a.clear_after_adds(Some(k));
    }
    let rc = rc;
    let rc_keys: Vec<i64> = (0..rc.ways)
        .map(|w| i64::from(rc_base) + 16 * w as i64)
        .collect();
    let frame: i32 = rc_base + 16 * rc.ways as i32;
    // Then the inlined calls' words (`a64_inline::Slots`), and their guards'
    // proofs (`a64_inline::Proof`) while the frame stays in the prologue's
    // reach, each key emptied as the receiver cache's.
    let inl_slots = inl.map(|p| super::a64_inline::Slots::at(i64::from(frame), p.levels));
    let frame = frame + inl_slots.map_or(0, |s| s.bytes());
    // (A polymorphic site's shared identification, `a64_inline::Share`.)
    let poly_slots = inl
        .filter(|p| p.shares())
        .map(|_| super::a64_inline::PolySlots::at(i64::from(frame)));
    let frame = frame + poly_slots.map_or(0, |_| super::a64_inline::PolySlots::BYTES);
    let (inl_proofs, proof_bytes) = inl.map_or((Vec::new(), 0), |p| {
        p.proofs(i64::from(frame), i64::from(496 - frame))
    });
    let frame = frame + ((proof_bytes as i32 + 15) & !15);
    // (And the inlined `new`s' fresh words, `a64_obj::emit_note_fresh`.)
    let (inl_fresh, fresh_bytes) = inl.map_or((Vec::new(), 0), |p| {
        p.fresh(i64::from(frame), i64::from(496 - frame))
    });
    let frame = frame + fresh_bytes as i32;
    // (And each empty object literal's, `Op::NewObject`, allocated inline
    // too: per pc, its words, while the frame stays in the prologue's
    // reach.)
    let mut lit_fresh: Vec<Option<i64>> = alloc::vec![None; n];
    let mut frame = frame;
    if super::a64_obj::enabled() {
        for (pc, op) in ops.iter().enumerate() {
            if matches!(op, Op::NewObject { .. })
                && frame + 16 <= 496
                && lit_fresh.iter().flatten().count() < super::a64_inline::MAX_FRESH
            {
                lit_fresh[pc] = Some(i64::from(frame));
                frame += 16;
            }
        }
    }
    // (And a computed key's call's word, `Op::CallKey`: the method its
    // element read found, which the call then makes, while the frame
    // stays in the prologue's reach.)
    let key_scratch = (ops.iter().any(|op| matches!(op, Op::CallKey { .. })) && frame + 16 <= 496)
        .then(|| {
            frame += 16;
            i64::from(frame - 16)
        });
    // (And the activation limits proof's word, for a body that makes native
    // calls or has inlined guards: `a64_inline::emit_limits`.)
    let act_limits = (super::a64_inline::act_limits_enabled()
        && frame + 16 <= 496
        && ops.iter().any(|op| {
            matches!(
                op,
                Op::CallValue { .. }
                    | Op::CallMethod { .. }
                    | Op::CallWithMethod { .. }
                    | Op::CallKey { .. }
                    | Op::Construct { .. }
                    | Op::TailCallValue { .. }
                    | Op::InlineGuard { .. }
            )
        }))
    .then(|| {
        frame += 16;
        i64::from(frame - 16)
    });
    let frame = frame;
    let levels = inl_slots.map_or(0, |s| i64::from(s.levels));
    a.set_act_limits(act_limits.map(|w| (w, 2 * levels)));
    for k in inl_proofs
        .iter()
        .flatten()
        .flat_map(|p| core::iter::once(p.key).chain(p.shape))
    {
        a.clear_after_calls(Some(k));
    }
    for &k in inl_fresh.iter().chain(&lit_fresh).flatten() {
        a.clear_after_calls(Some(k));
    }
    for &k in &rc_keys {
        a.clear_after_calls(Some(k));
    }
    if let Some(s) = inl_slots
        .as_ref()
        .filter(|_| super::a64_inline::limits_proofs_enabled())
    {
        a.clear_after_calls(Some(s.limits()));
    }
    if has_memo {
        a.clear_after_calls(Some(super::a64_coll::MEMO_RECV));
    }
    for s in 0..n_forin {
        a.clear_after_calls(Some(fi_memo(s).obj));
    }
    // Prologue: the frame record and the four callee-saved registers.
    let prologue = |a: &mut A64Assembler| {
        a.set_base_reg(None);
        a.stp_pre(FP, LR, SP, -frame);
        a.mov_sp(FP, SP);
        a.stp(CTX, REGS, SP, 16);
        a.stp(COUNT, QNAN_R, SP, 32);
        if has_memo {
            a.str(super::a64::ZR, FP, super::a64_coll::MEMO_RECV);
        }
        for s in 0..n_forin {
            a.str(super::a64::ZR, FP, fi_memo(s).obj);
        }
        for &k in &rc_keys {
            a.str(super::a64::ZR, FP, k);
        }
        if let Some(s) = &inl_slots {
            super::a64_inline::emit_prologue(a, s);
        }
        for k in inl_proofs
            .iter()
            .flatten()
            .flat_map(|p| core::iter::once(p.key).chain(p.shape))
        {
            a.str(super::a64::ZR, FP, k);
        }
        for &k in inl_fresh.iter().chain(&lit_fresh).flatten() {
            a.str(super::a64::ZR, FP, k);
        }
        if let Some(w) = act_limits {
            a.str(super::a64::ZR, FP, w);
        }
        a.mov(CTX, 0);
        a.mov(REGS, 1);
        a.mov_imm(COUNT, 1); // poll at the first back-edge
        a.mov_imm(QNAN_R, QNAN);
        // (`undefined`, the booleans and the sentinels from `QNAN_R`, each
        // one `add`: the body's code after this keeps it.)
        if qnan_consts_enabled() {
            a.set_base_reg(Some((QNAN_R, QNAN)));
        }
    };
    prologue(&mut a);
    // Entry dispatch: pc 0 or a loop header; anything else is refused with
    // the throw sentinel, the register file untouched.
    a.cbz(2, labels[0]);
    for &e in entries {
        if e == 0 || e >= n {
            continue;
        }
        a.mov_imm(9, e as u64);
        a.cmp(2, 9);
        a.b_cond(Cond::Eq, labels[e]);
    }
    a.mov_imm(0, NanBox::jit_throw_bits());
    a.b(epilogue);

    let throw_bits = NanBox::jit_throw_bits();
    let exit_bits = NanBox::jit_exit_bits();
    let (false_bits, true_bits) = (
        NanBox::boolean(false).to_bits(),
        NanBox::boolean(true).to_bits(),
    );
    let ops_ptr = ops.as_ptr() as u64;

    // Runs op `pc` through the interpreter; a throw leaves with the sentinel
    // (already in x0).
    let exec_op = |a: &mut A64Assembler, pc: usize| {
        a.mov(0, CTX);
        a.mov(1, REGS);
        a.mov_imm(2, n_regs as u64);
        a.mov_wide(3, core::ptr::from_ref(&ops[pc]) as u64);
        a.call_abs(h.exec_op);
        a.cbnz(0, thrown);
    };
    // The back-edge poll before a backward branch to `header`: every
    // `countdown` iterations, the helper (interrupts, agents, the GC
    // safepoint), which may also ask the body to leave at `header`.
    let poll = |a: &mut A64Assembler, header: usize| {
        let skip = a.new_label();
        a.sub_imm(COUNT, COUNT, 1);
        a.cbnz(COUNT, skip);
        a.mov(0, CTX);
        a.mov(1, REGS);
        a.mov_imm(2, n_regs as u64);
        a.mov_imm(3, ops_ptr);
        a.mov_imm(4, n as u64);
        a.mov_imm(5, header as u64);
        a.call_abs(h.backedge);
        a.mov_imm(9, throw_bits);
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, thrown);
        a.mov_imm(9, exit_bits);
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, epilogue);
        a.mov(COUNT, 0);
        a.bind(skip);
    };
    // Branches to `slow` unless x9 and x10 both hold Numbers.
    let both_numbers = |a: &mut A64Assembler, slow: Label| {
        a.and(11, 9, QNAN_R);
        a.cmp(11, QNAN_R);
        a.b_cond(Cond::Eq, slow);
        a.and(11, 10, QNAN_R);
        a.cmp(11, QNAN_R);
        a.b_cond(Cond::Eq, slow);
        a.fmov_from_x(0, 9);
        a.fmov_from_x(1, 10);
    };

    // Each property op's cache, in op order (`Sites::for_ops`).
    let mut next_cache = 0usize;
    let mut next_global = 0usize;
    let mut next_method = 0usize;
    let mut next_call = 0usize;
    let mut next_cmethod = 0usize;
    let mut next_wmethod = 0usize;
    let mut next_spread = 0usize;
    let mut next_super = 0usize;
    let mut next_ident = 0usize;
    // Each literal site's word in `sites.lits`, by pc.
    let lit_word: Vec<Option<usize>> = {
        let mut k = 0;
        ops.iter()
            .map(|op| {
                super::lit_site(op).then(|| {
                    k += 1;
                    k - 1
                })
            })
            .collect()
    };
    // The direct string calls that hand a lending literal back
    // (`a64_str::lent`).
    let str_lent = if l.str.is_some() {
        super::a64_str::lent(ops, entries)
    } else {
        Vec::new()
    };
    let hole_bits = NanBox::hole().to_bits();
    // `Realm::array_push_plain`'s append of the registers `vals` in turn
    // (`arr_push`, `a.push(x)` / `a.push(x, y, …)`), with `x14` the arena
    // slot of a plain array the caller proved (no side-table state, its
    // `[[Prototype]]` record the running realm's tag for arrays, no array
    // prototype with an index accessor) and `x11` the realm: done here only
    // when all of them fit (every value's write barrier has nothing to do,
    // the new length stays within `max_array_len`, and the inline elements
    // or the `Vec`'s spare capacity hold them all), the new length stored
    // to `dst`; else to `call` with nothing done. Clobbers `x0`, `x2`,
    // `x3`, `x8`, `x10`, `x12`, `x13`.
    let push_n = |a: &mut A64Assembler, vals: &[u16], dst: u16, call: Label| {
        let k = vals.len() as i64;
        let old = crate::gc::OLD_AGE;
        // The write barrier, per value: nothing to do (a non-handle value;
        // or no incremental marking, and a young container, one its next
        // minor collection rescans whole, or an old value).
        for &v in vals {
            let no_barrier = a.new_label();
            a.ldr(8, REGS, slot(v));
            a.mov_imm(0, NanBox::handle(0).to_bits());
            a.cmp(8, 0);
            a.b_cond(Cond::Lo, no_barrier);
            a.ldrb(2, 11, i64::from(l.marking));
            a.cbnz(2, call);
            a.ldrb(2, 14, i64::from(l.off_slot_age));
            a.cmp_imm(2, i64::from(old));
            a.b_cond(Cond::Lo, no_barrier);
            a.ldrb(2, 14, i64::from(l.off_slot_dirty));
            a.mov_imm(3, u64::from(crate::heap::JIT_DIRTY_WHOLE));
            a.tst(2, 3);
            a.b_cond(Cond::Ne, no_barrier);
            a.ldr(2, 11, i64::from(l.heap_ptr));
            a.ldr(3, 11, i64::from(l.heap_len));
            a.mov_w(0, 8);
            a.cmp(0, 3);
            a.b_cond(Cond::Hs, call);
            emit_slot_addr(a, l, (0, 0, 2, 3));
            a.ldrb(2, 0, i64::from(l.off_slot_age));
            a.cmp_imm(2, i64::from(old));
            a.b_cond(Cond::Lo, call);
            a.bind(no_barrier);
        }
        // x12 = the length, x3 = the new one (within `max_array_len`); the
        // values stored from x10 = the elements' address on (one value:
        // still in x8 from its barrier check).
        let store = |a: &mut A64Assembler| {
            if let [_] = vals {
                a.str_idx(8, 10, 12);
            } else {
                a.add_shifted(10, 10, 12, Shift::Lsl, 3);
                for (i, &v) in vals.iter().enumerate() {
                    a.ldr(8, REGS, slot(v));
                    a.str(8, 10, 8 * i as i64);
                }
            }
        };
        let heap = a.new_label();
        let stored = a.new_label();
        a.ldr(13, 11, i64::from(l.max_array_len));
        a.ldrb(12, 14, i64::from(l.off_arr_inline_len));
        a.cmp_imm(12, i64::from(crate::cell::ARRAY_ON_HEAP));
        a.b_cond(Cond::Eq, heap);
        a.add_imm(3, 12, k);
        a.cmp(3, 13);
        a.b_cond(Cond::Hi, call);
        a.cmp_imm(3, crate::cell::ARRAY_INLINE_CAP as i64);
        a.b_cond(Cond::Hi, call);
        a.add_imm(10, 14, i64::from(l.off_arr_inline));
        store(a);
        a.strb(3, 14, i64::from(l.off_arr_inline_len));
        a.b(stored);
        a.bind(heap);
        a.ldr(12, 14, i64::from(l.off_arr_len));
        a.add_imm(3, 12, k);
        a.cmp(3, 13);
        a.b_cond(Cond::Hi, call);
        a.ldr(10, 14, i64::from(l.off_arr_cap));
        a.cmp(3, 10);
        a.b_cond(Cond::Hi, call);
        a.ldr(10, 14, i64::from(l.off_arr_ptr));
        store(a);
        a.str(3, 14, i64::from(l.off_arr_len));
        a.bind(stored);
        a.scvtf(0, 3);
        a.str_d(0, REGS, slot(dst));
    };
    // `x14` = the arena slot of the heap handle in `x9`, else to `miss`.
    // Clobbers `x10..x13`, `x15`.
    let walk = |a: &mut A64Assembler, miss: Label| {
        a.mov_imm(10, NanBox::handle(0).to_bits());
        a.cmp(9, 10);
        a.b_cond(Cond::Lo, miss);
        a.ldr(11, CTX, i64::from(l.realm));
        a.ldr(12, 11, i64::from(l.heap_ptr));
        a.ldr(13, 11, i64::from(l.heap_len));
        a.mov_w(14, 9);
        a.cmp(14, 13);
        a.b_cond(Cond::Hs, miss);
        emit_slot_addr(a, l, (14, 14, 12, 15));
    };
    // With `x14` the arena slot of the receiver `x9` holds: its method
    // through the method site `ms`'s chain cache (a way of its layout; for
    // an inherited method the chain as validated at the prototype epoch
    // the way was stamped with) in `x9`, then to `hit`. An ordinary shaped
    // object, not host-exotic, is required (any other receiver to
    // `other`: neither the ways nor the lookup helper serve it), with no
    // accessors of its own (what the ways record; else to `lookup`, as a
    // miss of every way). Clobbers `x3..x5`, `x10..x15`.
    let chain_ways =
        |a: &mut A64Assembler, ms: u64, (hit, other, lookup): (Label, Label, Label)| {
            use super::props::entry_off as E;
            emit_object_family(a, l, true, other);
            let no_acc = a.new_label();
            a.ldr(10, 14, i64::from(l.off_extra));
            a.cbz(10, no_acc);
            a.ldr(10, 10, i64::from(l.extra_rare));
            a.cbz(10, no_acc);
            a.ldr(10, 10, i64::from(l.rare_acc_len));
            a.cbnz(10, lookup);
            a.bind(no_acc);
            // x3 = the way, x4 = ways left, x5 = the receiver's shape.
            let way = a.new_label();
            let next = a.new_label();
            let own = a.new_label();
            a.mov_imm(3, ms + E::ENTRIES as u64);
            a.mov_imm(4, super::props::METHOD_WAYS as u64);
            a.ldr(5, 14, i64::from(l.off_shape));
            a.bind(way);
            a.ldr(10, 3, i64::from(E::SHAPE));
            a.cmp(10, 5);
            a.b_cond(Cond::Ne, next);
            a.ldr_w(10, 3, i64::from(E::ACC));
            a.cbnz(10, next);
            a.ldr_w(10, 3, i64::from(E::DEPTH));
            a.cbz(10, own);
            // Inherited: the stamp still the prototype epoch, the
            // receiver's `[[Prototype]]` the recorded one, the holder's
            // value at its recorded address.
            a.mov_wide(11, crate::object::proto_epoch_addr() as u64);
            a.ldr(11, 11, 0);
            a.ldr(12, 3, i64::from(E::STAMP));
            a.cmp(11, 12);
            a.b_cond(Cond::Ne, next);
            a.ldr(11, 14, i64::from(l.off_proto));
            a.ldr(12, 3, i64::from(E::PROTO));
            a.cmp(11, 12);
            a.b_cond(Cond::Ne, next);
            a.ldr(15, 3, i64::from(E::VALUE));
            a.cbz(15, next);
            a.ldr(9, 15, 0);
            a.b(hit);
            // The receiver's own: its `slot`-th value.
            a.bind(own);
            {
                let spill = a.new_label();
                let far = a.new_label();
                let have = a.new_label();
                a.ldr_w(12, 3, i64::from(E::SLOT));
                a.ldrh(13, 14, i64::from(l.off_slots_len));
                a.cmp(12, 13);
                a.b_cond(Cond::Hs, next);
                a.cmp_imm(12, INLINE);
                a.b_cond(Cond::Hs, spill);
                a.add_shifted(15, 14, 12, Shift::Lsl, 3);
                a.add_imm(15, 15, i64::from(l.off_inline));
                a.b(have);
                a.bind(spill);
                a.ldr(15, 14, i64::from(l.off_extra));
                a.cmp_imm(12, FAR_FROM);
                a.b_cond(Cond::Hs, far);
                a.add_shifted(15, 15, 12, Shift::Lsl, 3);
                a.add_imm(15, 15, i64::from(l.extra_near) - 8 * INLINE);
                a.b(have);
                a.bind(far);
                a.ldr(15, 15, i64::from(l.extra_rare));
                a.ldr(15, 15, i64::from(l.rare_far_ptr));
                a.add_shifted(15, 15, 12, Shift::Lsl, 3);
                a.sub_imm(15, 15, 8 * FAR_FROM);
                a.bind(have);
                a.ldr(9, 15, 0);
                a.b(hit);
            }
            a.bind(next);
            a.add_imm(3, 3, i64::from(E::SIZE));
            a.sub_imm(4, 4, 1);
            a.cbnz(4, way);
            a.b(lookup);
        };
    // To `miss` unless the slot `x14` holds an ordinary shaped object of no
    // host-exotic flag (the object family of the receiver cache's ways,
    // `a64_recv::Family::Obj`). Clobbers `x10`.
    let object_family = |a: &mut A64Assembler, miss: Label| {
        emit_object_family(a, l, true, miss);
    };
    // The frame words that may name the object in register `obj` at op
    // `pc` as **fresh** (`a64_obj::emit_note_fresh`): an inlined `new`'s
    // `this` — the guard of the inlined body holding the op when `obj` is
    // its `this` register, or (`define`, a literal's definition: a class
    // field's, in the field initializer the constructor's body inlined)
    // the innermost enclosing `new`'s — or the last empty literal made into
    // `obj` (or a register copied to it) before it (first, for a
    // `define`). Which words to compare is a guess: words naming another
    // object, or none, miss at run time.
    // The run of writes to the fresh object `obj` from op `pc` on whose
    // adds are compiled in and chain, every slot inline
    // (`a64_obj::emit_fresh_run`): consecutive writes of other values.
    let fresh_run = |pc: usize, obj: u16| -> Vec<super::a64_obj::RunAdd> {
        let mut run: Vec<super::a64_obj::RunAdd> = Vec::new();
        if !super::a64_obj::fresh_runs_enabled() {
            return run;
        }
        for (q, op) in ops.iter().enumerate().skip(pc) {
            let (Op::SetProp { obj: o, src, .. } | Op::SetPropStrict { obj: o, src, .. }) = *op
            else {
                break;
            };
            let Some(b) = sites.baked_add.get(q).copied().flatten() else {
                break;
            };
            let ms = sites
                .accessor_at
                .get(q)
                .copied()
                .flatten()
                .and_then(|k| sites.accessors.get(k));
            let (Some((ms, _)), true) = (ms, o == obj && src != obj && i64::from(b.slot) < INLINE)
            else {
                break;
            };
            if run.last().is_some_and(|r| r.add.to != b.from) {
                break;
            }
            run.push(super::a64_obj::RunAdd {
                add: b,
                src,
                ms: ms.get() as u64,
            });
        }
        run
    };
    let fresh_words = |pc: usize, obj: u16, define: bool| -> Option<i64> {
        let guard = inl.and_then(|p| {
            let mut g = p.region.get(pc).copied().flatten()?;
            loop {
                let gd = p.guards.get(g as usize)?;
                if let Some(f) = inl_fresh.get(g as usize).copied().flatten() {
                    let this = match ops.get(gd.pc)? {
                        Op::InlineGuard { caps, n_caps, .. } if *n_caps > 0 => {
                            Some(caps + n_caps - 1)
                        }
                        _ => None,
                    };
                    return (define || this == Some(obj)).then_some(f);
                }
                if !define {
                    return None;
                }
                g = gd.parent?;
            }
        });
        // (The literal's register, or one it was copied to: `const o = {}`
        // is the literal then a `Move` into the binding. The nearest
        // within a short reach.)
        let made = {
            let mut regs: Vec<u16> = alloc::vec![obj];
            let mut found = None;
            for q in (pc.saturating_sub(256)..pc).rev() {
                match ops[q] {
                    Op::NewObject { dst } if regs.contains(&dst) => {
                        found = lit_fresh[q];
                        break;
                    }
                    Op::Move { dst, src } if regs.contains(&dst) && !regs.contains(&src) => {
                        regs.push(src);
                    }
                    _ => {}
                }
            }
            found
        };
        if define {
            made.or(guard)
        } else {
            guard.or(made)
        }
    };
    // ToBoolean of the value in `x1` (kept), as the x86-64 tier's
    // `emit_truthy_branch`: `undefined`, `null`, `false`, `±0` and NaN to
    // `no`; `true`, any other Number, a VM function, an array and a shaped
    // ordinary object without the `[[IsHTMLDDA]]` brand to `yes`, with no
    // call; anything else (a String, a BigInt, a built-in function, …) by
    // `jit_helper_truthy`. Clobbers `x0`, `x9..x15`, `d0`.
    let truthy_br = |a: &mut A64Assembler, (yes, no): (Label, Label)| {
        const U: u64 = NanBox::undefined().to_bits();
        const _: () = assert!(
            NanBox::null().to_bits() == U + 1
                && NanBox::boolean(false).to_bits() == U + 2
                && NanBox::boolean(true).to_bits() == U + 3
        );
        let not_imm = a.new_label();
        let num = a.new_label();
        let not_obj = a.new_label();
        let helper = a.new_label();
        // (`undefined`, `null`, `false`, `true`: four consecutive words.)
        a.mov_imm(9, U);
        a.sub(10, 1, 9);
        a.cmp_imm(10, 3);
        a.b_cond(Cond::Hi, not_imm);
        a.b_cond(Cond::Eq, yes);
        a.b(no);
        a.bind(not_imm);
        a.and(11, 1, QNAN_R);
        a.cmp(11, QNAN_R);
        a.b_cond(Cond::Ne, num);
        a.mov(9, 1);
        walk(a, helper);
        a.ldrb(10, 14, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(l.cell_object_disc));
        a.b_cond(Cond::Ne, not_obj);
        if (l.off_od_tag, l.obj_shaped_disc) != (l.off_cell_tag, l.cell_object_disc) {
            a.ldrb(10, 14, i64::from(l.off_od_tag));
            a.cmp_imm(10, i64::from(l.obj_shaped_disc));
            a.b_cond(Cond::Ne, helper);
        }
        a.ldr(11, 14, i64::from(l.off_shape));
        a.ldrb(10, 11, i64::from(l.shape_brands));
        a.tbnz(
            10,
            crate::shape::brand_bit(crate::shape::BRAND_KEYS[1]).trailing_zeros() as u8,
            helper,
        );
        a.b(yes);
        a.bind(not_obj);
        a.cmp_imm(10, i64::from(l.vmfn_disc));
        a.b_cond(Cond::Eq, yes);
        a.cmp_imm(10, i64::from(l.cell_array_disc));
        a.b_cond(Cond::Eq, yes);
        a.b(helper);
        // A Number: falsy when `±0` (equal) or NaN (unordered).
        a.bind(num);
        a.fmov_from_x(0, 1);
        a.fcmp_zero(0);
        a.b_cond(Cond::Eq, no);
        a.b_cond(Cond::Vs, no);
        a.b(yes);
        a.bind(helper);
        a.mov(0, CTX);
        a.call_abs(h.truthy);
        a.cbnz(0, yes);
        a.b(no);
    };
    // `x12` = the element count and `x13` = the first element's address of
    // the plain array whose slot is `x14`, else (not an array, or one with
    // side state) to `miss`. Clobbers `x10`.
    let array_family = |a: &mut A64Assembler, miss: Label| {
        a.ldrb(10, 14, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(l.cell_array_disc));
        a.b_cond(Cond::Ne, miss);
        a.ldrb(10, 14, i64::from(l.off_arr_side));
        a.cbnz(10, miss);
    };
    // (`array` past its family checks.)
    let array_elems = |a: &mut A64Assembler| {
        let on_heap = a.new_label();
        let have = a.new_label();
        a.ldrb(12, 14, i64::from(l.off_arr_inline_len));
        a.cmp_imm(12, i64::from(crate::cell::ARRAY_ON_HEAP));
        a.b_cond(Cond::Eq, on_heap);
        a.add_imm(13, 14, i64::from(l.off_arr_inline));
        a.b(have);
        a.bind(on_heap);
        a.ldr(12, 14, i64::from(l.off_arr_len));
        a.ldr(13, 14, i64::from(l.off_arr_ptr));
        a.bind(have);
    };
    let array = |a: &mut A64Assembler, miss: Label| {
        array_family(a, miss);
        array_elems(a);
    };
    // The walk of the receiver in `x9` and the array family's checks
    // (else to `not_arr`, `miss` for no heap handle), through the receiver
    // cache's way (`a64_recv`), then `array`'s element count and address.
    let array_site = |a: &mut A64Assembler,
                      way: Option<super::a64_recv::Site>,
                      (miss, not_arr): (Label, Label)| {
        super::a64_recv::emit(a, way, &mut |a: &mut A64Assembler| {
            walk(a, miss);
            array_family(a, not_arr);
        });
        array_elems(a);
    };
    // `x15` = the address of the value slot the property cache at `cache`
    // names on the object whose handle is in `x9` (an ordinary, shaped, not
    // host-exotic object of the cached shape; for a `store`, also none of
    // the flags that keep stores out of line and no primitive wrapper),
    // else to `miss`. `x14` = its arena slot; for a `store`, `x10` = its
    // shape word and `x12` = the slot's index (what the in-place store of
    // any value checks the layout's record of Number-only slots with,
    // `a64_obj::emit_store_any`). Clobbers `x10..x13`. (With `shape_miss`
    // other than `miss`: an object of another shape, walked and past the
    // store's guards, goes there, its shape word in `x10`.)
    // `x15` = the address of slot `slot` of the object whose arena slot is
    // `x14`, a slot its shape (compared by the caller) has: inline, or in
    // its `extra` part's near spill or far array (as long as the shape
    // requires). Clobbers nothing else.
    let fixed_slot = |a: &mut A64Assembler, slot: u32| {
        let k = i64::from(slot);
        if k < INLINE {
            a.add_imm(15, 14, i64::from(l.off_inline) + 8 * k);
        } else if k < FAR_FROM {
            a.ldr(15, 14, i64::from(l.off_extra));
            a.add_imm(15, 15, i64::from(l.extra_near) + 8 * (k - INLINE));
        } else {
            a.ldr(15, 14, i64::from(l.off_extra));
            a.ldr(15, 15, i64::from(l.extra_rare));
            a.ldr(15, 15, i64::from(l.rare_far_ptr));
            a.add_imm(15, 15, 8 * (k - FAR_FROM));
        }
    };
    // (With `baked`, a receiver of the site's compiled-in layout first: its
    // slot at a fixed place, with no read of the cache.)
    let prop_slot_at = |a: &mut A64Assembler,
                        cache: u64,
                        store: bool,
                        (miss, shape_miss): (Label, Label),
                        way: Option<super::a64_recv::Site>,
                        baked: Option<Baked>| {
        let spill = a.new_label();
        let far = a.new_label();
        let have = a.new_label();
        let store_ok = |a: &mut A64Assembler| {
            if store {
                a.ldrb(10, 14, i64::from(l.off_jit_flags));
                a.mov_imm(11, u64::from(l.no_inline_store));
                a.tst(10, 11);
                a.b_cond(Cond::Ne, miss);
            }
        };
        let family = |a: &mut A64Assembler, exotic: bool| {
            emit_object_family(a, l, exotic, miss);
        };
        // (A way of the receiver cache whose sites all compile in this
        // layout holds only objects of it, `a64_recv::Site::shape`: its hit
        // needs no compare, and a walk fills it only past the compare.)
        let shaped = way.zip(baked).filter(|(w, b)| w.shape == Some(b.shape));
        if let Some((w, b)) = shaped {
            let walk_l = a.new_label();
            let proved = a.new_label();
            let cached = a.new_label();
            if w.check {
                a.ldr(10, FP, w.key);
                a.mvn(11, 9);
                a.cmp(10, 11);
                a.b_cond(Cond::Ne, walk_l);
                a.ldr(14, FP, w.key + 8);
                a.b(proved);
            }
            a.bind(walk_l);
            walk(a, miss);
            family(a, true);
            a.ldr(10, 14, i64::from(l.off_shape));
            a.mov_wide(11, b.shape);
            a.cmp(10, 11);
            a.b_cond(Cond::Ne, cached);
            if w.fill {
                a.mvn(11, 9);
                a.str(11, FP, w.key);
                a.str(14, FP, w.key + 8);
            }
            a.bind(proved);
            store_ok(a);
            fixed_slot(a, b.slot);
            if store {
                // (The layout and the slot, for the store's checks: a hit
                // of the way read neither.)
                a.mov_wide(10, b.shape);
                a.mov_imm(12, u64::from(b.slot));
            }
            a.b(have);
            a.bind(cached);
            store_ok(a);
        } else {
            // (The walk and the object family's checks, or a way of the
            // receiver cache that holds them: `a64_recv`.)
            super::a64_recv::emit(a, way, &mut |a: &mut A64Assembler| {
                walk(a, miss);
                family(a, !(store && way.is_none()));
            });
            store_ok(a);
            if let Some(b) = baked {
                // (Its brands are the shape's: `Sites::bake` takes no
                // wrapper.)
                let cached = a.new_label();
                a.ldr(10, 14, i64::from(l.off_shape));
                a.mov_wide(11, b.shape);
                a.cmp(10, 11);
                a.b_cond(Cond::Ne, cached);
                fixed_slot(a, b.slot);
                if store {
                    // (The slot, for the store's checks; `x10` is the
                    // layout.)
                    a.mov_imm(12, u64::from(b.slot));
                }
                a.b(have);
                a.bind(cached);
            }
        }
        a.ldr(10, 14, i64::from(l.off_shape));
        a.mov_wide(11, cache);
        a.ldr(12, 11, i64::from(l.cache_shape_off));
        a.cmp(10, 12);
        a.b_cond(Cond::Ne, shape_miss);
        if store {
            a.ldrb(13, 10, i64::from(l.shape_brands));
            a.tbnz(13, 0, miss);
        }
        // (The hit counted, as the interpreter's and x86-64's are: what the
        // site reports to a caller inlining the body or its recompile,
        // `Sites::memo_of`, says whether it settled.)
        let hits = i64::from(super::compute_jit_layout().cache_hits_off);
        a.ldr_w(13, 11, hits);
        a.add_imm(13, 13, 1);
        a.str_w(13, 11, hits);
        a.ldr_w(12, 11, i64::from(l.cache_slot_off));
        a.ldrh(13, 14, i64::from(l.off_slots_len));
        a.cmp(12, 13);
        a.b_cond(Cond::Hs, miss);
        a.cmp_imm(12, INLINE);
        a.b_cond(Cond::Hs, spill);
        a.add_shifted(15, 14, 12, Shift::Lsl, 3);
        a.add_imm(15, 15, i64::from(l.off_inline));
        a.b(have);
        a.bind(spill);
        a.ldr(15, 14, i64::from(l.off_extra));
        a.cmp_imm(12, FAR_FROM);
        a.b_cond(Cond::Hs, far);
        a.add_shifted(15, 15, 12, Shift::Lsl, 3);
        a.add_imm(15, 15, i64::from(l.extra_near) - 8 * INLINE);
        a.b(have);
        a.bind(far);
        a.ldr(15, 15, i64::from(l.extra_rare));
        a.ldr(15, 15, i64::from(l.rare_far_ptr));
        a.add_shifted(15, 15, 12, Shift::Lsl, 3);
        a.sub_imm(15, 15, 8 * FAR_FROM);
        a.bind(have);
    };
    let prop_slot = |a: &mut A64Assembler,
                     cache: u64,
                     store: bool,
                     miss: Label,
                     way: Option<super::a64_recv::Site>,
                     baked: Option<Baked>| {
        prop_slot_at(a, cache, store, (miss, miss), way, baked);
    };
    // With `x14` the arena slot of the receiver the walk found and `x1`
    // the bits of an integral Number index below the length of
    // a typed-array view there, over a store the inline path serves
    // (`Owned`, or a Shared Data Block read through its `jit` mirror, see
    // `typed::TypedLayout::shared_adjust`): `x10` = the view's kind, `x1` =
    // the index, `x12` = the length, `x4` = its byte offset, `x3` = the
    // address of its first element and `x5` = its store's byte length;
    // else to `miss`. Clobbers `x2`, `x11`, `x13`, `x15`, `d0`, `d1`.
    // With `x14` the arena slot of the receiver the walk found: `x15` =
    // the slot of its byte store when it is a typed-array view over a store
    // the inline path serves (as `typed_elem`), read as an owned one's, and
    // `x10` = the store's tag; else to `miss`. Clobbers `x2`, `x11..x13`.
    let typed_view = |a: &mut A64Assembler, t: &super::typed::TypedLayout, miss: Label| {
        let ok = a.new_label();
        a.ldrb(10, 14, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(t.typed_disc));
        a.b_cond(Cond::Ne, miss);
        // The buffer handle (a field of a rooted cell): its slot in `x15`.
        a.ldr_w(11, 14, i64::from(t.off_buf_index));
        a.ldr(15, CTX, i64::from(l.realm));
        a.ldr(13, 15, i64::from(l.heap_len));
        a.ldr(12, 15, i64::from(l.heap_ptr));
        a.cmp(11, 13);
        a.b_cond(Cond::Hs, miss);
        a.mov_imm(13, l.stride as u64);
        a.mul(11, 11, 13);
        a.add(15, 11, 12);
        a.ldrb(10, 15, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(t.bytes_disc));
        a.b_cond(Cond::Ne, miss);
        a.ldrb(10, 15, i64::from(t.off_store_tag));
        a.cmp_imm(10, i64::from(t.owned_tag));
        match t.shared_adjust {
            None => a.b_cond(Cond::Ne, miss),
            Some(adjust) => {
                // A Shared Data Block: `x15` = its `Arc` pointer adjusted so
                // the owned store's displacements read its `jit` mirror.
                // Its elements are then plain aligned accesses: the relaxed
                // ones an unordered access is (`cell::shared`).
                let fixed = a.new_label();
                let arc = a.new_label();
                a.b_cond(Cond::Eq, ok);
                a.cmp_imm(10, i64::from(t.shared_fixed_tag));
                a.b_cond(Cond::Eq, fixed);
                a.cmp_imm(10, i64::from(t.shared_tag));
                a.b_cond(Cond::Ne, miss);
                a.ldr(15, 15, i64::from(t.off_shared_arc));
                a.b(arc);
                a.bind(fixed);
                a.ldr(15, 15, i64::from(t.off_shared_fixed_arc));
                a.bind(arc);
                a.mov_imm(2, i64::from(adjust) as u64);
                a.add(15, 15, 2);
            }
        }
        a.bind(ok);
    };
    let typed_elem = |a: &mut A64Assembler, t: &super::typed::TypedLayout, miss: Label| {
        typed_view(a, t, miss);
        // The index: an integral Number below the length.
        a.and(2, 1, QNAN_R);
        a.cmp(2, QNAN_R);
        a.b_cond(Cond::Eq, miss);
        a.fmov_from_x(0, 1);
        a.fcvtzs(1, 0);
        a.scvtf(1, 1);
        a.fcmp(0, 1);
        a.b_cond(Cond::Ne, miss);
        a.ldr(12, 14, i64::from(t.off_length));
        a.cmp(1, 12);
        a.b_cond(Cond::Hs, miss); // (also a negative index)
        a.ldrb(10, 14, i64::from(t.off_kind));
        a.ldr(4, 14, i64::from(t.off_byte_offset));
        a.ldr(3, 15, i64::from(t.off_data_ptr));
        a.add(3, 3, 4);
        a.ldr(5, 15, i64::from(t.off_data_len));
    };
    // With `x14` the arena slot of the receiver the walk found: `x12` =
    // its `length` when it is a typed-array view `typed_view` serves,
    // wholly inside its store's bytes (so in bounds), and a typed array's
    // `.length` is its length (`typed::X64Assembler::t_len_intact`: the
    // realm proved no own property or prototype redefines it, at the
    // current prototype epoch); else to `miss`. A length-tracking view
    // over a growable shared buffer (its `shared_tracking` flag) has the
    // length of the block's current byte length past its offset, read
    // with a load-acquire (the sequentially consistent read
    // `ArrayBufferByteLength` makes) from the block's `jit` mirror.
    // Clobbers `x2`, `x4`, `x5`, `x10`, `x11`, `x13`, `x15`.
    let typed_len = |a: &mut A64Assembler, t: &super::typed::TypedLayout, miss: Label| {
        let stamp = crate::realm::Realm::jit_typed_len_stamp_offset();
        let have = a.new_label();
        let fixed = a.new_label();
        typed_view(a, t, miss);
        a.ldr(11, CTX, i64::from(l.realm));
        a.ldr(11, 11, stamp as i64);
        a.mov_wide(13, crate::object::proto_epoch_addr() as u64);
        a.ldr(13, 13, 0);
        a.cmp(11, 13);
        a.b_cond(Cond::Ne, miss);
        a.ldr(4, 14, i64::from(t.off_byte_offset));
        if t.shared_adjust.is_some() {
            a.cmp_imm(10, i64::from(t.owned_tag));
            a.b_cond(Cond::Eq, fixed);
            a.ldrb(11, 14, i64::from(t.off_shared_tracking));
            a.cbz(11, fixed);
            a.add_imm(13, 15, i64::from(t.off_data_len));
            a.ldar(12, 13);
            a.subs(12, 12, 4);
            a.b_cond(Cond::Lo, miss);
            a.ldrb(10, 14, i64::from(t.off_kind));
            for (last, s) in [
                (super::typed::UINT8_CLAMPED, 0),
                (super::typed::UINT16, 1),
                (super::typed::FLOAT32, 2),
                (super::typed::FLOAT64, 3),
            ] {
                let next = a.new_label();
                a.cmp_imm(10, i64::from(last));
                a.b_cond(Cond::Hi, next);
                a.lsr_imm(12, 12, s);
                a.b(have);
                a.bind(next);
            }
            a.b(miss);
        }
        a.bind(fixed);
        a.ldr(12, 14, i64::from(t.off_length));
        a.ldr(5, 15, i64::from(t.off_data_len));
        a.ldrb(10, 14, i64::from(t.off_kind));
        for (last, s) in [
            (super::typed::UINT8_CLAMPED, 0),
            (super::typed::UINT16, 1),
            (super::typed::FLOAT32, 2),
            (super::typed::FLOAT64, 3),
        ] {
            let next = a.new_label();
            a.cmp_imm(10, i64::from(last));
            a.b_cond(Cond::Hi, next);
            a.lsl_imm(2, 12, s);
            a.add(2, 2, 4);
            a.cmp(2, 5);
            a.b_cond(Cond::Hi, miss);
            a.b(have);
            a.bind(next);
        }
        a.b(miss);
        a.bind(have);
    };
    // After `typed_elem`: to `other` unless the view's kind is `kind`, then
    // to `miss` unless its whole extent lies in its store's bytes; then
    // `x7` = the element's address. Clobbers `x6`.
    let typed_kind = |a: &mut A64Assembler, kind: u8, other: Label, miss: Label| {
        let s = super::typed::size_log2(kind);
        a.cmp_imm(10, i64::from(kind));
        a.b_cond(Cond::Ne, other);
        a.lsl_imm(6, 12, s);
        a.add(6, 6, 4);
        a.cmp(6, 5);
        a.b_cond(Cond::Hi, miss);
        a.add_shifted(7, 3, 1, Shift::Lsl, s);
    };
    // After `typed_elem`: `x0` = the element as a Number's bits, then to
    // `got`; else to `miss`. Clobbers `x6..x8`, `d0`.
    let typed_get = |a: &mut A64Assembler, got: Label, miss: Label| {
        use super::typed::{
            FLOAT32, FLOAT64, INT8, INT16, INT32, READ_ORDER, UINT8, UINT8_CLAMPED, UINT16,
        };
        for kind in READ_ORDER {
            let next = a.new_label();
            typed_kind(a, kind, next, miss);
            if kind == FLOAT32 || kind == FLOAT64 {
                if kind == FLOAT32 {
                    a.ldr_s(0, 7, 0);
                    a.fcvt_d_s(0, 0);
                } else {
                    a.ldr_d(0, 7, 0);
                }
                // A NaN is the canonical one.
                let num = a.new_label();
                a.fcmp(0, 0);
                a.b_cond(Cond::Vc, num);
                a.mov_imm(0, NanBox::number(f64::NAN).to_bits());
                a.b(got);
                a.bind(num);
            } else {
                match kind {
                    INT8 => a.ldrsb_x(8, 7, 0),
                    UINT8 | UINT8_CLAMPED => a.ldrb(8, 7, 0),
                    INT16 => a.ldrsh_x(8, 7, 0),
                    UINT16 => a.ldrh(8, 7, 0),
                    INT32 => a.ldrsw(8, 7, 0),
                    _ => a.ldr_w(8, 7, 0),
                }
                a.scvtf(0, 8);
            }
            a.fmov_to_x(0, 0);
            a.b(got);
            a.bind(next);
        }
        a.b(miss);
    };
    // After `typed_elem`, with `x8` a Number's bits: stores it as the
    // element (Float32 rounded as `as f32` does; an integer kind its
    // truncation's low bits, for a Number below 2^63 in magnitude), then
    // to `done`; else (nothing written: Uint8Clamped, a larger Number) to
    // `miss`. Clobbers `x2`, `x6`, `x7`, `d2`, `d3`.
    let typed_set = |a: &mut A64Assembler, done: Label, miss: Label| {
        use super::typed::{
            FLOAT32, FLOAT64, INT8, INT16, INT32, UINT8, UINT16, UINT32, size_log2,
        };
        a.fmov_from_x(2, 8);
        for kind in [FLOAT64, INT32, UINT8, FLOAT32, UINT16, INT16, INT8, UINT32] {
            let next = a.new_label();
            typed_kind(a, kind, next, miss);
            match kind {
                FLOAT64 => a.str_d(2, 7, 0),
                FLOAT32 => {
                    a.fcvt_s_d(3, 2);
                    a.str_s(3, 7, 0);
                }
                _ => {
                    // `fcvtzs` makes a NaN 0 (`ToInt32`'s answer too) and
                    // saturates anything past `i64`'s range to its ends,
                    // which the helper takes instead.
                    a.fcvtzs(6, 2);
                    a.mov_imm(2, i64::MAX as u64);
                    a.cmp(6, 2);
                    a.b_cond(Cond::Eq, miss);
                    a.mov_imm(2, i64::MIN as u64);
                    a.cmp(6, 2);
                    a.b_cond(Cond::Eq, miss);
                    match size_log2(kind) {
                        0 => a.strb(6, 7, 0),
                        1 => a.strh(6, 7, 0),
                        _ => a.str_w(6, 7, 0),
                    }
                }
            }
            a.b(done);
            a.bind(next);
        }
        a.b(miss);
    };
    // The body's two typed-array element routines (emitted after it, see
    // the end), which its element sites call (`bl`; the frame record holds
    // the caller's `lr`): with `x14` the receiver's slot and `x1` the key's
    // bits (and for a write `x8` a Number's bits), the read leaves the
    // element in `x0`, the write stores it; `x2` = 0, else (nothing done)
    // `x2` = 1, for the helper.
    let typed_get_sub = a.new_label();
    let typed_set_sub = a.new_label();
    // Before a helper that may throw an engine error or run code without
    // noting its op: the op's site and the window (`Realm::vm_site`,
    // `vm_site_regs`), through `ip0` / `ip1` (free at a call).
    let note_site = |a: &mut A64Assembler, op: &Op| {
        use super::a64::{IP0, IP1};
        let vs = core::mem::offset_of!(crate::realm::Realm, vm_site) as u64;
        let vr = core::mem::offset_of!(crate::realm::Realm, vm_site_regs) as u64;
        a.ldr(IP1, CTX, i64::from(l.realm));
        a.mov_imm(IP0, vs);
        a.add(IP1, IP1, IP0);
        a.mov_imm(IP0, core::ptr::from_ref(op) as usize as u64 | 1);
        a.str(IP0, IP1, 0);
        a.mov_imm(IP0, vr.wrapping_sub(vs));
        a.add(IP1, IP1, IP0);
        a.str(REGS, IP1, 0);
    };
    // The `switch` dispatches that become jump tables
    // (`switch_tree::Dispatch`), by their first op.
    let mut dispatches: Vec<super::switch_tree::Dispatch> = Vec::new();
    if super::switch_tree::table_enabled() {
        let mut pc = 0;
        while pc < n {
            match super::switch_tree::dispatch(ops, pc) {
                Some(d) => {
                    pc = d.ops.last().map_or(pc, |&e| e.max(pc)) + 1;
                    dispatches.push(d);
                }
                None => pc += 1,
            }
        }
    }
    let mut next_dispatch = 0usize;
    // The branch fusions (as the x86-64 tier's): an op whose result only
    // the `JumpIfFalse` right after tests (`while (q.length)`, `if (s ===
    // 'o')`) stores it as usual and then branches to that test's successor
    // itself, on what its fast path knows of the value. `test_of(pc, dst)`
    // is the target of that test (no `switch` dispatch starting at it);
    // `branch_on(a, test, truthy, target)` the test at `test`'s branch.
    let test_of = |pc: usize, dst: u16| match ops.get(pc + 1) {
        Some(&Op::JumpIfFalse { cond, target })
            if cond == dst && target <= n && !dispatches.iter().any(|d| d.ops[0] == pc + 1) =>
        {
            Some(target)
        }
        _ => None,
    };
    let branch_on = |a: &mut A64Assembler, test: usize, truthy: bool, target: usize| {
        if truthy {
            a.b(labels[test + 1]);
        } else {
            if target <= test {
                poll(a, target);
            }
            a.b(labels[target]);
        }
    };
    // The inline closures whose `Op::InitFnPrototype` right after them (the
    // codegen pairs them) they do too: that op then emits nothing. (Not
    // when anything enters at that op.)
    let entered = |t: usize| {
        entries.contains(&t)
            || ops.iter().any(|o| {
                matches!(o, Op::Jump { target } | Op::JumpIfFalse { target, .. }
                    | Op::PushHandler { target, .. } if *target == t)
            })
    };
    // The integral constant (within ±2^53) the op right before `pc` loaded
    // into register `r`, when nothing else reaches `pc` (so `r` holds it
    // there): a bitwise operator's or a `%`'s constant operand.
    let const_int = |pc: usize, r: u16| -> Option<i64> {
        if pc == 0 || entered(pc) || !const_operands_enabled() {
            return None;
        }
        let Op::LoadConst { dst, value } = ops[pc - 1] else {
            return None;
        };
        let v = value.as_number().filter(|_| dst == r)?;
        (v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0).then_some(v as i64)
    };
    let owed: Vec<bool> = (0..n)
        .map(|pc| {
            sites.closures.get(pc).copied().unwrap_or(false)
                && matches!((&ops[pc], ops.get(pc + 1)),
                    (Op::MakeClosure { dst, .. }, Some(Op::InitFnPrototype { f })) if f == dst)
                && !entered(pc + 1)
        })
        .collect();
    let num_env = super::a64_numtier::Env {
        labels: &labels,
        epilogue,
        thrown,
        n_regs,
        ops,
        backedge: h.backedge,
        layout: l,
    };
    // The inlined calls' materialization stubs (`a64_inline::emit_stub`),
    // one per guard.
    let inl_stubs: Vec<Label> = inl.map_or_else(Vec::new, |p| {
        p.guards.iter().map(|_| a.new_label()).collect()
    });
    // (The pointer-chasing loops, `a64_chase`.)
    let chase_at = if super::a64_chase::enabled() {
        super::chase::plan(ops)
    } else {
        Vec::new()
    };
    let mapping = op_map_path().is_some();
    if mapping {
        OP_MAP.with(|m| m.borrow_mut().clear());
    }
    for (pc, op) in ops.iter().enumerate() {
        a.bind(labels[pc]);
        if mapping {
            OP_MAP.with(|m| m.borrow_mut().push(a.pos()));
        }
        // (Inside an inlined body, every call first makes its activation
        // concrete: `a64_inline`. A numeric region's own code at an inlined
        // loop's header, its back-edge poll's call, too.)
        if let (Some(p), Some(s)) = (inl, &inl_slots) {
            a.set_pre_call(p.region[pc].and_then(|g| {
                Some(super::a64::PreCall {
                    hdr: s.hdr(p.guards.get(g as usize)?.level),
                    stub: *inl_stubs.get(g as usize)?,
                    level: p.guards.get(g as usize)?.level,
                })
            }));
        }
        // A numeric loop region's own code (`a64_numtier`), entered first.
        super::a64_numtier::emit(&mut a, &sites.num, pc, &num_env);
        // A `switch` dispatch: one jump table on its subject's exact int32
        // (any other value, the default's). Its own ops are still emitted
        // after it, unreached (no other op enters them or reads what they
        // write).
        if let Some(d) = dispatches.get(next_dispatch).filter(|d| d.ops[0] == pc) {
            next_dispatch += 1;
            jump_table(&mut a, d, &labels);
        }
        let cache = if cache_op(op) {
            next_cache += 1;
            sites.caches.get(next_cache - 1)?.get() as u64
        } else if global_op(op) {
            next_global += 1;
            sites.globals.get(next_global - 1)?.get() as u64
        } else {
            0
        };
        match *op {
            // (Done by the inline closure before it.)
            Op::InitFnPrototype { .. } if pc > 0 && owed[pc - 1] => {}
            Op::MakeClosure {
                dst,
                func,
                ref captures,
            } if sites.closures.get(pc).copied().unwrap_or(false) => {
                // A closure that needs nothing but its cell and its realm
                // byte, in a realm whose closures' prototype is the
                // recorded default (`vmfn_plain`, which the interpreter
                // sets; the main realm of a single-realm run, or a created
                // realm whose closures carry it in their realm byte),
                // inline from the heap's free list when no incremental
                // marking runs (as the x86-64 tier's `p_alloc_closure`);
                // else the interpreter's op.
                let owe = owed[pc];
                let slow = a.new_label();
                let done = a.new_label();
                let single = a.new_label();
                let go = a.new_label();
                a.ldr(11, CTX, i64::from(l.realm));
                a.ldrb(10, 11, i64::from(l.vmfn_plain));
                a.cbz(10, slow);
                a.ldrb(10, 11, i64::from(l.in_created));
                a.cbz(10, single);
                a.ldrb(10, 11, i64::from(l.vmfn_realm));
                a.cbz(10, slow);
                a.b(go);
                a.bind(single);
                a.ldrb(10, CTX, i64::from(l.main_realm));
                a.cbz(10, slow);
                a.bind(go);
                if owe {
                    // (`Realm::defer_vm_fn_prototype`'s terms: a default
                    // `[[Prototype]]` for the closure's `prototype`.)
                    a.ldr(10, 11, i64::from(l.default_proto));
                    a.cmp_imm(10, -1); // `NO_PROTO`
                    a.b_cond(Cond::Eq, slow);
                }
                a.ldrb(10, 11, i64::from(l.marking));
                a.cbnz(10, slow);
                // The free list's last slot: x2 = its index, x14 = it.
                a.ldr(12, 11, i64::from(l.free_len));
                a.cbz(12, slow);
                a.sub_imm(12, 12, 1);
                a.ldr(13, 11, i64::from(l.free_ptr));
                a.add_shifted(13, 13, 12, Shift::Lsl, 2);
                a.ldr_w(2, 13, 0);
                a.str(12, 11, i64::from(l.free_len));
                a.ldr(12, 11, i64::from(l.heap_allocs));
                a.add_imm(12, 12, 1);
                a.str(12, 11, i64::from(l.heap_allocs));
                a.ldr(12, 11, i64::from(l.heap_ptr));
                emit_slot_addr(&mut a, l, (14, 2, 12, 13));
                // `Cell::VmFunction`, field by field.
                a.mov_imm(10, u64::from(l.vmfn_disc));
                a.strb(10, 14, i64::from(l.off_cell_tag));
                a.mov_imm(10, u64::from(func));
                a.str_w(10, 14, i64::from(l.off_vmfn_func));
                a.mov_imm(10, u64::from(owe));
                a.strb(10, 14, i64::from(l.off_vmfn_owes_proto));
                a.ldrb(10, 11, i64::from(l.vmfn_realm));
                a.strb(10, 14, i64::from(l.off_vmfn_realm));
                for (k, &w) in l.empty_vec.iter().enumerate() {
                    a.mov_imm(10, w);
                    a.str(10, 14, i64::from(l.off_vmfn_caps_vec) + 8 * k as i64);
                }
                a.mov_imm(10, captures.len() as u64);
                a.strb(10, 14, i64::from(l.off_vmfn_caps_inline_len));
                for (k, &c) in captures.iter().enumerate() {
                    a.ldr(10, REGS, slot(c));
                    a.str(10, 14, i64::from(l.off_vmfn_caps_inline) + 8 * k as i64);
                }
                a.mov_imm(10, NanBox::undefined().to_bits());
                for k in captures.len()..crate::cell::CAPTURES_INLINE_CAP {
                    a.str(10, 14, i64::from(l.off_vmfn_caps_inline) + 8 * k as i64);
                }
                // The slot: its generation stays; age 0, occupied.
                super::a64_obj::emit_slot_marks(&mut a, l);
                // x0 = NanBox::handle(generation << 32 | index).
                a.ldrh(10, 14, i64::from(l.off_slot_gen));
                a.mov_imm(0, NanBox::handle(0).to_bits());
                a.orr(0, 0, 2);
                a.add_shifted(0, 0, 10, Shift::Lsl, 32);
                a.str(0, REGS, slot(dst));
                if owe {
                    // Owing its `prototype`: appended to the realm's list
                    // in place while it has room, else by the helper.
                    let push_slow = a.new_label();
                    a.ldr(12, 11, i64::from(l.owed_len));
                    a.ldr(13, 11, i64::from(l.owed_cap));
                    a.cmp(12, 13);
                    a.b_cond(Cond::Hs, push_slow);
                    a.ldr(13, 11, i64::from(l.owed_ptr));
                    a.mov_imm(10, 0x0000_ffff_ffff_ffff); // the raw handle
                    a.and(10, 10, 0);
                    a.add_shifted(13, 13, 12, Shift::Lsl, 3);
                    a.str(10, 13, 0);
                    a.add_imm(12, 12, 1);
                    a.str(12, 11, i64::from(l.owed_len));
                    a.b(done);
                    a.bind(push_slow);
                    a.mov(1, 0);
                    a.mov(0, CTX);
                    a.call_abs(h.owe_fn_proto);
                }
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                if owe {
                    exec_op(&mut a, pc + 1);
                }
                a.bind(done);
            }
            // An inlined call's guard and end (`a64_inline`).
            Op::InlineGuard {
                dst,
                key,
                caps,
                n_caps,
                ..
            } if inl.is_some() => {
                let (p, s) = (inl?, inl_slots.as_ref()?);
                let gi = p.guard_at.get(pc).copied().flatten()? as usize;
                let g = p.guards.get(gi)?;
                debug_assert!(g.pc == pc && matches!(ops.get(g.leave), Some(Op::InlineLeave)));
                let ms = match g.src {
                    super::a64_inline::Src::Method(_, k) => sites.call_methods.get(k)?.get() as u64,
                    super::a64_inline::Src::Accessor(_) => {
                        let k = sites
                            .accessor_at
                            .get(p.guards.get(gi)?.call)?
                            .unwrap_or(usize::MAX);
                        sites.accessors.get(k)?.0.get() as u64
                    }
                    super::a64_inline::Src::Reg(_) | super::a64_inline::Src::Construct(_) => 0,
                };
                // (A construct's: its op's call site, by op order.)
                let ctor = match g.src {
                    super::a64_inline::Src::Construct(_) => {
                        // (A `super(…)`'s: its own, `Sites::supers`.)
                        let before = ops.get(..g.call)?.iter();
                        let site = if g.sup.is_some() {
                            let k = before
                                .filter(|o| matches!(o, Op::SuperCallArgs { .. }))
                                .count();
                            sites.supers.get(k)?.get() as u64
                        } else {
                            let k = before.filter(|o| call_op(o)).count();
                            sites.calls.get(k)?.get() as u64
                        };
                        Some(super::a64_inline::Ctor {
                            site,
                            info: h.construct_info,
                            fresh: inl_fresh.get(gi).copied().flatten(),
                        })
                    }
                    _ => None,
                };
                // (Fused with the test right after it, which only it
                // reaches: `dst` is then read by no code.)
                let (hit, miss, fused) = match test_of(pc, dst) {
                    Some(t) if !entered(pc + 1) => (labels[pc + 2], labels[t], true),
                    _ => (labels[pc + 1], labels[pc + 1], false),
                };
                // (A polymorphic method site's first way: its ways' memos
                // and keys, `a64_inline::PolyMemo`.)
                let memo_keys: Vec<u64> = match (sites.poly_memo_at.get(pc), ops.get(pc)) {
                    (Some(Some(_)), Some(&Op::InlineGuard { call, poly, .. })) => {
                        let ways = poly >> 8;
                        (0..ways)
                            .map_while(|w| {
                                ops.iter().find_map(|o| match *o {
                                    Op::InlineGuard {
                                        call: c,
                                        poly: q,
                                        key,
                                        ..
                                    } if c == call && q == (ways << 8) | w => Some(key),
                                    _ => None,
                                })
                            })
                            .collect()
                    }
                    _ => Vec::new(),
                };
                let memos = sites
                    .poly_memo_at
                    .get(pc)
                    .copied()
                    .flatten()
                    .and_then(|k| sites.poly_memos.get(k))
                    .filter(|_| memo_keys.len() >= 2)
                    .map(|m| (m.get() as u64, &memo_keys[..]));
                let walks = super::a64_inline::Walks {
                    walk: &walk,
                    chain: &chain_ways,
                    way: rc.site(pc),
                    memos,
                };
                super::a64_inline::emit_guard(
                    &mut a,
                    l,
                    g,
                    (dst, key, caps, n_caps),
                    (ms, p.max_argc, inl_proofs.get(gi).copied().flatten()),
                    p.levels,
                    (ctor, poly_slots),
                    s,
                    &walks,
                    (hit, miss, fused),
                );
            }
            Op::InlineLeave if inl.is_some() => {
                let (p, s) = (inl?, inl_slots.as_ref()?);
                let g = p
                    .guards
                    .get(p.leave_at.get(pc).copied().flatten()? as usize)?;
                super::a64_inline::emit_leave(&mut a, l, s, g.level);
            }
            Op::LoadConst { dst, value } => {
                a.mov_imm(9, value.to_bits());
                a.str(9, REGS, slot(dst));
            }
            Op::Move { dst, src } => {
                a.ldr(9, REGS, slot(src));
                a.str(9, REGS, slot(dst));
            }
            // No-ops in the interpreter too (their values are placed by the
            // caller).
            Op::MakeArguments { .. } | Op::LoadNewTarget { .. } => {}
            Op::Jump { target } => {
                if target <= pc {
                    poll(&mut a, target);
                }
                a.b(labels[target]);
            }
            Op::JumpIfFalse { cond, target } => {
                // ToBoolean inline for a boolean, `undefined` / `null`, a
                // Number and an object (`truthy_br`), else by the helper.
                let taken = a.new_label();
                let fall = labels[pc + 1];
                a.ldr(1, REGS, slot(cond));
                a.mov_imm(9, false_bits);
                a.cmp(1, 9);
                a.b_cond(Cond::Eq, taken);
                a.mov_imm(9, true_bits);
                a.cmp(1, 9);
                a.b_cond(Cond::Eq, fall);
                truthy_br(&mut a, (fall, taken));
                a.bind(taken);
                if target <= pc {
                    poll(&mut a, target);
                }
                a.b(labels[target]);
            }
            Op::Return { src } => {
                a.ldr(0, REGS, slot(src));
                a.b(epilogue);
            }
            Op::PushHandler { target, reg } => {
                a.mov(0, CTX);
                a.mov_imm(1, own_pc(target) as u64);
                a.mov_imm(2, u64::from(reg));
                a.call_abs(h.push_handler);
                a.cbnz(0, thrown);
            }
            Op::PopHandler => {
                a.mov(0, CTX);
                a.call_abs(h.pop_handler);
            }
            // A suspension: the helper records what it yields and where the
            // resumption re-enters, and the body leaves (everything is in
            // the register file); a `yield*` step that finished falls
            // through.
            ref op if suspends(op, is_async, is_generator) => {
                a.mov(0, CTX);
                a.mov(1, REGS);
                a.mov_imm(2, n_regs as u64);
                a.mov_wide(3, core::ptr::from_ref(op) as u64);
                a.mov_imm(4, own_pc(pc) as u64);
                a.call_abs(h.suspend);
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.cbnz(0, epilogue);
            }
            Op::Add { dst, a: ra, b: rb }
            | Op::AddValue { dst, a: ra, b: rb }
            | Op::Sub { dst, a: ra, b: rb }
            | Op::Mul { dst, a: ra, b: rb }
            | Op::Div { dst, a: ra, b: rb } => {
                let slow = a.new_label();
                let nan = a.new_label();
                let done = a.new_label();
                a.ldr(9, REGS, slot(ra));
                a.ldr(10, REGS, slot(rb));
                both_numbers(&mut a, slow);
                match op {
                    Op::Sub { .. } => a.fsub(0, 0, 1),
                    Op::Mul { .. } => a.fmul(0, 0, 1),
                    Op::Div { .. } => a.fdiv(0, 0, 1),
                    _ => a.fadd(0, 0, 1),
                }
                a.fcmp(0, 0);
                a.b_cond(Cond::Vs, nan);
                a.str_d(0, REGS, slot(dst));
                a.b(done);
                a.bind(nan);
                a.mov_imm(9, CANONICAL_NAN);
                a.str(9, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                // Not two Numbers: the interpreter's operation, by its helper.
                a.mov(0, CTX);
                a.mov(1, 9);
                a.mov(2, 10);
                match op {
                    Op::Sub { .. } | Op::Mul { .. } | Op::Div { .. } => {
                        let ga = match op {
                            Op::Sub { .. } => crate::nbvm::GA_SUB,
                            Op::Mul { .. } => crate::nbvm::GA_MUL,
                            _ => crate::nbvm::GA_DIV,
                        };
                        a.mov_imm(3, u64::from(ga));
                        {
                            note_site(&mut a, op);
                            a.call_abs(h.arith)
                        };
                    }
                    _ => {
                        note_site(&mut a, op);
                        a.call_abs(h.add)
                    }
                }
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.str(0, REGS, slot(dst));
                a.bind(done);
            }
            Op::Lt { dst, a: ra, b: rb }
            | Op::Compare {
                dst,
                op: 0..=3,
                a: ra,
                b: rb,
            }
            | Op::StrictEq { dst, a: ra, b: rb } => {
                // On two Numbers: the ordered comparison (a NaN operand
                // makes every one false), as a boolean.
                let cond = match op {
                    Op::Compare { op: 1, .. } => Cond::Gt,
                    Op::Compare { op: 2, .. } => Cond::Ls,
                    Op::Compare { op: 3, .. } => Cond::Ge,
                    Op::StrictEq { .. } => Cond::Eq,
                    _ => Cond::Mi,
                };
                let slow = a.new_label();
                let done = a.new_label();
                a.ldr(9, REGS, slot(ra));
                a.ldr(10, REGS, slot(rb));
                both_numbers(&mut a, slow);
                a.fcmp(0, 1);
                // false + (cond ? 1 : 0) is the boolean's word (`TAG_TRUE`
                // is `TAG_FALSE + 1`).
                a.cset(11, cond);
                a.mov_imm(9, false_bits);
                a.add(9, 9, 11);
                a.str(9, REGS, slot(dst));
                // The test of it right after, which nothing else enters,
                // taken on the flags (a NaN operand fails every condition,
                // whose inverse then holds: the branch is taken as for
                // `false`); the slow path's boolean goes through the test's
                // own code.
                match ops.get(pc + 1) {
                    Some(&Op::JumpIfFalse { cond: c, target })
                        if c == dst && !entered(pc + 1) && fused_tests_enabled() =>
                    {
                        let taken = a.new_label();
                        a.b_cond(cond.invert(), taken);
                        a.b(labels[pc + 2]);
                        a.bind(taken);
                        if target <= pc + 1 {
                            poll(&mut a, target);
                        }
                        a.b(labels[target]);
                    }
                    _ => a.b(done),
                }
                a.bind(slow);
                if matches!(op, Op::StrictEq { .. }) {
                    // Not both Numbers: the same bits are equal, and unless
                    // both are heap values (strings and BigInts compare by
                    // contents) unequal; two distinct handles are unequal
                    // when either is compared by identity (an object, a VM
                    // function, an array), and two strings held in their
                    // nodes compare their first 32 bytes, then their
                    // lengths when both fit (as the x86-64 tier's
                    // `p_strict_eq_identity` and `p_small_str_eq`). Anything
                    // else is the helper's, which never throws.
                    let same = a.new_label();
                    let unequal = a.new_label();
                    let helper = a.new_label();
                    a.cmp(9, 10);
                    a.b_cond(Cond::Eq, same);
                    a.mov_imm(11, NanBox::handle(0).to_bits());
                    a.cmp(9, 11);
                    a.b_cond(Cond::Lo, unequal);
                    a.cmp(10, 11);
                    a.b_cond(Cond::Lo, unequal);
                    // x4 / x6 = the cells' tags, x5 / x7 their rope words.
                    a.mov(3, 10);
                    for (t, rope) in [(4u8, 5u8), (6, 7)] {
                        if t == 6 {
                            a.mov(9, 3);
                        }
                        walk(&mut a, helper);
                        a.ldrb(t, 14, i64::from(l.off_cell_tag));
                        for disc in [l.cell_object_disc, l.vmfn_disc, l.cell_array_disc] {
                            a.cmp_imm(t, i64::from(disc));
                            a.b_cond(Cond::Eq, unequal);
                        }
                        if let Some(s) = &l.str {
                            a.ldr(rope, 14, i64::from(s.off_str_rope));
                        }
                    }
                    if let Some(s) = &l.str {
                        let r = &s.rope;
                        for (t, rope) in [(4u8, 5u8), (6, 7)] {
                            a.cmp_imm(t, i64::from(s.cell_str_disc));
                            a.b_cond(Cond::Ne, helper);
                            a.ldrb(t, rope, i64::from(r.tag));
                            a.cmp_imm(t, i64::from(r.small_tag));
                            a.b_cond(Cond::Ne, helper);
                        }
                        for k in 0..4 {
                            let d = i64::from(r.small_buf) + 8 * k;
                            a.ldr(4, 5, d);
                            a.ldr(6, 7, d);
                            a.cmp(4, 6);
                            a.b_cond(Cond::Ne, unequal);
                        }
                        a.ldrb(4, 5, i64::from(r.small_len));
                        a.ldrb(6, 7, i64::from(r.small_len));
                        a.cmp_imm(4, 32);
                        a.b_cond(Cond::Hi, helper);
                        a.cmp(4, 6);
                        a.cset(11, Cond::Eq);
                        a.mov_imm(9, false_bits);
                        a.add(9, 9, 11);
                        a.str(9, REGS, slot(dst));
                        a.b(done);
                    }
                    a.b(helper);
                    a.bind(same);
                    a.mov_imm(9, true_bits);
                    a.str(9, REGS, slot(dst));
                    a.b(done);
                    a.bind(unequal);
                    a.mov_imm(9, false_bits);
                    a.str(9, REGS, slot(dst));
                    a.b(done);
                    a.bind(helper);
                    a.ldr(9, REGS, slot(ra));
                    a.ldr(10, REGS, slot(rb));
                    a.mov(0, CTX);
                    a.mov(1, 9);
                    a.mov(2, 10);
                    a.call_abs(h.strict_eq);
                    a.str(0, REGS, slot(dst));
                } else {
                    exec_op(&mut a, pc);
                }
                a.bind(done);
            }
            Op::GetProp { dst, obj, ref key } | Op::GetMethod { dst, obj, ref key } => {
                // The monomorphic hit inline: an ordinary shaped object whose
                // shape is the cache's, its cached slot loaded. Anything else
                // is the helper, which also arms the cache.
                let miss = a.new_label();
                let done = a.new_label();
                let got = a.new_label();
                // `a.push` / `a.pop` / `a.shift` read before the call's
                // arguments, on an array that owns no named property (no
                // side-table state) and keeps the default `[[Prototype]]`
                // (its record the running realm's tag for arrays): the
                // built-in the site's proof found where the lookup
                // continues (`native_call::prove_array_push` and the like),
                // while that slot still holds it — x86-64's method read.
                // A stale proof is made again and tested once more; any
                // other receiver is the paths below.
                let arr_read = matches!(op, Op::GetMethod { .. })
                    && matches!(key.as_str(), "push" | "pop" | "shift")
                    && super::arr_push::method_read_enabled();
                if arr_read {
                    use super::props::entry_off as E;
                    let (m, _) = sites.methods.get(next_method)?;
                    let m = m.get() as u64;
                    let other = a.new_label();
                    let prove = a.new_label();
                    let check = a.new_label();
                    a.ldrb(10, CTX, i64::from(l.hosted));
                    a.cbz(10, other);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.tagless));
                    a.cbnz(10, other);
                    a.ldr(9, REGS, slot(obj));
                    walk(&mut a, other);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.cell_array_disc));
                    a.b_cond(Cond::Ne, other);
                    a.ldrb(10, 14, i64::from(l.off_arr_side));
                    a.cbnz(10, miss);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.array_tag));
                    a.ldrb(13, 14, i64::from(l.off_arr_proto_set));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, miss);
                    // The proof at the current prototype epoch, and its
                    // slot still holding the proved method (then in x0).
                    a.mov_wide(12, m);
                    a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
                    a.ldr(10, 10, 0);
                    a.ldr(13, 12, i64::from(E::PROOF_STAMP));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, prove);
                    a.bind(check);
                    a.ldr(13, 12, i64::from(E::PROOF_PTR));
                    a.ldr(0, 13, 0);
                    a.ldr(10, 12, i64::from(E::PROOF_METHOD));
                    a.cmp(0, 10);
                    a.b_cond(Cond::Eq, got);
                    a.b(miss);
                    a.bind(prove);
                    a.mov(0, CTX);
                    a.ldr(1, REGS, slot(obj));
                    a.mov_wide(2, m);
                    a.mov_imm(3, 0);
                    a.call_abs(h.str_proof);
                    a.mov_wide(12, m);
                    a.b(check);
                    a.bind(other);
                }
                // (A read's method site, with its `NativeOwn` memo.)
                let read_site = match op {
                    Op::GetProp { .. } if native_own_reads_enabled() => sites
                        .accessor_at
                        .get(pc)
                        .copied()
                        .flatten()
                        .and_then(|k| sites.accessors.get(k))
                        .map(|(m, _)| m.get() as u64),
                    _ => None,
                };
                let ways = if matches!(op, Op::GetMethod { .. }) || read_site.is_some() {
                    a.new_label()
                } else {
                    miss
                };
                let baked = sites.baked.get(pc).copied().flatten();
                // `while (q.link) q = q.link`: while the next object has the
                // compiled-in layout, hop straight to it (`a64_chase`).
                if let (true, Some(b), Some(Op::JumpIfFalse { target, .. })) = (
                    chase_at.get(pc).copied().unwrap_or(false),
                    baked,
                    ops.get(pc + 1),
                ) && i64::from(b.slot) < INLINE
                {
                    let normal = a.new_label();
                    let way = rc.site(pc).map(|w| super::a64_chase::Way {
                        key: w.key,
                        proved: w.shape == Some(b.shape),
                    });
                    super::a64_chase::emit(
                        &mut a,
                        l,
                        (obj, dst),
                        (b.shape, b.slot),
                        way,
                        (normal, labels[*target]),
                    );
                    a.bind(normal);
                }
                a.ldr(9, REGS, slot(obj));
                // A hit of a way that proves the compiled-in layout, its slot
                // inline: the value straight from the receiver's slot (then
                // the way is not compared again on the walk's path).
                let mut way = rc.site(pc);
                if let (Some(w), Some(b)) = (way, baked)
                    && w.check
                    && w.shape == Some(b.shape)
                    && i64::from(b.slot) < INLINE
                    && matches!(op, Op::GetProp { .. })
                {
                    let walk_l = a.new_label();
                    a.ldr(10, FP, w.key);
                    a.mvn(11, 9);
                    a.cmp(10, 11);
                    a.b_cond(Cond::Ne, walk_l);
                    a.ldr(14, FP, w.key + 8);
                    a.ldr(0, 14, i64::from(l.off_inline) + 8 * i64::from(b.slot));
                    a.str(0, REGS, slot(dst));
                    a.b(done);
                    a.bind(walk_l);
                    way = Some(super::a64_recv::Site { check: false, ..w });
                }
                prop_slot(&mut a, cache, false, ways, way, baked);
                a.ldr(0, 15, 0);
                a.b(got);
                if let Some(ms) = read_site {
                    // A receiver the cache turns away: a built-in
                    // function's own data property (`Object.prototype`)
                    // from the site's `NativeOwn` memo, in one realm (as
                    // x86-64's read); else the helper.
                    a.bind(ways);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.in_created));
                    a.cbnz(10, miss);
                    super::a64_direct::native_own_hit(&mut a, obj, ms, miss);
                    a.b(got);
                }
                if ways != miss && read_site.is_none() {
                    // A method read (`Math.min` before the arguments of
                    // the call it is for): through the method site's chain
                    // cache, which its helper fills, as at a `CallMethod`
                    // site (in a hosted run, as there).
                    // A receiver that is no ordinary object (a built-in
                    // function's own method, `Array.isArray`): the site's
                    // `NativeOwn` memo of it, in one realm (as x86-64's
                    // read).
                    let (m, _) = sites.methods.get(next_method)?;
                    let found = a.new_label();
                    let native = a.new_label();
                    a.bind(ways);
                    a.ldrb(10, CTX, i64::from(l.hosted));
                    a.cbz(10, miss);
                    a.ldr(9, REGS, slot(obj));
                    walk(&mut a, miss);
                    chain_ways(&mut a, m.get() as u64, (found, native, miss));
                    a.bind(found);
                    a.mov(0, 9);
                    a.b(got);
                    a.bind(native);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.in_created));
                    a.cbnz(10, miss);
                    super::a64_direct::native_own_hit(&mut a, obj, m.get() as u64, miss);
                    a.b(got);
                }
                a.bind(miss);
                // An array receiver's named own data property (a match
                // result's `index`) through the realm's aux-link table, once
                // the site's own-property memo has recorded a receiver (its
                // helper then keeps the receivers it meets again on that
                // memo's shorter path): `emit_aux_read`.
                if let (Op::GetProp { .. }, Some(ms)) = (op, read_site)
                    && aux_reads_enabled()
                    && crate::realm::array_named_key(key)
                {
                    let call = a.new_label();
                    emit_aux_read(&mut a, l, (obj, ms, cache), call);
                    a.b(got);
                    a.bind(call);
                }
                a.mov(0, CTX);
                a.ldr(1, REGS, slot(obj));
                if matches!(op, Op::GetMethod { .. }) {
                    // (A method read first asks the site's built-in memo.)
                    let (m, c) = sites.methods.get(next_method)?;
                    next_method += 1;
                    a.mov_imm(2, m.get() as u64);
                    a.mov_imm(3, c.get() as u64);
                    a.call_abs(h.get_method_site);
                } else if let Some(k) = sites.accessor_at.get(pc).copied().flatten() {
                    // (An inlined getter's read: its site learns the
                    // getters it finds, `a64_inline`. A read with a site
                    // only for its `NativeOwn` memo, which only a function
                    // receiver fills: any other's is the lean helper, with
                    // none of the site's fills.)
                    let (m, c) = sites.accessors.get(k)?;
                    let fallback = inl.is_some_and(|p| p.guards.iter().any(|g| g.call == pc));
                    let called = a.new_label();
                    if !fallback {
                        let lean = a.new_label();
                        let filling = a.new_label();
                        a.ldr(9, REGS, slot(obj));
                        walk(&mut a, lean);
                        a.ldrb(10, 14, i64::from(l.off_cell_tag));
                        a.cmp_imm(10, i64::from(l.native_disc));
                        a.b_cond(Cond::Eq, filling);
                        a.cmp_imm(10, i64::from(l.vmfn_disc));
                        a.b_cond(Cond::Eq, filling);
                        // (And an array's, for a key it keeps among its
                        // named ones, whose memo the aux-link read is gated
                        // on: `emit_aux_read`.)
                        if aux_reads_enabled() && crate::realm::array_named_key(key) {
                            a.cmp_imm(10, i64::from(l.cell_array_disc));
                            a.b_cond(Cond::Eq, filling);
                        }
                        a.bind(lean);
                        a.mov(0, CTX);
                        a.ldr(1, REGS, slot(obj));
                        a.mov_imm(2, key.as_ptr() as u64);
                        a.mov_imm(3, key.len() as u64);
                        a.mov_wide(4, cache);
                        a.call_abs(h.get);
                        a.b(called);
                        a.bind(filling);
                        a.mov(0, CTX);
                        a.ldr(1, REGS, slot(obj));
                    }
                    a.mov_wide(2, m.get() as u64);
                    a.mov_wide(3, c.get() as u64);
                    a.call_abs(h.get_site);
                    a.bind(called);
                } else {
                    a.mov_imm(2, key.as_ptr() as u64);
                    a.mov_imm(3, key.len() as u64);
                    a.mov_wide(4, cache);
                    a.call_abs(h.get);
                }
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.bind(got);
                a.str(0, REGS, slot(dst));
                a.bind(done);
            }
            Op::SetProp { obj, ref key, src }
            | Op::SetPropStrict { obj, ref key, src }
            | Op::InitProp { obj, ref key, src } => {
                let helper = match op {
                    Op::SetProp { .. } => h.set,
                    Op::SetPropStrict { .. } => h.set_strict,
                    _ => h.init_prop,
                };
                let miss = a.new_label();
                let done = a.new_label();
                // (The write's method site: its add cache, `a64_obj`.)
                let add_site = sites
                    .accessor_at
                    .get(pc)
                    .copied()
                    .flatten()
                    .and_then(|k| sites.accessors.get(k))
                    .map(|(m, _)| m.get() as u64)
                    .filter(|_| super::a64_obj::enabled());
                if let (false, Some(ms)) = (matches!(op, Op::InitProp { .. }), add_site) {
                    // Any value into an existing writable data slot of the
                    // cache's shape, in place: a Number needs nothing for
                    // the write barrier and keeps the layout's record of
                    // Number-only slots; any other value is checked for
                    // both (`a64_obj::emit_store_any`). An object of
                    // another shape may take the site's recorded add
                    // (`a64_obj::emit_add`). Anything else is the helper's.
                    let shape_miss = a.new_label();
                    let number = a.new_label();
                    a.ldr(8, REGS, slot(src));
                    a.ldr(9, REGS, slot(obj));
                    // A write to the `this` an inlined `new` around it
                    // allocated inline, or to the object the last empty
                    // literal into `obj` before it did, still the fresh
                    // object (its words name it): the add without what only
                    // Rust code changes.
                    if let Some(f) = fresh_words(pc, obj, false) {
                        let regular = a.new_label();
                        a.ldr(10, FP, f);
                        a.mvn(11, 9);
                        a.cmp(10, 11);
                        a.b_cond(Cond::Ne, regular);
                        a.ldr(14, FP, f + 8);
                        // (The whole run of writes from here, at once, when
                        // their adds are compiled in: `a64_obj::emit_fresh_run`.)
                        let run = fresh_run(pc, obj);
                        if run.len() >= 2 {
                            let single = a.new_label();
                            super::a64_obj::emit_fresh_run(
                                &mut a,
                                l,
                                &run,
                                (labels[pc + run.len()], single),
                            );
                            a.bind(single);
                            a.ldr(8, REGS, slot(src));
                        }
                        super::a64_obj::emit_add(&mut a, l, (ms, true), (done, regular));
                        a.bind(regular);
                    }
                    let baked = sites.baked.get(pc).copied().flatten();
                    prop_slot_at(&mut a, cache, true, (miss, shape_miss), rc.site(pc), baked);
                    a.and(11, 8, QNAN_R);
                    a.cmp(11, QNAN_R);
                    a.b_cond(Cond::Ne, number);
                    super::a64_obj::emit_store_any(&mut a, l, done, miss);
                    a.bind(number);
                    a.str(8, 15, 0);
                    a.b(done);
                    a.bind(shape_miss);
                    super::a64_obj::emit_add(&mut a, l, (ms, false), (done, miss));
                } else if matches!(op, Op::InitProp { .. }) {
                    // A literal's own definition through its site's
                    // transition cache (`a64_obj::emit_init`, the x86-64
                    // tier's `p_init_prop_inline`): on a fresh object — an
                    // empty literal's, an inlined `new`'s `this` (a class
                    // field's define, its initializer inlined in the
                    // constructor) — without what only Rust code changes;
                    // else on the walked object. An internal key is the
                    // helper's.
                    if !key.starts_with('\0') && super::a64_obj::enabled() {
                        a.ldr(8, REGS, slot(src));
                        a.ldr(9, REGS, slot(obj));
                        if let Some(f) = fresh_words(pc, obj, true) {
                            let regular = a.new_label();
                            a.ldr(10, FP, f);
                            a.mvn(11, 9);
                            a.cmp(10, 11);
                            a.b_cond(Cond::Ne, regular);
                            a.ldr(14, FP, f + 8);
                            super::a64_obj::emit_init(&mut a, l, (cache, true), (done, regular));
                            a.bind(regular);
                        }
                        super::a64_recv::emit(&mut a, rc.site(pc), &mut |a: &mut A64Assembler| {
                            walk(a, miss);
                            object_family(a, miss);
                        });
                        super::a64_obj::emit_init(&mut a, l, (cache, false), (done, miss));
                    }
                } else {
                    // A Number into an existing writable data slot of the
                    // cache's shape, in place (as the x86-64 tier's Number
                    // store: nothing for the write barrier, and the layout's
                    // record of Number-only slots holds either way). Any
                    // other value or object is the helper's.
                    a.ldr(9, REGS, slot(src));
                    a.and(11, 9, QNAN_R);
                    a.cmp(11, QNAN_R);
                    a.b_cond(Cond::Eq, miss);
                    a.mov(8, 9);
                    a.ldr(9, REGS, slot(obj));
                    let baked = sites.baked.get(pc).copied().flatten();
                    prop_slot(&mut a, cache, true, miss, rc.site(pc), baked);
                    a.str(8, 15, 0);
                    a.b(done);
                }
                a.bind(miss);
                a.mov(0, CTX);
                a.ldr(1, REGS, slot(obj));
                if let Some(k) = sites.accessor_at.get(pc).copied().flatten() {
                    // (An inlined setter's write: its site learns the
                    // setters it finds, `a64_inline`.)
                    let (m, c) = sites.accessors.get(k)?;
                    a.mov_wide(2, m.get() as u64);
                    a.ldr(3, REGS, slot(src));
                    a.mov_imm(4, u64::from(matches!(op, Op::SetPropStrict { .. })));
                    a.mov_wide(5, c.get() as u64);
                    a.call_abs(h.set_site);
                } else {
                    a.mov_imm(2, key.as_ptr() as u64);
                    a.mov_imm(3, key.len() as u64);
                    a.mov_wide(4, cache);
                    a.ldr(5, REGS, slot(src));
                    a.call_abs(helper);
                }
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.bind(done);
            }
            // An empty object literal, from the heap's free list with the
            // realm's default `[[Prototype]]` (as the x86-64 tier's), and
            // noted fresh for the adds after it (`a64_obj::emit_note_fresh`);
            // else the interpreter's op.
            Op::NewObject { dst } if lit_fresh[pc].is_some() => {
                let slow = a.new_label();
                let done = a.new_label();
                a.ldr(11, CTX, i64::from(l.realm));
                a.ldr(1, 11, i64::from(l.default_proto));
                super::a64_obj::emit_alloc_object(&mut a, l, slow);
                if let Some(f) = lit_fresh[pc] {
                    super::a64_obj::emit_note_fresh(&mut a, f);
                }
                a.str(0, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            // An object literal with a constant key set, in its site's
            // memoized shape (`a64_obj::emit_alloc_object_lit`); else the
            // interpreter's op (which builds it member by member and arms
            // the memo).
            Op::NewObjectLit { dst, ref lit }
                if super::a64_obj::enabled()
                    && lit.srcs.len() <= crate::nbvm::objlit::OBJ_LIT_MAX_KEYS =>
            {
                let slow = a.new_label();
                let done = a.new_label();
                super::a64_obj::emit_alloc_object_lit(
                    &mut a,
                    l,
                    core::ptr::from_ref(&lit.cache) as u64,
                    &lit.srcs,
                    slow,
                );
                a.str(0, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            // A small array literal, its elements in the cell
            // (`a64_obj::emit_alloc_array`), and `NewArray` of a few
            // `undefined`s (the literal of that many copies of the
            // destination, which first holds `undefined`: nothing reads it
            // before the op overwrites it), as on x86-64; else the
            // interpreter's op.
            Op::NewArrayFrom { dst, ref elems }
                if super::a64_obj::enabled() && elems.len() <= crate::cell::ARRAY_INLINE_CAP =>
            {
                let slow = a.new_label();
                let done = a.new_label();
                super::a64_obj::emit_alloc_array(&mut a, l, elems, slow);
                a.str(0, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            Op::NewArray { dst, len }
                if super::a64_obj::enabled()
                    && len <= crate::cell::ARRAY_INLINE_CAP
                    && (len > 0 || super::empty_array_inline_on()) =>
            {
                let slow = a.new_label();
                let done = a.new_label();
                a.mov_imm(10, NanBox::undefined().to_bits());
                a.str(10, REGS, slot(dst));
                super::a64_obj::emit_alloc_array(&mut a, l, &alloc::vec![dst; len], slow);
                a.str(0, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            // An inlined `f(...xs)`'s spread (`inline::split_spread`), as on
            // x86-64: over a plain array whose iteration is the built-in one
            // (the realm's published array-iteration open still holds, the
            // array has no side-table state and the running realm's default
            // `[[Prototype]]` record) of exactly `dsts.len()` elements, none
            // a hole, those elements and `true` inline; anything else
            // `false` (the site's spread call then makes the call, and
            // publishes the iteration memo this test reads).
            Op::SpreadInto { ok, src, ref dsts } if dsts.len() <= 32 => {
                use crate::realm::builtins_fast::ArrayIterJit as J;
                use core::mem::offset_of;
                let slow = a.new_label();
                let fin = a.new_label();
                let jit = |f: usize| (offset_of!(crate::realm::Realm, array_iter_jit) + f) as i64;
                a.ldr(11, CTX, i64::from(l.realm));
                a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
                a.ldr(10, 10, 0);
                a.ldr(12, 11, jit(offset_of!(J, stamp)));
                a.cmp(10, 12);
                a.b_cond(Cond::Ne, slow);
                for (at, f) in [
                    (offset_of!(J, iter_ptr), offset_of!(J, iter_fn)),
                    (offset_of!(J, next_ptr), offset_of!(J, next_fn)),
                ] {
                    a.ldr(12, 11, jit(at));
                    a.ldr(12, 12, 0);
                    a.ldr(13, 11, jit(f));
                    a.cmp(12, 13);
                    a.b_cond(Cond::Ne, slow);
                }
                a.ldr(9, REGS, slot(src));
                walk(&mut a, slow);
                array_family(&mut a, slow);
                a.ldr(11, CTX, i64::from(l.realm));
                a.ldrb(10, 11, i64::from(l.array_tag));
                a.ldrb(13, 14, i64::from(l.off_arr_proto_set));
                a.cmp(10, 13);
                a.b_cond(Cond::Ne, slow);
                array_elems(&mut a);
                a.cmp_imm(12, dsts.len() as i64);
                a.b_cond(Cond::Ne, slow);
                a.mov_imm(10, hole_bits);
                for i in 0..dsts.len() {
                    a.ldr(11, 13, 8 * i as i64);
                    a.cmp(11, 10);
                    a.b_cond(Cond::Eq, slow);
                }
                for (i, &d) in dsts.iter().enumerate() {
                    a.ldr(11, 13, 8 * i as i64);
                    a.str(11, REGS, slot(d));
                }
                a.mov_imm(10, true_bits);
                a.str(10, REGS, slot(ok));
                a.b(fin);
                a.bind(slow);
                a.mov_imm(10, false_bits);
                a.str(10, REGS, slot(ok));
                a.bind(fin);
            }
            // GetSuperConstructor of a function value seen before at this
            // prototype epoch, or a constructor whose fields initializer
            // does nothing: the site's identity memo, as on x86-64 (the
            // value it recorded; nothing to do); else the interpreter's op
            // through the helper that refills it.
            Op::SuperCtor { f: key, .. } | Op::InitFields { ctor: key, .. } => {
                use super::call_seq::{IDENT_STAMP, IDENT_VALUE};
                let site = sites.idents.get(next_ident)?.get() as u64;
                next_ident += 1;
                let key_off = core::mem::offset_of!(super::call_seq::CallSite, ident)
                    + core::mem::offset_of!(super::call_seq::IdentMemo, key);
                let slow = a.new_label();
                let done = a.new_label();
                a.ldr(9, REGS, slot(key));
                a.mov_wide(11, site);
                a.ldr(10, 11, key_off as i64);
                a.cmp(9, 10);
                a.b_cond(Cond::Ne, slow);
                a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
                a.ldr(10, 10, 0);
                a.ldr(12, 11, i64::from(IDENT_STAMP));
                a.cmp(10, 12);
                a.b_cond(Cond::Ne, slow);
                if let Op::SuperCtor { dst, .. } = *op {
                    a.ldr(10, 11, i64::from(IDENT_VALUE));
                    a.str(10, REGS, slot(dst));
                }
                a.b(done);
                a.bind(slow);
                a.mov(0, CTX);
                a.mov(1, REGS);
                a.mov_imm(2, n_regs as u64);
                a.mov_wide(3, core::ptr::from_ref(op) as u64);
                a.mov_wide(4, site);
                a.mov_imm(5, 0);
                a.call_abs(h.ident_op);
                a.cbnz(0, thrown);
                a.bind(done);
            }
            // A `super(…)` with its arguments in registers: the
            // interpreter's, through the helper that first points its site
            // at the super constructor (as on x86-64), whose construct
            // record an inlined `super(…)`'s guard then reads.
            Op::SuperCallArgs { .. } => {
                let site = sites.supers.get(next_super)?.get() as u64;
                next_super += 1;
                // (Once the site holds a way, the interpreter's op alone:
                // the helper's refill costs more than the op.)
                let fill = a.new_label();
                let done = a.new_label();
                let t_key = core::mem::offset_of!(super::call_seq::CallSite, targets)
                    + core::mem::offset_of!(super::call_seq::CallTarget, key);
                a.mov_wide(11, site);
                a.ldr(10, 11, t_key as i64);
                a.mov_imm(12, super::CallSite::EMPTY);
                a.cmp(10, 12);
                a.b_cond(Cond::Eq, fill);
                exec_op(&mut a, pc);
                a.b(done);
                a.bind(fill);
                a.mov(0, CTX);
                a.mov(1, REGS);
                a.mov_imm(2, n_regs as u64);
                a.mov_wide(3, core::ptr::from_ref(op) as u64);
                a.mov_wide(4, site);
                a.mov_imm(5, 0);
                a.call_abs(h.super_call);
                a.cbnz(0, thrown);
                a.bind(done);
            }
            // A call with spread arguments: the interpreter's, through the
            // helper that publishes a plain array's iteration first (as on
            // x86-64), so an inlined spread's inline test (`SpreadInto`)
            // finds it.
            Op::CallSpreadPlain { .. } => {
                let site = sites.spreads.get(next_spread)?.get() as u64;
                next_spread += 1;
                a.mov(0, CTX);
                a.mov(1, REGS);
                a.mov_imm(2, n_regs as u64);
                a.mov_wide(3, core::ptr::from_ref(op) as u64);
                a.mov_wide(4, site);
                a.mov_imm(5, 0);
                a.call_abs(h.call_spread);
                a.cbnz(0, thrown);
            }
            // A proper tail call (a strict `return f(…)`), as on x86-64:
            // while the realm's call depth is under half its limit, the
            // ordinary call (its native sequence, its slow path the tail
            // helper's ordinary call), whose value the activation returns;
            // deeper, `jit_helper_tail_call` hands the call to the
            // trampoline when the interpreter entered the activation (the
            // exit sentinel, `jit_tier::left_at`), else makes it through
            // `call_with` (whose trampoline takes the callee's own tail
            // calls) — so unbounded tail recursion runs in bounded space.
            // (Never inside an inlined body: the splice makes its tail
            // calls ordinary ones, `inline::untail`.)
            Op::TailCallValue { callee, ref args } => {
                if a.in_inlined() {
                    return None;
                }
                let site = sites.calls.get(next_call)?.get() as u64;
                next_call += 1;
                let deep = a.new_label();
                emit_tail_depth_check(&mut a, l, deep);
                emit_native_call(
                    &mut a,
                    l,
                    (op, n_regs),
                    (callee, callee, None, args),
                    (site, h.tail_call, site),
                    thrown,
                    None,
                    (None, true, None),
                )?;
                a.ldr(0, REGS, slot(callee));
                a.b(epilogue);
                a.bind(deep);
                emit_tail_helper(&mut a, (op, n_regs), (h.tail_call, site, true), thrown);
                a.b(epilogue);
            }
            // A static one: always the helper (as on x86-64).
            Op::TailCall { .. } => {
                if a.in_inlined() {
                    return None;
                }
                emit_tail_helper(&mut a, (op, n_regs), (h.tail_call, 0, true), thrown);
                a.b(epilogue);
            }
            // A tail call guard: nothing while the call depth is shallow
            // (the call op after it runs); deeper, the helper's tail call
            // (or ordinary call) is the activation's value — unless it
            // declined (a callee that is not a VM function: the fall-off
            // sentinel), when the call op runs.
            Op::TailCallGuard { .. } | Op::TailSpreadGuard { .. } | Op::TailMethodGuard { .. } => {
                if a.in_inlined() {
                    return None;
                }
                let deep = a.new_label();
                let cont = labels[pc + 1];
                emit_tail_depth_check(&mut a, l, deep);
                a.b(cont);
                a.bind(deep);
                emit_tail_helper(&mut a, (op, n_regs), (h.tail_call, 0, true), thrown);
                a.mov_imm(9, NanBox::jit_falloff_bits());
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, cont);
                a.b(epilogue);
            }
            Op::CallValue {
                dst,
                callee,
                ref args,
                ..
            } => {
                let site = sites.calls.get(next_call)?.get() as u64;
                next_call += 1;
                // (`jit_helper_call_value(.., op, site, _)`.)
                emit_call_value(
                    &mut a,
                    l,
                    (op, n_regs),
                    (dst, callee, None, args),
                    (site, h.call_value, site),
                    thrown,
                )?;
            }
            Op::CallWithMethod {
                dst,
                callee,
                recv,
                ref key,
                ref args,
            } => {
                // (`jit_helper_call_with_method(.., op, cache, site)`.)
                let site = sites.calls.get(next_call)?.get() as u64;
                next_call += 1;
                let ms = sites.with_methods.get(next_wmethod)?.get() as u64;
                next_wmethod += 1;
                let after = a.new_label();
                // `Math.f(xs[i])`, `Math.min(a, Math.max(b, x))`, … (the
                // method read before the arguments): when the callee is
                // the very built-in the call site's helper last served
                // (its identity memo, filled only in Rust: the key,
                // `stamp == u64::MAX` and the built-in's id + 1), computed
                // in place (`a64_math`, as x86-64's `emit_got_math`).
                if let Some((native, f)) = super::a64_math::of(key, args.len()) {
                    use super::call_seq::{IDENT_KEY, IDENT_STAMP, IDENT_VALUE};
                    let call = a.new_label();
                    a.ldr(9, REGS, slot(callee));
                    a.mov_wide(12, site);
                    a.ldr(10, 12, i64::from(IDENT_KEY));
                    a.cmp(9, 10);
                    a.b_cond(Cond::Ne, call);
                    a.ldr(10, 12, i64::from(IDENT_STAMP));
                    a.cmp_imm(10, -1); // (`cmn x10, #1`: u64::MAX)
                    a.b_cond(Cond::Ne, call);
                    a.ldr(10, 12, i64::from(IDENT_VALUE));
                    a.cmp_imm(10, i64::from(native) + 1);
                    a.b_cond(Cond::Ne, call);
                    super::a64_math::emit(&mut a, f, (args, dst), (call, after));
                    a.bind(call);
                }
                if let Some(kind) = super::direct_call::kind_of(key, args.len()) {
                    // `Array.isArray(xs[i])`, …: the static built-in the call
                    // site's helper last served, computed directly
                    // (`a64_direct`).
                    let (body, with_recv) = super::direct_call::body_kind(kind);
                    let mut argv: Vec<crate::nbvm::Reg> = Vec::with_capacity(args.len() + 1);
                    if with_recv {
                        argv.push(recv);
                    }
                    argv.extend_from_slice(args);
                    super::a64_direct::emit_got(
                        &mut a,
                        (l, h),
                        &super::a64_direct::Call {
                            guard: kind,
                            kind: body,
                            dst,
                            recv,
                            args: &argv,
                        },
                        (callee, site),
                        after,
                        &walk,
                    );
                }
                // `m.get(a[i])`, `m.set(k, m.get(k) + 1)`, … (the method
                // read before the arguments): when that method is the very
                // built-in the site's proof found, the `CallMethod` arm's
                // inline `Map`/`Set` call (`a64_coll`), else the call.
                if let (Some(c), Some((kind, k, v))) =
                    (l.coll.as_ref(), super::a64_coll::Kind::of(key, args))
                    && (matches!(kind, super::a64_coll::Kind::Lookup(_)) || c.write)
                {
                    let other = a.new_label();
                    a.ldr(9, REGS, slot(recv));
                    walk(&mut a, other);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.coll_disc));
                    a.b_cond(Cond::Ne, other);
                    super::a64_coll::emit(
                        &mut a,
                        l,
                        c,
                        h,
                        kind,
                        (Some(callee), recv, k, v, dst),
                        ms,
                        (other, after),
                        has_memo.then(|| memo_plan.get(pc).copied().unwrap_or(0)),
                    );
                    a.bind(other);
                }
                // `a.push(x, f(y))` likewise: when the method read is the
                // very built-in `push` the site's proof found, the appends
                // in place (`push_n`, under the `CallMethod` arm's guards
                // of the receiver), else the call. A stale proof is made
                // again and tested once more.
                if key == "push"
                    && super::push_n_enabled()
                    && (1..=super::arr_push::PUSH_N_MAX).contains(&args.len())
                {
                    use super::props::entry_off as E;
                    let call = a.new_label();
                    let prove = a.new_label();
                    let proven = a.new_label();
                    a.ldrb(10, CTX, i64::from(l.hosted));
                    a.cbz(10, call);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.tagless));
                    a.cbnz(10, call);
                    a.mov_imm(12, ms);
                    a.ldr(9, REGS, slot(callee));
                    a.ldr(10, 12, i64::from(E::PROOF_METHOD));
                    a.cmp(9, 10);
                    a.b_cond(Cond::Eq, proven);
                    a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
                    a.ldr(10, 10, 0);
                    a.ldr(13, 12, i64::from(E::PROOF_STAMP));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, prove);
                    a.b(call);
                    a.bind(proven);
                    a.ldr(9, REGS, slot(recv));
                    walk(&mut a, call);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.cell_array_disc));
                    a.b_cond(Cond::Ne, call);
                    a.ldrb(10, 14, i64::from(l.off_arr_side));
                    a.cbnz(10, call);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.array_tag));
                    a.ldrb(13, 14, i64::from(l.off_arr_proto_set));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, call);
                    a.ldrb(10, 11, i64::from(l.proto_index_dirty));
                    a.cbnz(10, call);
                    push_n(&mut a, args, dst, call);
                    a.b(after);
                    a.bind(prove);
                    a.mov(0, CTX);
                    a.ldr(1, REGS, slot(recv));
                    a.mov_imm(2, ms);
                    a.mov_imm(3, 0);
                    a.call_abs(h.str_proof);
                    a.mov_imm(12, ms);
                    a.ldr(9, REGS, slot(callee));
                    a.ldr(10, 12, i64::from(E::PROOF_METHOD));
                    a.cmp(9, 10);
                    a.b_cond(Cond::Eq, proven);
                    a.bind(call);
                }
                // `view.getUint32(f(i))`, … likewise: the inline accessor
                // for that very built-in (`a64_dv`).
                if let (Some(t), Some(acc)) = (
                    l.typed.as_ref(),
                    crate::nbexec::dv_access_for(key.as_bytes()),
                ) && let Some(o) =
                    super::a64_dv::DvRegs::of(acc, (Some(callee), recv, args, dst))
                {
                    super::a64_dv::emit(&mut a, (l, t, h), acc, o, ms, after);
                }
                // `s.split(sep)`, … likewise: the direct string call.
                if let (Some(s), Some(code)) =
                    (l.str.as_ref(), super::a64_str::call_code(key, args))
                {
                    super::a64_str::emit_call(
                        &mut a,
                        (l, s, h),
                        (op, n_regs),
                        (Some(callee), recv, args, dst),
                        (key, code),
                        ms,
                        (after, thrown),
                        &walk,
                    );
                }
                emit_call_value(
                    &mut a,
                    l,
                    (op, n_regs),
                    (dst, callee, Some(recv), args),
                    (site, h.call_with_method, cache),
                    thrown,
                )?;
                a.bind(after);
            }
            // `recv[key](args…)`: the method read once — a plain array's
            // present element at an integer index inline (`GetKey`'s fast
            // path), else `jit_helper_get_elem` — into the frame's word,
            // then the native call sequence of that value with `this` the
            // receiver (as the x86-64 tier's), its slow path
            // `jit_helper_call_this`, which also fills the site.
            Op::CallKey {
                dst,
                recv,
                key,
                ref args,
            } => {
                let site = sites.calls.get(next_call)?.get() as u64;
                next_call += 1;
                match key_scratch {
                    Some(scratch) => emit_call_key(
                        &mut a,
                        (l, h),
                        (op, n_regs),
                        (dst, recv, key, args),
                        (site, scratch),
                        thrown,
                        &array_site,
                        &note_site,
                    )?,
                    None => exec_op(&mut a, pc),
                }
            }
            Op::Construct {
                dst,
                ctor,
                ref args,
            } => {
                let site = sites.calls.get(next_call)?.get() as u64;
                next_call += 1;
                emit_construct(
                    &mut a,
                    l,
                    (op, n_regs),
                    (dst, ctor, args),
                    (site, h),
                    thrown,
                )?;
            }
            Op::CallMethod {
                dst,
                recv,
                ref key,
                ref args,
            } => {
                // The method through the site's chain cache inline (its
                // ways: a receiver layout, and for an inherited method the
                // chain as validated at the prototype epoch the way was
                // stamped with), then the native call sequence with `this`
                // the receiver. A lookup miss asks `jit_method_info`, which
                // refills the chain cache (and answers only a VM closure);
                // anything else is `jit_helper_call_method`, the
                // interpreter's call, which also fills the call site.
                let site = sites.calls.get(next_call)?.get() as u64;
                next_call += 1;
                let ms = sites.call_methods.get(next_cmethod)?.get() as u64;
                next_cmethod += 1;
                let decode = a.new_label();
                let general = a.new_label();
                let lookup = a.new_label();
                let after = a.new_label();
                if let Some((native, f)) = super::a64_math::of(key, args.len()) {
                    // `Math.f(x)` computed in place (`a64_math`) while the
                    // site's memo (`MethodSite::fill_math`, as x86-64's
                    // `p_math_memo_hit`) proves `recv[key]` the built-in:
                    // this receiver, at the current prototype epoch, its
                    // slot still holding the proved function. A miss
                    // (re)makes the memo, unless a recent try failed;
                    // anything else is the call below.
                    let [m_recv, m_stamp, m_ptr, m_method] = super::MethodSite::math_offsets();
                    let mskip = sites.math_skips.get(next_cmethod - 1)?.get() as u64;
                    let rest = a.new_label();
                    let proven = a.new_label();
                    let fill = a.new_label();
                    let failed = a.new_label();
                    let hit = |a: &mut A64Assembler, miss: Label| {
                        a.ldr(9, REGS, slot(recv));
                        a.mov_wide(12, ms);
                        a.ldr(10, 12, i64::from(m_recv));
                        a.cmp(9, 10);
                        a.b_cond(Cond::Ne, miss);
                        a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
                        a.ldr(10, 10, 0);
                        a.ldr(11, 12, i64::from(m_stamp));
                        a.cmp(10, 11);
                        a.b_cond(Cond::Ne, miss);
                        a.ldr(10, 12, i64::from(m_ptr));
                        a.ldr(10, 10, 0);
                        a.ldr(11, 12, i64::from(m_method));
                        a.cmp(10, 11);
                        a.b_cond(Cond::Ne, miss);
                    };
                    a.ldrb(10, CTX, i64::from(l.hosted));
                    a.cbz(10, rest);
                    hit(&mut a, fill);
                    a.b(proven);
                    a.bind(fill);
                    a.mov_wide(13, mskip);
                    a.ldrb(10, 13, 0);
                    let try_fill = a.new_label();
                    a.cbz(10, try_fill);
                    a.sub_imm(10, 10, 1);
                    a.strb(10, 13, 0);
                    a.b(rest);
                    a.bind(try_fill);
                    a.mov(0, CTX);
                    a.ldr(1, REGS, slot(recv));
                    a.mov_wide(2, ms);
                    a.mov_imm(3, u64::from(native));
                    a.call_abs(h.math_memo);
                    hit(&mut a, failed);
                    a.bind(proven);
                    super::a64_math::emit(&mut a, f, (args, dst), (rest, after));
                    a.bind(failed);
                    a.mov_wide(13, mskip);
                    a.mov_imm(10, u64::from(CALL_SKIP));
                    a.strb(10, 13, 0);
                    a.bind(rest);
                }
                let push = key == "push"
                    && (args.len() == 1
                        || (super::push_n_enabled()
                            && (2..=super::arr_push::PUSH_N_MAX).contains(&args.len())));
                // (`a.shift()` too, on an array of at most one element,
                // where it removes exactly what `pop()` does: x86-64's
                // `ap_shift`; a longer one, whose shift moves elements, is
                // the call's.)
                let shift = key == "shift" && args.is_empty() && super::arr_push::shift_enabled();
                if push || (key == "pop" && args.is_empty()) || shift {
                    // `a.push(x)` / `a.pop()` with no call (`arr_push`): on
                    // an array without side-table state whose
                    // `[[Prototype]]` record is the running realm's tag for
                    // arrays, while the site's proof (`MethodSite::
                    // set_str_proof`, made for the running realm by
                    // `jit_helper_str_proof`) says its lookup finds the
                    // built-in and no array prototype has an index
                    // accessor: `Realm::array_push_plain`'s append when it
                    // needs no allocation and nothing from the write
                    // barrier, `Realm::array_pop_plain`'s removal of a last
                    // element that is no hole. Anything else is the call's,
                    // with nothing done.
                    use super::props::entry_off as E;
                    let call = a.new_label();
                    let prove = a.new_label();
                    let heap = a.new_label();
                    a.ldrb(10, CTX, i64::from(l.hosted));
                    a.cbz(10, call);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.tagless));
                    a.cbnz(10, call);
                    a.mov_imm(12, ms);
                    a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
                    a.ldr(10, 10, 0);
                    a.ldr(13, 12, i64::from(E::PROOF_STAMP));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, prove);
                    a.ldr(13, 12, i64::from(E::PROOF_PTR));
                    a.ldr(13, 13, 0);
                    a.ldr(10, 12, i64::from(E::PROOF_METHOD));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, call);
                    a.ldr(9, REGS, slot(recv));
                    walk(&mut a, call);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.cell_array_disc));
                    a.b_cond(Cond::Ne, call);
                    a.ldrb(10, 14, i64::from(l.off_arr_side));
                    a.cbnz(10, call);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.array_tag));
                    a.ldrb(13, 14, i64::from(l.off_arr_proto_set));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, call);
                    a.ldrb(10, 11, i64::from(l.proto_index_dirty));
                    a.cbnz(10, call);
                    if push {
                        push_n(&mut a, args, dst, call);
                    } else {
                        // The last element (`undefined` from an empty
                        // array), its inline slot reset to `undefined`.
                        let empty = a.new_label();
                        let out = a.new_label();
                        a.mov_imm(2, NanBox::undefined().to_bits());
                        a.mov_imm(3, hole_bits);
                        a.ldrb(12, 14, i64::from(l.off_arr_inline_len));
                        a.cmp_imm(12, i64::from(crate::cell::ARRAY_ON_HEAP));
                        a.b_cond(Cond::Eq, heap);
                        if shift {
                            a.cmp_imm(12, 1);
                            a.b_cond(Cond::Hi, call);
                        }
                        a.cbz(12, empty);
                        a.sub_imm(12, 12, 1);
                        a.add_imm(10, 14, i64::from(l.off_arr_inline));
                        a.ldr_idx(0, 10, 12);
                        a.cmp(0, 3);
                        a.b_cond(Cond::Eq, call);
                        a.str_idx(2, 10, 12);
                        a.strb(12, 14, i64::from(l.off_arr_inline_len));
                        a.b(out);
                        a.bind(heap);
                        a.ldr(12, 14, i64::from(l.off_arr_len));
                        if shift {
                            a.cmp_imm(12, 1);
                            a.b_cond(Cond::Hi, call);
                        }
                        a.cbz(12, empty);
                        a.sub_imm(12, 12, 1);
                        a.ldr(10, 14, i64::from(l.off_arr_ptr));
                        a.ldr_idx(0, 10, 12);
                        a.cmp(0, 3);
                        a.b_cond(Cond::Eq, call);
                        a.str(12, 14, i64::from(l.off_arr_len));
                        a.b(out);
                        a.bind(empty);
                        a.mov(0, 2);
                        a.bind(out);
                        a.str(0, REGS, slot(dst));
                    }
                    a.b(after);
                    // A stale proof: made again for the running realm,
                    // then the call.
                    a.bind(prove);
                    a.mov(0, CTX);
                    a.ldr(1, REGS, slot(recv));
                    a.mov_imm(2, ms);
                    a.mov_imm(3, 0);
                    a.call_abs(h.str_proof);
                    a.bind(call);
                }
                // `view.getUint32(off, le)`, `view.setFloat64(off, v)`, …:
                // with no call on the view the site's memo names
                // (`a64_dv`).
                if let (Some(t), Some(acc)) = (
                    l.typed.as_ref(),
                    crate::nbexec::dv_access_for(key.as_bytes()),
                ) && let Some(o) = super::a64_dv::DvRegs::of(acc, (None, recv, args, dst))
                {
                    super::a64_dv::emit(&mut a, (l, t, h), acc, o, ms, after);
                }
                if let (Some(s), Some(code)) =
                    (l.str.as_ref(), super::a64_str::call_code(key, args))
                {
                    // `s.slice(a, b)`, `s.charCodeAt(i)`, …: a
                    // `String.prototype` method on a plain string cell
                    // under the site's proof of the built-in (`a64_str`).
                    let lent = if str_lent.get(pc) == Some(&true) {
                        crate::nbvm::native_call::STR_CALL_LENT
                    } else {
                        0
                    };
                    super::a64_str::emit_call(
                        &mut a,
                        (l, s, h),
                        (op, n_regs),
                        (None, recv, args, dst),
                        (key, code | lent),
                        ms,
                        (after, thrown),
                        &walk,
                    );
                }
                if let Some(hof) = crate::nbvm::array_hof::hof_for(key.as_bytes())
                    && super::hof_direct_enabled()
                    && !args.is_empty()
                {
                    // `a.map(f)`, `a.forEach(f)`, …: on an array without
                    // side-table state whose `[[Prototype]]` record is the
                    // running realm's tag for arrays, while the site's
                    // proof (`native_call::prove_array_hof`, made by
                    // `jit_helper_str_proof`) says its lookup finds the
                    // built-in: `array_hof::run` straight through
                    // `jit_helper_hof_call`, with no lookup (x86-64's direct
                    // run). A decline is the general call's, nothing done;
                    // a stale proof is made again for the next call.
                    use super::props::entry_off as E;
                    let other = a.new_label();
                    let prove = a.new_label();
                    a.ldrb(10, CTX, i64::from(l.hosted));
                    a.cbz(10, other);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.tagless));
                    a.cbnz(10, other);
                    a.mov_wide(12, ms);
                    a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
                    a.ldr(10, 10, 0);
                    a.ldr(13, 12, i64::from(E::PROOF_STAMP));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, prove);
                    a.ldr(13, 12, i64::from(E::PROOF_PTR));
                    a.ldr(13, 13, 0);
                    a.ldr(10, 12, i64::from(E::PROOF_METHOD));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, other);
                    a.ldr(9, REGS, slot(recv));
                    walk(&mut a, other);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.cell_array_disc));
                    a.b_cond(Cond::Ne, other);
                    a.ldrb(10, 14, i64::from(l.off_arr_side));
                    a.cbnz(10, other);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldrb(10, 11, i64::from(l.array_tag));
                    a.ldrb(13, 14, i64::from(l.off_arr_proto_set));
                    a.cmp(10, 13);
                    a.b_cond(Cond::Ne, other);
                    a.mov(0, CTX);
                    a.mov(1, REGS);
                    a.mov_imm(2, n_regs as u64);
                    a.mov_wide(3, core::ptr::from_ref(op) as u64);
                    a.mov_imm(4, 0);
                    a.mov_imm(5, crate::nbvm::array_hof::hof_code(hof) as u64);
                    a.call_abs(h.hof_call);
                    a.cbz(0, after);
                    a.mov_imm(9, NanBox::jit_throw_bits());
                    a.cmp(0, 9);
                    a.b_cond(Cond::Eq, thrown);
                    a.b(other);
                    a.bind(prove);
                    a.mov(0, CTX);
                    a.ldr(1, REGS, slot(recv));
                    a.mov_wide(2, ms);
                    a.mov_imm(3, 0);
                    a.call_abs(h.str_proof);
                    a.bind(other);
                }
                if let ("hasOwnProperty", &[k]) = (key.as_str(), &args[..])
                    && let Some(lp) = sites.forin.key_loop(k)
                {
                    // `o.hasOwnProperty(k)` in a compiled `for-in` over
                    // `o`, `k` its key: `true` when the loop's liveness
                    // check found `k` an own data property of this very
                    // `o` since the last call (`a64_forin`).
                    super::a64_forin::emit_has_own(
                        &mut a,
                        (l, h),
                        (dst, recv, k),
                        (fi_memo(lp.site), ms),
                        after,
                        &walk,
                        &chain_ways,
                    );
                }
                if let ("call", &[this, k]) = (key.as_str(), &args[..])
                    && let Some(lp) = sites.forin.key_loop(k)
                {
                    // `hasOwnProperty.call(o, k)` in a compiled `for-in`
                    // over `o`, `k` its key: `true` when the loop's
                    // liveness check found `k` an own data property of
                    // this very `o` since the last call and the site's
                    // memo proves the call `%Function.prototype.call%` of
                    // the built-in (`a64_forin`).
                    super::a64_forin::emit_has_own_call(
                        &mut a,
                        l,
                        (dst, recv, this, k),
                        (fi_memo(lp.site), site),
                        after,
                        &walk,
                    );
                }
                if let ("call", Some((&this, rest))) = (key.as_str(), args.split_first())
                    && (!a.in_inlined() || super::a64_inline::native_calls_enabled())
                {
                    // `f.call(thisArg, …args)` that the site's memo proves
                    // reaches `%Function.prototype.call%` on this very `f`
                    // (`FnCallMemo`): the native call sequence calls `f`
                    // itself with `this` the first argument (as x86-64's),
                    // its slow path the interpreter's call of the op (which
                    // refills the memo and points the site at `f`).
                    // Anything else is the general path below, nothing
                    // done yet.
                    let general = a.new_label();
                    super::a64_forin::emit_fncall_check(&mut a, recv, site, general);
                    emit_native_call(
                        &mut a,
                        l,
                        (op, n_regs),
                        (dst, recv, Some(this), rest),
                        (site, h.call_method, cache),
                        thrown,
                        None,
                        (None, false, None),
                    )?;
                    a.b(after);
                    a.bind(general);
                }
                if let Some(kind) = super::direct_call::kind_of(key, args.len()) {
                    // `Array.isArray(x)`, `Object.hasOwn(o, k)`,
                    // `o.hasOwnProperty(k)`, …: a static built-in (or that
                    // prototype method) the site proves, computed directly
                    // (`a64_direct`).
                    let (body, with_recv) = super::direct_call::body_kind(kind);
                    let mut argv: Vec<crate::nbvm::Reg> = Vec::with_capacity(args.len() + 1);
                    if with_recv {
                        argv.push(recv);
                    }
                    argv.extend_from_slice(args);
                    super::a64_direct::emit_site(
                        &mut a,
                        (l, h),
                        &super::a64_direct::Call {
                            guard: kind,
                            kind: body,
                            dst,
                            recv,
                            args: &argv,
                        },
                        ms,
                        after,
                        &super::a64_direct::Body {
                            walk: &walk,
                            chain: &chain_ways,
                        },
                    );
                }
                let other_recv = a.new_label();
                let interp_call = a.new_label();
                let skip = sites.call_skips.get(next_cmethod - 1)?.get() as u64;
                if matches!(key.as_str(), "get" | "set" | "has" | "add" | "delete")
                    && (1..=2).contains(&args.len())
                {
                    // `m.get(k)`, `s.add(v)`, …: on a `Map`/`Set` cell, the
                    // site's memo of that collection method served in one
                    // helper call (`jit_helper_coll_call`, which runs no
                    // code), else the interpreter's call.
                    let other = a.new_label();
                    a.ldr(9, REGS, slot(recv));
                    walk(&mut a, other);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.coll_disc));
                    a.b_cond(Cond::Ne, other);
                    // (With no call at all first, `a64_coll`.)
                    if let (Some(c), Some((kind, k, v))) =
                        (l.coll.as_ref(), super::a64_coll::Kind::of(key, args))
                    {
                        let lean = a.new_label();
                        super::a64_coll::emit(
                            &mut a,
                            l,
                            c,
                            h,
                            kind,
                            (None, recv, k, v, dst),
                            ms,
                            (lean, after),
                            has_memo.then(|| memo_plan.get(pc).copied().unwrap_or(0)),
                        );
                        a.bind(lean);
                    }
                    a.mov(0, CTX);
                    a.mov(1, REGS);
                    a.mov_imm(2, n_regs as u64);
                    a.mov_wide(3, core::ptr::from_ref(op) as u64);
                    a.mov_wide(4, cache);
                    a.mov_imm(5, 0);
                    a.call_abs(h.coll_call);
                    a.cbz(0, after);
                    a.b(other_recv);
                    a.bind(other);
                }
                // (A site whose lookup found no VM closure lately, or whose
                // receiver was no plain object: the interpreter's call,
                // counting down to the next try. Tested first: only a
                // hosted run sets the count.)
                let try_lookup = a.new_label();
                a.mov_wide(13, skip);
                a.ldrb(10, 13, 0);
                a.cbz(10, try_lookup);
                a.sub_imm(10, 10, 1);
                a.strb(10, 13, 0);
                a.b(interp_call);
                a.bind(try_lookup);
                a.ldrb(10, CTX, i64::from(l.hosted));
                a.cbz(10, general);
                a.ldr(9, REGS, slot(recv));
                walk(&mut a, other_recv);
                chain_ways(&mut a, ms, (decode, other_recv, lookup));
                emit_native_call(
                    &mut a,
                    l,
                    (op, n_regs),
                    (dst, recv, Some(recv), args),
                    (site, h.call_method, cache),
                    thrown,
                    None,
                    (Some((decode, general)), false, None),
                )?;
                a.b(after);
                // The lookup's miss: the helper's, with the method (a VM
                // closure) left on the native stack.
                a.bind(lookup);
                a.sub_imm(SP, SP, 16);
                a.mov(0, CTX);
                a.ldr(1, REGS, slot(recv));
                a.mov_imm(2, ms);
                a.mov_sp(3, SP);
                a.call_abs(h.method_info);
                a.ldr(9, SP, 0);
                a.add_imm(SP, SP, 16);
                let found = a.new_label();
                a.mov_imm(10, u64::MAX);
                a.cmp(0, 10);
                a.b_cond(Cond::Ne, found);
                a.mov_wide(13, skip);
                a.mov_imm(10, u64::from(CALL_SKIP));
                a.strb(10, 13, 0);
                a.b(general);
                a.bind(found);
                a.b(decode);
                // Any other receiver (a primitive, an array, a collection,
                // an exotic object): the interpreter's call, with no call
                // site to fill (no way of the sequence is tried for it).
                // (Its next calls skip the walk too, as above.)
                a.bind(other_recv);
                a.mov_wide(13, skip);
                a.mov_imm(10, u64::from(CALL_SKIP));
                a.strb(10, 13, 0);
                a.bind(interp_call);
                a.mov(0, CTX);
                a.mov(1, REGS);
                a.mov_imm(2, n_regs as u64);
                a.mov_wide(3, core::ptr::from_ref(op) as u64);
                a.mov_wide(4, cache);
                // (`f.call(…)`: with the call site, whose `FnCallMemo` the
                // helper fills for the `hasOwnProperty.call` test above.)
                if key == "call" {
                    a.mov_wide(5, site);
                } else {
                    a.mov_imm(5, 0);
                }
                a.call_abs(h.call_method);
                a.cbnz(0, thrown);
                a.bind(after);
            }
            Op::StrEqConst {
                dst,
                src,
                ref lit,
                kind,
            } if l.str.is_some() && lit.len() <= crate::rope::SMALL_CAP => {
                // `v === 'lit'` (`!==`, `==`, `!=`): a string compared
                // inline (`a64_str::eq_const`), for `===` a non-string
                // unequal; anything else the interpreter's op. Tested by
                // the `JumpIfFalse` right after: each answer, once stored,
                // goes straight to that test's successor.
                let s = l.str.as_ref()?;
                let neg = kind & crate::nbvm::STR_EQ_NEGATE != 0;
                let loose = kind & crate::nbvm::STR_EQ_LOOSE != 0;
                let (eq, ne, slow, done) =
                    (a.new_label(), a.new_label(), a.new_label(), a.new_label());
                super::a64_str::eq_const(&mut a, (l, s), (src, lit, loose), (eq, ne, slow), &walk);
                let test = test_of(pc, dst);
                for (at, answer) in [(eq, !neg), (ne, neg)] {
                    a.bind(at);
                    a.mov_imm(9, if answer { true_bits } else { false_bits });
                    a.str(9, REGS, slot(dst));
                    match test {
                        Some(target) => branch_on(&mut a, pc + 1, answer, target),
                        None => a.b(done),
                    }
                }
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            Op::PlainPrims { dst, ref regs } if l.str.is_some() => {
                // `true` when no checked register holds a heap value;
                // `false` at the first that is no string cell (an object, a
                // BigInt, a Symbol: `plain_prim` is false for it); a string
                // cell is the interpreter's (as the x86-64 tier's).
                let slow = a.new_label();
                let done = a.new_label();
                let not_plain = a.new_label();
                let mut seen: Vec<u16> = Vec::new();
                let mut heaps = Vec::new();
                for &r in regs {
                    if seen.contains(&r) {
                        continue;
                    }
                    seen.push(r);
                    let heap = a.new_label();
                    a.ldr(9, REGS, slot(r));
                    a.mov_imm(10, NanBox::handle(0).to_bits());
                    a.cmp(9, 10);
                    a.b_cond(Cond::Hs, heap);
                    heaps.push(heap);
                }
                a.mov_imm(9, true_bits);
                a.str(9, REGS, slot(dst));
                a.b(done);
                let str_disc = l.str.as_ref().map_or(0, |s| s.cell_str_disc);
                for heap in heaps {
                    // (x9: the register's bits, as its test left them.)
                    a.bind(heap);
                    walk(&mut a, slow);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(str_disc));
                    a.b_cond(Cond::Ne, not_plain);
                    a.b(slow);
                }
                a.bind(not_plain);
                a.mov_imm(9, false_bits);
                a.str(9, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            Op::NewString { dst, .. } | Op::NewBigInt { dst, .. }
                if lit_word.get(pc).copied().flatten().is_some() =>
            {
                // A literal: the cell its word holds, one load; the first
                // evaluation (or the first after a compaction emptied the
                // word) fills it out of line (`jit_helper_lit_string`).
                let i = lit_word.get(pc).copied().flatten()?;
                let slow = a.new_label();
                let done = a.new_label();
                a.mov_imm(10, sites.lits.word_addr(i));
                a.ldr(9, 10, 0);
                a.cbz(9, slow);
                a.str(9, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                a.mov(0, CTX);
                a.mov(1, REGS);
                a.mov_imm(2, n_regs as u64);
                a.mov_wide(3, core::ptr::from_ref(op) as u64);
                a.mov_imm(4, alloc::rc::Rc::as_ptr(&sites.lits) as u64);
                a.mov_imm(5, i as u64);
                a.call_abs(h.lit_string);
                a.bind(done);
            }
            Op::CheckTdz { src } => {
                // Nothing unless the binding is still uninitialized (then the
                // interpreter's op throws).
                let fine = a.new_label();
                a.ldr(9, REGS, slot(src));
                a.mov_imm(10, NanBox::tdz().to_bits());
                a.cmp(9, 10);
                a.b_cond(Cond::Ne, fine);
                exec_op(&mut a, pc);
                a.bind(fine);
            }
            Op::RequireObjectCoercible { src, .. } => {
                // Nothing unless the value reads as `undefined` or `null`
                // (`QNAN | 1, 2, 5, 6, 7`: not `false`/`true`, `| 3, 4`).
                let fine = a.new_label();
                a.ldr(9, REGS, slot(src));
                a.mov_imm(10, QNAN);
                a.sub(10, 9, 10);
                a.cmp_imm(10, 7);
                a.b_cond(Cond::Hi, fine);
                a.cmp_imm(10, 3);
                a.b_cond(Cond::Eq, fine);
                a.cmp_imm(10, 4);
                a.b_cond(Cond::Eq, fine);
                exec_op(&mut a, pc);
                a.bind(fine);
            }
            Op::LoadGlobal { dst, .. } | Op::StoreGlobal { src: dst, .. } => {
                // Through the site's `[epoch, address]` pair while the global
                // binding epoch is the noted one; else a fresh address from
                // the helper, else the interpreter's op.
                let fetch = a.new_label();
                let hit = a.new_label();
                let slow = a.new_label();
                let done = a.new_label();
                a.mov_imm(11, cache);
                a.ldr(12, 11, 0);
                a.ldr(13, 11, 8);
                a.mov_imm(10, l.global_epoch);
                a.ldr(10, 10, 0);
                a.cmp(10, 12);
                a.b_cond(Cond::Ne, fetch);
                a.cbz(13, fetch);
                a.bind(hit);
                if matches!(op, Op::LoadGlobal { .. }) {
                    a.ldr(9, 13, 0);
                    a.str(9, REGS, slot(dst));
                } else {
                    a.ldr(9, REGS, slot(dst));
                    a.str(9, 13, 0);
                    // A global `var`'s write goes to the global object's
                    // property too (`crate::nbvm::global_mirror`): at the
                    // target validated with the binding's address (none:
                    // `0`); a heap handle, which needs the write barrier,
                    // through the helper (else the interpreter's op).
                    if let Op::StoreGlobal { cache: c, .. } = op
                        && c.jit.on()
                    {
                        let handle = a.new_label();
                        a.mov_imm(11, c.jit.ptr_addr() as u64);
                        a.ldr(11, 11, 0);
                        a.cbz(11, done);
                        a.mov_imm(10, NanBox::handle(0).to_bits());
                        a.cmp(9, 10);
                        a.b_cond(Cond::Hs, handle);
                        a.str(9, 11, 0);
                        a.b(done);
                        a.bind(handle);
                        a.mov(0, CTX);
                        a.mov_imm(1, core::ptr::from_ref(op) as u64);
                        a.mov(2, 9);
                        a.call_abs(h.global_mirror);
                        a.cbz(0, done);
                        exec_op(&mut a, pc);
                    }
                }
                a.b(done);
                a.bind(fetch);
                // The epoch noted *before* validating (`x10`, as checked
                // above), the address emptied meanwhile: the helper lists a
                // write address for the minor collector under the epoch it
                // reads (`crate::env::WriteLog`), which must not be older
                // than the one the site then holds it under.
                a.mov_imm(11, cache);
                a.str(10, 11, 0);
                a.mov_imm(12, 0);
                a.str(12, 11, 8);
                a.mov(0, CTX);
                a.mov_imm(1, core::ptr::from_ref(op) as u64);
                a.call_abs(h.global_ref);
                a.cbz(0, slow);
                a.mov(13, 0);
                a.mov_imm(11, cache);
                a.str(13, 11, 8);
                a.b(hit);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            Op::GetKey { dst, obj, key } => {
                // A plain array's present element at an integer index inline;
                // anything else is the helper.
                let miss = a.new_label();
                let done = a.new_label();
                // (`o[k]` in a compiled `for-in` over `o`, `k` its key: the
                // slot its liveness check found, `a64_forin`.)
                if let Some(lp) = sites.forin.key_loop(key) {
                    super::a64_forin::emit_get(&mut a, l, (dst, obj, key), fi_memo(lp.site), done);
                }
                let not_arr = a.new_label();
                let typed_or_miss = if l.typed.is_some() { not_arr } else { miss };
                // An array with side-table state whose present elements are
                // still its own plain data properties (named properties, a
                // sparse length, an integrity mark, an explicit prototype:
                // only the host-indices bit, `cell::ARRAY_SIDE_HOST_INDICES`,
                // says otherwise; a queue-mode one reads as empty here, a
                // miss) is read too, as on x86-64 (`p_array_read_plain`): by
                // a site with no way, past its family checks; by one with a
                // way, after them (its way proves no side state to the
                // others, so it is not filled).
                let way = rc.site(pc);
                let plain = a.new_label();
                let read = a.new_label();
                let side_reads = side_reads_enabled();
                a.ldr(9, REGS, slot(obj));
                super::a64_recv::emit(&mut a, way, &mut |a: &mut A64Assembler| {
                    walk(a, miss);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.cell_array_disc));
                    a.b_cond(Cond::Ne, typed_or_miss);
                    a.ldrb(10, 14, i64::from(l.off_arr_side));
                    match (side_reads, way) {
                        (true, Some(_)) => a.cbnz(10, plain),
                        (true, None) => a.tbnz(10, HOST_INDICES_BIT, miss),
                        (false, _) => a.cbnz(10, typed_or_miss),
                    }
                });
                array_elems(&mut a);
                a.bind(read);
                a.ldr(10, REGS, slot(key));
                a.and(11, 10, QNAN_R);
                a.cmp(11, QNAN_R);
                a.b_cond(Cond::Eq, miss);
                a.fmov_from_x(0, 10);
                a.fcvtzs(11, 0);
                a.scvtf(1, 11);
                a.fcmp(0, 1);
                a.b_cond(Cond::Ne, miss);
                a.cmp(11, 12);
                a.b_cond(Cond::Hs, miss); // (also a negative index)
                a.ldr_idx(0, 13, 11);
                a.mov_imm(10, hole_bits);
                a.cmp(0, 10);
                a.b_cond(Cond::Eq, miss);
                a.str(0, REGS, slot(dst));
                a.b(done);
                if side_reads && way.is_some() {
                    a.bind(plain);
                    a.tbnz(10, HOST_INDICES_BIT, miss);
                    array_elems(&mut a);
                    a.b(read);
                }
                a.bind(not_arr);
                if l.typed.is_some() {
                    // A typed-array view's element (`x0` = its Number), by
                    // the body's shared typed-read routine.
                    a.ldr(1, REGS, slot(key));
                    a.bl(typed_get_sub);
                    a.cbnz(2, miss);
                    a.str(0, REGS, slot(dst));
                    a.b(done);
                }
                a.bind(miss);
                a.mov(0, CTX);
                a.ldr(1, REGS, slot(obj));
                a.ldr(2, REGS, slot(key));
                {
                    note_site(&mut a, op);
                    a.call_abs(h.get_elem)
                };
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.str(0, REGS, slot(dst));
                a.bind(done);
            }
            Op::SetKey { obj, key, src } | Op::SetKeyStrict { obj, key, src } => {
                // A plain array's present element at an integral in-bounds
                // index, overwritten in place when the write barrier has
                // nothing to do (as the x86-64 tier's: a non-handle value; or
                // no incremental marking, and a young container, one its next
                // minor collection rescans whole, or an old target). Anything
                // else is the helper's.
                let miss = a.new_label();
                let done = a.new_label();
                let no_barrier = a.new_label();
                let old = crate::gc::OLD_AGE;
                let not_arr = a.new_label();
                a.ldr(9, REGS, slot(obj));
                array_site(
                    &mut a,
                    rc.site(pc),
                    (miss, if l.typed.is_some() { not_arr } else { miss }),
                );
                // The barrier (x0..x3 scratch; x12/x13/x14 kept).
                a.ldr(8, REGS, slot(src));
                a.mov_imm(0, NanBox::handle(0).to_bits());
                a.cmp(8, 0);
                a.b_cond(Cond::Lo, no_barrier);
                a.ldr(1, CTX, i64::from(l.realm));
                a.ldrb(2, 1, i64::from(l.marking));
                a.cbnz(2, miss);
                a.ldrb(2, 14, i64::from(l.off_slot_age));
                a.cmp_imm(2, i64::from(old));
                a.b_cond(Cond::Lo, no_barrier);
                a.ldrb(2, 14, i64::from(l.off_slot_dirty));
                a.mov_imm(3, u64::from(crate::heap::JIT_DIRTY_WHOLE));
                a.tst(2, 3);
                a.b_cond(Cond::Ne, no_barrier);
                // The target (rooted: the value being stored): its age.
                a.ldr(2, 1, i64::from(l.heap_ptr));
                a.ldr(3, 1, i64::from(l.heap_len));
                a.mov_w(0, 8);
                a.cmp(0, 3);
                a.b_cond(Cond::Hs, miss);
                emit_slot_addr(&mut a, l, (0, 0, 2, 3));
                a.ldrb(2, 0, i64::from(l.off_slot_age));
                a.cmp_imm(2, i64::from(old));
                a.b_cond(Cond::Lo, miss);
                a.bind(no_barrier);
                // The index: an integral Number below the length.
                a.ldr(10, REGS, slot(key));
                a.and(11, 10, QNAN_R);
                a.cmp(11, QNAN_R);
                a.b_cond(Cond::Eq, miss);
                a.fmov_from_x(0, 10);
                a.fcvtzs(11, 0);
                a.scvtf(1, 11);
                a.fcmp(0, 1);
                a.b_cond(Cond::Ne, miss);
                a.cmp(11, 12);
                a.b_cond(Cond::Hs, miss); // (also a negative index)
                // Over no hole (an own data element, so no setter can run).
                a.ldr_idx(10, 13, 11);
                a.mov_imm(15, hole_bits);
                a.cmp(10, 15);
                a.b_cond(Cond::Eq, miss);
                a.str_idx(8, 13, 11);
                a.b(done);
                a.bind(not_arr);
                if l.typed.is_some() {
                    // A typed-array view's element, from a Number (any other
                    // value's `ToNumber` is the helper's).
                    a.ldr(8, REGS, slot(src));
                    a.and(2, 8, QNAN_R);
                    a.cmp(2, QNAN_R);
                    a.b_cond(Cond::Eq, miss);
                    a.ldr(1, REGS, slot(key));
                    a.bl(typed_set_sub);
                    a.cbz(2, done);
                }
                a.bind(miss);
                a.mov(0, CTX);
                a.ldr(1, REGS, slot(obj));
                a.ldr(2, REGS, slot(key));
                a.ldr(3, REGS, slot(src));
                a.mov_imm(4, u64::from(matches!(op, Op::SetKeyStrict { .. })));
                {
                    note_site(&mut a, op);
                    a.call_abs(h.set_elem)
                };
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.bind(done);
            }
            Op::ArrayLen { dst, arr } => {
                let miss = a.new_label();
                let done = a.new_label();
                let not_array = a.new_label();
                let got = a.new_label();
                a.ldr(9, REGS, slot(arr));
                array_site(&mut a, rc.site(pc), (miss, not_array));
                a.bind(got);
                a.scvtf(0, 12);
                a.str_d(0, REGS, slot(dst));
                // `while (q.length)`: the test right after, on the length
                // just read (falsy exactly when zero), straight to either
                // of its successors; the helper's answer reaches the test.
                match test_of(pc, dst) {
                    Some(target) if super::len_branch_enabled() => {
                        let falsy = a.new_label();
                        a.cbz(12, falsy);
                        branch_on(&mut a, pc + 1, true, target);
                        a.bind(falsy);
                        branch_on(&mut a, pc + 1, false, target);
                    }
                    _ => a.b(done),
                }
                a.bind(not_array);
                // A string's memoized `.length` (`a64_str::len`).
                if let Some(s) = &l.str {
                    super::a64_str::len(&mut a, l, s, (miss, got));
                }
                // A typed array's `.length`.
                if let Some(t) = &l.typed {
                    typed_len(&mut a, t, miss);
                    a.b(got);
                }
                a.bind(miss);
                a.mov(0, CTX);
                a.ldr(1, REGS, slot(arr));
                {
                    note_site(&mut a, op);
                    a.call_abs(h.array_len)
                };
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.str(0, REGS, slot(dst));
                a.bind(done);
            }
            Op::Not { dst, a: src } => {
                // `!b` of a boolean inline, and of what `truthy_br` decides
                // inline, else ToBoolean by the helper.
                let to_true = a.new_label();
                let to_false = a.new_label();
                let store = a.new_label();
                a.ldr(1, REGS, slot(src));
                a.mov_imm(9, false_bits);
                a.cmp(1, 9);
                a.b_cond(Cond::Eq, to_true);
                a.mov_imm(10, true_bits);
                a.cmp(1, 10);
                a.b_cond(Cond::Eq, to_false);
                truthy_br(&mut a, (to_false, to_true));
                a.bind(to_false);
                a.mov_imm(9, false_bits);
                a.b(store);
                a.bind(to_true);
                a.mov_imm(9, true_bits);
                a.bind(store);
                a.str(9, REGS, slot(dst));
            }
            Op::Neg { dst, a: src } | Op::Step { dst, src, .. } | Op::ToNumeric { dst, src } => {
                let slow = a.new_label();
                let done = a.new_label();
                a.ldr(9, REGS, slot(src));
                a.and(11, 9, QNAN_R);
                a.cmp(11, QNAN_R);
                a.b_cond(Cond::Eq, slow);
                match *op {
                    Op::Neg { .. } | Op::Step { .. } => {
                        a.fmov_from_x(0, 9);
                        match *op {
                            Op::Neg { .. } => a.fneg(0, 0),
                            Op::Step { dec, .. } => {
                                a.fmov_imm8(1, 0x70); // 1.0
                                if dec {
                                    a.fsub(0, 0, 1);
                                } else {
                                    a.fadd(0, 0, 1);
                                }
                            }
                            _ => {}
                        }
                        let nan = a.new_label();
                        a.fcmp(0, 0);
                        a.b_cond(Cond::Vs, nan);
                        a.str_d(0, REGS, slot(dst));
                        a.b(done);
                        a.bind(nan);
                        a.mov_imm(9, CANONICAL_NAN);
                        a.str(9, REGS, slot(dst));
                    }
                    _ => a.str(9, REGS, slot(dst)),
                }
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            Op::ValueBin {
                dst,
                op: vb @ 1..=6,
                a: ra,
                b: rb,
            } => {
                // Two integral Numbers: the 32-bit operation on their ToInt32
                // (exact below 2^63, where an integral double's low 32 bits
                // are its ToInt32). (A constant `b` the op right before
                // loaded, `x | 0`, is taken as it is: `const_int`.)
                let slow = a.new_label();
                let done = a.new_label();
                let kb = const_int(pc, rb);
                a.ldr(9, REGS, slot(ra));
                if kb.is_some() {
                    a.and(11, 9, QNAN_R);
                    a.cmp(11, QNAN_R);
                    a.b_cond(Cond::Eq, slow);
                    a.fmov_from_x(0, 9);
                } else {
                    a.ldr(10, REGS, slot(rb));
                    both_numbers(&mut a, slow);
                }
                a.fcvtzs(11, 0);
                a.scvtf(2, 11);
                a.fcmp(0, 2);
                a.b_cond(Cond::Ne, slow);
                // (Within ±2^53: `fcvtzs` saturates, and a saturated
                // result can convert back equal, as 2^63 does.)
                a.mov_imm(15, 1 << 53);
                a.add(14, 11, 15);
                a.mov_imm(15, 1 << 54);
                a.cmp(14, 15);
                a.b_cond(Cond::Hi, slow);
                if let Some(k) = kb {
                    a.mov_imm(12, k as u64);
                } else {
                    a.fcvtzs(12, 1);
                    a.scvtf(2, 12);
                    a.fcmp(1, 2);
                    a.b_cond(Cond::Ne, slow);
                    // (Within ±2^53: `fcvtzs` saturates, and a saturated
                    // result can convert back equal, as 2^63 does.)
                    a.mov_imm(15, 1 << 53);
                    a.add(14, 12, 15);
                    a.mov_imm(15, 1 << 54);
                    a.cmp(14, 15);
                    a.b_cond(Cond::Hi, slow);
                }
                match vb {
                    1 => a.and_w(11, 11, 12),
                    2 => a.orr_w(11, 11, 12),
                    3 => a.eor_w(11, 11, 12),
                    4 => a.lsl_w(11, 11, 12),
                    5 => a.asr_w(11, 11, 12),
                    _ => a.lsr_w(11, 11, 12),
                }
                if vb != 6 {
                    a.sxtw(11, 11);
                }
                a.scvtf(0, 11);
                a.str_d(0, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                a.mov(0, CTX);
                a.mov(1, 9);
                if kb.is_some() {
                    a.ldr(2, REGS, slot(rb));
                } else {
                    a.mov(2, 10);
                }
                a.mov_imm(3, u64::from(vb));
                {
                    note_site(&mut a, op);
                    a.call_abs(h.value_bin)
                };
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.str(0, REGS, slot(dst));
                a.bind(done);
            }
            Op::Mod { dst, a: ra, b: rb } => {
                // Integral `a >= 0`, `b > 0` below 2^53: the integer
                // remainder (exact, and never `-0`); else the interpreter.
                // (A positive constant `b` the op right before loaded, `x %
                // 7`, is taken as it is: `const_int`.)
                let slow = a.new_label();
                let done = a.new_label();
                let kb = const_int(pc, rb).filter(|&k| k > 0);
                a.ldr(9, REGS, slot(ra));
                if kb.is_some() {
                    a.and(11, 9, QNAN_R);
                    a.cmp(11, QNAN_R);
                    a.b_cond(Cond::Eq, slow);
                    a.fmov_from_x(0, 9);
                } else {
                    a.ldr(10, REGS, slot(rb));
                    both_numbers(&mut a, slow);
                }
                a.fcvtzs(11, 0);
                a.scvtf(2, 11);
                a.fcmp(0, 2);
                a.b_cond(Cond::Ne, slow);
                if let Some(k) = kb {
                    // (Within 0..2^53, which also rules out a negative
                    // dividend, as below: `fcvtzs` saturates, and a
                    // saturated result can convert back equal, as 2^63
                    // does.)
                    a.lsr_imm(14, 11, 53);
                    a.cbnz(14, slow);
                    a.mov_imm(12, k as u64);
                } else {
                    // (Within ±2^53: `fcvtzs` saturates, and a saturated
                    // result can convert back equal, as 2^63 does.)
                    a.mov_imm(15, 1 << 53);
                    a.add(14, 11, 15);
                    a.mov_imm(15, 1 << 54);
                    a.cmp(14, 15);
                    a.b_cond(Cond::Hi, slow);
                    a.fcvtzs(12, 1);
                    a.scvtf(2, 12);
                    a.fcmp(1, 2);
                    a.b_cond(Cond::Ne, slow);
                    // (Within ±2^53: `fcvtzs` saturates, and a saturated
                    // result can convert back equal, as 2^63 does.)
                    a.mov_imm(15, 1 << 53);
                    a.add(14, 12, 15);
                    a.mov_imm(15, 1 << 54);
                    a.cmp(14, 15);
                    a.b_cond(Cond::Hi, slow);
                    a.tbnz(11, 63, slow);
                    a.cmp_imm(12, 0);
                    a.b_cond(Cond::Le, slow);
                }
                // (A -0 dividend converts to 0 but its result is -0.)
                a.tbnz(9, 63, slow);
                a.sdiv(13, 11, 12);
                a.msub(11, 13, 12, 11);
                a.scvtf(0, 11);
                a.str_d(0, REGS, slot(dst));
                a.b(done);
                a.bind(slow);
                a.mov(0, CTX);
                a.mov(1, 9);
                if kb.is_some() {
                    a.ldr(2, REGS, slot(rb));
                } else {
                    a.mov(2, 10);
                }
                a.mov_imm(3, u64::from(crate::nbvm::GA_MOD));
                {
                    note_site(&mut a, op);
                    a.call_abs(h.arith)
                };
                a.mov_imm(9, throw_bits);
                a.cmp(0, 9);
                a.b_cond(Cond::Eq, thrown);
                a.str(0, REGS, slot(dst));
                a.bind(done);
            }
            Op::NewBox { dst } => {
                // A captured variable's binding cell, from the heap's free
                // list when no incremental marking runs: exactly
                // `Heap::alloc`'s free-list path over
                // `Cell::Box(undefined)` (the x86-64 tier's `p_alloc_box`);
                // else the interpreter's op.
                let slow = a.new_label();
                let done = a.new_label();
                a.ldr(11, CTX, i64::from(l.realm));
                a.ldrb(10, 11, i64::from(l.marking));
                a.cbnz(10, slow);
                // The free list's last slot: x2 = its index, x14 = it.
                a.ldr(12, 11, i64::from(l.free_len));
                a.cbz(12, slow);
                a.sub_imm(12, 12, 1);
                a.ldr(13, 11, i64::from(l.free_ptr));
                a.add_shifted(13, 13, 12, Shift::Lsl, 2);
                a.ldr_w(2, 13, 0);
                a.str(12, 11, i64::from(l.free_len));
                a.ldr(12, 11, i64::from(l.heap_allocs));
                a.add_imm(12, 12, 1);
                a.str(12, 11, i64::from(l.heap_allocs));
                a.ldr(12, 11, i64::from(l.heap_ptr));
                emit_slot_addr(&mut a, l, (14, 2, 12, 13));
                // `Cell::Box(undefined)`.
                a.mov_imm(10, u64::from(l.box_disc));
                a.strb(10, 14, i64::from(l.off_cell_tag));
                a.mov_imm(10, NanBox::undefined().to_bits());
                a.str(10, 14, i64::from(l.off_box_val));
                // The slot: its generation stays; age 0, occupied.
                super::a64_obj::emit_slot_marks(&mut a, l);
                // NanBox::handle(generation << 32 | index).
                a.ldrh(10, 14, i64::from(l.off_slot_gen));
                a.mov_imm(0, NanBox::handle(0).to_bits());
                a.orr(0, 0, 2);
                a.add_shifted(0, 0, 10, Shift::Lsl, 32);
                a.str(0, REGS, slot(dst));
                // (The box in hand: its way, for the `CellSet`s after.)
                if let Some(w) = rc.site(pc).filter(|w| w.fill) {
                    a.mvn(11, 0);
                    a.str(11, FP, w.key);
                    a.str(14, FP, w.key + 8);
                }
                a.b(done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            Op::CellSet { cell, src } => {
                // A `Cell::Box`'s value, or a one-element array cell's
                // present element, overwritten in place when the write
                // barrier has nothing to do for it (as `vm_cell_set` and
                // the x86-64 tier's inline store); anything else is the
                // interpreter's op.
                let miss = a.new_label();
                let done = a.new_label();
                let not_box = a.new_label();
                a.ldr(9, REGS, slot(cell));
                // (A box its way holds: no walk, and the barrier's only
                // when the value is a handle, `a64_recv::Family::Cell`.)
                if let Some(w) = rc.site(pc).filter(|w| w.check) {
                    let walked = a.new_label();
                    let put = a.new_label();
                    a.ldr(10, FP, w.key);
                    a.mvn(11, 9);
                    a.cmp(10, 11);
                    a.b_cond(Cond::Ne, walked);
                    a.ldr(14, FP, w.key + 8);
                    a.ldr(8, REGS, slot(src));
                    a.mov_imm(10, NanBox::handle(0).to_bits());
                    a.cmp(8, 10);
                    a.b_cond(Cond::Lo, put);
                    a.ldr(11, CTX, i64::from(l.realm));
                    a.ldr(12, 11, i64::from(l.heap_ptr));
                    a.ldr(13, 11, i64::from(l.heap_len));
                    super::a64_coll::barrier(&mut a, l, (8, 14), miss);
                    a.bind(put);
                    a.str(8, 14, i64::from(l.off_box_val));
                    a.b(done);
                    a.bind(walked);
                }
                walk(&mut a, miss);
                a.ldr(8, REGS, slot(src));
                super::a64_coll::barrier(&mut a, l, (8, 14), miss);
                a.ldrb(10, 14, i64::from(l.off_cell_tag));
                a.cmp_imm(10, i64::from(l.box_disc));
                a.b_cond(Cond::Ne, not_box);
                if let Some(w) = rc.site(pc).filter(|w| w.fill) {
                    // (`x9` the barrier's.)
                    a.ldr(11, REGS, slot(cell));
                    a.mvn(11, 11);
                    a.str(11, FP, w.key);
                    a.str(14, FP, w.key + 8);
                }
                a.str(8, 14, i64::from(l.off_box_val));
                a.b(done);
                a.bind(not_box);
                array(&mut a, miss);
                a.cbz(12, miss);
                a.ldr(0, 13, 0);
                a.mov_imm(10, hole_bits);
                a.cmp(0, 10);
                a.b_cond(Cond::Eq, miss);
                a.str(8, 13, 0);
                a.b(done);
                a.bind(miss);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            Op::CellGet { dst, cell } => {
                // A `Cell::Box`'s value, or a one-element array cell's present
                // element, inline; anything else is the interpreter's op.
                let miss = a.new_label();
                let done = a.new_label();
                let not_box = a.new_label();
                let got = a.new_label();
                a.ldr(9, REGS, slot(cell));
                // (Through the box's way: `a64_recv::Family::Cell`.)
                super::a64_recv::emit(&mut a, rc.site(pc), &mut |a: &mut A64Assembler| {
                    walk(a, miss);
                    a.ldrb(10, 14, i64::from(l.off_cell_tag));
                    a.cmp_imm(10, i64::from(l.box_disc));
                    a.b_cond(Cond::Ne, not_box);
                });
                a.ldr(0, 14, i64::from(l.off_box_val));
                a.b(got);
                a.bind(not_box);
                array(&mut a, miss);
                a.cbz(12, miss);
                a.ldr(0, 13, 0);
                a.mov_imm(10, hole_bits);
                a.cmp(0, 10);
                a.b_cond(Cond::Eq, miss);
                a.bind(got);
                a.str(0, REGS, slot(dst));
                a.b(done);
                a.bind(miss);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            // `OrdinaryCallBindThis` with no reader (as the x86-64 tier's
            // lowering): the bound `this` (the running realm's global
            // `this`, or a `ToObject` wrapper) is unobservable when no other
            // op names the register, so nothing is computed.
            Op::BindThis { this }
                if !ops
                    .iter()
                    .enumerate()
                    .any(|(i, o)| i != pc && crate::bytecode::op_mentions_reg(o, this)) => {}
            Op::BindThis { this } => {
                // An ordinary object is its own `this`: nothing to do. Anything
                // else is the interpreter's op.
                let slow = a.new_label();
                let done = a.new_label();
                a.ldr(9, REGS, slot(this));
                walk(&mut a, slow);
                a.ldrb(10, 14, i64::from(l.off_cell_tag));
                a.cmp_imm(10, i64::from(l.cell_object_disc));
                a.b_cond(Cond::Eq, done);
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            // A compiled `for-in`'s `EnumKeys` (`a64_forin`): through its
            // site, which keeps the key list's slot table.
            Op::EnumKeys { dst, obj }
                if sites.forin.site_at.get(pc).copied().flatten().is_some() =>
            {
                let s = sites.forin.site_at.get(pc).copied().flatten()?;
                // The table the site holds, when it still is the object's:
                // its array, with no call.
                let done = a.new_label();
                super::a64_forin::emit_enum_hit(
                    &mut a,
                    l,
                    (dst, obj, sites.forin.site_addr(s)?),
                    &walk,
                    done,
                );
                a.mov(0, CTX);
                a.mov(1, REGS);
                a.mov_imm(2, n_regs as u64);
                a.mov_wide(3, core::ptr::from_ref(op) as u64);
                a.mov_wide(4, sites.forin.site_addr(s)?);
                a.mov_imm(5, 0);
                a.call_abs(h.enum_keys);
                a.cbnz(0, thrown);
                a.bind(done);
            }
            // Its key read `cur = arr[i]`: the table's key `i`.
            Op::GetElem { dst, .. } if sites.forin.read_at.get(pc).copied().flatten().is_some() => {
                let lp = sites.forin.read_at.get(pc).copied().flatten()?;
                let done = a.new_label();
                super::a64_forin::emit_key_read(
                    &mut a,
                    (dst, sites.forin.site_addr(lp.site)?, lp),
                    done,
                );
                exec_op(&mut a, pc);
                a.bind(done);
            }
            // Its liveness check `cur in obj`.
            Op::Relational {
                dst,
                instanceof: false,
                a: key,
                b: obj,
            } if l.str.is_some() && sites.forin.key_loop(key).is_some_and(|lp| lp.obj == obj) => {
                let lp = sites.forin.key_loop(key)?;
                let (slow, done) = (a.new_label(), a.new_label());
                super::a64_forin::emit_in(
                    &mut a,
                    (l, h),
                    (dst, key, obj),
                    (sites.forin.site_addr(lp.site)?, lp, fi_memo(lp.site)),
                    (slow, done),
                    &walk,
                    l.str.as_ref()?.str_special,
                );
                a.bind(slow);
                exec_op(&mut a, pc);
                a.bind(done);
            }
            _ => exec_op(&mut a, pc),
        }
    }
    // Falling off the end.
    a.set_pre_call(None);
    a.bind(labels[n]);
    a.mov_imm(0, NanBox::jit_falloff_bits());
    if !catches.is_empty() || inl.is_some() {
        a.b(epilogue);
    }
    if let Some(s) = &inl_slots {
        // A throw out of an inlined body: its activation ends here (`x0`,
        // the sentinel, kept), then the handlers, if any.
        a.bind(thrown);
        for level in (1..=s.levels).rev() {
            super::a64_inline::emit_leave(&mut a, l, s, level);
        }
    }
    if !catches.is_empty() {
        // A throw: the innermost handler's catch pc (the value bound in
        // its register; the function's own pc), else out with the
        // sentinel.
        a.bind(thrown_on);
        a.mov(0, CTX);
        a.mov(1, REGS);
        a.mov_imm(2, n_regs as u64);
        a.call_abs(h.unwind);
        for &t in &catches {
            a.mov_imm(9, own_pc(t) as u64);
            a.cmp(0, 9);
            a.b_cond(Cond::Eq, labels[t]);
        }
        a.mov_imm(0, throw_bits);
    }
    a.bind(epilogue);
    a.set_base_reg(None);
    a.ldp(COUNT, QNAN_R, SP, 32);
    a.ldp(CTX, REGS, SP, 16);
    a.ldp_post(FP, LR, SP, frame);
    a.ret();
    // The native-call entry (see the function docs): x2 = argc, x3 = argv,
    // x4 = the captures, x5 = `this`.
    let native_at = native.map(|ns| {
        let at = a.pos();
        prologue(&mut a);
        let undef = NanBox::undefined().to_bits();
        a.mov_imm(9, undef);
        for i in 0..ns.n_params.min(n_regs) {
            let missing = a.new_label();
            let next = a.new_label();
            a.cmp_imm(2, i as i64);
            a.b_cond(Cond::Ls, missing);
            a.ldr(10, 3, 8 * i as i64);
            a.str(10, REGS, 8 * i as i64);
            a.b(next);
            a.bind(missing);
            a.str(9, REGS, 8 * i as i64);
            a.bind(next);
        }
        for j in 0..ns.n_caps {
            let r = ns.n_params + j;
            if r < n_regs {
                a.ldr(10, 4, 8 * j as i64);
                a.str(10, REGS, 8 * r as i64);
            }
        }
        let this_at = ns.n_params + ns.n_caps;
        if this_at < n_regs {
            a.str(5, REGS, 8 * this_at as i64);
        }
        // (Only the registers the body may read before it writes them, as
        // x86-64's entry: any other holds a value of the stack, which the
        // collector roots — `prologue::entry_fill`.)
        let fill = if entry_fill_enabled() && !is_async && !is_generator {
            super::prologue::entry_fill(
                ops,
                &|_| false,
                n_regs,
                (this_at + 1).min(n_regs),
                ns.new_target,
            )
        } else {
            alloc::vec![true; n_regs]
        };
        for r in (this_at + 1)..n_regs {
            if fill.get(r).copied().unwrap_or(true) {
                a.str(9, REGS, 8 * r as i64);
            }
        }
        if let Some(nt) = ns.new_target.filter(|&nt| nt < n_regs) {
            a.ldr(10, 3, -8);
            a.str(10, REGS, 8 * nt as i64);
        }
        // The objects made from every argument passed (x2 = argc, x3 =
        // argv, kept on the native stack across the helper calls), each
        // stored over its register once the window is complete: a rest
        // parameter's array over the parameter register the copy above
        // filled, then the `arguments` object over its `undefined`. The
        // helpers never collect or run user code, and the body reads the
        // heap arena afresh from the context wherever it needs it.
        let made = [
            ns.rest.map(|fixed| (fixed, fixed as u64, h.make_rest)),
            ns.arguments
                .map(|(dst, mapped)| (dst, u64::from(mapped), h.make_arguments)),
        ];
        if made.iter().any(Option::is_some) {
            a.stp_pre(2, 3, SP, -16);
            for (k, &(dst, arg, helper)) in made.iter().flatten().enumerate() {
                if k > 0 {
                    a.ldp(2, 3, SP, 0);
                }
                a.mov(0, CTX);
                a.mov(1, 2);
                a.mov(2, 3);
                a.mov_imm(3, arg);
                a.call_abs(helper);
                if dst < n_regs {
                    a.str(0, REGS, 8 * dst as i64);
                }
            }
            a.add_imm(SP, SP, 16);
        }
        // A body that may learn more while compiled callers alone call it
        // polls for its recompilation here (`tierup::ENTRY_POLL`): its
        // countdown (`a64_tierup::TierUp::entry_word`) run out, the helper
        // asks the body (`JitProto::entry_poll`), and this call goes on.
        if super::tierup::ENTRY_POLL.with(core::cell::Cell::get) {
            let go = a.new_label();
            let word = sites.tier.entry_word_addr();
            a.mov_wide(9, word);
            a.ldr(10, 9, 0);
            a.adds_imm(10, 10, -1);
            a.str(10, 9, 0);
            a.b_cond(Cond::Ne, go);
            a.mov(0, CTX);
            a.mov(1, 9);
            a.call_abs(h.entry_poll);
            a.bind(go);
        }
        a.b(labels[0]);
        at
    });
    // The inlined calls' materialization stubs (called).
    if let (Some(p), Some(s)) = (inl, &inl_slots) {
        for (g, &stub) in p.guards.iter().zip(&inl_stubs) {
            let parent = g.parent.and_then(|q| inl_stubs.get(q as usize).copied());
            super::a64_inline::emit_stub(&mut a, l, g, s, (stub, parent));
        }
    }
    if let Some(t) = &l.typed {
        for (entry, write) in [(typed_get_sub, false), (typed_set_sub, true)] {
            let miss = a.new_label();
            let ok = a.new_label();
            a.bind(entry);
            typed_elem(&mut a, t, miss);
            if write {
                // A view over an immutable buffer: the helper's (it throws).
                a.ldrb(2, 14, i64::from(t.off_immutable));
                a.cmp_imm(2, 0);
                a.b_cond(Cond::Ne, miss);
                typed_set(&mut a, ok, miss);
            } else {
                typed_get(&mut a, ok, miss);
            }
            a.bind(ok);
            a.mov_imm(2, 0);
            a.ret();
            a.bind(miss);
            a.mov_imm(2, 1);
            a.ret();
        }
    }
    Some((a.finish()?, native_at))
}

/// The ways of a call site the native call sequence tries (of
/// `CallSite::WAYS`).
/// A `switch` dispatch (`switch_tree::Dispatch`) as one indirect branch:
/// its subject's Number, when it is exactly an integer (`-0` as `0`), indexes
/// a table of `b` instructions placed right after the branch, one per value
/// from `d.min` on; any other value (a fraction, NaN, a non-Number, whose
/// bits are a NaN's, or an integer past the table) goes to the default.
/// Clobbers `x9..x11`, `d0`, `d1`.
fn jump_table(a: &mut A64Assembler, d: &super::switch_tree::Dispatch, labels: &[Label]) {
    let miss = labels[d.default];
    let exact = a.new_label();
    let table = a.new_label();
    a.ldr(9, REGS, slot(d.x));
    a.fmov_from_x(0, 9);
    a.fcvtzs(10, 0);
    a.scvtf(1, 10);
    a.fmov_to_x(11, 1);
    a.cmp(9, 11);
    a.b_cond(Cond::Eq, exact);
    // (Not the same bits: only `-0`, whose integer is `0`, is still one.)
    a.add(11, 9, 9);
    a.cbnz(11, miss);
    a.bind(exact);
    a.mov_imm(11, i64::from(d.min) as u64);
    a.sub(10, 10, 11);
    a.mov_imm(11, d.table.len() as u64);
    a.cmp(10, 11);
    a.b_cond(Cond::Hs, miss);
    a.adr(11, table);
    a.add_shifted(11, 11, 10, Shift::Lsl, 2);
    a.br(11);
    a.bind(table);
    for &t in &d.table {
        a.b(labels[t]);
    }
}

const CALL_WAYS: usize = 4;

/// `CallValue` (`dst = callee(args…)`, `this` undefined) as a **native call
/// sequence**, as the x86-64 tier makes it: the callee identified inline
/// (a VM closure: function id and capture count, the key `CallTarget`s
/// are filled under, and its captures); one of the site's first ways
/// holding that key gives the callee's native-call entry and window size;
/// then, with the depth limits not reached, a single realm, the native
/// stack above `JitStack::sp_limit`, this activation's window on the
/// register stack and room there, the call lays out a native-call header
/// (the previous header, the callee, the realm's mark word, the count,
/// `undefined`) and the arguments at the stack's top, as
/// `jit_tier::enter_native` does, counts the call depth, and enters the
/// callee, which builds its window above them. Anything else — and the
/// first call, which fills the way — is `jit_helper_call_value`, the
/// interpreter's call.
fn emit_call_value(
    a: &mut A64Assembler,
    l: &Layout,
    (op, n_regs): (&Op, usize),
    (dst, callee, this, args): (u16, u16, Option<u16>, &[u16]),
    (site, slow_helper, slow_arg4): (u64, u64, u64),
    thrown: Label,
) -> Option<()> {
    emit_native_call(
        a,
        l,
        (op, n_regs),
        (dst, callee, this, args),
        (site, slow_helper, slow_arg4),
        thrown,
        None,
        (None, false, None),
    )
}

/// `new C(args…)` (`Construct`) as a native call sequence: the x86-64
/// tier's leaf `jit_construct_info` checks the constructor against the site,
/// makes the `this` `[[Construct]]` starts with (a fresh object, or a
/// derived constructor's unbound sentinel) and reports the function whose
/// body runs (past forwarding default constructors) and its captures; the
/// header then marks a construct and carries `new.target` (the
/// constructor); a returned heap value — or any value, with `this` unbound —
/// goes through `jit_helper_construct_result` (an object is the result,
/// else `this`; a derived constructor's checks).
/// The slow path is `jit_helper_construct`, which fills the site.
fn emit_construct(
    a: &mut A64Assembler,
    l: &Layout,
    (op, n_regs): (&Op, usize),
    (dst, ctor, args): (u16, u16, &[u16]),
    (site, h): (u64, &Helpers),
    thrown: Label,
) -> Option<()> {
    emit_native_call(
        a,
        l,
        (op, n_regs),
        (dst, ctor, None, args),
        (site, h.construct, site),
        thrown,
        Some((h.construct_info, h.construct_result)),
        (None, false, None),
    )
}

/// The walk of an element site's receiver to a plain array (`x14` its slot,
/// `x12` its length, `x13` its elements), through the site's receiver-cache
/// way if it has one; else to the second label (or the first).
type ArraySite<'a> = dyn Fn(&mut A64Assembler, Option<super::a64_recv::Site>, (Label, Label)) + 'a;

/// `recv[key](args…)` (`Op::CallKey`) as the x86-64 tier makes it: the
/// method read once into the frame word at `scratch` — a plain array's
/// present element at an integer index inline (`GetKey`'s fast path:
/// `array_site` walks the receiver, `x12` its length and `x13` its
/// elements), else `jit_helper_get_elem` (noted at the op for a throw's
/// stack trace) — then the native call sequence of that value with `this`
/// the receiver, its slow path `jit_helper_call_this` (`h.call_this`),
/// which also fills the call site `site`.
#[allow(clippy::too_many_arguments)]
fn emit_call_key(
    a: &mut A64Assembler,
    (l, h): (&Layout, &Helpers),
    (op, n_regs): (&Op, usize),
    (dst, recv, key, args): (u16, u16, u16, &[u16]),
    (site, scratch): (u64, i64),
    thrown: Label,
    array_site: &ArraySite<'_>,
    note_site: &dyn Fn(&mut A64Assembler, &Op),
) -> Option<()> {
    let read = a.new_label();
    let have = a.new_label();
    a.ldr(9, REGS, slot(recv));
    array_site(a, None, (read, read));
    a.ldr(10, REGS, slot(key));
    a.and(11, 10, QNAN_R);
    a.cmp(11, QNAN_R);
    a.b_cond(Cond::Eq, read);
    a.fmov_from_x(0, 10);
    a.fcvtzs(11, 0);
    a.scvtf(1, 11);
    a.fcmp(0, 1);
    a.b_cond(Cond::Ne, read);
    a.cmp(11, 12);
    a.b_cond(Cond::Hs, read); // (also a negative index)
    a.ldr_idx(0, 13, 11);
    a.mov_imm(10, NanBox::hole().to_bits());
    a.cmp(0, 10);
    a.b_cond(Cond::Eq, read);
    a.str(0, FP, scratch);
    a.b(have);
    a.bind(read);
    a.mov(0, CTX);
    a.ldr(1, REGS, slot(recv));
    a.ldr(2, REGS, slot(key));
    note_site(a, op);
    a.call_abs(h.get_elem);
    a.mov_imm(9, NanBox::jit_throw_bits());
    a.cmp(0, 9);
    a.b_cond(Cond::Eq, thrown);
    a.str(0, FP, scratch);
    a.bind(have);
    emit_native_call(
        a,
        l,
        (op, n_regs),
        (dst, recv, Some(recv), args),
        (site, h.call_this, site),
        thrown,
        None,
        (None, false, Some(scratch)),
    )
}

/// The aarch64 cross-realm trampoline's machine code (see
/// `call_seq::xrealm_trampoline`): called by [`emit_native_call`] as a way's
/// native-call entry — `x0` the context, `x1` … `x5` the window, argument
/// count, arguments, captures and `this`, `x14` the way's record — it calls
/// `enter(ctx, rec, callee)` (the callee value from the header right below
/// the arguments), then the entry that answers with the arguments as they
/// were, then `leave(ctx)`, and returns the callee's result; when `enter`
/// answers `0`, `fallback(ctx, rec, saved)` (`saved`: `this`, the captures,
/// the arguments, their count, the window) instead.
#[cfg_attr(not(jit_a64), allow(dead_code))]
pub(crate) fn xrealm_trampoline_code(enter: u64, leave: u64, fallback: u64) -> Option<Vec<u8>> {
    let mut a = A64Assembler::new();
    let fail = a.new_label();
    a.stp_pre(FP, LR, SP, -16);
    a.mov_sp(FP, SP);
    a.sub_imm(SP, SP, 48);
    // The kept words, in `fallback`'s order.
    for (i, r) in [5u8, 4, 3, 2, 1, 14].into_iter().enumerate() {
        a.str(r, SP, 8 * i as i64);
    }
    a.mov(0, CTX);
    a.mov(1, 14);
    a.ldr(2, 3, -32); // the header's callee word
    a.call_abs(enter);
    a.cbz(0, fail);
    a.mov(15, 0);
    for (i, r) in [5u8, 4, 3, 2, 1].into_iter().enumerate() {
        a.ldr(r, SP, 8 * i as i64);
    }
    a.add_imm(SP, SP, 48);
    a.mov(0, CTX);
    a.blr(15);
    a.push(0);
    a.mov(0, CTX);
    a.call_abs(leave);
    a.pop(0);
    a.ldp_post(FP, LR, SP, 16);
    a.ret();
    a.bind(fail);
    a.mov(0, CTX);
    a.ldr(1, SP, 40);
    a.mov_sp(2, SP);
    a.call_abs(fallback);
    a.mov_sp(SP, FP);
    a.ldp_post(FP, LR, SP, 16);
    a.ret();
    a.finish()
}

/// The native call sequence of [`emit_call_value`] and [`emit_construct`]
/// (`construct`: the latter's `(construct_info, construct_result)`), and of
/// a method call (`method`: `(decode, slow)`, labels the caller's inline
/// lookup branches to — `decode` with the method's value in `x9`, which
/// the sequence then identifies instead of reading register `callee`;
/// `slow` the interpreter's call, bound with the sequence's own). With
/// `tail`, a proper tail call's ordinary call (`Op::TailCallValue`): its
/// slow path is `slow_helper` = `jit_helper_tail_call(.., op, site, 0)`,
/// whose result it stores to `dst`. With `scratch`, a computed key's call
/// (`Op::CallKey`): the callee is the value in the frame word at `scratch`
/// (`fp`-relative, the element read stored it), not register `callee`,
/// and the slow path is `slow_helper(.., op, site, callee value)`
/// (`jit_helper_call_this`'s order), the value read once.
#[allow(clippy::too_many_arguments)]
fn emit_native_call(
    a: &mut A64Assembler,
    l: &Layout,
    (op, n_regs): (&Op, usize),
    (dst, callee, this, args): (u16, u16, Option<u16>, &[u16]),
    (site, slow_helper, slow_arg4): (u64, u64, u64),
    thrown: Label,
    construct: Option<(u64, u64)>,
    (method, tail, scratch): (Option<(Label, Label)>, bool, Option<i64>),
) -> Option<()> {
    use super::call_seq::STACK_TOP;
    use super::call_seq::{CallMemo, CallSite, CallTarget, FRAME_HEADER, STACK_FRAMES};
    let off = |v: usize| i64::try_from(v).ok();
    let t0 = off(core::mem::offset_of!(CallSite, targets))?;
    let tsz = off(core::mem::size_of::<CallTarget>())?;
    let t_key = off(core::mem::offset_of!(CallTarget, key))?;
    let t_code = off(core::mem::offset_of!(CallTarget, code))?;
    let t_frame = off(core::mem::offset_of!(CallTarget, frame_bytes))?;
    let t_hl = off(core::mem::offset_of!(CallTarget, hl_code))?;
    let m0 = core::mem::offset_of!(CallSite, memo);
    let m_size = off(core::mem::size_of::<CallMemo>())?;
    let m_bits = off(m0 + core::mem::offset_of!(CallMemo, bits))?;
    let m_stamp = off(m0 + core::mem::offset_of!(CallMemo, stamp))?;
    let m_target = off(m0 + core::mem::offset_of!(CallMemo, target))?;
    let m_caps = off(m0 + core::mem::offset_of!(CallMemo, caps))?;
    let c_fresh = off(core::mem::offset_of!(CallSite, fresh))?;
    let c_misses = off(core::mem::offset_of!(CallSite, fresh_misses))?;
    const _: () = assert!(CallSite::EMPTY == u64::MAX - 1);
    // (A call from inside an inlined body is the native sequence too, after
    // the pre-call hook made the enclosing activations concrete, as on
    // x86-64 — a stack capture tells which inlined copy made it by the
    // caller's registers, `jit_tier::native_path`. With
    // `KATAAN_JIT_A64INLCALL=0` it is the interpreter's, whose helper notes
    // the site, `a64_inline::native_calls_enabled`.)
    if a.in_inlined() && (tail || !super::a64_inline::native_calls_enabled()) {
        if tail {
            return None;
        }
        if let Some((at, s)) = method {
            a.bind(at);
            a.bind(s);
        }
        emit_slow_call(a, (op, n_regs), (site, slow_helper, slow_arg4), scratch);
        a.cbnz(0, thrown);
        return Some(());
    }
    let argc = args.len() as i64;
    let hdr_bytes = 8 * (FRAME_HEADER as i64 + argc);
    let slow = a.new_label();
    let done = a.new_label();
    let hit = a.new_label();
    let have_caps = a.new_label();
    let caps_heap = a.new_label();
    // A construct's `this` slot on the native stack (`[sp]`), released on
    // every way out; `x8` = the key `jit_construct_info` reported.
    let slow_free = a.new_label();
    let slow_at = if construct.is_some() { slow_free } else { slow };
    if let Some((info, _)) = construct {
        a.sub_imm(SP, SP, 16);
        if super::a64_obj::enabled() {
            // The site's construct record (`a64_obj`): `this` made inline
            // (a base constructor's fresh object, a derived one's unbound
            // sentinel) and the record's way entered, with no call.
            let leaf = a.new_label();
            let derived = a.new_label();
            let made = a.new_label();
            a.ldr(9, REGS, slot(callee));
            super::a64_obj::emit_construct_record(a, (site, None), None, (Some(derived), leaf));
            super::a64_obj::emit_alloc_object(a, l, leaf);
            a.b(made);
            a.bind(derived);
            a.mov_imm(0, NanBox::tdz().to_bits());
            a.bind(made);
            a.str(0, SP, 0);
            super::a64_obj::emit_record_caps(a, site);
            a.ldr(9, REGS, slot(callee));
            a.ldr(17, 15, t_frame);
            a.ldr(14, 15, t_hl);
            a.ldr(15, 15, t_code);
            a.b(hit);
            a.bind(leaf);
        }
        a.mov(0, CTX);
        a.ldr(1, REGS, slot(callee));
        a.mov(2, 1);
        a.mov_sp(3, SP);
        a.mov_imm(4, site);
        a.call_abs(info);
        a.mov_imm(9, u64::MAX);
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, slow_free);
        // The callee: the function whose body runs (the constructor's
        // own, or past forwarding default constructors the one they
        // forward to) — its key (x10) and captures (x12) as the leaf
        // reported them; x9 the constructor value (the header's callee and
        // `new.target`). `this` is what `[[Construct]]` starts with: a
        // fresh object, or a derived constructor's unbound sentinel.
        a.mov(10, 0);
        a.mov(12, 1);
        a.ldr(9, REGS, slot(callee));
    }
    let slow = slow_at;
    let decoded = a.new_label();
    if construct.is_some() {
        a.b(decoded);
    }
    // The callee: a VM closure's key (x10) and captures (x12).
    match (method, scratch) {
        (Some((at, _)), _) => a.bind(at),
        (None, Some(off)) => a.ldr(9, FP, off),
        (None, None) => a.ldr(9, REGS, slot(callee)),
    }
    // The value a way's identity memo names (`CallMemo`, x86-64's), at the
    // current prototype epoch: that way's callee with the memo's captures,
    // with no walk or decode. (Way 0 tested first, the others out of the
    // monomorphic path's way. A site of fresh closures, whose memos keep
    // missing, `CallSite::fresh`, decodes at once.)
    let memo = construct.is_none() && call_memo_enabled();
    if memo {
        let decode = a.new_label();
        let found = a.new_label();
        let others = a.new_label();
        a.mov_wide(13, site);
        a.ldr(10, 13, m_bits);
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, others);
        a.bind(found);
        a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
        a.ldr(10, 10, 0);
        a.ldr(11, 13, m_stamp);
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, decode);
        a.ldr(12, 13, m_caps);
        a.ldr(10, 13, m_target);
        a.ldr(15, 10, t_code);
        a.ldr(17, 10, t_frame);
        a.ldr(14, 10, t_hl);
        a.b(hit);
        a.bind(others);
        // (A memo that names the value holds at a site of fresh closures
        // too: such a site only stops filling them.)
        a.ldrb(10, 13, c_fresh);
        a.cbnz(10, decode);
        // (A site that never took a callee — one serving a built-in — has
        // no way to find it in: ways fill from the first and are never
        // emptied.)
        a.ldr(10, 13, t0 + t_key);
        a.cmp_imm(10, -2); // (`CallSite::EMPTY`)
        a.b_cond(Cond::Eq, slow);
        for w in 1..CALL_WAYS as i64 {
            let next = a.new_label();
            a.ldr(10, 13, m_bits + w * m_size);
            a.cmp(9, 10);
            a.b_cond(Cond::Ne, next);
            // (`x13`: way `w`'s memo, addressed as way 0's.)
            a.add_imm(13, 13, w * m_size);
            a.b(found);
            a.bind(next);
        }
        a.bind(decode);
    }
    a.mov_imm(10, NanBox::handle(0).to_bits());
    a.cmp(9, 10);
    a.b_cond(Cond::Lo, slow);
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(12, 11, i64::from(l.heap_ptr));
    a.ldr(13, 11, i64::from(l.heap_len));
    a.mov_w(14, 9);
    a.cmp(14, 13);
    a.b_cond(Cond::Hs, slow);
    emit_slot_addr(a, l, (14, 14, 12, 15));
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(l.vmfn_disc));
    a.b_cond(Cond::Ne, slow);
    a.ldrb(11, 14, i64::from(l.off_vmfn_caps_inline_len));
    a.cmp_imm(11, i64::from(crate::cell::ARRAY_ON_HEAP));
    a.b_cond(Cond::Eq, caps_heap);
    a.add_imm(12, 14, i64::from(l.off_vmfn_caps_inline));
    a.b(have_caps);
    a.bind(caps_heap);
    a.ldr(12, 14, i64::from(l.off_vmfn_caps_ptr));
    a.ldr(11, 14, i64::from(l.off_vmfn_caps_len));
    a.bind(have_caps);
    a.ldr_w(10, 14, i64::from(l.off_vmfn_func));
    a.add_shifted(10, 10, 11, Shift::Lsl, 32);
    a.bind(decoded);
    // A way of the site holding it: x15 = the entry, x17 = the window size
    // (not x16: a load whose displacement does not encode computes its
    // address there, and the depth checks below read `Realm` fields at
    // large offsets, which clobbered it and failed the room check).
    a.mov_wide(13, site);
    for w in 0..CALL_WAYS as i64 {
        let next = a.new_label();
        a.ldr(15, 13, t0 + w * tsz + t_key);
        a.cmp(15, 10);
        a.b_cond(Cond::Ne, next);
        a.ldr(15, 13, t0 + w * tsz + t_code);
        a.ldr(17, 13, t0 + w * tsz + t_frame);
        // (A cross-realm way's record, for its trampoline: `x14` is free
        // from here to the call.)
        a.ldr(14, 13, t0 + w * tsz + t_hl);
        if memo {
            // Memoized in the way's memo: the value, the epoch, the way and
            // the captures — but at a site of fresh closures. (Over another
            // value: one more miss, which at `FRESH_LIMIT` marks the site
            // one.)
            let m = w * m_size;
            let store = a.new_label();
            let kept = a.new_label();
            a.ldrb(10, 13, c_fresh);
            a.cbnz(10, kept);
            a.ldr(10, 13, m_bits + m);
            a.cmp_imm(10, -2); // (`CallSite::EMPTY`)
            a.b_cond(Cond::Eq, store);
            a.ldr(10, 13, c_misses);
            a.add_imm(10, 10, 1);
            a.str(10, 13, c_misses);
            a.cmp_imm(10, i64::from(super::call_seq::FRESH_LIMIT));
            a.b_cond(Cond::Lo, store);
            a.mov_imm(10, 1);
            a.strb(10, 13, c_fresh);
            a.bind(store);
            a.str(9, 13, m_bits + m);
            a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
            a.ldr(10, 10, 0);
            a.str(10, 13, m_stamp + m);
            a.add_imm(10, 13, t0 + w * tsz);
            a.str(10, 13, m_target + m);
            a.str(12, 13, m_caps + m);
            a.bind(kept);
        }
        a.b(hit);
        a.bind(next);
    }
    a.b(slow);
    a.bind(hit);
    // (In an inlined body: its activation pushed before the sequence reads
    // the register stack and the depths, `a64_inline`; `x17` is live.)
    a.pre_call_hook_with(super::a64::IP0);
    // The depth limits (`call_with`'s recursion guard), no realm being
    // built, a nested call (`ctx.call_depth != 0`, as `call_compiled_with`
    // requires), the native stack, this window on the register stack, and
    // room for the header, the arguments and the callee's window under the
    // limit (`x6` = the header, `x7` = one past the callee's window).
    // (Past the pre-call hook, the context's depth counts every enclosing
    // inlined activation.)
    let counted = i64::from(a.inlined_level());
    super::a64_inline::emit_limits(a, l, (0, counted), (hdr_bytes, true), slow);
    // The header and the arguments.
    a.ldr(5, 4, i64::from(STACK_FRAMES));
    a.str(5, 6, 0);
    a.str(9, 6, 8);
    a.ldr(5, 11, i64::from(l.vm_mark));
    a.str(5, 6, 16);
    let count = if construct.is_some() {
        argc as u64 | super::call_seq::HDR_CONSTRUCT
    } else {
        argc as u64
    };
    a.mov_imm(5, count);
    a.str(5, 6, 24);
    if construct.is_some() {
        a.str(9, 6, 32); // `new.target`: the constructor
    } else {
        a.mov_imm(5, NanBox::undefined().to_bits());
        a.str(5, 6, 32);
    }
    for (i, &r) in args.iter().enumerate() {
        a.ldr(5, REGS, slot(r));
        a.str(5, 6, 8 * (FRAME_HEADER as i64 + i as i64));
    }
    a.str(6, 4, i64::from(STACK_FRAMES));
    a.str(7, 4, i64::from(STACK_TOP));
    // The call depth (x0, x2: the depths read above).
    a.add_imm(0, 0, 1);
    a.str(0, CTX, i64::from(l.call_depth));
    a.add_imm(2, 2, 1);
    a.str(2, 11, i64::from(l.total_depth));
    // Enter: (ctx, window, argc, argv, caps, this), the header kept on the
    // native stack across the call.
    a.push(6);
    a.mov(0, CTX);
    a.add_imm(1, 6, hdr_bytes);
    a.mov_imm(2, argc as u64);
    a.add_imm(3, 6, 8 * FRAME_HEADER as i64);
    a.mov(4, 12);
    match this {
        Some(r) => a.ldr(5, REGS, slot(r)),
        None if construct.is_some() => a.ldr(5, SP, 16),
        None => a.mov_imm(5, NanBox::undefined().to_bits()),
    }
    a.blr_unhooked(15);
    // Back: the header and window released, the depth restored.
    a.pop(6);
    a.ldr(4, CTX, i64::from(l.stack));
    a.str(6, 4, i64::from(STACK_TOP));
    a.ldr(5, 6, 0);
    a.str(5, 4, i64::from(STACK_FRAMES));
    a.ldr(5, CTX, i64::from(l.call_depth));
    a.sub_imm(5, 5, 1);
    a.str(5, CTX, i64::from(l.call_depth));
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(5, 11, i64::from(l.total_depth));
    a.sub_imm(5, 5, 1);
    a.str(5, 11, i64::from(l.total_depth));
    // The outcome: a value, the fall-off's `undefined`, or a throw.
    if let Some((_, result)) = construct {
        // `this` unless the body returned an object (a heap value: the
        // helper decides); the slot released first.
        // A derived constructor's (`this` started unbound) is the helper's
        // to validate whatever it is.
        let use_this = a.new_label();
        let have = a.new_label();
        let check = a.new_label();
        a.ldr(1, SP, 0);
        a.add_imm(SP, SP, 16);
        a.mov_imm(9, NanBox::jit_throw_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, thrown);
        a.mov_imm(9, NanBox::handle(0).to_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Lo, use_this); // (also the fall-off sentinel)
        a.bind(check);
        a.mov(2, 1);
        a.mov(1, 0);
        a.mov(0, CTX);
        a.call_abs(result);
        a.mov_imm(9, NanBox::jit_throw_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, thrown);
        a.b(have);
        a.bind(use_this);
        a.mov_imm(9, NanBox::tdz().to_bits());
        a.cmp(1, 9);
        a.b_cond(Cond::Eq, check);
        a.mov(0, 1);
        a.bind(have);
        a.str(0, REGS, slot(dst));
        a.b(done);
        a.bind(slow_free);
        a.add_imm(SP, SP, 16);
    } else {
        let value = a.new_label();
        a.mov_imm(9, NanBox::jit_falloff_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Ne, value);
        a.mov_imm(0, NanBox::undefined().to_bits());
        a.bind(value);
        a.mov_imm(9, NanBox::jit_throw_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, thrown);
        a.str(0, REGS, slot(dst));
        a.b(done);
    }
    // The interpreter's call, which also fills the site.
    if construct.is_none() {
        a.bind(slow);
    }
    if let Some((_, s)) = method {
        a.bind(s);
    }
    if tail {
        // (The tail helper's ordinary call: its value, or the throw.)
        emit_tail_helper(a, (op, n_regs), (slow_helper, site, false), thrown);
        a.str(0, REGS, slot(dst));
        a.bind(done);
        return Some(());
    }
    emit_slow_call(a, (op, n_regs), (site, slow_helper, slow_arg4), scratch);
    a.cbnz(0, thrown);
    a.bind(done);
    Some(())
}

/// A call op's slow path (see [`emit_native_call`]): `x0` =
/// `slow_helper(ctx, regs, n_regs, op, slow_arg4, site)`, or with
/// `scratch` `slow_helper(ctx, regs, n_regs, op, site, [fp + scratch])`.
fn emit_slow_call(
    a: &mut A64Assembler,
    (op, n_regs): (&Op, usize),
    (site, slow_helper, slow_arg4): (u64, u64, u64),
    scratch: Option<i64>,
) {
    a.mov(0, CTX);
    a.mov(1, REGS);
    a.mov_imm(2, n_regs as u64);
    a.mov_wide(3, core::ptr::from_ref(op) as u64);
    match scratch {
        Some(off) => {
            a.mov_imm(4, site);
            a.ldr(5, FP, off);
        }
        None => {
            a.mov_imm(4, slow_arg4);
            a.mov_imm(5, site);
        }
    }
    a.call_abs(slow_helper);
}

/// Whether the native call sequence first asks its ways' identity memos
/// (`call_seq::CallMemo`, x86-64's) for the callee value, skipping its
/// decode (`KATAAN_JIT_A64CALLMEMO=0` turns it off; read once per process).
fn call_memo_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64CALLMEMO").is_none_or(|v| v != "0"))
}

/// A proper tail call's depth test (the x86-64 tier's
/// `call_seq::emit_tail_depth_check`): to `deep` when the realm's call
/// depth is half its limit or more (`tail_deep`, where the interpreter's
/// guards reuse the frame). Clobbers `x9..x11`.
fn emit_tail_depth_check(a: &mut A64Assembler, l: &Layout, deep: Label) {
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(9, 11, i64::from(l.total_depth));
    a.add(9, 9, 9);
    a.ldr(10, 11, i64::from(l.max_depth));
    a.cmp(9, 10);
    a.b_cond(Cond::Hs, deep);
}

/// `x0` = `jit_helper_tail_call(ctx, regs, n_regs, op, site, deep)` (the
/// `tail` helper; `site` the op's call site, which it fills, or `0`); a
/// throw goes to `thrown`.
fn emit_tail_helper(
    a: &mut A64Assembler,
    (op, n_regs): (&Op, usize),
    (tail, site, deep): (u64, u64, bool),
    thrown: Label,
) {
    a.mov(0, CTX);
    a.mov(1, REGS);
    a.mov_imm(2, n_regs as u64);
    a.mov_wide(3, core::ptr::from_ref(op) as u64);
    a.mov_imm(4, site);
    a.mov_imm(5, u64::from(deep));
    a.call_abs(tail);
    a.mov_imm(9, NanBox::jit_throw_bits());
    a.cmp(0, 9);
    a.b_cond(Cond::Eq, thrown);
}

/// Whether the baseline generic tier runs on this target: aarch64, unless
/// `KATAAN_JIT_A64GEN=0` turns it (and with it the aarch64 JIT: see
/// `jit::backend_enabled`) off (read once per process; always on in the
/// crate's own tests).
#[must_use]
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(target_arch = "aarch64")
        && (cfg!(test)
            || *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64GEN").is_none_or(|v| v != "0")))
}

/// The layout of `proto`'s native-call entry (what
/// `jit_tier::call_compiled_with` and the compiled call sequence enter a
/// compiled callee through), or `None` for a body a call cannot enter that
/// way: a generator or async function, a body with `try` regions (whose
/// handler stack segment the entry would have to open), or one whose
/// `new.target` register is not past the inputs (as the x86-64 tier's rule).
///
/// A rest parameter's array and an `arguments` object (only as the body's
/// first op, where the compiler puts it: the op itself compiles to nothing)
/// are made by the entry, as the x86-64 entry makes them
/// (`call_seq::MadeArgs`): the rest parameter's register is among the
/// parameters, the `arguments` object's past `this`. (Before the entry made
/// them, a rest parameter held the first argument past the fixed ones and
/// `arguments` was `undefined`: a runaway `f(...a, 1)` threw a TypeError
/// instead of a RangeError.)
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
fn native_shape(proto: &crate::nbvm::FnProto) -> Option<NativeShape> {
    let new_target = proto.ops.iter().take(2).find_map(|o| match o {
        Op::LoadNewTarget { dst } => Some(*dst as usize),
        _ => None,
    });
    let this_at = proto.n_params + proto.n_captures;
    let arguments = match proto.ops.first() {
        Some(Op::MakeArguments { dst, mapped }) => Some((*dst as usize, *mapped)),
        _ => None,
    };
    let other_ops_ok = !proto
        .ops
        .iter()
        .skip(1)
        .any(|o| matches!(o, Op::MakeArguments { .. } | Op::PushHandler { .. }));
    (!proto.is_async
        && !proto.is_generator
        && other_ops_ok
        && !matches!(proto.ops.first(), Some(Op::PushHandler { .. }))
        && proto.rest_from.is_none_or(|fixed| fixed < proto.n_params)
        && arguments.is_none_or(|(dst, _)| dst > this_at)
        && new_target.is_none_or(|nt| nt > this_at))
    .then_some(NativeShape {
        n_params: proto.n_params,
        n_caps: proto.n_captures,
        new_target,
        rest: proto.rest_from,
        arguments,
    })
}

#[cfg(all(feature = "alloc", jit_native))]
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
impl super::JitProto {
    /// Compiles `proto` to the baseline generic body (see the module docs),
    /// or `None` when it is not [`eligible`] or its code does not encode.
    /// `plain(func)`: whether function `func`'s closures need nothing at
    /// creation but their cell (as for the x86-64 tier's
    /// `compile_generic_closures`).
    pub(crate) fn compile_a64_baseline(
        proto: &crate::nbvm::FnProto,
        helpers: &super::GenericHelpers,
        warm: &[Option<crate::ic::WarmEntry>],
        plain: &dyn Fn(u32) -> bool,
    ) -> Option<Self> {
        Self::compile_a64_body(proto, helpers, plain, None, warm)
    }

    /// [`compile_a64_baseline`](Self::compile_a64_baseline), of the
    /// function's bytecode with calls inlined (`spliced`, see
    /// `a64_inline`) when given. `warm` is the interpreter's memos of the
    /// function's property sites, by its own pc (a spliced body has its
    /// own, by its pc).
    pub(crate) fn compile_a64_body(
        proto: &crate::nbvm::FnProto,
        helpers: &super::GenericHelpers,
        plain: &dyn Fn(u32) -> bool,
        spliced: Option<super::a64_inline::Spliced>,
        warm: &[Option<crate::ic::WarmEntry>],
    ) -> Option<Self> {
        // The body's own copy of the bytecode: the code points into it.
        let mut spliced_warm = Vec::new();
        let (bytecode, n_regs, inl, pc_map) = match spliced {
            Some(s) => {
                spliced_warm = s.warm;
                (s.ops, s.n_regs, Some(s.plan), Some(s.pc_map))
            }
            None => {
                if !eligible(&proto.ops, proto.is_async, proto.is_generator) {
                    return None;
                }
                let b: alloc::boxed::Box<[Op]> = proto.ops.to_vec().into_boxed_slice();
                (b, proto.n_regs, None, None)
            }
        };
        // Which of its global writes mirror onto the global object (a
        // global `var`'s), on that copy (`crate::nbvm::global_mirror`).
        crate::nbvm::plan_global_mirrors(&bytecode);
        let kind = (proto.is_async, proto.is_generator);
        let mut entries = osr_entries(&bytecode);
        // (The function's own loop headers only: see `a64_inline`.)
        if let Some(p) = &inl {
            entries.retain(|&e| p.own(e) != usize::MAX);
        }
        entries.extend(resume_pcs(&bytecode, kind.0, kind.1));
        entries.sort_unstable();
        entries.dedup();
        let h = Helpers {
            exec_op: helpers.exec_op as usize as u64,
            truthy: helpers.truthy as usize as u64,
            backedge: helpers.backedge as usize as u64,
            push_handler: helpers.push_handler as usize as u64,
            pop_handler: helpers.pop_handler as usize as u64,
            unwind: helpers.unwind as usize as u64,
            suspend: helpers.suspend as usize as u64,
            get: helpers.get as usize as u64,
            set: helpers.set as usize as u64,
            get_site: helpers.get_site as usize as u64,
            set_site: helpers.set_site as usize as u64,
            set_strict: helpers.set_strict as usize as u64,
            init_prop: helpers.init_prop as usize as u64,
            call_method: helpers.call_method as usize as u64,
            call_value: helpers.call_value as usize as u64,
            call_this: helpers.call_this as usize as u64,
            construct: helpers.construct as usize as u64,
            construct_info: helpers.construct_info as usize as u64,
            construct_result: helpers.construct_result as usize as u64,
            global_ref: helpers.global_ref as usize as u64,
            global_mirror: helpers.global_mirror as usize as u64,
            get_elem: helpers.get_elem as usize as u64,
            set_elem: helpers.set_elem as usize as u64,
            array_len: helpers.array_len as usize as u64,
            get_method_site: helpers.get_method_site as usize as u64,
            call_with_method: helpers.call_with_method as usize as u64,
            strict_eq: helpers.strict_eq as usize as u64,
            add: helpers.add as usize as u64,
            arith: helpers.arith as usize as u64,
            value_bin: helpers.value_bin as usize as u64,
            make_rest: helpers.make_rest as usize as u64,
            make_arguments: helpers.make_arguments as usize as u64,
            method_info: helpers.method_info as usize as u64,
            owe_fn_proto: helpers.owe_fn_proto as usize as u64,
            str_proof: helpers.str_proof as usize as u64,
            coll_call: helpers.coll_call as usize as u64,
            coll_lookup: helpers.coll_lookup as usize as u64,
            coll_write: helpers.coll_write as usize as u64,
            str_call: helpers.str_call as usize as u64,
            lit_string: helpers.lit_string as usize as u64,
            math_memo: helpers.math_memo as usize as u64,
            hof_call: helpers.hof_call as usize as u64,
            direct_fill: helpers.direct_fill as usize as u64,
            direct_call: helpers.direct_call as usize as u64,
            direct_has_own: helpers.direct_has_own as usize as u64,
            enum_keys: helpers.enum_keys as usize as u64,
            has_prop: helpers.has_prop as usize as u64,
            site_fill: helpers.site_fill as usize as u64,
            tail_call: helpers.tail_call as usize as u64,
            call_spread: helpers.call_spread as usize as u64,
            super_call: helpers.super_call as usize as u64,
            ident_op: helpers.super_ctor as usize as u64,
            entry_poll: helpers.entry_poll as usize as u64,
        };
        let jl = super::compute_jit_layout();
        let (heap_ptr, heap_len) = (jl.props.heap_ptr, jl.props.heap_len);
        let l = Layout {
            realm: helpers.call_layout.realm,
            heap_ptr,
            heap_len,
            stride: jl.slot_stride,
            off_cell_tag: jl.off_cell_tag,
            cell_object_disc: jl.cell_object_disc,
            off_od_tag: jl.off_od_tag,
            obj_shaped_disc: jl.obj_shaped_disc,
            off_jit_flags: jl.props.off_jit_flags,
            off_shape: jl.off_shape,
            off_slots_len: jl.off_slots_len,
            off_inline: jl.off_inline,
            off_extra: jl.props.off_extra,
            extra_near: jl.extra_near,
            extra_rare: jl.extra_rare,
            rare_far_ptr: jl.rare_far_ptr,
            cache_shape_off: jl.cache_shape_off,
            cache_slot_off: jl.cache_slot_off,
            cell_array_disc: jl.cell_array_disc,
            off_arr_side: jl.off_arr_side,
            off_arr_inline_len: jl.off_arr_inline_len,
            off_arr_inline: jl.off_arr_inline,
            off_arr_ptr: jl.off_arr_ptr,
            off_arr_len: jl.off_arr_len,
            box_disc: jl.props.box_disc,
            off_box_val: jl.props.off_box_val,
            global_epoch: crate::env::global_binding_epoch_addr() as u64,
            no_inline_store: super::props::FLAGS_NO_INLINE_STORE,
            shape_brands: jl.props.shape_brands,
            marking: jl.props.marking,
            off_slot_age: jl.props.off_slot_age,
            off_slot_dirty: jl.props.off_slot_dirty,
            stack: helpers.call_layout.stack,
            call_depth: helpers.call_layout.call_depth,
            total_depth: helpers.call_layout.total_depth,
            max_depth: helpers.call_layout.max_depth,
            multi_realm: helpers.call_layout.calls_off,
            vm_mark: helpers.call_layout.callee_len,
            vmfn_disc: jl.props.vmfn_disc,
            off_vmfn_func: jl.props.off_vmfn_func,
            off_vmfn_caps_inline_len: jl.props.off_vmfn_caps_inline_len,
            off_vmfn_caps_inline: jl.props.off_vmfn_caps_inline,
            off_vmfn_caps_ptr: jl.props.off_vmfn_caps_ptr,
            off_vmfn_caps_len: jl.props.off_vmfn_caps_len,
            typed: Some(*super::typed::typed_layout()),
            hosted: helpers.call_layout.hosted,
            off_proto: jl.props.off_proto,
            rare_acc_len: jl.props.rare_acc_len,
            in_created: helpers.call_layout.multi_realm,
            vmfn_plain: helpers.call_layout.vmfn_plain,
            vmfn_realm: jl.props.vmfn_realm,
            free_ptr: jl.props.free_ptr,
            free_len: jl.props.free_len,
            heap_allocs: jl.props.heap_allocs,
            owed_ptr: jl.props.owed_ptr,
            owed_len: jl.props.owed_len,
            owed_cap: jl.props.owed_cap,
            default_proto: jl.props.default_proto,
            main_realm: helpers.call_layout.main_realm,
            off_slot_gen: jl.off_slot_gen,
            off_slot_occ: jl.off_slot_occ,
            slot_occupied: jl.slot_occupied_disc,
            off_vmfn_owes_proto: jl.props.off_vmfn_owes_proto,
            off_vmfn_realm: jl.props.off_vmfn_realm,
            off_vmfn_caps_vec: jl.props.off_vmfn_caps_vec,
            empty_vec: jl.arr_empty_vec,
            tagless: helpers.call_layout.tagless,
            array_tag: jl.props.array_tag,
            proto_index_dirty: jl.props.proto_index_dirty,
            max_array_len: jl.props.max_array_len,
            off_arr_proto_set: jl.off_arr_proto_set,
            off_arr_cap: jl.off_arr_cap,
            coll_disc: super::coll::coll_layout().disc(),
            native_disc: jl.props.native_disc,
            off_native_id: jl.props.off_native_id,
            coll: super::a64_coll::CollA64::probe(),
            str: Some(super::a64_str::StrA64::probe(
                helpers.call_layout.str_special,
            )),
        };
        let mut sites = alloc::boxed::Box::new(Sites::for_ops(&bytecode));
        sites.bake(&bytecode, if inl.is_some() { &spliced_warm } else { warm });
        sites.forin = super::a64_forin::plan(&bytecode, n_regs);
        let addrs = super::a64_numtier::SiteAddrs::of(&sites);
        sites.num = super::a64_numtier::plan(&bytecode, n_regs, &entries, &addrs);
        // (As the x86-64 tier's `inline_closures`.)
        for (c, op) in sites.closures.iter_mut().zip(bytecode.iter()) {
            *c = matches!(op, Op::MakeClosure { func, captures, .. }
                if captures.len() <= crate::cell::CAPTURES_INLINE_CAP && plain(*func));
        }
        let native = native_shape(proto);
        let (code, native_at) = compile_with(
            &bytecode,
            n_regs,
            kind,
            &entries,
            (&h, &l, &sites),
            native,
            inl.as_ref(),
        )?;
        let func = super::JitFunction::from_code(&code)?;
        write_op_map(func.code_ptr(), code.len(), proto, &bytecode);
        Some(Self {
            func,
            n_params: proto.n_params,
            kind: super::JitKind::Generic,
            native_entry: native_at.map(|at| super::NativeEntries {
                // (Only Rust enters an aarch64 body natively: no compiled
                // call sequence here takes the other entries.)
                general: at,
                rust: at,
                exact: at,
                exact_pinned: None,
                direct: None,
                direct_pinned: None,
                room: 0,
                legacy: proto.legacy,
            }),
            n_regs,
            osr_entries: entries,
            bytecode: Some(bytecode),
            sites: None,
            pc_map,
            returns_bool: false,
            gen_resume: Vec::new(),
            a64: Some(sites),
        })
    }
}

/// The read of an array receiver's (in register `obj`) named own data
/// property at the property site whose method site is `ms` and inline
/// cache `cache` (x86-64's `p_array_named_hit`, what
/// `Realm::array_named_data` answers): the receiver found in the realm's
/// aux-link table (`Realm::aux_links`, direct-mapped by its slot index's low
/// byte; it links only arrays that are not host-exotic, and is emptied
/// before every collection and per cell on a swap), its auxiliary object (a
/// checked walk: the table is a side table) a plain shaped object of the
/// layout the cache last resolved the key in, that slot an inline one: its
/// value in `x0`. Only once the site's own-property memo has recorded a
/// receiver (`NativeOwn::fills`). Else to `miss`. Clobbers `x0`, `x2`,
/// `x3`, `x9..x15`.
fn emit_aux_read(a: &mut A64Assembler, l: &Layout, (obj, ms, cache): (u16, u64, u64), miss: Label) {
    const _: () = assert!(crate::realm::AUX_LINKS == 256);
    const _: () = assert!(core::mem::size_of::<crate::realm::AuxLink>() == 16);
    let links = i64::try_from(crate::realm::Realm::jit_aux_links_offset()).unwrap_or(-1);
    let cell = core::mem::offset_of!(crate::realm::AuxLink, cell) as i64;
    let aux = core::mem::offset_of!(crate::realm::AuxLink, aux) as i64;
    a.mov_wide(11, ms);
    a.ldr_w(
        10,
        11,
        i64::from(super::MethodSite::native_own_fills_offset()),
    );
    a.cbz(10, miss);
    // x2 = &links[slot index & 255], its cell the receiver's bits.
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(2, 11, links);
    a.ldr(0, REGS, slot(obj));
    a.lsl_imm(3, 0, 56);
    a.lsr_imm(3, 3, 52);
    a.add(2, 2, 3);
    a.ldr(3, 2, cell);
    a.cmp(0, 3);
    a.b_cond(Cond::Ne, miss);
    // The auxiliary object's slot (x14), live with that generation.
    a.ldr(9, 2, aux);
    a.ldr(12, 11, i64::from(l.heap_ptr));
    a.ldr(13, 11, i64::from(l.heap_len));
    a.mov_w(14, 9);
    a.cmp(14, 13);
    a.b_cond(Cond::Hs, miss);
    emit_slot_addr(a, l, (14, 14, 12, 15));
    a.ldrb(10, 14, i64::from(l.off_slot_occ));
    a.cmp_imm(10, i64::from(l.slot_occupied));
    a.b_cond(Cond::Ne, miss);
    a.ldrh(10, 14, i64::from(l.off_slot_gen));
    a.lsl_imm(11, 9, 16);
    a.lsr_imm(11, 11, 48);
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
    // A plain shaped object, of the cache's layout, the slot inline.
    emit_object_family(a, l, true, miss);
    a.ldr(10, 14, i64::from(l.off_shape));
    a.mov_wide(11, cache);
    a.ldr(12, 11, i64::from(l.cache_shape_off));
    a.cmp(10, 12);
    a.b_cond(Cond::Ne, miss);
    let hits = i64::from(super::compute_jit_layout().cache_hits_off);
    a.ldr_w(12, 11, i64::from(l.cache_slot_off));
    a.ldr_w(13, 11, hits);
    a.add_imm(13, 13, 1);
    a.str_w(13, 11, hits);
    a.ldrh(13, 14, i64::from(l.off_slots_len));
    a.cmp(12, 13);
    a.b_cond(Cond::Hs, miss);
    a.cmp_imm(12, INLINE);
    a.b_cond(Cond::Hs, miss);
    a.add_shifted(15, 14, 12, Shift::Lsl, 3);
    a.ldr(0, 15, i64::from(l.off_inline));
}

/// The bit of an array's side-state byte that says its indices may be the
/// host's (`cell::ARRAY_SIDE_HOST_INDICES`).
const HOST_INDICES_BIT: u8 = crate::cell::ARRAY_SIDE_HOST_INDICES.trailing_zeros() as u8;
const _: () = assert!(crate::cell::ARRAY_SIDE_HOST_INDICES.is_power_of_two());

/// Whether an element read accepts an array whose side-table state leaves
/// its present elements plain (only `cell::ARRAY_SIDE_HOST_INDICES` tested;
/// `KATAAN_JIT_A64SIDE=0` takes any side state to the helper; read once per
/// process).
fn side_reads_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64SIDE").is_none_or(|v| v != "0"))
}

/// Whether a property read of a key an array keeps among its named ones
/// reads an array receiver's auxiliary object through the realm's
/// aux-link table (`Realm::aux_links`, x86-64's `p_array_named_hit`;
/// `KATAAN_JIT_A64AUX=0` turns it off; read once per process).
fn aux_reads_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64AUX").is_none_or(|v| v != "0"))
}

/// Whether a Number comparison takes the test of its result right after it
/// on the flags (`KATAAN_JIT_A64FUSE=0` tests the stored boolean; read once
/// per process).
fn fused_tests_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64FUSE").is_none_or(|v| v != "0"))
}

/// Whether a bitwise operator or `%` takes a constant operand the op right
/// before loaded as it is (`KATAAN_JIT_A64CONSTOP=0` checks it as any
/// register; read once per process).
fn const_operands_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64CONSTOP").is_none_or(|v| v != "0"))
}

/// `dst` = `base` + `index` × the arena's slot stride (`dst` not `base`):
/// two shifted adds for the 72-byte slot, else a multiply through
/// `scratch`.
pub(super) fn emit_slot_addr(
    a: &mut A64Assembler,
    l: &Layout,
    (dst, index, base, scratch): (u8, u8, u8, u8),
) {
    if l.stride == 72 && dst != base {
        a.add_shifted(dst, index, index, Shift::Lsl, 3);
        a.add_shifted(dst, base, dst, Shift::Lsl, 3);
    } else {
        a.mov_imm(scratch, l.stride as u64);
        a.mul(dst, index, scratch);
        a.add(dst, dst, base);
    }
}

/// To `miss` unless the arena slot `x14` holds an ordinary shaped object
/// (and, with `exotic`, one without the host-exotic flag). Clobbers `x10`.
pub(super) fn emit_object_family(a: &mut A64Assembler, l: &Layout, exotic: bool, miss: Label) {
    emit_object_family_in(a, l, (14, 10), exotic, miss);
}

/// [`emit_object_family`] of the arena slot in register `at`, clobbering
/// `scratch`: the cell tag and the flags byte tested together when the
/// layout allows (the object's tag `0`, the flags byte right after it, the
/// flag its bit 0).
pub(super) fn emit_object_family_in(
    a: &mut A64Assembler,
    l: &Layout,
    (at, scratch): (u8, u8),
    exotic: bool,
    miss: Label,
) {
    let exotic_bit = crate::object::JIT_FLAG_EXOTIC.trailing_zeros();
    let same_tag = (l.off_od_tag, l.obj_shaped_disc) == (l.off_cell_tag, l.cell_object_disc);
    if same_tag && l.cell_object_disc == 0 && family_pair_enabled() {
        if !exotic {
            a.ldrb(scratch, at, i64::from(l.off_cell_tag));
            a.cbnz(scratch, miss);
            return;
        }
        if l.off_jit_flags == l.off_cell_tag + 1 && exotic_bit == 0 {
            // (`ldrh`: the tag in the low byte, the flags in the high.)
            a.ldrh(scratch, at, i64::from(l.off_cell_tag));
            a.tst_w_low_ones(scratch, 9);
            a.b_cond(Cond::Ne, miss);
            return;
        }
    }
    a.ldrb(scratch, at, i64::from(l.off_cell_tag));
    a.cmp_imm(scratch, i64::from(l.cell_object_disc));
    a.b_cond(Cond::Ne, miss);
    if !same_tag {
        a.ldrb(scratch, at, i64::from(l.off_od_tag));
        a.cmp_imm(scratch, i64::from(l.obj_shaped_disc));
        a.b_cond(Cond::Ne, miss);
    }
    if exotic {
        a.ldrb(scratch, at, i64::from(l.off_jit_flags));
        a.tbnz(scratch, exotic_bit as u8, miss);
    }
}

/// Whether [`emit_object_family`] tests the tag and the flags with one load
/// (`KATAAN_JIT_A64FAMPAIR=0` tests each byte; read once per process).
fn family_pair_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64FAMPAIR").is_none_or(|v| v != "0"))
}

/// Whether the body makes the constants just above `QNAN` (`undefined`,
/// the booleans, the sentinels) from `QNAN_R`, one `add` each
/// (`A64Assembler::set_base_reg`; `KATAAN_JIT_A64QCONST=0` moves them in
/// whole; read once per process).
fn qnan_consts_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64QCONST").is_none_or(|v| v != "0"))
}

/// Whether the native-call entry stores `undefined` only in the registers
/// the body may read before it writes them (`prologue::entry_fill`;
/// `KATAAN_JIT_A64FILL=0` fills every one; read once per process).
fn entry_fill_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64FILL").is_none_or(|v| v != "0"))
}

/// `KATAAN_JIT_A64MAP`'s file, if set (read once per process): each
/// compiled body's code address and its ops' offsets, appended, for a
/// profiler that maps hot code to the ops it lowers. A debugging aid, never
/// consulted for a compile decision.
fn op_map_path() -> Option<&'static std::ffi::OsString> {
    static P: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    P.get_or_init(|| std::env::var_os("KATAAN_JIT_A64MAP"))
        .as_ref()
}

std::thread_local! {
    /// The op offsets of the body being compiled ([`op_map_path`]).
    static OP_MAP: core::cell::RefCell<Vec<usize>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// Appends the op offsets [`compile_with`] noted to [`op_map_path`]'s file
/// (`B <code address> <length> <function name>`, then `O <pc> <offset>
/// <op>` per op), if set. (A failed write only loses the map.)
fn write_op_map(at: usize, len: usize, proto: &crate::nbvm::FnProto, ops: &[Op]) {
    use std::io::Write;
    let Some(path) = op_map_path() else {
        return;
    };
    let offs = OP_MAP.with(|m| core::mem::take(&mut *m.borrow_mut()));
    let mut out = alloc::format!("B {at:x} {len} {}\n", proto.name);
    for (pc, (off, op)) in offs.iter().zip(ops).enumerate() {
        out.push_str(&alloc::format!("O {pc} {off:x} {op:?}\n"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(out.as_bytes());
    }
}

/// The emitter on any host (running the code is the aarch64 suite's job,
/// where every lib test runs with this tier on).
#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn protos(src: &str) -> Vec<crate::nbvm::FnProto> {
        let program = crate::parser::Parser::parse_program(src).expect("parse");
        crate::nbvm::compile_program(&program).expect("compile")
    }

    pub(in crate::jit) const H: Helpers = Helpers {
        exec_op: 0x1000,
        truthy: 0x2000,
        backedge: 0x3000,
        push_handler: 0x4000,
        pop_handler: 0x5000,
        unwind: 0x6000,
        suspend: 0x7000,
        get: 0x8000,
        set: 0x9000,
        get_site: 0x2_e000,
        set_site: 0x2_f000,
        set_strict: 0xa000,
        init_prop: 0xb000,
        call_method: 0xc000,
        call_value: 0x1_7000,
        call_this: 0x3_4000,
        construct: 0x1_8000,
        construct_info: 0x1_9000,
        construct_result: 0x1_a000,
        global_ref: 0xd000,
        global_mirror: 0x1_f000,
        get_elem: 0xe000,
        set_elem: 0xf000,
        array_len: 0x1_0000,
        get_method_site: 0x1_1000,
        call_with_method: 0x1_2000,
        strict_eq: 0x1_3000,
        add: 0x1_4000,
        arith: 0x1_5000,
        value_bin: 0x1_6000,
        make_rest: 0x1_b000,
        make_arguments: 0x1_c000,
        method_info: 0x1_d000,
        owe_fn_proto: 0x1_e000,
        str_proof: 0x1_f000,
        coll_call: 0x2_1000,
        coll_lookup: 0x2_2000,
        coll_write: 0x2_3000,
        str_call: 0x2_4000,
        lit_string: 0x2_5000,
        math_memo: 0x2_6000,
        hof_call: 0x2_7000,
        direct_fill: 0x2_8000,
        direct_call: 0x2_9000,
        direct_has_own: 0x2_a000,
        enum_keys: 0x2_b000,
        has_prop: 0x2_c000,
        site_fill: 0x2_d000,
        tail_call: 0x3_0000,
        call_spread: 0x3_1000,
        super_call: 0x3_2000,
        ident_op: 0x3_3000,
        entry_poll: 0x3_4000,
    };

    pub(in crate::jit) const L: Layout = Layout {
        realm: 8,
        heap_ptr: 16,
        heap_len: 24,
        stride: 72,
        off_cell_tag: 0,
        cell_object_disc: 0,
        off_od_tag: 0,
        obj_shaped_disc: 0,
        off_jit_flags: 1,
        off_shape: 8,
        off_slots_len: 16,
        off_inline: 24,
        off_extra: 56,
        extra_near: 0,
        extra_rare: 64,
        rare_far_ptr: 0,
        cache_shape_off: 0,
        cache_slot_off: 8,
        cell_array_disc: 3,
        off_arr_side: 2,
        off_arr_inline_len: 3,
        off_arr_inline: 8,
        off_arr_ptr: 40,
        off_arr_len: 48,
        box_disc: 4,
        off_box_val: 8,
        global_epoch: 0x2_0000,
        no_inline_store: 0x3e,
        shape_brands: 16,
        marking: 32,
        off_slot_age: 60,
        off_slot_dirty: 61,
        stack: 40,
        call_depth: 48,
        total_depth: 56,
        max_depth: 64,
        multi_realm: 72,
        vm_mark: 80,
        vmfn_disc: 5,
        off_vmfn_func: 8,
        off_vmfn_caps_inline_len: 12,
        off_vmfn_caps_inline: 16,
        off_vmfn_caps_ptr: 40,
        off_vmfn_caps_len: 48,
        typed: None,
        hosted: 88,
        off_proto: 32,
        rare_acc_len: 8,
        in_created: 96,
        vmfn_plain: 97,
        vmfn_realm: 98,
        free_ptr: 104,
        free_len: 112,
        heap_allocs: 120,
        owed_ptr: 128,
        owed_len: 136,
        owed_cap: 144,
        default_proto: 152,
        main_realm: 99,
        off_slot_gen: 64,
        off_slot_occ: 62,
        slot_occupied: 1,
        off_vmfn_owes_proto: 13,
        off_vmfn_realm: 14,
        off_vmfn_caps_vec: 40,
        empty_vec: [8, 0, 0],
        tagless: 160,
        array_tag: 161,
        proto_index_dirty: 162,
        max_array_len: 168,
        off_arr_proto_set: 4,
        off_arr_cap: 56,
        coll_disc: 6,
        native_disc: 7,
        off_native_id: 8,
        coll: None,
        str: None,
    };

    #[test]
    fn eligible_bodies_encode() {
        let funcs = protos(
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) { s += i * 2.5; } return s; }
             function g(o) { try { return o.x.y; } catch (e) { return 'caught ' + e; } }
             function h(a, b) { if (a <= b && a !== b) return [a, b].map(x => x / 3); return {a, b}; }
             f(10); g({}); h(1, 2);",
        );
        let mut compiled = 0;
        for p in &funcs {
            if eligible(&p.ops, p.is_async, p.is_generator) {
                let entries = osr_entries(&p.ops);
                let sites = Sites::for_ops(&p.ops);
                let native = native_shape(p);
                let code = compile(
                    &p.ops,
                    p.n_regs,
                    (false, false),
                    &entries,
                    (&H, &L, &sites),
                    native,
                );
                assert!(code.is_some(), "{} encodes", p.name);
                compiled += 1;
            }
        }
        assert!(compiled >= 4, "most bodies are eligible ({compiled})");
    }

    /// Element reads and writes encode with their inline typed-array paths
    /// (owned and shared stores).
    #[test]
    fn typed_element_sites_encode() {
        let funcs = protos(
            "function f(a, b) { for (let i = 0; i < a.length; i++) b[i] = a[i] * 2; return b; }
             f([1], [2]);",
        );
        let l = Layout {
            typed: Some(*crate::jit::typed::typed_layout()),
            ..L
        };
        let p = funcs.iter().find(|p| p.name == "f").expect("f");
        assert!(eligible(&p.ops, false, false));
        let sites = Sites::for_ops(&p.ops);
        let with = compile(
            &p.ops,
            p.n_regs,
            (false, false),
            &osr_entries(&p.ops),
            (&H, &l, &sites),
            None,
        );
        let without = compile(
            &p.ops,
            p.n_regs,
            (false, false),
            &osr_entries(&p.ops),
            (&H, &L, &sites),
            None,
        );
        let (with, without) = (with.expect("encodes").0, without.expect("encodes").0);
        assert!(
            with.len() > without.len() + 4 * 100,
            "the typed paths are inline"
        );
    }

    #[test]
    fn frame_bound_ops_are_refused() {
        let start = [Op::GeneratorStart {
            dead: crate::nbvm::DeadRegs::default(),
        }];
        assert_eq!(refusal(&start, false, false), Some("suspension"));
        assert_eq!(refusal(&start, false, true), None);
        assert_eq!(resume_pcs(&start, false, true), Vec::<usize>::new());
        let ops = [Op::TailCallThis {
            callee: 0,
            this: 1,
            args: Vec::new(),
        }];
        assert_eq!(refusal(&ops, false, false), Some("tail call"));
        let ops = [Op::TailCall {
            func: 0,
            args: Vec::new(),
        }];
        assert_eq!(refusal(&ops, false, false), None);
        let ops = [Op::Jump { target: 2 }];
        assert_eq!(refusal(&ops, false, false), Some("branch out of range"));
        assert_eq!(refusal(&[Op::PopHandler], false, false), None);
    }

    /// A body binding a rest parameter or an `arguments` object gets a
    /// native-call entry that makes them (`call_with_inner`'s binding), and
    /// it encodes; a body with `try` regions gets none.
    #[test]
    fn rest_and_arguments_bodies_get_a_making_native_entry() {
        let funcs = protos(
            "function plain(a, b) { return a + b; }
             function rest(a, ...r) { return r.length + a; }
             function onlyrest(...r) { return rest(r[0], 1); }
             function args() { return arguments.length; }
             function both(...r) { return arguments.length + r.length; }
             function guarded(...r) { try { return r[0]; } catch (e) { return 0; } }
             plain; rest; onlyrest; args; both; guarded;",
        );
        let find = |name: &str| funcs.iter().find(|p| p.name == name).expect(name);
        let shape = |name: &str| native_shape(find(name));
        let plain = shape("plain").expect("plain");
        assert!(plain.rest.is_none() && plain.arguments.is_none());
        assert_eq!(shape("rest").and_then(|s| s.rest), Some(1));
        assert_eq!(shape("onlyrest").and_then(|s| s.rest), Some(0));
        assert!(shape("args").and_then(|s| s.arguments).is_some());
        let both = shape("both").expect("both");
        assert!(both.rest == Some(0) && both.arguments.is_some());
        assert!(shape("guarded").is_none(), "try regions: no native entry");
        for name in ["plain", "rest", "onlyrest", "args", "both"] {
            let p = find(name);
            let code = compile(
                &p.ops,
                p.n_regs,
                (false, false),
                &osr_entries(&p.ops),
                (&H, &L, &Sites::for_ops(&p.ops)),
                native_shape(p),
            );
            assert!(code.is_some_and(|(_, at)| at.is_some()), "{name} encodes");
        }
    }

    #[test]
    fn loop_headers_are_entries() {
        let funcs = protos("function f(n) { let s = 0; while (s < n) { s++; } return s; } f;");
        let f = funcs.iter().find(|p| p.name == "f").expect("f");
        let entries = osr_entries(&f.ops);
        assert_eq!(entries.len(), 1, "one loop: {:?}", f.ops);
        let back = f.ops.iter().enumerate().any(|(pc, op)| {
            matches!(op, Op::Jump { target } | Op::JumpIfFalse { target, .. }
                if *target <= pc && *target == entries[0])
        });
        assert!(back, "the entry is a backward branch's target");
    }

    /// A body with calls inlined (`a64_inline`) encodes: a call of a value
    /// with two ways, a method call, in a loop inside a `try`; every
    /// inlined op lies in its guard's region, and the entries are the
    /// function's own loop headers only.
    #[test]
    fn spliced_bodies_encode() {
        use crate::jit::inline::{Candidate, expand};
        let funcs = protos(
            "function leaf(x) { return x + 1; }
             function other(x) { let t = 0; while (t < x) t = t + 2; return t; }
             function m(a) { return a - this.k; }
             function f(n, g, h, o) {
               let s = 0;
               for (let i = 0; i < n; i++) {
                 try { s += g(i) + o.m(i) + h(i); } catch (e) { s = 0; }
               }
               return s;
             }
             f;",
        );
        let find = |name: &str| funcs.iter().position(|p| p.name == name).expect(name);
        let cand = |i: usize| Candidate {
            key: i as u64 | ((funcs[i].n_captures as u64) << 32),
            proto: &funcs[i],
            warm: Vec::new(),
            nested: Vec::new(),
            demote: Vec::new(),
            kinds: Vec::new(),
        };
        let p = &funcs[find("f")];
        let e = expand(p, &[], &|_, op| {
            let cands = match op {
                Op::CallValue { .. } => alloc::vec![cand(find("leaf")), cand(find("other"))],
                Op::CallMethod { .. } => alloc::vec![cand(find("m"))],
                _ => Vec::new(),
            };
            super::super::a64_inline::filter(op, cands)
        })
        .expect("inlined");
        let plan = super::super::a64_inline::Plan::new(&e.ops, e.orig_of.clone()).expect("plan");
        assert_eq!(plan.guards.len(), 5, "two sites of two ways, one of one");
        // (Each two-way site's second way takes what its first found.)
        let later = plan
            .guards
            .iter()
            .filter(|g| g.share == Some(super::super::a64_inline::Share::Later))
            .count();
        assert!(plan.shares() && later == 2, "the later ways share");
        for g in &plan.guards {
            assert!((g.pc + 2..g.leave).all(|q| plan.region[q].is_some()));
            assert!(plan.region[g.pc].is_none() && plan.region[g.leave].is_none());
        }
        let mut entries = osr_entries(&e.ops);
        let all = entries.len();
        entries.retain(|&t| plan.own(t) != usize::MAX);
        assert!(
            entries.len() == 1 && all == 3,
            "the inlined loops are no entries"
        );
        let code = compile_with(
            &e.ops,
            e.n_regs,
            (false, false),
            &entries,
            (&H, &L, &Sites::for_ops(&e.ops)),
            native_shape(p),
            Some(&plan),
        );
        assert!(code.is_some(), "the spliced body encodes");
    }

    /// Calls inlined three levels deep (`a64_inline`, `inline::Candidate::
    /// nested`): a method whose `new` is inlined in turn, a getter whose
    /// method call is, and that method's own call: the plan nests their
    /// guards, and the body encodes.
    #[test]
    fn nested_bodies_encode() {
        use crate::jit::inline::{Candidate, expand};
        // (Hosted: a `new` of a function value.)
        let hosted = |src: &str| {
            let program = crate::parser::Parser::parse_program(src).expect("parse");
            let mut table = Vec::new();
            crate::nbvm::compile_program_into(&program, true, &mut table).expect("compile");
            table
        };
        let funcs = hosted(
            "function Vec(x, y) { this.x = x; this.y = y; }
             function add(o, V) { return new V(this.x + o.x, this.y + o.y); }
             function dot(o) { return this.x * o.x + this.sq(o.y); }
             function sq(y) { return y * y; }
             function f(v, d, n, V) {
               let t = 0;
               for (let i = 0; i < n; i++) { v = v.add(d, V); t += v.dot(d); }
               return t;
             }
             f;",
        );
        let find = |name: &str| funcs.iter().position(|p| p.name == name).expect(name);
        fn cand<'a>(
            funcs: &'a [crate::nbvm::FnProto],
            i: usize,
            nested: Vec<(usize, Candidate<'a>)>,
        ) -> Candidate<'a> {
            Candidate {
                key: i as u64 | ((funcs[i].n_captures as u64) << 32),
                proto: &funcs[i],
                warm: Vec::new(),
                nested,
                demote: Vec::new(),
                kinds: Vec::new(),
            }
        }
        let site = |f: usize, pred: &dyn Fn(&Op) -> bool| {
            let at = funcs[f].ops.iter().position(pred);
            at.unwrap_or_else(|| panic!("site in {:?}", funcs[f].ops))
        };
        let (add, dot, sq, ctor) = (find("add"), find("dot"), find("sq"), find("Vec"));
        let p = &funcs[find("f")];
        let e = expand(p, &[], &|_, op| {
            let cands = match op {
                Op::CallMethod { key, .. } | Op::CallWithMethod { key, .. } if key == "add" => {
                    let at = site(add, &|o| matches!(o, Op::Construct { .. }));
                    alloc::vec![cand(
                        &funcs,
                        add,
                        alloc::vec![(at, cand(&funcs, ctor, Vec::new()))]
                    )]
                }
                Op::CallMethod { key, .. } | Op::CallWithMethod { key, .. } if key == "dot" => {
                    let at = site(dot, &|o| {
                        matches!(o, Op::CallMethod { .. } | Op::CallWithMethod { .. })
                    });
                    alloc::vec![cand(
                        &funcs,
                        dot,
                        alloc::vec![(at, cand(&funcs, sq, Vec::new()))]
                    )]
                }
                _ => Vec::new(),
            };
            super::super::a64_inline::filter(op, cands)
        })
        .expect("inlined");
        let plan = super::super::a64_inline::Plan::new(&e.ops, e.orig_of.clone()).expect("plan");
        assert_eq!(plan.guards.len(), 4, "two sites, each with an inner one");
        assert_eq!(plan.levels, 2);
        for g in &plan.guards {
            assert!((g.pc + 2..g.leave).all(|q| plan.region[q].is_some()));
            if let Some(o) = g.parent {
                let o = &plan.guards[o as usize];
                assert!(o.pc < g.pc && g.leave < o.leave, "nested in its parent");
            }
        }
        let code = compile_with(
            &e.ops,
            e.n_regs,
            (false, false),
            &osr_entries(&e.ops),
            (&H, &L, &Sites::for_ops(&e.ops)),
            native_shape(p),
            Some(&plan),
        );
        assert!(code.is_some(), "the nested body encodes");
    }
}
