//! The context-based C ABI: the N-API-shaped mirror of the Rust embedding API
//! (`ROADMAP.md` §4.0). Declared in `include/kataan.h` (the `kt_ctx` section).
//!
//! Everything here is a thin layer over [`Interp`] / [`Ctx`]; no engine logic
//! is duplicated. The pieces:
//!
//! - **`kt_ctx`** ([`KtCtx`]) owns one [`Interp`]. The same pointer is handed to
//!   every C callback, so a callback uses exactly the API a top-level host uses.
//!   Inside a callback, operations go through that call's [`Ctx`]; outside, they
//!   go through [`Interp::with_ctx`].
//! - **`kt_value`** is an opaque, pointer-sized index into the context's
//!   **handle table**. Every entry pins its value with a persistent handle
//!   ([`Ctx::persist`]), so the collector keeps it alive and forwards it on
//!   relocation — a raw engine `Handle` never reaches C. Entries are released in
//!   LIFO blocks by **handle scopes** (`kt_open_handle_scope` /
//!   `kt_close_handle_scope`), and every callback runs inside an implicit scope
//!   closed when it returns.
//! - **`kt_ref`** is a persistent reference that outlives scopes and callbacks
//!   (released explicitly with `kt_ref_delete`).
//! - **JS exceptions** never cross as unwinding: a failing operation records the
//!   thrown value as the context's *pending exception* and returns
//!   `KT_PENDING_EXCEPTION`; a callback that returns with one pending throws it
//!   into JS. JS-running operations refuse to start while one is pending.
//! - **Rust panics** are caught at every entry point (`catch_unwind`) and become
//!   `KT_INTERNAL` (or a `NULL` value).
//!
//! A `kt_ctx` is single-threaded: it must only be used from the thread that
//! created it (every entry point checks, and refuses a foreign thread with
//! `KT_INTERNAL` / a `NULL` / `false` / `0` result), and never from inside a
//! `kt_wrap` finalizer.
//!
//! A C callback must return normally: unwinding out of it (`longjmp`, a C++
//! exception) skips the trampoline's bookkeeping and crosses Rust frames, which
//! is undefined behaviour.

use super::{KtStatus, copy_out};
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// The version of the context-based C ABI. Bumped on any incompatible change
/// to a declaration in the `kt_ctx` section of `include/kataan.h` (which
/// mirrors it as `KT_ABI_VERSION`); additions keep the number.
pub const KT_ABI_VERSION: u32 = 1;

/// Pointee of [`kt_value`]; never instantiated (the pointer is an index).
pub enum KtValueSlot {}
/// Pointee of [`kt_ref`]; never instantiated.
pub enum KtRefSlot {}
/// Pointee of [`kt_deferred`]; never instantiated.
pub enum KtDeferredSlot {}
/// Pointee of [`kt_handle_scope`]; never instantiated.
pub enum KtScopeSlot {}

/// A JS value held by C: `1 + index` into the context's handle table in the low
/// bits plus the entry's generation in the high bits (see [`pack`]; `NULL` is
/// never a valid value). Valid until the handle scope it was created in closes;
/// afterwards it is rejected (`KT_INVALID_HANDLE`) rather than aliasing whatever
/// value later reuses the same table index.
#[allow(non_camel_case_types)]
pub type kt_value = *mut KtValueSlot;
/// A persistent reference: `1 + persistent slot`, plus a generation (as for
/// [`kt_value`]). Valid until `kt_ref_delete`; a deleted ref's token never
/// matches a later ref that reuses the slot.
#[allow(non_camel_case_types)]
pub type kt_ref = *mut KtRefSlot;
/// A deferred-promise settle token: `1 + persistent slot`, plus a generation.
/// Valid until settled.
#[allow(non_camel_case_types)]
pub type kt_deferred = *mut KtDeferredSlot;
/// A handle scope: `1 + the handle-table length when it was opened`.
#[allow(non_camel_case_types)]
pub type kt_handle_scope = *mut KtScopeSlot;

/// The fixed C callback signature of a host function:
/// `kt_value (*)(kt_ctx*, kt_value this_, int argc, const kt_value* argv, void* userdata)`.
/// Returning `NULL` means `undefined`; returning with a pending exception
/// (`kt_throw`) throws it.
pub type KtCallback = unsafe extern "C" fn(
    ctx: *mut KtCtx,
    this_: kt_value,
    argc: c_int,
    argv: *const kt_value,
    userdata: *mut c_void,
) -> kt_value;

/// A `kt_wrap` finalizer: `void (*)(void* data, void* hint)`, run when the
/// wrapped object is collected (or the context is freed). It must not call back
/// into the engine.
pub type KtFinalize = unsafe extern "C" fn(data: *mut c_void, hint: *mut c_void);

/// `kt_typeof` results (the numeric values are part of the ABI).
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KtType {
    /// The handle was not valid.
    Invalid = -1,
    /// `undefined`.
    Undefined = 0,
    /// `null`.
    Null = 1,
    /// A Boolean.
    Boolean = 2,
    /// A Number.
    Number = 3,
    /// A String.
    String = 4,
    /// A Symbol.
    Symbol = 5,
    /// A BigInt.
    BigInt = 6,
    /// A non-callable object.
    Object = 7,
    /// A callable object.
    Function = 8,
}

/// An engine context owned by C (`kt_ctx`): one interpreter plus the handle
/// table, pending exception and live-token sets that make it safe to drive from
/// C. Created by [`kt_ctx_new`], freed by [`kt_ctx_free`].
pub struct KtCtx {
    /// The owned interpreter (`Box::into_raw`); freed by `kt_ctx_free`.
    interp: *mut Interp,
    /// The innermost in-flight callback's [`Ctx`], or null at top level.
    active: Cell<*mut Ctx<'static>>,
    /// A top-level operation currently holds `&mut *interp`.
    busy: Cell<bool>,
    /// A `kt_wrap` finalizer is running (the engine is mid-collection).
    in_finalizer: Cell<bool>,
    /// Nesting depth of in-flight callbacks.
    depth: Cell<u32>,
    /// The thread that created the context: the only one allowed to use it.
    owner: std::thread::ThreadId,
    /// Source of token generations (see [`pack`]).
    next_gen: Cell<u32>,
    /// Persistent slot and generation of each live `kt_value` (index =
    /// value − 1).
    handles: RefCell<Vec<(u32, u32)>>,
    /// Open handle scopes, innermost last.
    scopes: RefCell<Vec<OpenScope>>,
    /// Source of unique scope ids (so a closed scope's token never matches a
    /// later scope that happens to start at the same table length).
    next_scope: Cell<usize>,
    /// Persistent slot of the pending exception, if any.
    pending: Cell<Option<u32>>,
    /// Persistent slots issued as `kt_ref`s, with each one's generation (so a
    /// bogus or stale ref cannot release or read another ref's slot).
    refs: RefCell<BTreeMap<u32, u32>>,
    /// Unsettled `kt_deferred` tokens, with each one's generation.
    deferreds: RefCell<BTreeMap<u32, u32>>,
    /// Scripts evaluated at top level, kept alive for the interpreter's lifetime.
    /// Boxed so each AST keeps its address while the `Vec` grows (a run may
    /// push another program while an outer one is still executing).
    #[allow(clippy::vec_box)]
    programs: RefCell<Vec<Box<crate::ast::Program>>>,
}

/// One open handle scope.
struct OpenScope {
    /// The `kt_handle_scope` token value.
    id: usize,
    /// Handle-table length when it opened.
    mark: usize,
    /// Callback depth it was opened at: only that frame may close it.
    depth: u32,
}

/// Clears a flag when dropped (also on unwind).
struct ResetOnDrop<'a>(&'a Cell<bool>);
impl Drop for ResetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[inline]
fn token_ptr<T>(slot: usize) -> *mut T {
    ptr::without_provenance_mut(slot)
}

/// Low bits of a `kt_value` / `kt_ref` / `kt_deferred` token holding its index
/// (`1 + table index or slot`); the bits above hold a generation, so a token
/// that outlived its entry is told apart from the entry that later reuses the
/// index. 64-bit: 32 + 32 bits; 32-bit: 24 + 8 bits.
const IDX_BITS: u32 = if usize::BITS >= 64 { 32 } else { 24 };
/// Mask of a generation (the token bits above [`IDX_BITS`]).
const GEN_MASK: u32 = if usize::BITS - IDX_BITS >= 32 {
    u32::MAX
} else {
    (1u32 << (usize::BITS - IDX_BITS)) - 1
};

/// Packs `index` (≥ 1) and `generation` into a token.
fn pack<T>(index: usize, generation: u32) -> *mut T {
    assert!(
        index != 0 && index < (1usize << IDX_BITS),
        "kt token index out of range"
    );
    token_ptr(index | ((generation & GEN_MASK) as usize) << IDX_BITS)
}

/// Splits a token into `(index, generation)`.
fn unpack<T>(token: *mut T) -> (usize, u32) {
    let a = token.addr();
    (
        a & ((1usize << IDX_BITS) - 1),
        (a >> IDX_BITS) as u32 & GEN_MASK,
    )
}

/// Splits a `kt_ref` / `kt_deferred` token into the persistent slot it names
/// and its generation.
fn unpack_slot<T>(token: *mut T) -> Option<(u32, u32)> {
    let (i, generation) = unpack(token);
    Some((u32::try_from(i.checked_sub(1)?).ok()?, generation))
}

impl KtCtx {
    /// Runs `f` with the current [`Ctx`]: the innermost callback's, or a fresh
    /// top-level one over the owned interpreter.
    fn with_cx<R>(&self, f: impl FnOnce(&mut Ctx<'_>) -> R) -> Result<R, KtStatus> {
        if self.in_finalizer.get() {
            return Err(KtStatus::InvalidInput);
        }
        let a = self.active.get();
        if !a.is_null() {
            // SAFETY: `active` is set only by `trampoline` for the duration of the
            // C callback, from the callback's live `&mut Ctx`; the trampoline does
            // not touch that `Ctx` until the callback returns and it restores the
            // previous value. Single-threaded by contract, so no other alias runs.
            return Ok(f(unsafe { &mut *a }));
        }
        self.with_interp(|i| i.with_ctx(f))
    }

    /// Runs `f` with the owned interpreter — only at top level (no callback in
    /// flight, no other top-level operation holding it).
    fn with_interp<R>(&self, f: impl FnOnce(&mut Interp) -> R) -> Result<R, KtStatus> {
        if self.in_finalizer.get() || self.busy.get() || !self.active.get().is_null() {
            return Err(KtStatus::InvalidInput);
        }
        self.busy.set(true);
        let _reset = ResetOnDrop(&self.busy);
        // SAFETY: `interp` came from `Box::into_raw` in `kt_ctx_new` and lives
        // until `kt_ctx_free`. `busy` is now set and `active` is null, so no other
        // `&mut Interp` derived from it is live: every nested access during `f`
        // goes through a callback's `Ctx` (reborrowed from this one).
        Ok(f(unsafe { &mut *self.interp }))
    }

    /// A fresh token generation.
    fn bump_gen(&self) -> u32 {
        let g = self.next_gen.get().wrapping_add(1) & GEN_MASK;
        self.next_gen.set(g);
        g
    }

    /// Pins `v` in the handle table, returning its `kt_value`.
    fn push(&self, cx: &mut Ctx<'_>, v: NanBox) -> kt_value {
        let slot = cx.persist(v);
        let generation = self.bump_gen();
        let mut h = self.handles.borrow_mut();
        h.push((slot, generation));
        pack(h.len(), generation)
    }

    /// The value behind `v`, reflecting any relocation.
    fn read(&self, cx: &Ctx<'_>, v: kt_value) -> Result<NanBox, KtStatus> {
        let (i, generation) = unpack(v);
        let h = self.handles.borrow();
        match i.checked_sub(1).and_then(|i| h.get(i)) {
            Some(&(slot, g)) if g == generation => Ok(cx.persistent(slot)),
            _ => Err(KtStatus::InvalidHandle),
        }
    }

    /// Reads `argc` values from `argv`.
    ///
    /// # Safety
    /// `argv` must point to `argc` readable `kt_value`s when `argc > 0`.
    unsafe fn read_args(
        &self,
        cx: &Ctx<'_>,
        argc: c_int,
        argv: *const kt_value,
    ) -> Result<Vec<NanBox>, KtStatus> {
        let n = usize::try_from(argc).map_err(|_| KtStatus::InvalidInput)?;
        if n == 0 {
            return Ok(Vec::new());
        }
        if argv.is_null() {
            return Err(KtStatus::NullPointer);
        }
        // SAFETY: the caller guarantees `argv` covers `argc` entries.
        let raw = unsafe { core::slice::from_raw_parts(argv, n) };
        raw.iter().map(|&v| self.read(cx, v)).collect()
    }

    /// Removes `scope` (and any inner scopes left open) from the open-scope
    /// stack, returning the table length to truncate to. Only a scope opened
    /// by the current callback frame (or at top level, from top level) can be
    /// closed.
    fn pop_scope(&self, scope: kt_handle_scope) -> Result<usize, KtStatus> {
        let id = scope.addr();
        let mut scopes = self.scopes.borrow_mut();
        let pos = scopes
            .iter()
            .rposition(|s| s.id == id)
            .ok_or(KtStatus::InvalidHandle)?;
        if scopes[pos].depth != self.depth.get() {
            return Err(KtStatus::InvalidHandle);
        }
        let mark = scopes[pos].mark;
        scopes.truncate(pos);
        Ok(mark)
    }

    /// Releases every handle-table entry at or above `mark`.
    fn truncate(&self, cx: &mut Ctx<'_>, mark: usize) {
        let tail = {
            let mut h = self.handles.borrow_mut();
            if mark >= h.len() {
                return;
            }
            h.split_off(mark)
        };
        for (slot, _) in tail {
            cx.release_persistent(slot);
        }
    }

    /// Records `v` as the pending exception (replacing any earlier one).
    fn set_pending(&self, cx: &mut Ctx<'_>, v: NanBox) {
        let slot = cx.persist(v);
        if let Some(old) = self.pending.replace(Some(slot)) {
            cx.release_persistent(old);
        }
    }

    /// Takes the pending exception, unpinning it.
    fn take_pending(&self, cx: &mut Ctx<'_>) -> Option<NanBox> {
        let slot = self.pending.take()?;
        let v = cx.persistent(slot);
        cx.release_persistent(slot);
        Some(v)
    }

    /// Refuses a JS-running operation while an exception is pending.
    fn check_no_pending(&self) -> Result<(), KtStatus> {
        if self.pending.get().is_some() {
            Err(KtStatus::PendingException)
        } else {
            Ok(())
        }
    }

    /// Maps a JS completion: `Ok` pins the value into `*out` (when non-null),
    /// `Err` becomes the pending exception.
    ///
    /// # Safety
    /// `out` must be null or valid for a write.
    unsafe fn finish(
        &self,
        cx: &mut Ctx<'_>,
        r: Result<NanBox, NanBox>,
        out: *mut kt_value,
    ) -> KtStatus {
        match r {
            Ok(v) => {
                let hv = self.push(cx, v);
                if !out.is_null() {
                    // SAFETY: caller contract.
                    unsafe { out.write(hv) };
                }
                KtStatus::Ok
            }
            Err(e) => {
                self.set_pending(cx, e);
                KtStatus::PendingException
            }
        }
    }
}

/// Collapses a nested status result.
fn flat(r: Result<KtStatus, KtStatus>) -> KtStatus {
    r.unwrap_or_else(|s| s)
}

/// Whether the calling thread is the one that created `ctx`. A context is
/// single-threaded (its state is unsynchronized `Cell`s and the engine is not
/// `Send`), so every entry point refuses a call from any other thread.
///
/// # Safety
/// `ctx` must be a live context. Only the immutable `owner` field is read
/// (through the raw pointer, never forming a reference to the context), so a
/// foreign thread racing the owner's use of the context does not touch any
/// state the owner mutates.
unsafe fn on_owner_thread(ctx: *const KtCtx) -> bool {
    // SAFETY: caller contract; `owner` is written once, in `kt_ctx_new`.
    let owner = unsafe { (*ctx).owner };
    owner == std::thread::current().id()
}

/// Shared entry wrapper: null-checks `ctx`, refuses a foreign thread, and turns
/// a panic into `KT_INTERNAL`.
fn entry(ctx: *mut KtCtx, f: impl FnOnce(&KtCtx) -> KtStatus) -> c_int {
    if ctx.is_null() {
        return KtStatus::NullPointer as c_int;
    }
    // SAFETY: a non-null `ctx` is a live context (module contract).
    if !unsafe { on_owner_thread(ctx) } {
        return KtStatus::Internal as c_int;
    }
    let r = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: a non-null `ctx` is a live context from `kt_ctx_new` (the
        // module-level contract); only shared references to it are formed.
        f(unsafe { &*ctx })
    }));
    match r {
        Ok(s) => s as c_int,
        Err(_) => KtStatus::Internal as c_int,
    }
}

/// [`entry`] for operations returning a value directly (`NULL` on failure).
fn entry_val(ctx: *mut KtCtx, f: impl FnOnce(&KtCtx) -> Option<kt_value>) -> kt_value {
    // SAFETY: a non-null `ctx` is a live context (module contract).
    if ctx.is_null() || !unsafe { on_owner_thread(ctx) } {
        return ptr::null_mut();
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as in `entry`.
        f(unsafe { &*ctx })
    }))
    .ok()
    .flatten()
    .unwrap_or(ptr::null_mut())
}

/// Borrows a NUL-terminated UTF-8 C string.
///
/// # Safety
/// `p` must be null or a valid NUL-terminated string outliving `'a`.
unsafe fn c_str<'a>(p: *const c_char) -> Result<&'a str, KtStatus> {
    if p.is_null() {
        return Err(KtStatus::NullPointer);
    }
    // SAFETY: caller contract.
    let s = unsafe { CStr::from_ptr(p) };
    s.to_str().map_err(|_| KtStatus::InvalidInput)
}

/// Borrows `len` bytes of UTF-8 (a null pointer with zero length is empty).
///
/// # Safety
/// `p` must point to `len` readable bytes when `len > 0`.
unsafe fn utf8_slice<'a>(p: *const c_char, len: usize) -> Result<&'a str, KtStatus> {
    if len == 0 {
        return Ok("");
    }
    if p.is_null() {
        return Err(KtStatus::NullPointer);
    }
    // SAFETY: caller contract.
    let bytes = unsafe { core::slice::from_raw_parts(p.cast::<u8>(), len) };
    core::str::from_utf8(bytes).map_err(|_| KtStatus::InvalidInput)
}

/// Writes `v` through `out`, or fails on a null `out`.
///
/// # Safety
/// `out` must be null or valid for a write.
unsafe fn put<T>(out: *mut T, v: T) -> KtStatus {
    if out.is_null() {
        return KtStatus::NullPointer;
    }
    // SAFETY: caller contract.
    unsafe { out.write(v) };
    KtStatus::Ok
}

// --- context lifecycle -----------------------------------------------------

/// Returns [`KT_ABI_VERSION`], so a host can check the library it linked
/// against the header it compiled with.
#[unsafe(no_mangle)]
pub extern "C" fn kt_abi_version() -> u32 {
    KT_ABI_VERSION
}

/// Creates a context owning a fresh engine with the standard globals. Returns
/// `NULL` if the engine could not be created. Free it with [`kt_ctx_free`].
#[unsafe(no_mangle)]
pub extern "C" fn kt_ctx_new() -> *mut KtCtx {
    catch_unwind(|| {
        let interp = Box::into_raw(Box::new(Interp::new()));
        Box::into_raw(Box::new(KtCtx {
            interp,
            active: Cell::new(ptr::null_mut()),
            busy: Cell::new(false),
            in_finalizer: Cell::new(false),
            depth: Cell::new(0),
            owner: std::thread::current().id(),
            next_gen: Cell::new(0),
            handles: RefCell::new(Vec::new()),
            scopes: RefCell::new(Vec::new()),
            next_scope: Cell::new(1),
            pending: Cell::new(None),
            refs: RefCell::new(BTreeMap::new()),
            deferreds: RefCell::new(BTreeMap::new()),
            programs: RefCell::new(Vec::new()),
        }))
    })
    .unwrap_or(ptr::null_mut())
}

/// Frees a context: drops the engine (running every pending `kt_wrap`
/// finalizer) and invalidates all its values, refs and tokens. `NULL` is a
/// no-op. Calling it from inside a callback is refused (the context leaks
/// rather than being freed under a running engine).
///
/// # Safety
/// `ctx` must be null or a context from [`kt_ctx_new`] not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_ctx_free(ctx: *mut KtCtx) {
    // From a foreign thread the context leaks rather than being torn down
    // under its owner.
    // SAFETY: a non-null `ctx` is live (caller contract).
    if ctx.is_null() || !unsafe { on_owner_thread(ctx) } {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: live context (caller contract); shared access only here.
        let (interp, in_use) = unsafe {
            let k = &*ctx;
            (
                k.interp,
                k.busy.get() || k.depth.get() > 0 || k.in_finalizer.get(),
            )
        };
        if in_use {
            return;
        }
        // SAFETY: `interp` is the `Box::into_raw` from `kt_ctx_new`, and no
        // borrow of it is live (checked above). It is dropped first, while the
        // `KtCtx` is still allocated, because `kt_wrap` finalizers it runs
        // reach the context through a raw pointer; then the context itself
        // (and the program ASTs the engine referenced) is freed.
        unsafe {
            drop(Box::from_raw(interp));
            drop(Box::from_raw(ctx));
        }
    }));
}

/// Evaluates `source` (`source_len` bytes of UTF-8) as a Script in the
/// context's global scope and stores its completion value in `*out` (when
/// `out` is non-null). At top level the engine also runs the event loop to
/// quiescence; inside a callback it is an indirect `eval`.
///
/// Returns `KT_OK`, `KT_PENDING_EXCEPTION` on a syntax error or uncaught throw
/// (the error is the pending exception), or `KT_INVALID_INPUT` for non-UTF-8.
///
/// # Safety
/// `ctx` must be live; `source` must cover `source_len` bytes; `out` null or
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_eval_in(
    ctx: *mut KtCtx,
    source: *const c_char,
    source_len: usize,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        // SAFETY: caller contract.
        let src = match unsafe { utf8_slice(source, source_len) } {
            Ok(s) => s,
            Err(e) => return e,
        };
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        if !k.active.get().is_null() {
            // Inside a callback: an indirect eval through the global `eval`.
            return flat(k.with_cx(|cx| {
                let g = cx.global();
                let r = cx.get(g, "eval").and_then(|ev| {
                    let s = cx.string(src);
                    cx.call(ev, NanBox::undefined(), &[s])
                });
                // SAFETY: caller contract on `out`.
                unsafe { k.finish(cx, r, out) }
            }));
        }
        let parsed = crate::parser::Parser::parse_program(src);
        flat(k.with_interp(|interp| {
            let r = match parsed {
                Ok(program) => {
                    let boxed = Box::new(program);
                    let p: *const crate::ast::Program = &*boxed;
                    k.programs.borrow_mut().push(boxed);
                    // SAFETY: the box is owned by `programs`, never removed
                    // before the interpreter is dropped, and its heap address
                    // is stable across `Vec` growth; no `RefCell` borrow is held
                    // across the run.
                    let program = unsafe { &*p };
                    interp.run(program).map_err(|e| interp.exec_error_value(e))
                }
                Err(e) => {
                    let msg = e.to_string();
                    Err(interp.with_ctx(|cx| cx.error(&msg)))
                }
            };
            // SAFETY: caller contract on `out`.
            interp.with_ctx(|cx| unsafe { k.finish(cx, r, out) })
        }))
    })
}

// --- handle scopes & references ------------------------------------------

/// Opens a handle scope: every `kt_value` created until the matching
/// [`kt_close_handle_scope`] is released by it. Scopes nest strictly (LIFO).
///
/// # Safety
/// `ctx` must be live; `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_open_handle_scope(ctx: *mut KtCtx, out: *mut kt_handle_scope) -> c_int {
    entry(ctx, |k| {
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        let id = k.next_scope.get();
        k.next_scope.set(id.wrapping_add(1).max(1));
        k.scopes.borrow_mut().push(OpenScope {
            id,
            mark: k.handles.borrow().len(),
            depth: k.depth.get(),
        });
        // SAFETY: checked non-null; caller contract.
        unsafe { put(out, token_ptr(id)) }
    })
}

/// Closes `scope`, releasing every value created since it opened (including
/// those of inner scopes left open). Returns `KT_INVALID_HANDLE` for a scope
/// already closed or one opened outside the current callback.
///
/// # Safety
/// `ctx` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_close_handle_scope(ctx: *mut KtCtx, scope: kt_handle_scope) -> c_int {
    entry(ctx, |k| {
        // Pop the scope only once the context agreed to run the release (a
        // refused call must leave the scope open, not orphan its handles).
        flat(k.with_cx(|cx| {
            let mark = match k.pop_scope(scope) {
                Ok(m) => m,
                Err(e) => return e,
            };
            k.truncate(cx, mark);
            KtStatus::Ok
        }))
    })
}

/// Closes `scope` like [`kt_close_handle_scope`] but carries `value` out: the
/// value is re-created in the enclosing scope and stored in `*out` (the
/// `napi_escape_handle` analog).
///
/// # Safety
/// `ctx` must be live; `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_close_handle_scope_escape(
    ctx: *mut KtCtx,
    scope: kt_handle_scope,
    value: kt_value,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        flat(k.with_cx(|cx| {
            let v = match k.read(cx, value) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mark = match k.pop_scope(scope) {
                Ok(m) => m,
                Err(e) => return e,
            };
            // Pin it before releasing the scope so no collection can intervene.
            let hold = cx.persist(v);
            k.truncate(cx, mark);
            let hv = k.push(cx, v);
            cx.release_persistent(hold);
            // SAFETY: `out` checked non-null; caller contract.
            unsafe { out.write(hv) };
            KtStatus::Ok
        }))
    })
}

/// The number of live `kt_value` handles in the context (diagnostic; shows a
/// scope released what it should). Returns 0 for a `NULL` context.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_handle_count(ctx: *mut KtCtx) -> usize {
    // SAFETY: a non-null `ctx` is live (caller contract).
    if ctx.is_null() || !unsafe { on_owner_thread(ctx) } {
        return 0;
    }
    // SAFETY: live context (caller contract).
    catch_unwind(AssertUnwindSafe(|| unsafe {
        (*ctx).handles.borrow().len()
    }))
    .unwrap_or(0)
}

/// Creates a persistent reference to `value`, valid across scopes and
/// callbacks until [`kt_ref_delete`] (the value stays alive meanwhile).
///
/// # Safety
/// `ctx` must be live; `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_ref_new(ctx: *mut KtCtx, value: kt_value, out: *mut kt_ref) -> c_int {
    entry(ctx, |k| {
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        flat(k.with_cx(|cx| match k.read(cx, value) {
            Ok(v) => {
                let slot = cx.persist(v);
                let generation = k.bump_gen();
                k.refs.borrow_mut().insert(slot, generation);
                // SAFETY: checked non-null; caller contract.
                unsafe { out.write(pack(slot as usize + 1, generation)) };
                KtStatus::Ok
            }
            Err(e) => e,
        }))
    })
}

/// Reads a persistent reference into a `kt_value` in the current scope.
///
/// # Safety
/// `ctx` must be live; `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_ref_get(ctx: *mut KtCtx, r: kt_ref, out: *mut kt_value) -> c_int {
    entry(ctx, |k| {
        let Some(slot) = ref_slot(k, r) else {
            return KtStatus::InvalidHandle;
        };
        flat(k.with_cx(|cx| {
            let v = cx.persistent(slot);
            let hv = k.push(cx, v);
            // SAFETY: caller contract.
            unsafe { put(out, hv) }
        }))
    })
}

/// Releases a persistent reference. Returns `KT_INVALID_HANDLE` if it was not
/// live.
///
/// # Safety
/// `ctx` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_ref_delete(ctx: *mut KtCtx, r: kt_ref) -> c_int {
    entry(ctx, |k| {
        let Some(slot) = ref_slot(k, r) else {
            return KtStatus::InvalidHandle;
        };
        // Forget the ref only once the context agreed to run the release (a
        // refused call must leave the ref live, not leak its slot).
        flat(k.with_cx(|cx| {
            k.refs.borrow_mut().remove(&slot);
            cx.release_persistent(slot);
            KtStatus::Ok
        }))
    })
}

/// The persistent slot behind a live `kt_ref` (`None` for a bogus, deleted or
/// stale one).
fn ref_slot(k: &KtCtx, r: kt_ref) -> Option<u32> {
    let (slot, generation) = unpack_slot(r)?;
    (k.refs.borrow().get(&slot) == Some(&generation)).then_some(slot)
}

// --- value constructors ----------------------------------------------------

/// Pushes the value `f` builds (the shape of every constructor below).
fn make(ctx: *mut KtCtx, f: impl FnOnce(&mut Ctx<'_>) -> Option<NanBox>) -> kt_value {
    entry_val(ctx, |k| {
        k.with_cx(|cx| f(cx).map(|v| k.push(cx, v))).ok().flatten()
    })
}

/// `undefined` (`NULL` only for a `NULL`/unusable context, as for every
/// constructor here).
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_undefined(ctx: *mut KtCtx) -> kt_value {
    make(ctx, |_| Some(NanBox::undefined()))
}

/// `null`.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_null(ctx: *mut KtCtx) -> kt_value {
    make(ctx, |_| Some(NanBox::null()))
}

/// The global object (`globalThis`).
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_global(ctx: *mut KtCtx) -> kt_value {
    make(ctx, |cx| Some(cx.global()))
}

/// A Boolean.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_boolean(ctx: *mut KtCtx, b: bool) -> kt_value {
    make(ctx, |cx| Some(cx.boolean(b)))
}

/// A Number.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_number(ctx: *mut KtCtx, n: f64) -> kt_value {
    make(ctx, |cx| Some(cx.number(n)))
}

/// A String from `len` bytes of UTF-8 (`NULL` for invalid UTF-8).
///
/// # Safety
/// `ctx` must be null or live; `s` must cover `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_string_utf8(
    ctx: *mut KtCtx,
    s: *const c_char,
    len: usize,
) -> kt_value {
    // SAFETY: caller contract.
    let Ok(text) = (unsafe { utf8_slice(s, len) }) else {
        return ptr::null_mut();
    };
    make(ctx, |cx| Some(cx.string(text)))
}

/// A fresh empty object (`{}`).
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_object(ctx: *mut KtCtx) -> kt_value {
    make(ctx, |cx| Some(cx.new_object()))
}

/// A fresh empty array (`[]`).
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_array(ctx: *mut KtCtx) -> kt_value {
    make(ctx, |cx| Some(cx.new_array(Vec::new())))
}

/// Which error constructor an error builder uses.
#[derive(Clone, Copy)]
enum ErrKind {
    Error,
    Type,
    Range,
}

fn build_error(cx: &mut Ctx<'_>, kind: ErrKind, msg: &str) -> NanBox {
    match kind {
        ErrKind::Error => cx.error(msg),
        ErrKind::Type => cx.type_error(msg),
        ErrKind::Range => cx.range_error(msg),
    }
}

/// # Safety
/// `msg` must be null or NUL-terminated.
unsafe fn new_error_of(ctx: *mut KtCtx, kind: ErrKind, msg: *const c_char) -> kt_value {
    // SAFETY: caller contract.
    let Ok(m) = (unsafe { c_str(msg) }) else {
        return ptr::null_mut();
    };
    make(ctx, |cx| Some(build_error(cx, kind, m)))
}

/// A new `Error` with message `msg` (NUL-terminated UTF-8); not thrown.
///
/// # Safety
/// `ctx` must be null or live; `msg` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_error(ctx: *mut KtCtx, msg: *const c_char) -> kt_value {
    // SAFETY: caller contract.
    unsafe { new_error_of(ctx, ErrKind::Error, msg) }
}

/// A new `TypeError` with message `msg`; not thrown.
///
/// # Safety
/// `ctx` must be null or live; `msg` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_type_error(ctx: *mut KtCtx, msg: *const c_char) -> kt_value {
    // SAFETY: caller contract.
    unsafe { new_error_of(ctx, ErrKind::Type, msg) }
}

/// A new `RangeError` with message `msg`; not thrown.
///
/// # Safety
/// `ctx` must be null or live; `msg` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_range_error(ctx: *mut KtCtx, msg: *const c_char) -> kt_value {
    // SAFETY: caller contract.
    unsafe { new_error_of(ctx, ErrKind::Range, msg) }
}

// --- inspection & coercion ---------------------------------------------------

/// The `typeof` class of `value` as a `KtType` (`KT_TYPE_INVALID` for a bad
/// handle).
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_typeof(ctx: *mut KtCtx, value: kt_value) -> c_int {
    let t = inspect(ctx, value, |cx, v| {
        if v.is_null() {
            return KtType::Null;
        }
        match cx.type_of(v) {
            "undefined" => KtType::Undefined,
            "boolean" => KtType::Boolean,
            "number" => KtType::Number,
            "string" => KtType::String,
            "symbol" => KtType::Symbol,
            "bigint" => KtType::BigInt,
            "function" => KtType::Function,
            _ => KtType::Object,
        }
    });
    t.unwrap_or(KtType::Invalid) as c_int
}

/// Runs a pure inspection of `value`.
fn inspect<R>(
    ctx: *mut KtCtx,
    value: kt_value,
    f: impl FnOnce(&Ctx<'_>, NanBox) -> R,
) -> Option<R> {
    // SAFETY: a non-null `ctx` is a live context (module contract).
    if ctx.is_null() || !unsafe { on_owner_thread(ctx) } {
        return None;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as in `entry`.
        let k = unsafe { &*ctx };
        k.with_cx(|cx| k.read(cx, value).ok().map(|v| f(cx, v)))
            .ok()
            .flatten()
    }))
    .ok()
    .flatten()
}

/// Whether `value` is an Array (`Array.isArray`). `false` for a bad handle.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_is_array(ctx: *mut KtCtx, value: kt_value) -> bool {
    inspect(ctx, value, |cx, v| cx.is_array(v)).unwrap_or(false)
}

/// Whether `value` is callable.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_is_function(ctx: *mut KtCtx, value: kt_value) -> bool {
    inspect(ctx, value, |cx, v| cx.is_callable(v)).unwrap_or(false)
}

/// Whether `value` is a genuine Promise.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_is_promise(ctx: *mut KtCtx, value: kt_value) -> bool {
    inspect(ctx, value, |cx, v| cx.is_promise(v)).unwrap_or(false)
}

/// Reads a Number without coercion. `KT_INVALID_INPUT` if `value` is not a
/// Number.
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_get_number(ctx: *mut KtCtx, value: kt_value, out: *mut f64) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| match k.read(cx, value) {
            // SAFETY: caller contract.
            Ok(v) => match v.as_number() {
                Some(n) => unsafe { put(out, n) },
                None => KtStatus::InvalidInput,
            },
            Err(e) => e,
        }))
    })
}

/// Reads a Boolean without coercion. `KT_INVALID_INPUT` if `value` is not a
/// Boolean.
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_get_bool(ctx: *mut KtCtx, value: kt_value, out: *mut bool) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| match k.read(cx, value) {
            // SAFETY: caller contract.
            Ok(v) => match v.as_boolean() {
                Some(b) => unsafe { put(out, b) },
                None => KtStatus::InvalidInput,
            },
            Err(e) => e,
        }))
    })
}

/// `ToNumber(value)` — may run JS (`valueOf`), so it may leave an exception
/// pending (`KT_PENDING_EXCEPTION`).
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_to_number(ctx: *mut KtCtx, value: kt_value, out: *mut f64) -> c_int {
    entry(ctx, |k| {
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let v = match k.read(cx, value) {
                Ok(v) => v,
                Err(e) => return e,
            };
            match cx.to_number(v) {
                // SAFETY: checked non-null.
                Ok(n) => unsafe { put(out, n) },
                Err(e) => {
                    k.set_pending(cx, e);
                    KtStatus::PendingException
                }
            }
        }))
    })
}

/// `ToBoolean(value)` (truthiness; never runs JS).
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_to_boolean(ctx: *mut KtCtx, value: kt_value, out: *mut bool) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| match k.read(cx, value) {
            // SAFETY: caller contract.
            Ok(v) => unsafe { put(out, cx.to_boolean(v)) },
            Err(e) => e,
        }))
    })
}

/// `ToString(value)` as a new String value — may run JS (`toString`).
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_to_string(
    ctx: *mut KtCtx,
    value: kt_value,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let v = match k.read(cx, value) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let r = cx.to_string(v).map(|s| cx.string(&s));
            // SAFETY: checked non-null.
            unsafe { k.finish(cx, r, out) }
        }))
    })
}

/// Copies `ToString(value)` as UTF-8 into `buf` (capacity `*len`) per the
/// in/out length convention (no NUL is written; call with `*len == 0` to query).
/// For a String the read is pure; any other value is coerced on every call (so
/// convert once with [`kt_to_string`] first if coercion has side effects). Lone
/// surrogates are written as U+FFFD.
///
/// # Safety
/// `ctx` must be live; `len` writable; `buf` must hold `*len` bytes when the
/// text fits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_get_utf8(
    ctx: *mut KtCtx,
    value: kt_value,
    buf: *mut c_char,
    len: *mut usize,
) -> c_int {
    entry(ctx, |k| {
        if len.is_null() {
            return KtStatus::NullPointer;
        }
        flat(k.with_cx(|cx| {
            let v = match k.read(cx, value) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if cx.type_of(v) != "string" && k.pending.get().is_some() {
                return KtStatus::PendingException;
            }
            match cx.to_string(v) {
                // SAFETY: `len` checked non-null; `buf` per caller contract.
                Ok(s) => unsafe { copy_out(s.as_bytes(), buf, len) },
                Err(e) => {
                    k.set_pending(cx, e);
                    KtStatus::PendingException
                }
            }
        }))
    })
}

// --- properties --------------------------------------------------------------

/// `obj[key]` (`[[Get]]`, prototype chain and getters included). `key` is a
/// NUL-terminated UTF-8 property name.
///
/// # Safety
/// `ctx` must be live; `key` NUL-terminated; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_get_property(
    ctx: *mut KtCtx,
    obj: kt_value,
    key: *const c_char,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        // SAFETY: caller contract.
        let key = match unsafe { c_str(key) } {
            Ok(s) => s,
            Err(e) => return e,
        };
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let o = match k.read(cx, obj) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let r = cx.get(o, key);
            // SAFETY: checked non-null.
            unsafe { k.finish(cx, r, out) }
        }))
    })
}

/// `obj[key] = value` (full `[[Set]]`: setters, proxies, non-writable checks).
/// A non-object `obj` is a no-op.
///
/// # Safety
/// `ctx` must be live; `key` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_set_property(
    ctx: *mut KtCtx,
    obj: kt_value,
    key: *const c_char,
    value: kt_value,
) -> c_int {
    entry(ctx, |k| {
        // SAFETY: caller contract.
        let key = match unsafe { c_str(key) } {
            Ok(s) => s,
            Err(e) => return e,
        };
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let (o, v) = match (k.read(cx, obj), k.read(cx, value)) {
                (Ok(o), Ok(v)) => (o, v),
                (Err(e), _) | (_, Err(e)) => return e,
            };
            match cx.set_property(o, key, v) {
                Ok(()) => KtStatus::Ok,
                Err(e) => {
                    k.set_pending(cx, e);
                    KtStatus::PendingException
                }
            }
        }))
    })
}

/// `key in obj` into `*out` (`false` for a non-object).
///
/// # Safety
/// `ctx` must be live; `key` NUL-terminated; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_has_property(
    ctx: *mut KtCtx,
    obj: kt_value,
    key: *const c_char,
    out: *mut bool,
) -> c_int {
    entry(ctx, |k| {
        // SAFETY: caller contract.
        let key = match unsafe { c_str(key) } {
            Ok(s) => s,
            Err(e) => return e,
        };
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| match k.read(cx, obj) {
            // SAFETY: caller contract.
            Ok(o) => unsafe { put(out, cx.has(o, key)) },
            Err(e) => e,
        }))
    })
}

/// `delete obj[key]`; `*out` (when non-null) receives whether the property is
/// gone afterwards.
///
/// # Safety
/// `ctx` must be live; `key` NUL-terminated; `out` null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_delete_property(
    ctx: *mut KtCtx,
    obj: kt_value,
    key: *const c_char,
    out: *mut bool,
) -> c_int {
    entry(ctx, |k| {
        // SAFETY: caller contract.
        let key = match unsafe { c_str(key) } {
            Ok(s) => s,
            Err(e) => return e,
        };
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| match k.read(cx, obj) {
            Ok(o) => {
                let gone = cx.delete(o, key);
                if !out.is_null() {
                    // SAFETY: non-null; caller contract.
                    unsafe { out.write(gone) };
                }
                KtStatus::Ok
            }
            Err(e) => e,
        }))
    })
}

/// The `length` of an Array. `KT_INVALID_INPUT` if `arr` is not an Array.
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_array_length(ctx: *mut KtCtx, arr: kt_value, out: *mut u32) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| match k.read(cx, arr) {
            Ok(a) => match cx.array_len(a).and_then(|n| u32::try_from(n).ok()) {
                // SAFETY: caller contract.
                Some(n) => unsafe { put(out, n) },
                None => KtStatus::InvalidInput,
            },
            Err(e) => e,
        }))
    })
}

/// `obj[index]`: an Array's element, or any object's `"<index>"` property.
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_get_element(
    ctx: *mut KtCtx,
    obj: kt_value,
    index: u32,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let o = match k.read(cx, obj) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let r = if cx.is_array(o) {
                Ok(cx.array_get(o, index as usize))
            } else {
                cx.get(o, &index.to_string())
            };
            // SAFETY: checked non-null.
            unsafe { k.finish(cx, r, out) }
        }))
    })
}

/// `obj[index] = value` (an Array grows as needed).
///
/// # Safety
/// `ctx` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_set_element(
    ctx: *mut KtCtx,
    obj: kt_value,
    index: u32,
    value: kt_value,
) -> c_int {
    entry(ctx, |k| {
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let (o, v) = match (k.read(cx, obj), k.read(cx, value)) {
                (Ok(o), Ok(v)) => (o, v),
                (Err(e), _) | (_, Err(e)) => return e,
            };
            if cx.array_set(o, index as usize, v) {
                return KtStatus::Ok;
            }
            match cx.set_property(o, &index.to_string(), v) {
                Ok(()) => KtStatus::Ok,
                Err(e) => {
                    k.set_pending(cx, e);
                    KtStatus::PendingException
                }
            }
        }))
    })
}

// --- binary data -------------------------------------------------------------

/// `kt_buffer_kind` values (the numeric values are part of the ABI).
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KtBufferKind {
    /// An `ArrayBuffer`.
    ArrayBuffer = 0,
    /// A `SharedArrayBuffer`.
    SharedArrayBuffer = 1,
    /// A typed array (`Uint8Array`, `Float64Array`, ...).
    TypedArray = 2,
    /// A `DataView`.
    DataView = 3,
}

impl From<crate::nbexec::BufferKind> for KtBufferKind {
    fn from(k: crate::nbexec::BufferKind) -> Self {
        use crate::nbexec::BufferKind as B;
        match k {
            B::ArrayBuffer => KtBufferKind::ArrayBuffer,
            B::SharedArrayBuffer => KtBufferKind::SharedArrayBuffer,
            B::TypedArray => KtBufferKind::TypedArray,
            B::DataView => KtBufferKind::DataView,
        }
    }
}

/// `len` bytes at `data` as a slice (`data` may be null when `len` is 0).
///
/// # Safety
/// `data` must cover `len` readable bytes when `len > 0`.
unsafe fn byte_slice<'a>(data: *const c_void, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    if data.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    Some(unsafe { core::slice::from_raw_parts(data.cast::<u8>(), len) })
}

/// A fresh `ArrayBuffer` holding a copy of the `len` bytes at `data` (`NULL`
/// when `data` is null and `len > 0`).
///
/// # Safety
/// `ctx` must be null or live; `data` must cover `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_arraybuffer(
    ctx: *mut KtCtx,
    data: *const c_void,
    len: usize,
) -> kt_value {
    // SAFETY: caller contract.
    let Some(bytes) = (unsafe { byte_slice(data, len) }) else {
        return ptr::null_mut();
    };
    make(ctx, |cx| Some(cx.new_array_buffer(bytes)))
}

/// A fresh `Uint8Array` (over a fresh `ArrayBuffer`) holding a copy of the
/// `len` bytes at `data`.
///
/// # Safety
/// `ctx` must be null or live; `data` must cover `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_uint8array(
    ctx: *mut KtCtx,
    data: *const c_void,
    len: usize,
) -> kt_value {
    // SAFETY: caller contract.
    let Some(bytes) = (unsafe { byte_slice(data, len) }) else {
        return ptr::null_mut();
    };
    make(ctx, |cx| Some(cx.new_uint8_array(bytes)))
}

/// Describes the bytes a `BufferSource` exposes (the whole of an
/// `ArrayBuffer` / `SharedArrayBuffer`, or a typed array's / `DataView`'s
/// `[byteOffset, byteOffset + byteLength)` window; none for a detached or
/// out-of-bounds view). Every out-pointer may be `NULL`. `*data` points at the
/// first byte (`NULL` when the length is 0) and is valid **only until the next
/// `kt_*` call on this context** — any call may run JS that detaches or
/// resizes the buffer, or free it. Write through it only when `*writable`
/// (false for an immutable `ArrayBuffer`). `KT_INVALID_INPUT` if `value` is
/// not a `BufferSource`.
///
/// # Safety
/// `ctx` must be live; each non-null out-pointer writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_get_buffer_info(
    ctx: *mut KtCtx,
    value: kt_value,
    data: *mut *mut c_void,
    len: *mut usize,
    kind: *mut c_int,
    writable: *mut bool,
) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| {
            let v = match k.read(cx, value) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let Some(bk) = cx.buffer_kind(v) else {
                return KtStatus::InvalidInput;
            };
            let (p, n, w) = match cx.with_bytes_mut(v, |b| (b.as_mut_ptr(), b.len())) {
                Some((p, n)) => (p, n, true),
                None => match cx.with_bytes(v, |b| (b.as_ptr().cast_mut(), b.len())) {
                    Some((p, n)) => (p, n, false),
                    None => return KtStatus::InvalidInput,
                },
            };
            let p = if n == 0 { ptr::null_mut() } else { p };
            // SAFETY: each pointer is written only when non-null (caller contract).
            unsafe {
                if !data.is_null() {
                    data.write(p.cast::<c_void>());
                }
                if !len.is_null() {
                    len.write(n);
                }
                if !kind.is_null() {
                    kind.write(KtBufferKind::from(bk) as c_int);
                }
                if !writable.is_null() {
                    writable.write(w);
                }
            }
            KtStatus::Ok
        }))
    })
}

/// Copies the bytes a `BufferSource` exposes (as [`kt_get_buffer_info`]
/// describes them) into `buf` per the in/out length convention (call with
/// `*len == 0` to query the size). `KT_INVALID_INPUT` if `value` is not a
/// `BufferSource`.
///
/// # Safety
/// `ctx` must be live; `len` writable; `buf` must hold `*len` bytes when the
/// data fits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_copy_buffer_data(
    ctx: *mut KtCtx,
    value: kt_value,
    buf: *mut c_void,
    len: *mut usize,
) -> c_int {
    entry(ctx, |k| {
        if len.is_null() {
            return KtStatus::NullPointer;
        }
        flat(k.with_cx(|cx| {
            let v = match k.read(cx, value) {
                Ok(v) => v,
                Err(e) => return e,
            };
            // SAFETY: `len` checked non-null; `buf` per caller contract.
            cx.with_bytes(v, |b| unsafe { copy_out(b, buf.cast::<c_char>(), len) })
                .unwrap_or(KtStatus::InvalidInput)
        }))
    })
}

// --- calls & exceptions ------------------------------------------------------

/// Calls `func` with `this_` and `argc` arguments from `argv`, re-entering JS.
/// The result goes to `*out` (when non-null); a throw leaves the exception
/// pending and returns `KT_PENDING_EXCEPTION`.
///
/// # Safety
/// `ctx` must be live; `argv` must hold `argc` values; `out` null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_call(
    ctx: *mut KtCtx,
    func: kt_value,
    this_: kt_value,
    argc: c_int,
    argv: *const kt_value,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let f = match k.read(cx, func) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let this = if this_.is_null() {
                Ok(NanBox::undefined())
            } else {
                k.read(cx, this_)
            };
            let this = match this {
                Ok(v) => v,
                Err(e) => return e,
            };
            // SAFETY: caller contract on `argv`.
            let args = match unsafe { k.read_args(cx, argc, argv) } {
                Ok(a) => a,
                Err(e) => return e,
            };
            // Everything C holds is a persistent slot, and this frame holds
            // nothing after the call but those: inside a callback whose call
            // qualifies, the callee may collect (see `trampoline`).
            let r = cx.call_rooted(f, this, &args);
            // SAFETY: caller contract on `out`.
            unsafe { k.finish(cx, r, out) }
        }))
    })
}

/// `new ctor(...argv)`, re-entering JS. As [`kt_call`] for results/throws.
///
/// # Safety
/// `ctx` must be live; `argv` must hold `argc` values; `out` null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_construct(
    ctx: *mut KtCtx,
    ctor: kt_value,
    argc: c_int,
    argv: *const kt_value,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        flat(k.with_cx(|cx| {
            let c = match k.read(cx, ctor) {
                Ok(v) => v,
                Err(e) => return e,
            };
            // SAFETY: caller contract on `argv`.
            let args = match unsafe { k.read_args(cx, argc, argv) } {
                Ok(a) => a,
                Err(e) => return e,
            };
            // (May collect, as `kt_call`'s callee may.)
            let r = cx.construct_rooted(c, &args);
            // SAFETY: caller contract on `out`.
            unsafe { k.finish(cx, r, out) }
        }))
    })
}

/// Makes `value` the pending exception. Returned from a callback, it is thrown
/// into JS; at top level, retrieve it with [`kt_get_and_clear_exception`].
///
/// # Safety
/// `ctx` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_throw(ctx: *mut KtCtx, value: kt_value) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| match k.read(cx, value) {
            Ok(v) => {
                k.set_pending(cx, v);
                KtStatus::Ok
            }
            Err(e) => e,
        }))
    })
}

/// # Safety
/// As for the `kt_throw_*` entry points.
unsafe fn throw_of(ctx: *mut KtCtx, kind: ErrKind, msg: *const c_char) -> c_int {
    entry(ctx, |k| {
        // SAFETY: caller contract.
        let m = match unsafe { c_str(msg) } {
            Ok(s) => s,
            Err(e) => return e,
        };
        flat(k.with_cx(|cx| {
            let e = build_error(cx, kind, m);
            k.set_pending(cx, e);
            KtStatus::Ok
        }))
    })
}

/// Makes a new `Error(msg)` the pending exception.
///
/// # Safety
/// `ctx` must be live; `msg` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_throw_error(ctx: *mut KtCtx, msg: *const c_char) -> c_int {
    // SAFETY: caller contract.
    unsafe { throw_of(ctx, ErrKind::Error, msg) }
}

/// Makes a new `TypeError(msg)` the pending exception.
///
/// # Safety
/// `ctx` must be live; `msg` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_throw_type_error(ctx: *mut KtCtx, msg: *const c_char) -> c_int {
    // SAFETY: caller contract.
    unsafe { throw_of(ctx, ErrKind::Type, msg) }
}

/// Makes a new `RangeError(msg)` the pending exception.
///
/// # Safety
/// `ctx` must be live; `msg` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_throw_range_error(ctx: *mut KtCtx, msg: *const c_char) -> c_int {
    // SAFETY: caller contract.
    unsafe { throw_of(ctx, ErrKind::Range, msg) }
}

/// Whether an exception is pending on the context.
///
/// # Safety
/// `ctx` must be null or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_is_exception_pending(ctx: *mut KtCtx) -> bool {
    // SAFETY: live context (caller contract); the pending slot is read only
    // from the owning thread.
    !ctx.is_null() && unsafe { on_owner_thread(ctx) && (*ctx).pending.get().is_some() }
}

/// Takes the pending exception into `*out` and clears it (`undefined` when
/// none is pending).
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_get_and_clear_exception(ctx: *mut KtCtx, out: *mut kt_value) -> c_int {
    entry(ctx, |k| {
        if out.is_null() {
            return KtStatus::NullPointer;
        }
        flat(k.with_cx(|cx| {
            let v = k.take_pending(cx).unwrap_or(NanBox::undefined());
            let hv = k.push(cx, v);
            // SAFETY: checked non-null.
            unsafe { put(out, hv) }
        }))
    })
}

// --- host functions & constructors ----------------------------------------

/// Bridges one engine call of a registered C host function: pins `this` and the
/// arguments in a fresh implicit scope, publishes the call's [`Ctx`] as the
/// active one, runs the C callback, and maps its result or pending exception.
///
/// Registered as a scoped host call (`Ctx::register_rooted_fn`): once `this`
/// and the arguments are pinned, nothing here or in C holds a bare heap value
/// — every `kt_value`, the pending exception and the result live in
/// persistent slots, forwarded by the collector — so when the call qualifies
/// (straight from a VM frame), a `kt_call` / `kt_construct` the callback makes
/// may collect, and a C loop calling a JS allocator stays bounded.
fn trampoline(
    k: &KtCtx,
    kptr: *mut KtCtx,
    cx: &mut Ctx<'_>,
    cb: KtCallback,
    userdata: *mut c_void,
    this: NanBox,
    args: &[NanBox],
) -> Result<NanBox, NanBox> {
    let mark = k.handles.borrow().len();
    let this_v = k.push(cx, this);
    let argv: Vec<kt_value> = args.iter().map(|&a| k.push(cx, a)).collect();
    let argc = c_int::try_from(argv.len()).unwrap_or(c_int::MAX);
    let saved_active = k
        .active
        .replace((cx as *mut Ctx<'_>).cast::<Ctx<'static>>());
    // Normally none: JS-running entry points refuse to start with one pending.
    let saved_pending = k.pending.take();
    let outer_depth = k.depth.get();
    k.depth.set(outer_depth + 1);
    // SAFETY: `cb` is the C function the host registered with this signature;
    // `argv` holds `argc` live handles for the duration of the call. A C
    // function cannot unwind into this frame.
    let ret = unsafe { cb(kptr, this_v, argc, argv.as_ptr(), userdata) };
    k.depth.set(outer_depth);
    // Scopes the callback left open die with its implicit scope.
    k.scopes.borrow_mut().retain(|s| s.depth <= outer_depth);
    k.active.set(saved_active);
    let outcome = match k.pending.replace(saved_pending) {
        Some(slot) => {
            let e = cx.persistent(slot);
            cx.release_persistent(slot);
            Err(e)
        }
        None if ret.is_null() => Ok(NanBox::undefined()),
        None => Ok(k.read(cx, ret).unwrap_or(NanBox::undefined())),
    };
    k.truncate(cx, mark);
    outcome
}

/// The Rust closure registered for a C callback.
fn host_closure(
    kptr: *mut KtCtx,
    cb: KtCallback,
    userdata: *mut c_void,
) -> impl FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static {
    move |cx, this, args| {
        // SAFETY: the closure lives in the interpreter `kptr` owns, so the
        // context outlives every call (it is freed only after the interpreter).
        let k = unsafe { &*kptr };
        trampoline(k, kptr, cx, cb, userdata, this, args)
    }
}

/// Registers a callback as a function value (and, when `global`, binds it as a
/// global named `name`).
///
/// # Safety
/// `name` NUL-terminated; `out` null or writable.
#[allow(clippy::too_many_arguments)]
unsafe fn create_fn(
    ctx: *mut KtCtx,
    name: *const c_char,
    length: u32,
    cb: Option<KtCallback>,
    userdata: *mut c_void,
    constructor: bool,
    global: bool,
    out: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        // SAFETY: caller contract.
        let name = match unsafe { c_str(name) } {
            Ok(s) => s,
            Err(e) => return e,
        };
        let Some(cb) = cb else {
            return KtStatus::NullPointer;
        };
        let f = host_closure(ctx, cb, userdata);
        // A rooted (scoped) registration: the trampoline holds only
        // handle-table slots across the callback, so the `kt_call`s it makes
        // may collect.
        let make = |cx: &mut Ctx<'_>| cx.register_rooted_fn(name, length, constructor, f);
        let publish = |cx: &mut Ctx<'_>, v: NanBox| {
            if !out.is_null() {
                let hv = k.push(cx, v);
                // SAFETY: non-null; caller contract.
                unsafe { out.write(hv) };
            }
            KtStatus::Ok
        };
        if global && k.active.get().is_null() {
            // Top level: a real global binding (scope + `globalThis`).
            flat(k.with_interp(|interp| {
                let v = interp.with_ctx(make);
                interp.declare_global(name, v);
                interp.with_ctx(|cx| publish(cx, v))
            }))
        } else {
            flat(k.with_cx(|cx| {
                let v = make(cx);
                if global {
                    // Inside a callback: a `globalThis` property.
                    let g = cx.global();
                    cx.set(g, name, v);
                }
                publish(cx, v)
            }))
        }
    })
}

/// Registers `cb` as a global function named `name` (`length` 0), callable
/// from scripts. `userdata` is passed back to every call.
///
/// # Safety
/// `ctx` must be live; `name` NUL-terminated; `cb` a valid callback for the
/// context's lifetime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_register_function(
    ctx: *mut KtCtx,
    name: *const c_char,
    cb: Option<KtCallback>,
    userdata: *mut c_void,
) -> c_int {
    // SAFETY: caller contract.
    unsafe { create_fn(ctx, name, 0, cb, userdata, false, true, ptr::null_mut()) }
}

/// Registers `cb` as a global **constructor** named `name`: `new Name(...)`
/// calls `cb` with a fresh object as `this` (its prototype is
/// `Name.prototype`), and the result is that object unless `cb` returns another
/// object. Pair with [`kt_wrap`] to give instances native state.
///
/// # Safety
/// As [`kt_register_function`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_register_constructor(
    ctx: *mut KtCtx,
    name: *const c_char,
    cb: Option<KtCallback>,
    userdata: *mut c_void,
) -> c_int {
    // SAFETY: caller contract.
    unsafe { create_fn(ctx, name, 0, cb, userdata, true, true, ptr::null_mut()) }
}

/// Creates (without binding) a function value with own `name`/`length`.
///
/// # Safety
/// As [`kt_register_function`]; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_function(
    ctx: *mut KtCtx,
    name: *const c_char,
    length: u32,
    cb: Option<KtCallback>,
    userdata: *mut c_void,
    out: *mut kt_value,
) -> c_int {
    if out.is_null() {
        return KtStatus::NullPointer as c_int;
    }
    // SAFETY: caller contract.
    unsafe { create_fn(ctx, name, length, cb, userdata, false, false, out) }
}

/// Creates (without binding) a constructor value, as
/// [`kt_register_constructor`].
///
/// # Safety
/// As [`kt_register_function`]; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_constructor(
    ctx: *mut KtCtx,
    name: *const c_char,
    length: u32,
    cb: Option<KtCallback>,
    userdata: *mut c_void,
    out: *mut kt_value,
) -> c_int {
    if out.is_null() {
        return KtStatus::NullPointer as c_int;
    }
    // SAFETY: caller contract.
    unsafe { create_fn(ctx, name, length, cb, userdata, true, false, out) }
}

// --- native state (napi_wrap) ------------------------------------------------

/// The native state `kt_wrap` attaches: its `Drop` is the finalizer.
struct CNative {
    data: *mut c_void,
    finalize: Option<KtFinalize>,
    hint: *mut c_void,
    ctx: *const KtCtx,
}

impl Drop for CNative {
    fn drop(&mut self) {
        let Some(f) = self.finalize else {
            return;
        };
        // SAFETY: native state lives in the interpreter the context owns, and
        // `kt_ctx_free` drops the interpreter before the context, so `ctx` is
        // live whenever this runs.
        let k = unsafe { &*self.ctx };
        let prev = k.in_finalizer.replace(true);
        // SAFETY: the host registered `f` for exactly this `data`/`hint`; a C
        // function cannot unwind.
        unsafe { f(self.data, self.hint) };
        k.in_finalizer.set(prev);
    }
}

/// Attaches opaque native `data` to the object `obj` (the `napi_wrap` analog).
/// When `obj` is garbage-collected — or at the latest when the context is
/// freed — `finalize(data, hint)` runs (if non-null). The finalizer must not
/// call back into the engine. Returns `KT_INVALID_INPUT` if `obj` is not an
/// object or is already wrapped.
///
/// # Safety
/// `ctx` must be live; `finalize` (if non-null) must be safe to call once with
/// `data`/`hint`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_wrap(
    ctx: *mut KtCtx,
    obj: kt_value,
    data: *mut c_void,
    finalize: Option<KtFinalize>,
    hint: *mut c_void,
) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| {
            let o = match k.read(cx, obj) {
                Ok(v) => v,
                Err(e) => return e,
            };
            if !cx.is_object(o) || cx.native_state::<CNative>(o).is_some() {
                return KtStatus::InvalidInput;
            }
            cx.set_native_state(
                o,
                CNative {
                    data,
                    finalize,
                    hint,
                    ctx,
                },
            );
            KtStatus::Ok
        }))
    })
}

/// Reads the native data attached by [`kt_wrap`]. `KT_INVALID_INPUT` if `obj`
/// carries none.
///
/// # Safety
/// `ctx` must be live; `out` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_unwrap(ctx: *mut KtCtx, obj: kt_value, out: *mut *mut c_void) -> c_int {
    entry(ctx, |k| {
        flat(k.with_cx(|cx| {
            let o = match k.read(cx, obj) {
                Ok(v) => v,
                Err(e) => return e,
            };
            match cx.native_state::<CNative>(o) {
                // SAFETY: caller contract.
                Some(n) => unsafe { put(out, n.data) },
                None => KtStatus::InvalidInput,
            }
        }))
    })
}

// --- deferred promises -----------------------------------------------------

/// Creates a pending promise (into `*promise`) plus a `kt_deferred` token the
/// host settles later with [`kt_resolve_deferred`] / [`kt_reject_deferred`] —
/// e.g. from an I/O completion after the script returned.
///
/// # Safety
/// `ctx` must be live; `deferred` and `promise` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_new_deferred(
    ctx: *mut KtCtx,
    deferred: *mut kt_deferred,
    promise: *mut kt_value,
) -> c_int {
    entry(ctx, |k| {
        if deferred.is_null() || promise.is_null() {
            return KtStatus::NullPointer;
        }
        flat(k.with_cx(|cx| match cx.deferred() {
            Ok((p, token)) => {
                let generation = k.bump_gen();
                k.deferreds.borrow_mut().insert(token, generation);
                let hv = k.push(cx, p);
                // SAFETY: both checked non-null.
                unsafe {
                    deferred.write(pack(token as usize + 1, generation));
                    promise.write(hv);
                }
                KtStatus::Ok
            }
            Err(e) => {
                k.set_pending(cx, e);
                KtStatus::PendingException
            }
        }))
    })
}

fn settle(ctx: *mut KtCtx, d: kt_deferred, value: kt_value, fulfill: bool) -> c_int {
    entry(ctx, |k| {
        let Some(token) = unpack_slot(d)
            .filter(|(t, generation)| k.deferreds.borrow().get(t) == Some(generation))
            .map(|(t, _)| t)
        else {
            return KtStatus::InvalidHandle;
        };
        if let Err(e) = k.check_no_pending() {
            return e;
        }
        if k.active.get().is_null() {
            // Top level: settle and drain the microtask queue so reactions run.
            return flat(k.with_interp(|interp| {
                let v = match interp.with_ctx(|cx| k.read(cx, value)) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                k.deferreds.borrow_mut().remove(&token);
                let r = if fulfill {
                    interp.resolve_deferred(token, v)
                } else {
                    interp.reject_deferred(token, v)
                };
                match r {
                    Ok(()) => KtStatus::Ok,
                    Err(e) => interp.with_ctx(|cx| {
                        k.set_pending(cx, e);
                        KtStatus::PendingException
                    }),
                }
            }));
        }
        // Inside a callback: call the capability's resolve/reject; the engine
        // drains the reactions at its next checkpoint.
        flat(k.with_cx(|cx| {
            let v = match k.read(cx, value) {
                Ok(v) => v,
                Err(e) => return e,
            };
            k.deferreds.borrow_mut().remove(&token);
            let cap = cx.persistent(token);
            let f = cx.array_get(cap, usize::from(!fulfill));
            cx.release_persistent(token);
            match cx.call(f, NanBox::undefined(), &[v]) {
                Ok(_) => KtStatus::Ok,
                Err(e) => {
                    k.set_pending(cx, e);
                    KtStatus::PendingException
                }
            }
        }))
    })
}

/// Fulfills a deferred promise with `value` and releases the token (at top
/// level its reactions run before this returns).
///
/// # Safety
/// `ctx` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_resolve_deferred(
    ctx: *mut KtCtx,
    deferred: kt_deferred,
    value: kt_value,
) -> c_int {
    settle(ctx, deferred, value, true)
}

/// Rejects a deferred promise with `reason` and releases the token.
///
/// # Safety
/// `ctx` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kt_reject_deferred(
    ctx: *mut KtCtx,
    deferred: kt_deferred,
    reason: kt_value,
) -> c_int {
    settle(ctx, deferred, reason, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use core::sync::atomic::{AtomicUsize, Ordering};

    fn eval(ctx: *mut KtCtx, src: &str) -> Result<String, c_int> {
        let mut v: kt_value = ptr::null_mut();
        // SAFETY: live context; `src` covers its length; `v` writable.
        let rc = unsafe { kt_eval_in(ctx, src.as_ptr().cast(), src.len(), &mut v) };
        if rc != 0 {
            return Err(rc);
        }
        Ok(text(ctx, v))
    }

    fn text(ctx: *mut KtCtx, v: kt_value) -> String {
        let mut buf = [0u8; 256];
        let mut len = buf.len();
        // SAFETY: `buf` holds `len` bytes.
        let rc = unsafe { kt_get_utf8(ctx, v, buf.as_mut_ptr().cast(), &mut len) };
        assert_eq!(rc, 0);
        String::from_utf8(buf[..len].to_vec()).unwrap()
    }

    unsafe extern "C" fn cb_sum(
        ctx: *mut KtCtx,
        _this: kt_value,
        argc: c_int,
        argv: *const kt_value,
        _ud: *mut c_void,
    ) -> kt_value {
        let mut s = 0.0;
        for i in 0..usize::try_from(argc).unwrap() {
            let mut n = 0.0;
            // SAFETY: the engine passes `argc` live handles.
            if unsafe { kt_to_number(ctx, *argv.add(i), &mut n) } != 0 {
                return ptr::null_mut();
            }
            s += n;
        }
        // SAFETY: live context.
        unsafe { kt_new_number(ctx, s) }
    }

    /// Inside a callback: registers a global, refuses to close the caller's
    /// scope (its id arrives as the argument), and evaluates (indirect eval).
    unsafe extern "C" fn cb_nested(
        ctx: *mut KtCtx,
        _this: kt_value,
        _argc: c_int,
        argv: *const kt_value,
        _ud: *mut c_void,
    ) -> kt_value {
        let src = "21 * 2";
        let mut v: kt_value = ptr::null_mut();
        // SAFETY: live context and valid buffers throughout.
        unsafe {
            assert_eq!(
                kt_register_function(ctx, c"late".as_ptr(), Some(cb_sum), ptr::null_mut()),
                0
            );
            let mut n = 0.0;
            assert_eq!(kt_get_number(ctx, *argv, &mut n), 0);
            assert_eq!(
                kt_close_handle_scope(ctx, token_ptr(n as usize)),
                KtStatus::InvalidHandle as c_int
            );
            let mut inner: kt_handle_scope = ptr::null_mut();
            assert_eq!(kt_open_handle_scope(ctx, &mut inner), 0); // left open on purpose
            if kt_eval_in(ctx, src.as_ptr().cast(), src.len(), &mut v) != 0 {
                return ptr::null_mut();
            }
        }
        v
    }

    #[test]
    fn register_call_throw_and_scopes() {
        let ctx = kt_ctx_new();
        assert!(!ctx.is_null());
        // SAFETY: live context and valid arguments throughout.
        unsafe {
            assert_eq!(
                kt_register_function(ctx, c"sum".as_ptr(), Some(cb_sum), ptr::null_mut()),
                0
            );
            assert_eq!(eval(ctx, "sum(1, 2, 3)").unwrap(), "6");
            // A valueOf throw inside the callback's coercion propagates to JS.
            assert_eq!(
                eval(
                    ctx,
                    "try { sum({ valueOf() { throw 'x' } }) } catch (e) { 'caught ' + e }"
                )
                .unwrap(),
                "caught x"
            );
            assert_eq!(
                eval(ctx, "throw new TypeError('t')"),
                Err(KtStatus::PendingException as c_int)
            );
            let mut e: kt_value = ptr::null_mut();
            assert_eq!(kt_get_and_clear_exception(ctx, &mut e), 0);
            assert_eq!(text(ctx, e), "TypeError: t");

            // Scopes release values; a stale scope token is rejected.
            let mut s: kt_handle_scope = ptr::null_mut();
            let before = kt_handle_count(ctx);
            assert_eq!(kt_open_handle_scope(ctx, &mut s), 0);
            let o = kt_new_object(ctx);
            assert!(!o.is_null());
            assert_eq!(kt_handle_count(ctx), before + 1);
            assert_eq!(kt_close_handle_scope(ctx, s), 0);
            assert_eq!(kt_handle_count(ctx), before);
            assert_eq!(
                kt_close_handle_scope(ctx, s),
                KtStatus::InvalidHandle as c_int
            );
            assert_eq!(kt_typeof(ctx, o), KtType::Invalid as c_int);

            // Callback-side eval, registration, and scope-frame isolation.
            assert_eq!(kt_open_handle_scope(ctx, &mut s), 0);
            let mut nested: kt_value = ptr::null_mut();
            assert_eq!(
                kt_new_function(
                    ctx,
                    c"nested".as_ptr(),
                    1,
                    Some(cb_nested),
                    ptr::null_mut(),
                    &mut nested
                ),
                0
            );
            let arg = kt_new_number(ctx, s.addr() as f64);
            let mut r: kt_value = ptr::null_mut();
            assert_eq!(kt_call(ctx, nested, ptr::null_mut(), 1, &arg, &mut r), 0);
            assert_eq!(text(ctx, r), "42");
            assert_eq!(kt_close_handle_scope(ctx, s), 0);
            assert_eq!(kt_handle_count(ctx), before);
            assert_eq!(eval(ctx, "late(40, 2)").unwrap(), "42");
            kt_ctx_free(ctx);
        }
    }

    static FINALIZED: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn fin(data: *mut c_void, _hint: *mut c_void) {
        // SAFETY: `data` is the `Box<u32>` leaked by the test.
        drop(unsafe { Box::from_raw(data.cast::<u32>()) });
        FINALIZED.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn wrap_finalizer_and_deferred() {
        let ctx = kt_ctx_new();
        // SAFETY: live context and valid arguments throughout.
        unsafe {
            let o = kt_new_object(ctx);
            let data = Box::into_raw(Box::new(7u32)).cast::<c_void>();
            assert_eq!(kt_wrap(ctx, o, data, Some(fin), ptr::null_mut()), 0);
            assert_eq!(
                kt_wrap(ctx, o, data, Some(fin), ptr::null_mut()),
                KtStatus::InvalidInput as c_int
            );
            let mut back: *mut c_void = ptr::null_mut();
            assert_eq!(kt_unwrap(ctx, o, &mut back), 0);
            assert_eq!(*back.cast::<u32>(), 7);

            let mut d: kt_deferred = ptr::null_mut();
            let mut p: kt_value = ptr::null_mut();
            assert_eq!(kt_new_deferred(ctx, &mut d, &mut p), 0);
            assert!(kt_is_promise(ctx, p));
            let g = kt_global(ctx);
            assert_eq!(kt_set_property(ctx, g, c"p".as_ptr(), p), 0);
            assert_eq!(
                eval(ctx, "var out = 'wait'; p.then(v => { out = v }); out").unwrap(),
                "wait"
            );
            let s = kt_new_string_utf8(ctx, c"done".as_ptr(), 4);
            assert_eq!(kt_resolve_deferred(ctx, d, s), 0);
            assert_eq!(eval(ctx, "out").unwrap(), "done");
            assert_eq!(
                kt_reject_deferred(ctx, d, s),
                KtStatus::InvalidHandle as c_int
            );
            let before = FINALIZED.load(Ordering::SeqCst);
            kt_ctx_free(ctx);
            assert_eq!(FINALIZED.load(Ordering::SeqCst), before + 1);
        }
    }

    #[test]
    fn stale_tokens_are_rejected_not_aliased() {
        let ctx = kt_ctx_new();
        // SAFETY: live context and valid arguments throughout.
        unsafe {
            // A value from a closed scope does not name the value that later
            // reuses its table index.
            let mut s: kt_handle_scope = ptr::null_mut();
            assert_eq!(kt_open_handle_scope(ctx, &mut s), 0);
            let old = kt_new_number(ctx, 1.0);
            assert_eq!(kt_close_handle_scope(ctx, s), 0);
            let new = kt_new_number(ctx, 2.0);
            assert_eq!(unpack(old).0, unpack(new).0, "same table index reused");
            let mut n = 0.0;
            assert_eq!(
                kt_get_number(ctx, old, &mut n),
                KtStatus::InvalidHandle as c_int
            );
            assert_eq!(kt_get_number(ctx, new, &mut n), 0);
            assert_eq!(n, 2.0);

            // A deleted ref does not name the ref that later reuses its slot,
            // so kt_unwrap through it cannot return another object's data.
            let a = kt_new_object(ctx);
            let mut ra: kt_ref = ptr::null_mut();
            assert_eq!(kt_ref_new(ctx, a, &mut ra), 0);
            let b = kt_new_object(ctx);
            assert_eq!(kt_ref_delete(ctx, ra), 0);
            let mut rb: kt_ref = ptr::null_mut();
            assert_eq!(kt_ref_new(ctx, b, &mut rb), 0);
            assert_eq!(unpack_slot(ra).unwrap().0, unpack_slot(rb).unwrap().0);
            let mut v: kt_value = ptr::null_mut();
            assert_eq!(
                kt_ref_get(ctx, ra, &mut v),
                KtStatus::InvalidHandle as c_int
            );
            assert_eq!(kt_ref_delete(ctx, ra), KtStatus::InvalidHandle as c_int);
            assert_eq!(kt_ref_get(ctx, rb, &mut v), 0);
            assert_eq!(kt_ref_delete(ctx, rb), 0);

            // Likewise a settled deferred.
            let mut d1: kt_deferred = ptr::null_mut();
            let mut p: kt_value = ptr::null_mut();
            assert_eq!(kt_new_deferred(ctx, &mut d1, &mut p), 0);
            let u = kt_undefined(ctx);
            assert_eq!(kt_resolve_deferred(ctx, d1, u), 0);
            let mut d2: kt_deferred = ptr::null_mut();
            assert_eq!(kt_new_deferred(ctx, &mut d2, &mut p), 0);
            assert_ne!(d1, d2);
            assert_eq!(
                kt_reject_deferred(ctx, d1, u),
                KtStatus::InvalidHandle as c_int
            );
            assert_eq!(kt_resolve_deferred(ctx, d2, u), 0);
            kt_ctx_free(ctx);
        }
    }

    #[test]
    fn refused_release_leaves_refs_and_scopes_intact() {
        let ctx = kt_ctx_new();
        // SAFETY: live context and valid arguments throughout.
        unsafe {
            let o = kt_new_object(ctx);
            let mut r: kt_ref = ptr::null_mut();
            assert_eq!(kt_ref_new(ctx, o, &mut r), 0);
            let mut s: kt_handle_scope = ptr::null_mut();
            assert_eq!(kt_open_handle_scope(ctx, &mut s), 0);
            let inner = kt_new_number(ctx, 5.0);

            // As if called from a finalizer: both releases are refused...
            (*ctx).in_finalizer.set(true);
            assert_eq!(kt_ref_delete(ctx, r), KtStatus::InvalidInput as c_int);
            assert_eq!(
                kt_close_handle_scope(ctx, s),
                KtStatus::InvalidInput as c_int
            );
            (*ctx).in_finalizer.set(false);

            // ...and change nothing: the ref and the scope are still live.
            let mut v: kt_value = ptr::null_mut();
            assert_eq!(kt_ref_get(ctx, r, &mut v), 0);
            let mut n = 0.0;
            assert_eq!(kt_get_number(ctx, inner, &mut n), 0);
            assert_eq!(kt_close_handle_scope(ctx, s), 0);
            assert_eq!(kt_ref_delete(ctx, r), 0);
            kt_ctx_free(ctx);
        }
    }

    #[test]
    fn foreign_thread_is_refused() {
        struct SendPtr(*mut KtCtx);
        // SAFETY: the other thread only hands the pointer to entry points,
        // which must refuse it without touching the context.
        unsafe impl Send for SendPtr {}
        let ctx = kt_ctx_new();
        // SAFETY: live context.
        let g = unsafe { kt_global(ctx) };
        let p = SendPtr(ctx);
        let g_addr = g.addr();
        let (rc, val_null, pending, count) = std::thread::spawn(move || {
            let p = p;
            // SAFETY: the context is live; each call must refuse this thread.
            unsafe {
                let mut n = 0.0;
                (
                    kt_get_number(p.0, token_ptr(g_addr), &mut n),
                    kt_new_object(p.0).is_null(),
                    kt_is_exception_pending(p.0),
                    kt_handle_count(p.0),
                )
            }
        })
        .join()
        .unwrap();
        assert_eq!(rc, KtStatus::Internal as c_int);
        assert!(val_null);
        assert!(!pending);
        assert_eq!(count, 0);
        // SAFETY: live context, on its own thread.
        unsafe {
            assert_eq!(kt_typeof(ctx, g), KtType::Object as c_int);
            kt_ctx_free(ctx);
        }
    }

    #[test]
    fn null_context_and_bad_input_are_rejected() {
        // SAFETY: null / invalid inputs are part of the contract.
        unsafe {
            assert!(kt_new_object(ptr::null_mut()).is_null());
            assert_eq!(
                kt_eval_in(ptr::null_mut(), ptr::null(), 0, ptr::null_mut()),
                KtStatus::NullPointer as c_int
            );
            kt_ctx_free(ptr::null_mut());
            let ctx = kt_ctx_new();
            assert!(kt_new_string_utf8(ctx, c"\xff".as_ptr(), 1).is_null());
            assert_eq!(
                kt_get_number(ctx, token_ptr(12345), &mut 0.0),
                KtStatus::InvalidHandle as c_int
            );
            assert_eq!(kt_abi_version(), KT_ABI_VERSION);
            kt_ctx_free(ctx);
        }
    }
}
