//! The array higher-order built-ins, run inside the VM.
//!
//! `arr.map(f)` with a VM closure `f` used to be a delegated host call: the
//! VM lent its realm to the host, the host's `Array.prototype.map` looped, and
//! every element's callback re-entered the VM through a fresh context
//! (`call_vm_function`): two realm swaps, a context built and dropped, and the
//! generic host call path, per element. Here the loop runs in the calling VM
//! context instead, and each callback is an ordinary VM call
//! ([`call_closure`]), which takes the tiered / compiled path like any other.
//!
//! The loops follow the ECMA-262 algorithms (23.1.3) step by step. What makes
//! them cheap is only how each step is *performed*:
//!
//! * The method is recognized by identity: the receiver's `key` resolves,
//!   through an ordinary chain of data properties, to the built-in
//!   `%Array.prototype%` function of that name. A replaced, deleted or
//!   shadowed method, an accessor or an exotic object on the way, all miss.
//! * `LengthOfArrayLike(O)` of a dense array (no sparse tail) is its element
//!   count, read once.
//! * Per index, `HasProperty(O, k)` + `Get(O, k)` of a *present dense slot* is
//!   the slot itself (an index accessor lives in the side table over a hole).
//!   Anything else — a hole, an index past a callback's truncation — is asked
//!   of the host with its full `[[HasProperty]]` / `[[Get]]` (the prototype
//!   chain, inherited getters, proxies). The check is repeated per element, so
//!   a callback that mutates the array is observed exactly as the spec says.
//! * `ArraySpeciesCreate(O, n)` is taken here only when it is the default
//!   `ArrayCreate(n)`: `O.constructor` is a data property holding `%Array%`
//!   whose `@@species` is still the built-in getter (which returns `this`).
//!   Those reads have no side effects, so doing them up front is exact.
//!
//! Everything else (a native or bound callback, a typed array, a subclass, a
//! custom species, more than one realm) returns `None`: the host's built-in
//! runs as before.
//!
//! GC: the loop publishes the caller's registers plus the receiver, callback,
//! `thisArg` and the result / accumulator into [`Ctx::frame_shadow`] (the same
//! protocol as a JS-to-JS call), so a collection inside a callback sees every
//! value the loop still holds.

use super::stack_trace::NativeName;
use super::{
    Ctx, FnProto, HostError, Realm, VmError, call_closure, host_get, host_get_str, vm_error,
    with_host,
};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{N_ARRAY_PROTO_FN, N_BASE_ARRAY, N_TYPED_ARRAY_SPECIES};
use alloc::vec::Vec;

/// Whether the lean loop is on (`KATAAN_JIT_HOFLEAN=0` turns it off; read
/// once per process): a caller whose register window is on the register
/// stack (a GC root already) is not published again, a present dense
/// element is read once (no absent-run probe first), and a compiled
/// callback keeps a few captures in place (`jit_tier::CompiledCallback`).
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn lean_on() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_HOFLEAN").is_none_or(|v| v != "0"))
}

/// See the JIT build's.
#[cfg(not(all(feature = "jit", jit_native)))]
#[inline]
pub(super) fn lean_on() -> bool {
    false
}

/// The built-ins this module runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hof {
    ForEach,
    Map,
    Filter,
    Some,
    Every,
    Find,
    FindIndex,
    FindLast,
    FindLastIndex,
    Reduce,
    ReduceRight,
    Sort,
    FlatMap,
}

/// `op`'s code for compiled code's direct call (`jit_tier::jit_helper_hof_call`).
#[cfg(all(feature = "jit", jit_native))]
#[must_use]
pub(crate) fn hof_code(op: Hof) -> usize {
    op as usize
}

/// The built-in of a [`hof_code`].
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn hof_of_code(code: usize) -> Option<Hof> {
    const ALL: [Hof; 13] = [
        Hof::ForEach,
        Hof::Map,
        Hof::Filter,
        Hof::Some,
        Hof::Every,
        Hof::Find,
        Hof::FindIndex,
        Hof::FindLast,
        Hof::FindLastIndex,
        Hof::Reduce,
        Hof::ReduceRight,
        Hof::Sort,
        Hof::FlatMap,
    ];
    ALL.iter().copied().find(|&h| h as usize == code)
}

/// The built-in `Array.prototype` method named `name`, if it is one of these.
pub(crate) fn hof_for(name: &[u8]) -> Option<Hof> {
    Some(match name {
        b"forEach" => Hof::ForEach,
        b"map" => Hof::Map,
        b"filter" => Hof::Filter,
        b"some" => Hof::Some,
        b"every" => Hof::Every,
        b"find" => Hof::Find,
        b"findIndex" => Hof::FindIndex,
        b"findLast" => Hof::FindLast,
        b"findLastIndex" => Hof::FindLastIndex,
        b"reduce" => Hof::Reduce,
        b"reduceRight" => Hof::ReduceRight,
        b"sort" => Hof::Sort,
        b"flatMap" => Hof::FlatMap,
        _ => return None,
    })
}

/// `key` looked up along `h`'s prototype chain when every object on the way
/// is ordinary and holds no accessor for it: `Ok(Some(v))` for a data
/// property, `Ok(None)` when absent. `Err(())` when the lookup could run code
/// or be exotic (an accessor, a proxy, a module namespace, …).
pub(super) fn chain_data(realm: &Realm, h: Handle, key: &str) -> Result<Option<NanBox>, ()> {
    let mut cur = Some(h);
    let mut depth = 0usize;
    while let Some(c) = cur {
        if !realm.is_ordinary_get_cell(c) || realm.is_host_exotic(c) {
            return Err(());
        }
        if realm.accessor(c, key).is_some() {
            return Err(());
        }
        if let Some(v) = realm.get_property(c, key) {
            return Ok(Some(v));
        }
        depth += 1;
        if depth > 64 {
            return Err(());
        }
        cur = realm.object_proto(c);
    }
    Ok(None)
}

/// Whether `ArraySpeciesCreate(O, n)` for the array `h` is the default
/// `ArrayCreate(n)`, decided with no observable effect (see the module docs).
/// From the realm's memo when it covers `h` (see [`default_species_armed`]).
pub(super) fn default_species(realm: &Realm, h: Handle) -> bool {
    if let Some(ok) = species_memo_hit(realm, h) {
        return ok;
    }
    default_species_walk(realm, h)
}

/// [`default_species`], arming the realm's memo (see
/// [`ArraySpeciesMemo`](crate::realm::builtins_fast::ArraySpeciesMemo)) on
/// a positive walk for an array with no own named properties, so the next
/// such array with the same prototype skips the walk.
pub(super) fn default_species_armed(realm: &mut Realm, h: Handle) -> bool {
    if let Some(ok) = species_memo_hit(realm, h) {
        return ok;
    }
    if !default_species_walk(realm, h) {
        return false;
    }
    if !realm.is_host_exotic(h)
        && let Some(p) = realm.plain_array_root_proto(h)
        && let Some(Some(at)) = realm.watch_get_chain(p, "constructor")
        && let Some(ctor) = realm.stamped_slot(&at).and_then(|c| c.as_handle())
    {
        // The `@@species` getter lives on `%Array%` itself: watched too, so
        // redefining that accessor moves the epoch.
        realm.watch_cell(ctor);
        realm.species_memo = Some(alloc::boxed::Box::new(
            crate::realm::builtins_fast::ArraySpeciesMemo {
                proto: p.to_raw(),
                stamp: crate::object::proto_epoch(),
                at,
                ctor,
            },
        ));
    }
    true
}

/// `Some(true)` when the memo covers the array `h`: `h` owns no named
/// property (so no own `constructor`) and has the realm's first
/// `%Array.prototype%` as its prototype (as its sticky flags tell), that
/// prototype is the memo's, the epoch is the memo's, and the found slot
/// still holds the memo's `%Array%` (an in-place write would not move the
/// epoch; redefining `%Array%`'s `@@species` accessor would, as `%Array%` is
/// watched). `None` otherwise (the walk decides).
#[inline]
fn species_memo_hit(realm: &Realm, h: Handle) -> Option<bool> {
    let m = realm.species_memo.as_deref()?;
    if m.stamp != crate::object::proto_epoch()
        || realm.plain_array_root_proto(h).map(Handle::to_raw) != Some(m.proto)
        || realm.is_host_exotic(h)
        || realm.stamped_slot(&m.at).and_then(|c| c.as_handle()) != Some(m.ctor)
    {
        return None;
    }
    Some(true)
}

/// Whether `ch` is `%Array%` with its built-in `@@species` getter.
fn species_getter_intrinsic(realm: &Realm, ch: Handle) -> bool {
    if realm.native_at(ch) != Some(N_BASE_ARRAY) {
        return false;
    }
    let Some(key) = realm.vm_array_iter().species_key.as_deref() else {
        return false;
    };
    realm.accessor(ch, key).is_some_and(|(g, _)| {
        g.as_handle()
            .is_some_and(|g| realm.native_at(Handle::from_raw(g)) == Some(N_TYPED_ARRAY_SPECIES))
    })
}

/// [`default_species`] by the lookups themselves.
fn default_species_walk(realm: &Realm, h: Handle) -> bool {
    let Ok(Some(c)) = chain_data(realm, h, "constructor") else {
        return false;
    };
    let Some(ch) = c.as_handle().map(Handle::from_raw) else {
        return false;
    };
    species_getter_intrinsic(realm, ch)
}

/// `recv[key](...args)` when `recv` is a plain array, `key` resolves to one
/// of the built-ins above, and the callback is a VM closure; `None` to take
/// the ordinary (host) call path. This resolves the method itself (an
/// ordinary data-property chain walk); a call site that has already proven
/// which intrinsic it calls enters [`run`] directly (`native_call`).
pub(super) fn try_call(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    key: &str,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    let h = Handle::from_raw(recv.as_handle()?);
    ctx.realm.array_elements(h)?;
    let op = hof_for(key.as_bytes())?;
    // The method must be the built-in `Array.prototype[key]` itself.
    let m = Handle::from_raw(chain_data(&ctx.realm, h, key).ok()??.as_handle()?);
    let (id, target) = ctx.realm.bound_native_at(m)?;
    // (Another realm's built-in makes its realm's arrays: the host's.)
    if id != N_ARRAY_PROTO_FN
        || !ctx.realm.is_running_realm_fn(m)
        || ctx.realm.string_value(target).as_deref() != Some(key)
    {
        return None;
    }
    run(ctx, funcs, regs, recv, op, args)
}

/// The built-in `op` called with `this = recv` and `args` — the caller has
/// established that the method called *is* that intrinsic — when `recv` is
/// a plain array, the callback a VM closure, and (`map`/`filter`) the species
/// the default; `None` to take the ordinary (host) call path. `regs` are the
/// calling frame's registers, published for the GC while the loop runs.
pub(super) fn run(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    op: Hof,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    // (The built-in's activation, for stack traces: `at Array.map`.)
    let frame = ctx
        .realm
        .push_native_frame(hof_name(op).code(), recv, false);
    let r = run_unframed(ctx, funcs, regs, recv, op, args);
    ctx.realm.pop_native_frame(frame);
    r
}

/// The stack-trace name of `op`.
fn hof_name(op: Hof) -> NativeName {
    match op {
        Hof::ForEach => NativeName::ForEach,
        Hof::Map => NativeName::Map,
        Hof::Filter => NativeName::Filter,
        Hof::Some => NativeName::Some,
        Hof::Every => NativeName::Every,
        Hof::Find => NativeName::Find,
        Hof::FindIndex => NativeName::FindIndex,
        Hof::FindLast => NativeName::FindLast,
        Hof::FindLastIndex => NativeName::FindLastIndex,
        Hof::Reduce => NativeName::Reduce,
        Hof::ReduceRight => NativeName::ReduceRight,
        Hof::Sort => NativeName::Sort,
        Hof::FlatMap => NativeName::FlatMap,
    }
}

/// [`run`] once the built-in's frame is entered.
fn run_unframed(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    op: Hof,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    let h = Handle::from_raw(recv.as_handle()?);
    let len = ctx.realm.array_elements(h)?.len();
    let cb = args.first().copied()?;
    // (In any realm: the caller proved the method the running realm's own;
    // what it makes, `ArraySpeciesCreate`'s array, is made in the running
    // realm, and the callback's call enters its own realm.)
    if !cb
        .as_handle()
        .is_some_and(|c| ctx.realm.is_vm_function(Handle::from_raw(c)))
        // A sparse tail (`length` beyond the dense storage) is the host's.
        || ctx.realm.array_length(h) != Some(len)
    {
        return None;
    }
    if matches!(op, Hof::Map | Hof::Filter | Hof::FlatMap)
        && !default_species_armed(&mut ctx.realm, h)
    {
        return None;
    }
    // `sort` collects then writes back; here only over an array whose every
    // index in range is a present, ordinary data slot (the host's precise
    // `SortIndexedProperties` path takes the rest).
    if op == Hof::Sort
        && (ctx.realm.array_has_index_overrides(h)
            || ctx
                .realm
                .array_elements(h)
                .is_some_and(|e| e.iter().any(|v| v.is_hole())))
    {
        return None;
    }
    let this_arg = args.get(1).copied().unwrap_or(NanBox::undefined());
    #[cfg(all(feature = "jit", jit_native))]
    if let Some(r) = run_direct(ctx, funcs, regs, recv, h, len, op, cb, this_arg, args) {
        return Some(r);
    }
    // Publish the caller's registers (unless they are a GC root already)
    // and everything the loop holds.
    let mark = ctx.frame_shadow.len();
    #[cfg(all(feature = "jit", jit_native))]
    let rooted = lean_on() && super::jit_tier::on_register_stack(ctx, regs);
    #[cfg(not(all(feature = "jit", jit_native)))]
    let rooted = false;
    if !rooted {
        ctx.frame_shadow.extend_from_slice(regs);
    }
    ctx.frame_shadow.extend_from_slice(&[recv, cb, this_arg]);
    let slot = ctx.frame_shadow.len();
    ctx.frame_shadow.push(NanBox::undefined());
    ctx.frames_published += 1;
    let mut l = Loop {
        callee: Callee::new(ctx, funcs, cb),
        h,
        recv,
        this_arg,
        slot,
    };
    let r = match op {
        Hof::Sort => l.sort(ctx, len),
        Hof::FlatMap => {
            let callee = &mut l.callee;
            flat_map_steps(ctx, recv, h, len, |ctx, a| callee.invoke(ctx, a, this_arg))
        }
        Hof::Reduce | Hof::ReduceRight => l.reduce(ctx, len, op == Hof::ReduceRight, args),
        _ => l.iterate(ctx, len, op),
    };
    ctx.frames_published -= 1;
    ctx.frame_shadow.truncate(mark);
    Some(r)
}

/// `Array.from(items, mapFn, thisArg)` with `this` the (single) realm's own
/// `%Array%`, `items` a string primitive whose iteration is the built-in
/// String Iterator (`iter_fast::open_string`), and `mapFn` absent /
/// `undefined` or a VM closure: `Construct(%Array%)` makes a fresh array no
/// code can see, each step decodes one code point (the String Iterator's
/// `next`, captured at `GetIterator`, runs no code), each mapped value is an
/// append, and a throwing `mapFn` closes the iterator (calling a `return`
/// that some code put on `%StringIteratorPrototype%`'s chain, made real at
/// its position first) before the throw propagates. `None` for anything
/// else (the host's built-in).
#[allow(clippy::too_many_arguments)]
pub(super) fn from_string(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    ctor: Handle,
    items: NanBox,
    map_fn: NanBox,
    this_arg: NanBox,
) -> Option<Result<NanBox, VmError>> {
    let frame = ctx.realm.push_native_frame(
        NativeName::ArrayFrom.code(),
        NanBox::handle(ctor.to_raw()),
        false,
    );
    let r = from_string_unframed(ctx, funcs, regs, ctor, items, map_fn, this_arg);
    ctx.realm.pop_native_frame(frame);
    r
}

/// [`from_string`] once the built-in's frame is entered.
#[allow(clippy::too_many_arguments)]
fn from_string_unframed(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    ctor: Handle,
    items: NanBox,
    map_fn: NanBox,
    this_arg: NanBox,
) -> Option<Result<NanBox, VmError>> {
    if !ctx.realm.realm_fast_for(ctor) || ctx.realm.native_at(ctor) != Some(N_BASE_ARRAY) {
        return None;
    }
    let mapping = !map_fn.is_undefined();
    if mapping
        && !map_fn
            .as_handle()
            .is_some_and(|c| ctx.realm.is_vm_function(Handle::from_raw(c)))
    {
        return None;
    }
    if !super::iter_fast::open_string(&mut ctx.realm, items) {
        return None;
    }
    let s = Handle::from_raw(items.as_handle()?);
    // Publish the caller's registers (unless a GC root already) and what
    // the loop holds; the result's elements follow on the frame shadow.
    let mark = ctx.frame_shadow.len();
    #[cfg(all(feature = "jit", jit_native))]
    let rooted = lean_on() && super::jit_tier::on_register_stack(ctx, regs);
    #[cfg(not(all(feature = "jit", jit_native)))]
    let rooted = false;
    if !rooted {
        ctx.frame_shadow.extend_from_slice(regs);
    }
    ctx.frame_shadow
        .extend_from_slice(&[items, map_fn, this_arg]);
    ctx.frames_published += 1;
    let out = ctx.frame_shadow.len();
    let mut callee = mapping.then(|| Callee::new(ctx, funcs, map_fn));
    let mut cursor = 0usize;
    let mut k = 0usize;
    let r = loop {
        let v = match super::iter_fast::string_code_point(&mut ctx.realm, s, &mut cursor) {
            Ok(Some(v)) => v,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        let v = match &mut callee {
            None => v,
            Some(c) => match c.invoke(ctx, &[v, NanBox::number(k as f64)], this_arg) {
                Ok(r) => r,
                Err(e) => {
                    // `IteratorClose(iteratorRecord, completion)` with a throw
                    // completion: a `return` found is called (its outcome
                    // ignored), then the throw goes on.
                    if matches!(e, VmError::Thrown(_))
                        && !super::iter_fast::string_return_absent(&ctx.realm)
                        && let Some(it) = with_host(ctx, |h| h.array_iterator_at(items, cursor))
                        && it.as_handle().is_some()
                    {
                        ctx.frame_shadow.push(it);
                        let _ = with_host(ctx, |h| h.iter_close(it));
                    }
                    break Err(e);
                }
            },
        };
        ctx.frame_shadow.push(v);
        k += 1;
    };
    let r = r.map(|()| {
        let elems = ctx.frame_shadow.split_off(out);
        NanBox::handle(ctx.realm.new_array(elems).to_raw())
    });
    ctx.frames_published -= 1;
    ctx.frame_shadow.truncate(mark);
    Some(r)
}

/// [`run`]'s lean lane for `forEach`, `map`, `filter`, `some`, `every`, the
/// `find` family and `reduce` / `reduceRight`:
/// a caller whose window is a GC root already (on the register stack) and
/// a callback whose compiled body is entered through its native-call entry
/// (`jit_tier::DirectCallee`), the steps [`Loop::iterate`] takes with none of
/// its per-call setup. `None`, having done nothing, for anything else.
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
fn run_direct(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    h: Handle,
    len: usize,
    op: Hof,
    cb: NanBox,
    this_arg: NanBox,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    if op == Hof::Sort || !lean_on() || !super::jit_tier::on_register_stack(ctx, regs) {
        return None;
    }
    let (fid, _) = ctx.realm.vm_function(Handle::from_raw(cb.as_handle()?))?;
    let id = fid as usize;
    let proto = funcs.get(id).filter(|p| !p.class_ctor)?;
    let direct = super::jit_tier::DirectCallee::new(ctx, proto, id)?;
    // The loop's roots: the receiver, callback and `thisArg`, then (`map`,
    // `filter`) the result's elements, as `Loop::iterate` keeps them.
    let mark = ctx.frame_shadow.len();
    ctx.frame_shadow.extend_from_slice(&[recv, cb, this_arg]);
    ctx.frames_published += 1;
    let out = ctx.frame_shadow.len();
    if op == Hof::Map {
        ctx.frame_shadow.reserve(len);
    }
    let r = match op {
        Hof::FlatMap => flat_map_steps(ctx, recv, h, len, |ctx, a| {
            match direct.call(ctx, funcs, cb, this_arg, a) {
                Some(r) => r,
                None => call_closure(ctx, funcs, cb, a, this_arg),
            }
        }),
        Hof::Find | Hof::FindIndex | Hof::FindLast | Hof::FindLastIndex => {
            direct_find(ctx, funcs, &direct, recv, h, len, op, cb, this_arg)
        }
        Hof::Reduce | Hof::ReduceRight => {
            direct_reduce(ctx, funcs, &direct, recv, h, len, op, cb, args)
        }
        _ => direct_steps(ctx, funcs, &direct, recv, h, len, op, cb, this_arg),
    };
    let r = r.map(|v| match op {
        Hof::Map | Hof::Filter => {
            let elems = ctx.frame_shadow.split_off(out);
            NanBox::handle(ctx.realm.new_array(elems).to_raw())
        }
        _ => v,
    });
    ctx.frames_published -= 1;
    ctx.frame_shadow.truncate(mark);
    Some(r)
}

/// [`run_direct`]'s steps `0..len`: the built-in's result for `some` /
/// `every` / `forEach` (`map` / `filter` leave theirs on the frame shadow).
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
fn direct_steps(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    direct: &super::jit_tier::DirectCallee,
    recv: NanBox,
    h: Handle,
    len: usize,
    op: Hof,
    cb: NanBox,
    this_arg: NanBox,
) -> Result<NanBox, VmError> {
    for k in 0..len {
        // `HasProperty(O, k)` + `Get(O, k)`: a present dense slot is both;
        // anything else is the host's (`element_general`).
        let present = ctx
            .realm
            .array_elements(h)
            .and_then(|e| e.get(k).copied())
            .filter(|v| !v.is_hole());
        let v = match present {
            Some(v) => v,
            None => match element_general(ctx, recv, k, true)? {
                Some(v) => v,
                None => {
                    if op == Hof::Map {
                        ctx.frame_shadow.push(NanBox::hole());
                    }
                    continue;
                }
            },
        };
        let a = [v, NanBox::number(k as f64), recv];
        let r = match direct.call(ctx, funcs, cb, this_arg, &a) {
            Some(r) => r?,
            None => call_closure(ctx, funcs, cb, &a, this_arg)?,
        };
        match op {
            Hof::Map => ctx.frame_shadow.push(r),
            Hof::Filter if ctx.realm.truthy(r) => ctx.frame_shadow.push(v),
            Hof::Some if ctx.realm.truthy(r) => return Ok(NanBox::boolean(true)),
            Hof::Every if !ctx.realm.truthy(r) => return Ok(NanBox::boolean(false)),
            _ => {}
        }
    }
    Ok(match op {
        Hof::Some => NanBox::boolean(false),
        Hof::Every => NanBox::boolean(true),
        _ => NanBox::undefined(),
    })
}

/// [`run_direct`]'s `find` / `findIndex` / `findLast` / `findLastIndex`
/// (23.1.3.9-12): every index of `0..len` (descending for the last two)
/// read with a plain `Get` — a present dense slot, else the host's
/// (`element_general`) — and the callback called on it; the first truthy
/// result decides. (`kValue` is the callee's argument, so a value a getter
/// produced stays rooted across the call it is returned after.)
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
fn direct_find(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    direct: &super::jit_tier::DirectCallee,
    recv: NanBox,
    h: Handle,
    len: usize,
    op: Hof,
    cb: NanBox,
    this_arg: NanBox,
) -> Result<NanBox, VmError> {
    let back = matches!(op, Hof::FindLast | Hof::FindLastIndex);
    let index = matches!(op, Hof::FindIndex | Hof::FindLastIndex);
    for n in 0..len {
        let k = if back { len - 1 - n } else { n };
        let present = ctx
            .realm
            .array_elements(h)
            .and_then(|e| e.get(k).copied())
            .filter(|v| !v.is_hole());
        let v = match present {
            Some(v) => v,
            None => element_general(ctx, recv, k, false)?.unwrap_or(NanBox::undefined()),
        };
        let a = [v, NanBox::number(k as f64), recv];
        let r = match direct.call(ctx, funcs, cb, this_arg, &a) {
            Some(r) => r?,
            None => call_closure(ctx, funcs, cb, &a, this_arg)?,
        };
        if ctx.realm.truthy(r) {
            return Ok(if index { NanBox::number(k as f64) } else { v });
        }
    }
    Ok(if index {
        NanBox::number(-1.0)
    } else {
        NanBox::undefined()
    })
}

/// [`run_direct`]'s `reduce` / `reduceRight` (23.1.3.24-25): the accumulator
/// (the initial value, else the first present element; none is a
/// TypeError) folded over the present indices of `0..len`, each
/// `HasProperty` + `Get` a present dense slot or the host's. The
/// accumulator stays rooted on the frame shadow (the slot pushed here)
/// while the host may run code between calls.
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
fn direct_reduce(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    direct: &super::jit_tier::DirectCallee,
    recv: NanBox,
    h: Handle,
    len: usize,
    op: Hof,
    cb: NanBox,
    args: &[NanBox],
) -> Result<NanBox, VmError> {
    let right = op == Hof::ReduceRight;
    let at = |n: usize| if right { len - 1 - n } else { n };
    let slot = ctx.frame_shadow.len();
    ctx.frame_shadow.push(NanBox::undefined());
    let element = |ctx: &mut Ctx, k: usize| -> Result<Option<NanBox>, VmError> {
        match ctx
            .realm
            .array_elements(h)
            .and_then(|e| e.get(k).copied())
            .filter(|v| !v.is_hole())
        {
            Some(v) => Ok(Some(v)),
            None => element_general(ctx, recv, k, true),
        }
    };
    let mut n = 0;
    let mut acc = if args.len() >= 2 {
        args[1]
    } else {
        loop {
            if n >= len {
                let e = vm_error(
                    ctx,
                    "TypeError",
                    "Reduce of empty array with no initial value",
                );
                return Err(VmError::Thrown(e));
            }
            let k = at(n);
            n += 1;
            if let Some(v) = element(ctx, k)? {
                break v;
            }
        }
    };
    while n < len {
        let k = at(n);
        n += 1;
        ctx.frame_shadow[slot] = acc;
        let Some(v) = element(ctx, k)? else {
            continue;
        };
        let a = [acc, v, NanBox::number(k as f64), recv];
        acc = match direct.call(ctx, funcs, cb, NanBox::undefined(), &a) {
            Some(r) => r?,
            None => call_closure(ctx, funcs, cb, &a, NanBox::undefined())?,
        };
    }
    Ok(acc)
}

/// `flatMap`'s `FlattenIntoArray(A, O, len, 0, 1, mapper, thisArg)`
/// (23.1.3.14.1) over the array `recv` (`h`), `A` the default
/// `ArrayCreate(0)` (checked by the caller): unreachable from user code until
/// it is returned, so its elements are collected (rooted) on the frame
/// shadow and the array is made from them at the end — each
/// `CreateDataPropertyOrThrow(A, targetIndex, …)` is the next entry. Per
/// present index (`HasProperty` + `Get`: a present dense slot, else the
/// host's), the mapper (`call`) runs; a result that is an Array (`IsArray`,
/// which sees through proxies and throws for a revoked one) is spread one
/// level — its `LengthOfArrayLike` read first, then each index `HasProperty` and
/// `Get` live (holes inherited or skipped, a getter's mutation observed) —
/// and anything else is appended as is.
fn flat_map_steps<F>(
    ctx: &mut Ctx,
    recv: NanBox,
    h: Handle,
    len: usize,
    mut call: F,
) -> Result<NanBox, VmError>
where
    F: FnMut(&mut Ctx, &[NanBox]) -> Result<NanBox, VmError>,
{
    // The mapper's current result stays rooted while its elements are read
    // (a getter may collect); the output follows it.
    let held = ctx.frame_shadow.len();
    ctx.frame_shadow.push(NanBox::undefined());
    let out = ctx.frame_shadow.len();
    let r = (|| {
        for k in 0..len {
            let present = ctx
                .realm
                .array_elements(h)
                .and_then(|e| e.get(k).copied())
                .filter(|v| !v.is_hole());
            let v = match present {
                Some(v) => v,
                None => match element_general(ctx, recv, k, true)? {
                    Some(v) => v,
                    None => continue,
                },
            };
            let r = call(ctx, &[v, NanBox::number(k as f64), recv])?;
            ctx.frame_shadow[held] = r;
            let Some(inner) = flatten_source(ctx, r)? else {
                ctx.frame_shadow.push(r);
                continue;
            };
            // `LengthOfArrayLike(element)`: an Array's own `length` (a data
            // property), or, through a proxy, `ToLength(Get(element,
            // "length"))`.
            let n = match inner {
                Some(ih) => ctx.realm.array_length(ih).unwrap_or(0),
                None => {
                    let l = host_get_str(ctx, r, "length", None)?;
                    let l = with_host(ctx, |host| host.unary(crate::ast::UnaryOp::Plus, l))
                        .unwrap_or(Err(HostError::Fault))
                        .map_err(VmError::from)?;
                    let l = l.as_number().unwrap_or(0.0);
                    if l.is_nan() || l <= 0.0 {
                        0
                    } else {
                        l.min(9_007_199_254_740_991.0) as usize
                    }
                }
            };
            for i in 0..n {
                let present = inner.and_then(|ih| {
                    ctx.realm
                        .array_elements(ih)
                        .and_then(|e| e.get(i).copied())
                        .filter(|v| !v.is_hole())
                });
                let e = match present {
                    Some(e) => e,
                    None => match element_general(ctx, r, i, true)? {
                        Some(e) => e,
                        None => continue,
                    },
                };
                ctx.frame_shadow.push(e);
            }
        }
        Ok(())
    })();
    let elems = ctx.frame_shadow.split_off(out);
    ctx.frame_shadow.truncate(held);
    r.map(|()| NanBox::handle(ctx.realm.new_array(elems).to_raw()))
}

/// `IsArray(v)` for `flatMap`'s step: `None` when `v` is not an Array;
/// `Some(Some(h))` for an Array exotic object `h` itself, `Some(None)` for a
/// proxy whose (innermost) target is one (its reads then go through the
/// proxy); a `TypeError` for a revoked proxy on the way.
fn flatten_source(ctx: &mut Ctx, v: NanBox) -> Result<Option<Option<Handle>>, VmError> {
    let mut cur = v;
    let mut proxied = false;
    for _ in 0..1000 {
        let Some(raw) = cur.as_handle() else {
            return Ok(None);
        };
        let ch = Handle::from_raw(raw);
        if ctx.realm.proxy_revoked(ch) {
            let e = vm_error(
                ctx,
                "TypeError",
                "Cannot perform operation on a revoked proxy",
            );
            return Err(VmError::Thrown(e));
        }
        if let Some((target, _)) = ctx.realm.proxy_at(ch) {
            proxied = true;
            cur = NanBox::handle(target.to_raw());
            continue;
        }
        if !ctx.realm.is_array(ch) || ctx.realm.is_vm_function(ch) {
            return Ok(None);
        }
        return Ok(Some((!proxied).then_some(ch)));
    }
    Ok(None)
}

/// `HasProperty(O, k)` (when `probe`) then `Get(O, k)` of the array `recv`
/// by the host's full `[[HasProperty]]` / `[[Get]]`: `None` for an absent
/// index.
#[cold]
fn element_general(
    ctx: &mut Ctx,
    recv: NanBox,
    k: usize,
    probe: bool,
) -> Result<Option<NanBox>, VmError> {
    let key = NanBox::handle(ctx.realm.new_string(&alloc::format!("{k}")).to_raw());
    if probe {
        let has = with_host(ctx, |host| host.relational(false, key, recv))
            .unwrap_or(Err(HostError::Fault))
            .map_err(VmError::from)?;
        if !ctx.realm.truthy(has) {
            return Ok(None);
        }
    }
    host_get(ctx, recv, key, None).map(Some)
}

/// The callback, and how [`Callee::invoke`] calls it.
pub(super) struct Callee<'f> {
    funcs: &'f [FnProto],
    cb: NanBox,
    /// The callback's function, when it is one of `funcs` and callable (not a
    /// class constructor): the candidate for the direct compiled calls.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    proto: Option<&'f FnProto>,
    /// The prepared direct call into its compiled generic body, once it has one.
    #[cfg(all(feature = "jit", jit_native))]
    compiled: Option<super::jit_tier::CompiledCallback>,
    /// Its Int/Float-tier code, once it has some (`jit_tier::unboxed_target`).
    #[cfg(all(feature = "jit", jit_native))]
    unboxed: Option<alloc::rc::Rc<crate::jit::JitProto>>,
    /// Calls that found no compiled body to enter; past [`COMPILED_MISS_LIMIT`]
    /// the loop stops looking (a callee that has not compiled by then — the
    /// tier-up threshold is a handful of calls — will not).
    #[cfg(all(feature = "jit", jit_native))]
    misses: u32,
    /// `proto`'s parameter count: the arguments an unboxed tier is called with.
    #[cfg(all(feature = "jit", jit_native))]
    n_params: usize,
}

/// See [`Callee::misses`].
#[cfg(all(feature = "jit", jit_native))]
const COMPILED_MISS_LIMIT: u32 = 64;

impl<'f> Callee<'f> {
    pub(super) fn new(ctx: &Ctx, funcs: &'f [FnProto], cb: NanBox) -> Self {
        let proto = cb
            .as_handle()
            .and_then(|c| ctx.realm.vm_function(Handle::from_raw(c)))
            .and_then(|(id, _)| funcs.get(id as usize))
            .filter(|p| !p.class_ctor);
        Callee {
            funcs,
            cb,
            proto,
            #[cfg(all(feature = "jit", jit_native))]
            compiled: None,
            #[cfg(all(feature = "jit", jit_native))]
            unboxed: None,
            #[cfg(all(feature = "jit", jit_native))]
            misses: 0,
            #[cfg(all(feature = "jit", jit_native))]
            n_params: proto.map_or(0, |p| p.n_params),
        }
    }

    /// `Call(callbackfn, this, args)`. A callee with a compiled generic body
    /// is entered directly (as a compiled caller enters it), and a hot one
    /// with Int/Float-tier code runs on its arguments alone (as
    /// `call_with_inner` runs it); anything else is the ordinary VM call. The
    /// loop's frame is already published, so the callee may collect.
    #[inline]
    pub(super) fn invoke(
        &mut self,
        ctx: &mut Ctx,
        args: &[NanBox],
        this: NanBox,
    ) -> Result<NanBox, VmError> {
        #[cfg(all(feature = "jit", jit_native))]
        {
            if let Some(c) = &mut self.compiled {
                return c.call(ctx, self.funcs, this, args);
            }
            if let Some(v) = self.unboxed_call(ctx, args) {
                return Ok(v);
            }
        }
        self.invoke_slow(ctx, args, this)
    }

    /// The resolved Int/Float-tier call of [`Self::invoke`]: `None` when there
    /// is none (yet), the depth limit is reached, or its guard declines these
    /// arguments.
    #[cfg(all(feature = "jit", jit_native))]
    #[inline(always)]
    fn unboxed_call(&self, ctx: &Ctx, args: &[NanBox]) -> Option<NanBox> {
        let j = self.unboxed.as_ref()?;
        if ctx.call_depth >= ctx.realm.limits.max_call_depth
            || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        {
            return None;
        }
        j.call_guarded(args.get(..self.n_params)?)
    }

    /// The callee's Int/Float-tier code when it is resolved and may be called
    /// right now (the depth limits, which no such call changes, not reached),
    /// with its parameter count: what a loop needs to call it directly.
    #[cfg(all(feature = "jit", jit_native))]
    #[inline]
    fn unboxed_ready(&self, ctx: &Ctx) -> Option<(alloc::rc::Rc<crate::jit::JitProto>, usize)> {
        let j = self.unboxed.as_ref()?;
        (ctx.call_depth < ctx.realm.limits.max_call_depth
            && ctx.realm.vm_total_depth < ctx.realm.limits.max_call_depth)
            .then(|| (alloc::rc::Rc::clone(j), self.n_params))
    }

    /// [`Self::invoke`] while no direct call is resolved: look for one (until
    /// [`COMPILED_MISS_LIMIT`]), else the ordinary VM call.
    #[inline(never)]
    fn invoke_slow(
        &mut self,
        ctx: &mut Ctx,
        args: &[NanBox],
        this: NanBox,
    ) -> Result<NanBox, VmError> {
        #[cfg(all(feature = "jit", jit_native))]
        if let Some(proto) = self.proto
            && self.compiled.is_none()
            && self.unboxed.is_none()
            && self.misses < COMPILED_MISS_LIMIT
        {
            if ctx.call_depth < ctx.realm.limits.max_call_depth
                && ctx.realm.vm_total_depth < ctx.realm.limits.max_call_depth
            {
                // `unboxed_fast_call`, with its (permanent) lookup done once.
                self.unboxed = super::jit_tier::unboxed_target(proto);
                if let Some(v) = self.unboxed_call(ctx, args) {
                    return Ok(v);
                }
            }
            if self.unboxed.is_none() {
                if let Some(mut c) =
                    super::jit_tier::CompiledCallback::new(ctx, self.funcs, self.cb)
                {
                    let r = c.call(ctx, self.funcs, this, args);
                    self.compiled = Some(c);
                    return r;
                }
                self.misses += 1;
            }
        }
        call_closure(ctx, self.funcs, self.cb, args, this)
    }
}

/// One running built-in: the receiver, the callback, and the published root
/// slot (`ctx.frame_shadow[slot]`) holding the result or accumulator.
struct Loop<'f> {
    callee: Callee<'f>,
    h: Handle,
    recv: NanBox,
    this_arg: NanBox,
    slot: usize,
}

impl Loop<'_> {
    /// `HasProperty(O, k)` (when `probe`) then `Get(O, k)`: `None` for an
    /// absent index.
    #[inline]
    fn element(&self, ctx: &mut Ctx, k: usize, probe: bool) -> Result<Option<NanBox>, VmError> {
        if let Some(v) = ctx
            .realm
            .array_elements(self.h)
            .and_then(|e| e.get(k).copied())
            .filter(|v| !v.is_hole())
        {
            return Ok(Some(v));
        }
        self.element_slow(ctx, k, probe)
    }

    /// How many of the indices from `k` on (descending when `backwards`, at
    /// most `max`) are holes of the dense store that `HasProperty` reports
    /// absent with no effect: the array has no per-index side table and its
    /// prototype chain (the default one) owns no index at all. A run of them
    /// is skipped at once — nothing runs between its steps.
    fn absent_run(&self, ctx: &mut Ctx, k: usize, max: usize, backwards: bool) -> usize {
        let hole_at = |ctx: &Ctx, i: usize| {
            ctx.realm
                .array_elements(self.h)
                .and_then(|e| e.get(i))
                .is_some_and(|v| v.is_hole())
        };
        if max == 0
            || !hole_at(ctx, k)
            || ctx.realm.array_has_index_side_table(self.h)
            || !ctx.realm.array_chain_index_free(self.h)
        {
            return 0;
        }
        let Some(e) = ctx.realm.array_elements(self.h) else {
            return 0;
        };
        if backwards {
            let lo = (k + 1).saturating_sub(max);
            e[lo..=k].iter().rev().take_while(|v| v.is_hole()).count()
        } else {
            let hi = e.len().min(k.saturating_add(max));
            e[k..hi].iter().take_while(|v| v.is_hole()).count()
        }
    }

    /// [`Self::element`] for an index that is not a present dense slot: the
    /// host's full `[[HasProperty]]` / `[[Get]]`.
    #[cold]
    fn element_slow(
        &self,
        ctx: &mut Ctx,
        k: usize,
        probe: bool,
    ) -> Result<Option<NanBox>, VmError> {
        element_general(ctx, self.recv, k, probe)
    }

    /// `Call(callbackfn, thisArg, « kValue, k, O »)`.
    #[inline]
    fn call(&mut self, ctx: &mut Ctx, v: NanBox, k: usize) -> Result<NanBox, VmError> {
        let a = [v, NanBox::number(k as f64), self.recv];
        self.callee.invoke(ctx, &a, self.this_arg)
    }

    /// `forEach`, `map`, `filter`, `some`, `every` and the `find` family.
    fn iterate(&mut self, ctx: &mut Ctx, len: usize, op: Hof) -> Result<NanBox, VmError> {
        // `ArraySpeciesCreate` (default, checked by the caller): `map` gets
        // `ArrayCreate(len)` (all holes), `filter` `ArrayCreate(0)`. That new
        // array `A` is unreachable from user code until it is returned, and
        // its creation has no observable effect, so its elements are
        // collected (rooted) on the frame shadow past `out` and the array is
        // made from them at the end: `map`'s `CreateDataPropertyOrThrow(A, k,
        // mappedValue)` is the `k`-th entry (a hole for an index skipped),
        // `filter`'s `(A, to, kValue)` the `to`-th.
        let out = ctx.frame_shadow.len();
        if op == Hof::Map {
            ctx.frame_shadow.reserve(len);
        }
        // The `find` family reads every index with a plain `Get` (no
        // `HasProperty`), the rest skip absent indices.
        let probe = !matches!(
            op,
            Hof::Find | Hof::FindIndex | Hof::FindLast | Hof::FindLastIndex
        );
        let backwards = matches!(op, Hof::FindLast | Hof::FindLastIndex);
        let lean = lean_on();
        let mut n = 0;
        while n < len {
            // A callee on an unboxed tier runs as many elements as it can
            // straight off the dense storage, then (if any are left) the
            // element it stopped at takes the ordinary step below.
            #[cfg(all(feature = "jit", jit_native))]
            if !backwards && let Some((j, np)) = self.callee.unboxed_ready(ctx) {
                let (next, done) = self.unboxed_run(ctx, &j, np, n, len, op);
                if let Some(r) = done {
                    return Ok(r);
                }
                n = next;
                if n >= len {
                    break;
                }
            }
            let k = if backwards { len - 1 - n } else { n };
            // (Lean: a present dense slot, read once, starts no absent run.)
            let present = if lean {
                ctx.realm
                    .array_elements(self.h)
                    .and_then(|e| e.get(k).copied())
                    .filter(|v| !v.is_hole())
            } else {
                None
            };
            if probe && present.is_none() {
                let run = self.absent_run(ctx, k, len - n, backwards);
                if run > 0 {
                    if op == Hof::Map {
                        ctx.frame_shadow
                            .extend(core::iter::repeat_n(NanBox::hole(), run));
                    }
                    n += run;
                    continue;
                }
            }
            n += 1;
            let got = match present {
                Some(v) => Some(v),
                None => self.element(ctx, k, probe)?,
            };
            let v = match got {
                Some(v) => v,
                None if probe => {
                    if op == Hof::Map {
                        ctx.frame_shadow.push(NanBox::hole());
                    }
                    continue;
                }
                None => NanBox::undefined(),
            };
            let r = self.call(ctx, v, k)?;
            match op {
                Hof::ForEach => {}
                Hof::Map => ctx.frame_shadow.push(r),
                Hof::Filter => {
                    if ctx.realm.truthy(r) {
                        ctx.frame_shadow.push(v);
                    }
                }
                Hof::Some => {
                    if ctx.realm.truthy(r) {
                        return Ok(NanBox::boolean(true));
                    }
                }
                Hof::Every => {
                    if !ctx.realm.truthy(r) {
                        return Ok(NanBox::boolean(false));
                    }
                }
                Hof::Find | Hof::FindLast => {
                    if ctx.realm.truthy(r) {
                        return Ok(v);
                    }
                }
                Hof::FindIndex | Hof::FindLastIndex => {
                    if ctx.realm.truthy(r) {
                        return Ok(NanBox::number(k as f64));
                    }
                }
                Hof::Reduce | Hof::ReduceRight | Hof::Sort | Hof::FlatMap => unreachable!(),
            }
        }
        Ok(match op {
            Hof::Map | Hof::Filter => {
                let elems = ctx.frame_shadow.split_off(out);
                debug_assert!(op != Hof::Map || elems.len() == len);
                NanBox::handle(ctx.realm.new_array(elems).to_raw())
            }
            Hof::Some => NanBox::boolean(false),
            Hof::Every => NanBox::boolean(true),
            Hof::FindIndex | Hof::FindLastIndex => NanBox::number(-1.0),
            _ => NanBox::undefined(),
        })
    }

    /// [`Self::iterate`]'s steps `from..` (forwards) with a callee on an
    /// unboxed (Int/Float) tier, `j` over `np` parameters, for as long as each
    /// index is a present dense slot and `j`'s guard takes the arguments.
    /// Such a callee is a pure function of its numeric arguments: it reads
    /// and writes nothing in the realm, cannot throw, allocate or collect, so
    /// nothing can change the array between steps and its storage is read in
    /// place. Returns the first index not done, and the built-in's result if
    /// it is decided.
    #[cfg(all(feature = "jit", jit_native))]
    fn unboxed_run(
        &mut self,
        ctx: &mut Ctx,
        j: &crate::jit::JitProto,
        np: usize,
        from: usize,
        len: usize,
        op: Hof,
    ) -> (usize, Option<NanBox>) {
        let recv = self.recv;
        let Some(elems) = ctx.realm.array_elements(self.h) else {
            return (from, None);
        };
        if np > 3 {
            return (from, None);
        }
        let end = len.min(elems.len());
        let shadow = &mut ctx.frame_shadow;
        let mut k = from;
        while k < end {
            let v = elems[k];
            if v.is_hole() {
                break;
            }
            let a = [v, NanBox::number(k as f64), recv];
            let Some(r) = j.call_guarded(&a[..np]) else {
                break;
            };
            match op {
                Hof::ForEach => {}
                Hof::Map => shadow.push(r),
                Hof::Filter => {
                    if r.to_boolean() {
                        shadow.push(v);
                    }
                }
                Hof::Some => {
                    if r.to_boolean() {
                        return (k, Some(NanBox::boolean(true)));
                    }
                }
                Hof::Every => {
                    if !r.to_boolean() {
                        return (k, Some(NanBox::boolean(false)));
                    }
                }
                Hof::Find => {
                    if r.to_boolean() {
                        return (k, Some(v));
                    }
                }
                Hof::FindIndex => {
                    if r.to_boolean() {
                        return (k, Some(NanBox::number(k as f64)));
                    }
                }
                _ => return (k, None),
            }
            k += 1;
        }
        (k, None)
    }

    /// `reduce` / `reduceRight` (23.1.3.24 / .25).
    fn reduce(
        &mut self,
        ctx: &mut Ctx,
        len: usize,
        right: bool,
        args: &[NanBox],
    ) -> Result<NanBox, VmError> {
        let at = |n: usize| if right { len - 1 - n } else { n };
        let mut n = 0;
        let mut acc = if args.len() >= 2 {
            args[1]
        } else {
            // The first present element seeds the accumulator.
            loop {
                if n >= len {
                    let e = vm_error(
                        ctx,
                        "TypeError",
                        "Reduce of empty array with no initial value",
                    );
                    return Err(VmError::Thrown(e));
                }
                let k = at(n);
                let run = self.absent_run(ctx, k, len - n, right);
                if run > 0 {
                    n += run;
                    continue;
                }
                n += 1;
                if let Some(v) = self.element(ctx, k, true)? {
                    break v;
                }
            }
        };
        while n < len {
            // An unboxed-tier callee (see `unboxed_run`) folds straight over
            // the dense storage while the accumulator and elements stay
            // within its guard.
            #[cfg(all(feature = "jit", jit_native))]
            if !right
                && let Some((j, np)) = self.callee.unboxed_ready(ctx)
                && np <= 4
                && let Some(elems) = ctx.realm.array_elements(self.h)
            {
                let end = len.min(elems.len());
                let recv = self.recv;
                while n < end {
                    let v = elems[n];
                    if v.is_hole() {
                        break;
                    }
                    let a = [acc, v, NanBox::number(n as f64), recv];
                    let Some(r) = j.call_guarded(&a[..np]) else {
                        break;
                    };
                    acc = r;
                    n += 1;
                }
                if n >= len {
                    break;
                }
            }
            let k = at(n);
            let run = self.absent_run(ctx, k, len - n, right);
            if run > 0 {
                n += run;
                continue;
            }
            n += 1;
            let Some(v) = self.element(ctx, k, true)? else {
                continue;
            };
            ctx.frame_shadow[self.slot] = acc;
            let a = [acc, v, NanBox::number(k as f64), self.recv];
            acc = self.callee.invoke(ctx, &a, NanBox::undefined())?;
        }
        Ok(acc)
    }

    /// `sort(comparefn)` (23.1.3.30) over a hole-free, override-free array:
    /// `SortIndexedProperties` collects every element, sorts the list, and the
    /// result is written back with `Set(obj, j, v, true)`.
    fn sort(&mut self, ctx: &mut Ctx, len: usize) -> Result<NanBox, VmError> {
        let items: Vec<NanBox> = ctx
            .realm
            .array_elements(self.h)
            .map(|e| e[..len.min(e.len())].to_vec())
            .unwrap_or_default();
        // The list's values stay rooted for the whole sort (it only permutes
        // them).
        ctx.frame_shadow.extend_from_slice(&items);
        // `undefined` sorts after everything, never passed to the comparator.
        let undefined_count = items.iter().filter(|v| v.is_undefined()).count();
        let mut v: Vec<NanBox> = items.into_iter().filter(|v| !v.is_undefined()).collect();
        let mut buf = alloc::vec![NanBox::undefined(); v.len()];
        self.sort_run(ctx, &mut v, &mut buf)?;
        v.extend(core::iter::repeat_n(NanBox::undefined(), undefined_count));
        // Write back. A comparator may have changed the array: a slot that is
        // still a present ordinary data element takes a plain store, anything
        // else the host's full `[[Set]]` (which throws on failure).
        for (j, x) in v.into_iter().enumerate() {
            let plain = ctx
                .realm
                .array_elements(self.h)
                .is_some_and(|e| e.get(j).is_some_and(|s| !s.is_hole()))
                && !ctx.realm.array_index_has_override(self.h, j);
            if plain {
                ctx.realm.set_element(self.h, j, x);
            } else {
                let key = NanBox::handle(ctx.realm.new_string(&alloc::format!("{j}")).to_raw());
                let recv = self.recv;
                with_host(ctx, |host| host.set_member(recv, key, x, true))
                    .unwrap_or(Err(HostError::Fault))
                    .map_err(VmError::from)?;
            }
        }
        Ok(self.recv)
    }

    /// `SortCompare(x, y)` with the user comparator: `ToNumber` of its result,
    /// `NaN` taken as `+0`.
    fn compare(&mut self, ctx: &mut Ctx, x: NanBox, y: NanBox) -> Result<f64, VmError> {
        let r = self.callee.invoke(ctx, &[x, y], NanBox::undefined())?;
        let n = match r.as_number() {
            Some(n) => n,
            None => {
                let n = super::host_unary_any(ctx, crate::ast::UnaryOp::Plus, r, None)?;
                n.as_number().unwrap_or(f64::NAN)
            }
        };
        Ok(if n.is_nan() { 0.0 } else { n })
    }

    /// Stable merge sort of `v` (`buf` is same-length scratch): the same
    /// algorithm, and so the same comparator call sequence, as the host's
    /// `Interp::sort_run` — insertion sort for short runs, no merge for two
    /// halves already in order, and merges that take from the left on ties.
    fn sort_run(
        &mut self,
        ctx: &mut Ctx,
        v: &mut [NanBox],
        buf: &mut [NanBox],
    ) -> Result<(), VmError> {
        let n = v.len();
        if n <= 1 {
            return Ok(());
        }
        if n <= 16 {
            // (The host's binary insertion, `nbexec::sort_binary_insertion`:
            // the same calls in the same order.)
            if crate::nbexec::sort_binary_insertion() {
                for i in 1..n {
                    let x = v[i];
                    if self.compare(ctx, v[i - 1], x)? <= 0.0 {
                        continue;
                    }
                    let (mut lo, mut hi) = (0usize, i - 1);
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        if self.compare(ctx, v[mid], x)? > 0.0 {
                            hi = mid;
                        } else {
                            lo = mid + 1;
                        }
                    }
                    v[lo..=i].rotate_right(1);
                }
                return Ok(());
            }
            for i in 1..n {
                let mut j = i;
                while j > 0 && self.compare(ctx, v[j - 1], v[j])? > 0.0 {
                    v.swap(j - 1, j);
                    j -= 1;
                }
            }
            return Ok(());
        }
        let mid = n / 2;
        {
            let (left, right) = v.split_at_mut(mid);
            let (bl, br) = buf.split_at_mut(mid);
            self.sort_run(ctx, left, bl)?;
            self.sort_run(ctx, right, br)?;
        }
        // Halves already in order (a sorted or nearly sorted input): the
        // merge would only copy them back. One comparison decides it (as
        // the host's `sort_run`).
        if self.compare(ctx, v[mid - 1], v[mid])? <= 0.0 {
            return Ok(());
        }
        let (mut i, mut j, mut k) = (0usize, mid, 0usize);
        while i < mid && j < n {
            if self.compare(ctx, v[i], v[j])? <= 0.0 {
                buf[k] = v[i];
                i += 1;
            } else {
                buf[k] = v[j];
                j += 1;
            }
            k += 1;
        }
        buf[k..k + (mid - i)].copy_from_slice(&v[i..mid]);
        k += mid - i;
        buf[k..k + (n - j)].copy_from_slice(&v[j..n]);
        v.copy_from_slice(&buf[..n]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::nbexec::Interp;
    use crate::parser::Parser;

    /// Runs `src` hosted and renders its completion value.
    fn run(src: &str) -> alloc::string::String {
        let program = Parser::parse_program(src).expect("parse");
        let mut interp = Interp::new();
        let value = interp.run(&program).expect("exec");
        interp.realm().to_display_string(value)
    }

    #[test]
    fn flat_map_spreads_one_level() {
        assert_eq!(run("[1,2].flatMap(x => [x, [x]]).length"), "4");
        assert_eq!(run("[1,,3].flatMap(x => [x,,'z']).join()"), "1,z,3,z");
        assert_eq!(
            run(
                "Array.prototype[1] = 'P'; var r = [0,,2].flatMap(x => [x,,9]).join(); delete Array.prototype[1]; r"
            ),
            "0,P,9,P,P,9,2,P,9"
        );
        // An array-like is appended as is; a proxy of an array is spread.
        assert_eq!(run("[1].flatMap(() => ({ length: 1, 0: 5 })).length"), "1");
        assert_eq!(
            run("[1].flatMap(() => new Proxy([5, 6], {})).join()"),
            "5,6"
        );
        assert_eq!(
            run(
                "var p = Proxy.revocable([1], {}); p.revoke(); try { [1].flatMap(() => p.proxy); 'no' } catch (e) { e.constructor.name }"
            ),
            "TypeError"
        );
    }

    #[test]
    fn callbacks_see_live_mutation_and_holes() {
        // Holes are skipped; an index the prototype supplies is visited.
        assert_eq!(
            run("[1,,3].map(x => x * 2).length + ':' + (1 in [1,,3].map(x => x))"),
            "3:false"
        );
        assert_eq!(
            run(
                "Array.prototype[1] = 'P'; var r = [1,,3].map(x => x).join(); delete Array.prototype[1]; r"
            ),
            "1,P,3"
        );
        // `length` is read once; a push is not visited, a pop is.
        assert_eq!(
            run(
                "var a = [1,2,3], s = []; a.forEach(x => { s.push(x); a.push(9); }); s.join() + '/' + a.length"
            ),
            "1,2,3/6"
        );
        assert_eq!(
            run("var a = [1,2,3,4], s = []; a.forEach(x => { s.push(x); a.pop(); }); s.join()"),
            "1,2"
        );
        // A getter installed mid-iteration fires.
        assert_eq!(
            run(
                "var a = [1,2,3]; a.map((x, i) => { if (i === 0) Object.defineProperty(a, 2, { get() { return 'G'; } }); return x; }).join()"
            ),
            "1,2,G"
        );
        // `find` reads holes with a plain `Get` (no skipping).
        assert_eq!(run("var n = 0; [1,,3].find(() => { n++; }); n"), "3");
    }

    #[test]
    fn results_this_and_throws() {
        assert_eq!(
            run("[1,2].map(function (x) { return x + this.k; }, { k: 5 }).join()"),
            "6,7"
        );
        assert_eq!(run("[0,1,2,3].filter(x => x % 2).join()"), "1,3");
        assert_eq!(run("[1,2,3,4].reduce((a, b) => a + b)"), "10");
        assert_eq!(
            run("['a','b','c'].reduceRight((a, b, i) => a + b + i)"),
            "cb1a0"
        );
        assert_eq!(
            run("try { [].reduce((a, b) => a) } catch (e) { e instanceof TypeError }"),
            "true"
        );
        assert_eq!(
            run("try { [1,2].map(x => { throw x * 7; }) } catch (e) { e }"),
            "7"
        );
        assert_eq!(
            run("try { [1].map(class {}) } catch (e) { e instanceof TypeError }"),
            "true"
        );
        assert_eq!(run("[1,2,3,4].findLastIndex(x => x % 2 === 1)"), "2");
        assert_eq!(
            run("[1,2].some(x => x > 1) + ',' + [1,2].every(x => x > 1)"),
            "true,false"
        );
    }

    #[test]
    fn non_default_species_and_replaced_methods_take_the_host() {
        assert_eq!(
            run("class A extends Array {}; A.from([1,2]).map(x => x) instanceof A"),
            "true"
        );
        assert_eq!(
            run(
                "var o = Array.prototype.map; Array.prototype.map = function () { return 'mine'; }; var r = [1].map(x => x); Array.prototype.map = o; r"
            ),
            "mine"
        );
    }

    #[test]
    fn sort_with_a_comparator() {
        assert_eq!(
            run("[5,1,4,2,3,9,8,7,6,10,11,12,13,14,15,16,17,18].sort((a, b) => a - b).join()"),
            "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18"
        );
        assert_eq!(
            run("[3,undefined,1,2].sort((a, b) => b - a).join()"),
            "3,2,1,"
        );
        // Abrupt comparator: the array is left as it was.
        assert_eq!(
            run("var a = [3,1,2]; try { a.sort(() => { throw 0; }); } catch (e) {} a.join()"),
            "3,1,2"
        );
        // A result object is ToNumber'd; an inconsistent comparator is safe.
        assert_eq!(
            run("[3,1,2].sort((a, b) => ({ valueOf() { return a - b; } })).join()"),
            "1,2,3"
        );
        assert_eq!(
            run(
                "var s = 1, a = []; for (var i = 0; i < 300; i++) a.push(i); a.sort(() => (s = s * 16807 % 2147483647) % 3 - 1); a.length + ':' + a.reduce((x, y) => x + y)"
            ),
            "300:44850"
        );
        // Mutation by the comparator: the sorted list is written back with `Set`.
        assert_eq!(
            run(
                "var a = [3,1,2], n = 0; a.sort((x, y) => { if (n++ === 0) a.push(9); return x - y; }); a.join()"
            ),
            "1,2,3,9"
        );
        assert_eq!(
            run("var a = [3,1,2]; a.sort((x, y) => { a.length = 0; return x - y; }); a.join()"),
            "1,2,3"
        );
        assert_eq!(
            run(
                "var a = [3,1,2]; try { a.sort((x, y) => { Object.freeze(a); return x - y; }); } catch (e) { e instanceof TypeError }"
            ),
            "true"
        );
    }
}
