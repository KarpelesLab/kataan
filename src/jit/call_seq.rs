//! The generic tier's machine-code call sequence (`ROADMAP.md` §2.1): a call
//! from one compiled body to another that stays in native code.
//!
//! A call site keeps a one-entry cache ([`CallSite`]) naming the function it
//! last called and that function's native entry. The emitted sequence asks a
//! leaf helper which VM function the callee value is ([`CalleeInfo`]: its id
//! and captures, read straight out of the heap cell), compares that with the
//! cache, checks the interpreter's limits, lays the callee's register window
//! out on the per-thread register stack ([`JitStack`]) and calls the callee's
//! native entry (see `emit_native_entry`), which fills its own parameter,
//! capture and `this` registers. Anything the sequence does not handle — a
//! different callee, a full stack, the depth limit, several realms — takes the
//! site's helper, which is the interpreter's call (and refills the cache).
//!
//! The interpreter state the ordinary call keeps is kept here too, more
//! cheaply:
//!
//! * the call depth: a native activation counts in the realm's
//!   `vm_total_depth` (bumped and restored in place; the limit is checked
//!   before the call, and the limit itself is the helper's: it throws the
//!   catchable `RangeError`), but not in the context's `call_depth` and
//!   `frames_published`. Those two count the *Rust* activations below: the
//!   GC safepoint asks only that they differ by one (every Rust frame below
//!   published its registers), which a native call, publishing its caller's
//!   window by keeping it on the register stack (which the safepoint scans
//!   from its base to its top), would bump both of anyway; and nothing else
//!   reads `call_depth` but its own limit — implied by `vm_total_depth`'s,
//!   which is never smaller — and whether it is `0` or `1`, which a native
//!   activation never changes: its caller ran at a nonzero depth (see
//!   [`ACT_OK`]) and the Rust code it re-enters bumps the count first;
//! * the `f.caller` / `f.arguments` activation stack: instead of pushing onto
//!   the realm's `vm_callee_stack`, each native activation leaves a header on
//!   the register stack — the previous header, the callee, where the realm's
//!   stack stood, and the arguments — and a reader merges the two stacks only
//!   when it needs them (`jit_tier::callee_view`). An activation whose
//!   callee no legacy read can name (not a sloppy ordinary function, or
//!   one while no code can read those: `crate::legacy_reach`) needs no
//!   header at all: it is entered **headerless** ([`emit_headerless`]),
//!   its arguments laid straight into its window's parameter registers, and
//!   only counted, in the realm's `vm_mark`, which every visible activation
//!   records — so a legacy `f.caller` that would skip past an invisible
//!   (strict) caller answers `null`, as that caller's own entry would have
//!   made it.

use super::{Label, X64Assembler};

/// x86-64 register numbers (the ModRM/REX encoding).
pub(crate) mod r {
    pub(crate) const RAX: u8 = 0;
    pub(crate) const RCX: u8 = 1;
    pub(crate) const RDX: u8 = 2;
    pub(crate) const RBX: u8 = 3;
    pub(crate) const RSP: u8 = 4;
    pub(crate) const RBP: u8 = 5;
    pub(crate) const RSI: u8 = 6;
    pub(crate) const RDI: u8 = 7;
    pub(crate) const R8: u8 = 8;
    pub(crate) const R9: u8 = 9;
    pub(crate) const R10: u8 = 10;
    pub(crate) const R11: u8 = 11;
    pub(crate) const R15: u8 = 15;
}

/// Condition codes for [`X64Assembler::g_jcc`] (the low nibble of `0F 8x`).
pub(crate) mod cc {
    /// Unsigned `<` (CF=1).
    pub(crate) const B: u8 = 0x2;
    /// Unsigned `>=` (CF=0).
    pub(crate) const AE: u8 = 0x3;
    /// Equal (ZF=1).
    pub(crate) const E: u8 = 0x4;
    /// Not equal (ZF=0).
    pub(crate) const NE: u8 = 0x5;
    /// Unsigned `<=`.
    pub(crate) const BE: u8 = 0x6;
    /// Unsigned `>`.
    pub(crate) const A: u8 = 0x7;
}

/// The per-thread native register stack. Every compiled activation's register
/// window lives here (contiguously, innermost last), so the GC can root all of
/// them by scanning `base..top`, and a native call can lay out its callee's
/// window by bumping `top`. `#[repr(C)]`: emitted code addresses the fields at
/// the `STACK_*` offsets.
///
/// **No word of the stack ever names a collected object.** Words below `top`
/// are roots. Words in `top..limit` may still hold what a finished activation
/// left there, but the collector zeroes them (and pulls `limit` down) before
/// every collection, whichever path asked for it (`Realm::maybe_collect_with`
/// calls `nbvm::jit_stack_collection_roots`, which also roots `base..top`),
/// so whatever they name was alive when it was written and
/// has not been through a collection since. Words from `limit` to `end` hold
/// no handle at all. So a native-call entry need not fill a register the body
/// writes before it reads it: until then the GC sees in it, at worst, an
/// object it keeps one cycle longer (see `prologue::entry_fill`).
#[repr(C)]
#[derive(Debug)]
pub struct JitStack {
    /// One past the innermost window (the next free word).
    pub top: *mut u64,
    /// One past the last word an activation may claim without asking: the end
    /// of the part a finished activation may have left values in. The VM
    /// raises it (up to `end`) for an activation it lays out itself
    /// (`jit_tier::reserve`); emitted code that finds no room takes its slow
    /// path, which is such an activation.
    pub limit: *mut u64,
    /// The innermost native-call header (null when there is none). A header is
    /// [`FRAME_HEADER`] words — the previous header, the callee value, the
    /// realm's `vm_callee_stack` length at the call, the argument count and
    /// `new.target` — followed by the arguments, then the callee's window.
    /// The count's word has [`HDR_CONSTRUCT`] set for a construct; for any
    /// other call `new.target` is `undefined` and its word is left as it was
    /// (whatever a finished activation left there: see above), so read the
    /// count with [`header_argc`] and `new.target` only after that test.
    pub frames: *mut u64,
    /// The first word.
    pub base: *mut u64,
    /// One past the last word of the allocation.
    pub end: *mut u64,
    /// The lowest native stack address a native call may lay its activation
    /// out from: this thread's limit address (`crate::stack`). A call
    /// sequence whose `rsp` is below it takes its slow path, the
    /// interpreter's call, whose native-stack check throws the catchable
    /// `RangeError`.
    pub sp_limit: usize,
    /// Nonzero once this thread's code may read a sloppy function's legacy
    /// `f.caller` / `f.arguments` (`crate::legacy_reach::reachable`,
    /// mirrored here when it turns on): a call from an inlined body whose
    /// pending activation is a sloppy function's may then not leave that
    /// activation unrecorded (see `emit_enter`).
    pub legacy: usize,
}

/// [`JitStack::top`]'s offset.
pub(crate) const STACK_TOP: i32 = 0;
/// [`JitStack::limit`]'s offset.
pub(crate) const STACK_LIMIT: i32 = 8;
/// [`JitStack::frames`]'s offset.
pub(crate) const STACK_FRAMES: i32 = 16;
/// [`JitStack::base`]'s offset.
pub(crate) const STACK_BASE: i32 = 24;
/// [`JitStack::sp_limit`]'s offset.
pub(crate) const STACK_SP_LIMIT: i32 = 40;
/// [`JitStack::legacy`]'s offset.
pub(crate) const STACK_LEGACY: i32 = 48;
const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(JitStack, top) == STACK_TOP as usize);
    assert!(offset_of!(JitStack, limit) == STACK_LIMIT as usize);
    assert!(offset_of!(JitStack, frames) == STACK_FRAMES as usize);
    assert!(offset_of!(JitStack, base) == STACK_BASE as usize);
    assert!(offset_of!(JitStack, sp_limit) == STACK_SP_LIMIT as usize);
    assert!(offset_of!(JitStack, legacy) == STACK_LEGACY as usize);
};
/// Words in a native-call header (see [`JitStack::frames`]).
pub const FRAME_HEADER: usize = 5;

/// The flag in a native-call header's argument-count word (its fourth) that
/// says the call is a construct, its `new.target` in the fifth word: the
/// count's word is then the count with every bit from 31 up set (a
/// sign-extended 32-bit immediate).
pub const HDR_CONSTRUCT: u64 = 1 << 63;

/// The argument count a native-call header's fourth word `w` records.
#[must_use]
pub const fn header_argc(w: u64) -> usize {
    (w & 0x7fff_ffff) as usize
}

/// A header's argument-count word as an immediate (see [`HDR_CONSTRUCT`]).
fn argc_word(argc: usize, construct: bool) -> Option<i32> {
    let n = i32::try_from(argc).ok()?;
    Some(if construct { n | i32::MIN } else { n })
}

/// One callee a call site has seen. `#[repr(C)]`: emitted code reads it at
/// the `SITE_*` offsets.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CallTarget {
    /// The callee's [`CalleeInfo::key`]: function id and capture count, or
    /// [`CallSite::EMPTY`] (which no key equals — not even the
    /// not-a-closure `u64::MAX`).
    pub key: u64,
    /// The callee's native entry address (see `emit_native_entry`).
    pub code: u64,
    /// The callee's register-window size in bytes.
    pub frame_bytes: u64,
    /// The callee's direct entry (see `emit_native_entry`), for a
    /// headerless call ([`CallTarget::hl_frame`]); `0` when it has none.
    pub hl_code: u64,
    /// What a headerless call lays out at the stack top for the callee
    /// (its window, whose parameter registers the call fills with the
    /// arguments, and the inlined calls' room), or [`CallTarget::NO_HL`]
    /// when the callee is not entered that way: that size never fits under
    /// the stack's limit, so the call sequence's room test for it is also
    /// its test of whether the way may be entered headerless (see
    /// `emit_enter`).
    pub hl_frame: u64,
}

impl CallTarget {
    /// [`CallTarget::hl_frame`] for a way never entered headerless.
    pub const NO_HL: u64 = 1 << 62;

    /// A way entered with a native-call header only.
    #[must_use]
    pub const fn plain(key: u64, code: u64, frame_bytes: u64) -> Self {
        Self {
            key,
            code,
            frame_bytes,
            hl_code: 0,
            hl_frame: Self::NO_HL,
        }
    }
}

/// A call site's cache: up to [`CallSite::WAYS`] callees (a polymorphic site —
/// `task.run()` over several task classes — keeps each of them), replaced
/// round-robin. Empty until the site's helper fills it.
#[repr(C)]
#[derive(Debug)]
pub struct CallSite {
    /// The cached callees.
    pub targets: [CallTarget; CallSite::WAYS],
    /// The way the next new callee replaces.
    pub next: usize,
    /// How many callees the site has taken in (see [`CallSite::fill`]).
    pub fills: u32,
    /// Per way, the last callee value the sequence identified as it (see
    /// [`CallMemo`]): a polymorphic site's values each keep theirs.
    pub memo: [CallMemo; CallSite::WAYS],
    /// A `new` site's inline constructor cache (see [`ConstructFast`]).
    pub fast: ConstructFast,
    /// An identity cache for a non-call op that keeps one here (see
    /// [`IdentMemo`]).
    pub ident: IdentMemo,
    /// A `new` site's constructor cache (unused by other sites).
    pub construct: super::props::ConstructCache,
    /// A `f.call(…)` method site's proof that the method is
    /// `%Function.prototype.call%` (see [`FnCallMemo`]).
    pub fncall: FnCallMemo,
    /// The identity memos of a polymorphic inlined site's later ways (its
    /// first way's is `ident`), as `ident` is for a monomorphic one (see
    /// `InlineEmit::memo`).
    pub poly: [IdentMemo; CallSite::POLY_MEMOS],
    /// An inlined method call's guard memos, one per way (see
    /// `GuardMemo`).
    pub guard: [GuardMemo; crate::ic::CalleeHint::POLY_MAX],
    /// A `GetMethod` op's memo of its last lookup (see
    /// `emit_get_method`), kept in the call site of the call it feeds.
    pub getm: GetMethodMemo,
    /// How many times an inlined call's guard of this site missed in a
    /// speculative loop's fast version, leaving it for the plain copy (see
    /// `numeric::guard_diamonds`): at `SPEC_MISS_LIMIT` the body asks to
    /// be recompiled (which inlines what the site has seen since). Whether
    /// the fast version is still entered is the leave count's to say
    /// (`numeric::SPEC_LEAVE_LIMIT`).
    pub spec_misses: u64,
    /// The argument count every native call sequence emitted for this site
    /// passes ([`CallSite::ENTRY_UNSET`] before the first is emitted,
    /// [`CallSite::ENTRY_MIXED`] once two differ, as a `f.call(…)` site's
    /// two do): a target with exactly that many parameters is entered at
    /// its `exact` entry (see `emit_native_entry`). Written while the body
    /// is emitted, before it can run.
    pub entry_argc: u32,
    /// Whether the body that emitted this site's call sequences pins the
    /// heap arena (`pin`): a pinned target is then entered at its
    /// `exact_pinned` entry.
    pub entry_pinned: bool,
    /// A `new C()` site's last constructor that was a realm's default
    /// `Map` or `Set` constructor (its value's bits; `u64::MAX` before):
    /// the compiled sequence sends that value straight to the lean
    /// collection helper (`emit_new_coll_check`), which checks it again.
    pub coll_ctor: u64,
    /// Whether a method call site last resumed a VM generator through
    /// `%GeneratorPrototype%.next` (set by its slow path): the compiled
    /// sequence then tries the lean resumption helper first
    /// (`jit_helper_gen_call`), which clears it when it does not apply.
    pub gen_next: bool,
    /// The iterator result a `g.next(v)` site whose results never escape
    /// (`jit_helper_gen_call_reuse`) stores each yielded value in (its
    /// value's bits; `0`, no handle, before one is made). Not a root: a result
    /// swept since (its handle stale) is replaced by a fresh one.
    pub iter_reuse: u64,
    /// How many times the call sequence identified a callee by its function
    /// (its way's key) after its way's memo had named another value of the
    /// same way — a fresh closure of a function the site knows (see
    /// [`CallSite::fresh`]).
    pub fresh_misses: u64,
    /// Whether the site's callees are mostly fresh closures
    /// ([`CallSite::fresh_misses`] reached its limit, 16): every callee
    /// value is a new one (`ev.fn()` over events each made with its own
    /// arrow function), so no memo would name it. The sequence then
    /// identifies the callee by its function at once (`KATAAN_JIT_FRESHCALL`):
    /// past the first way's, no memo is compared (nor a method-call memo
    /// tried). Only which checks run first changes: the identification is
    /// the same.
    pub fresh: bool,
    /// A `g.next(v)` site's native resumption memo (`super::gen_native`).
    pub gnat: super::gen_native::GenMemo,
    /// The bodies whose native entries the ways name (see `KeepBodies`).
    pub keep: KeepBodies,
    /// The cross-realm ways' records (see [`XRealmWay`]).
    pub xways: XRealmWays,
}

/// The compiled bodies a [`CallSite`]'s ways enter, kept alive by the site:
/// a way holds a raw entry address, and the body the site's own code
/// belongs to may outlive every other owner of its callee's body — a
/// function table copy (eval code's, a lazily loaded module's evaluation)
/// dropped with its tier slots, a pooled context's compiled-callee memo
/// reset. A call into freed code then crashed. Not the site's own body (a
/// self-recursive call), which would keep itself alive forever; a cycle of
/// mutually recursive bodies does stay alive with its tables.
#[derive(Default)]
pub struct KeepBodies(alloc::vec::Vec<alloc::rc::Rc<super::JitProto>>);

impl core::fmt::Debug for KeepBodies {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "KeepBodies({})", self.0.len())
    }
}

impl KeepBodies {
    /// None kept.
    #[must_use]
    pub const fn new() -> Self {
        Self(alloc::vec::Vec::new())
    }
}

/// A way into another realm's compiled function (a **cross-realm way**):
/// what the call sequence's entry, the cross-realm trampoline
/// ([`xrealm_trampoline`]), enters the callee's realm with before it calls
/// the callee's own native-call entry. The way's `code` is the trampoline,
/// its `hl_code` this record's address (its `hl_frame` is
/// [`CallTarget::NO_HL`]: never headerless), its `frame_bytes` the callee's.
/// `#[repr(C)]`: the trampoline hands the record to its helper.
#[repr(C)]
pub struct XRealmWay {
    /// The callee body's native-call entry the trampoline calls.
    pub entry: u64,
    /// The callee's realm (`Realm::running_realm`'s numbering).
    pub realm: u32,
    /// The bytes the call sequence laid out for the callee's window and
    /// its inlined calls (the way's `frame_bytes`).
    pub frame: u64,
    /// The function table the callee runs with (its realm's, newer than
    /// the caller's), or `None` for the caller's own.
    pub table: Option<crate::nbvm::FnTable>,
    /// The callee's body, kept alive while the way enters it.
    pub body: alloc::rc::Rc<super::JitProto>,
}

impl core::fmt::Debug for XRealmWay {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("XRealmWay")
            .field("entry", &self.entry)
            .field("realm", &self.realm)
            .finish_non_exhaustive()
    }
}

/// A site's [`XRealmWay`]s, kept while a way names one.
#[derive(Default)]
pub struct XRealmWays(alloc::vec::Vec<alloc::rc::Rc<XRealmWay>>);

impl core::fmt::Debug for XRealmWays {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "XRealmWays({})", self.0.len())
    }
}

impl XRealmWays {
    /// None kept.
    #[must_use]
    pub const fn new() -> Self {
        Self(alloc::vec::Vec::new())
    }
}

/// The address of the **cross-realm trampoline** (x86-64), made once per
/// process: the `code` of every cross-realm way ([`XRealmWay`]). A call
/// sequence calls it as it calls any way's native-call entry — the
/// callee's header and arguments laid out, the way in `r11` — and it:
///
/// 1. keeps the entry's arguments (`rsi` … `r9`) and the way, and calls
///    `enter(ctx, way.hl_code, callee)` (the callee value from its
///    header), which enters the callee's realm (and its function table)
///    and answers the callee's entry, or `0` when it cannot;
/// 2. calls that entry with the arguments as they were (and `r10` the
///    register stack, as a call sequence leaves it);
/// 3. calls `leave(ctx)` (the callee's result kept), which leaves the
///    realm, and returns the result.
///
/// When `enter` answers `0` it calls `fallback(ctx, rec, saved)` instead
/// (`saved`: the entry's `this`, captures, arguments, argument count and
/// window, in that order), which makes the call the general way, and
/// returns its result. The call sequence treats the trampoline as the
/// callee: everything it spills and reloads around a native call it does
/// around this one.
///
/// The aarch64 trampoline (`a64_generic::xrealm_trampoline_code`) does the
/// same with the record in `x14`, which that backend's call sequence loads
/// from the way.
#[cfg(all(jit_native, feature = "std"))]
pub(crate) fn xrealm_trampoline(enter: u64, leave: u64, fallback: u64, stack_off: i32) -> u64 {
    *XREALM_TRAMPOLINE.get_or_init(|| {
        #[cfg(jit_a64)]
        let c = {
            let _ = stack_off;
            match super::a64_generic::xrealm_trampoline_code(enter, leave, fallback) {
                Some(c) => c,
                None => return 0,
            }
        };
        #[cfg(jit_x64)]
        let c = xrealm_trampoline_x64(enter, leave, fallback, stack_off);
        match super::JitFunction::from_code(&c) {
            Some(f) => {
                let addr = f.buf.ptr() as u64;
                // (Made once for the process, never freed.)
                core::mem::forget(f);
                addr
            }
            None => 0,
        }
    })
}

/// The x86-64 [`xrealm_trampoline`]'s machine code.
#[cfg(all(jit_x64, feature = "std"))]
fn xrealm_trampoline_x64(
    enter: u64,
    leave: u64,
    fallback: u64,
    stack_off: i32,
) -> alloc::vec::Vec<u8> {
    {
        let mut c: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        let movabs_rax = |c: &mut alloc::vec::Vec<u8>, imm: u64| {
            c.extend_from_slice(&[0x48, 0xb8]);
            c.extend_from_slice(&imm.to_le_bytes());
        };
        // push rbp; mov rbp, rsp (rsp 16-aligned from here)
        c.extend_from_slice(&[0x55, 0x48, 0x89, 0xe5]);
        // push rsi; push rdx; push rcx; push r8; push r9; push r11
        c.extend_from_slice(&[0x56, 0x52, 0x51, 0x41, 0x50, 0x41, 0x51, 0x41, 0x53]);
        // mov rdi, r15; mov rsi, [r11 + SITE_HL_CODE]
        c.extend_from_slice(&[0x4c, 0x89, 0xff, 0x49, 0x8b, 0x73]);
        c.push(SITE_HL_CODE as u8);
        // mov rdx, [rcx - 32]: the callee value, the header's second word
        // (`rcx` is the arguments, right past the header).
        const _: () = assert!(FRAME_HEADER == 5);
        c.extend_from_slice(&[0x48, 0x8b, 0x51, 0xe0]);
        movabs_rax(&mut c, enter);
        c.extend_from_slice(&[0xff, 0xd0]); // call rax
        // test rax, rax; jz fail (rel32, patched below)
        c.extend_from_slice(&[0x48, 0x85, 0xc0, 0x0f, 0x84, 0, 0, 0, 0]);
        let jz_end = c.len();
        // pop r11; pop r9; pop r8; pop rcx; pop rdx; pop rsi
        c.extend_from_slice(&[0x41, 0x5b, 0x41, 0x59, 0x41, 0x58, 0x59, 0x5a, 0x5e]);
        // mov r10, [r15 + stack_off]
        c.extend_from_slice(&[0x4d, 0x8b, 0x97]);
        c.extend_from_slice(&stack_off.to_le_bytes());
        c.extend_from_slice(&[0xff, 0xd0]); // call rax
        // push rax; push rax; mov rdi, r15; call leave; pop rax; pop rax
        c.extend_from_slice(&[0x50, 0x50, 0x4c, 0x89, 0xff]);
        movabs_rax(&mut c, leave);
        c.extend_from_slice(&[0xff, 0xd0, 0x58, 0x58]);
        // pop rbp; ret
        c.extend_from_slice(&[0x5d, 0xc3]);
        let fail = c.len();
        let rel = i32::try_from(fail - jz_end).unwrap_or(0);
        c[jz_end - 4..jz_end].copy_from_slice(&rel.to_le_bytes());
        // fail: mov rdi, r15; mov rsi, [rsp] (the way); mov rsi, [rsi +
        // SITE_HL_CODE] (its record); lea rdx, [rsp + 8] (the kept `r9`,
        // `r8`, `rcx`, `rdx`, `rsi`); call fallback; mov rsp, rbp; pop rbp;
        // ret
        c.extend_from_slice(&[0x4c, 0x89, 0xff, 0x48, 0x8b, 0x34, 0x24, 0x48, 0x8b, 0x76]);
        c.push(SITE_HL_CODE as u8);
        c.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x08]);
        movabs_rax(&mut c, fallback);
        c.extend_from_slice(&[0xff, 0xd0, 0x48, 0x89, 0xec, 0x5d, 0xc3]);
        c
    }
}

/// The cross-realm trampoline's address once made ([`xrealm_trampoline`]),
/// else `0`.
#[cfg(all(jit_native, feature = "std"))]
pub(crate) fn xrealm_trampoline_addr() -> u64 {
    XREALM_TRAMPOLINE.get().copied().unwrap_or(0)
}

/// Where [`xrealm_trampoline`] keeps its address.
#[cfg(all(jit_native, feature = "std"))]
static XREALM_TRAMPOLINE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// [`CallSite::fresh_misses`] at which a site turns [`CallSite::fresh`].
pub(crate) const FRESH_LIMIT: i8 = 16;

/// `CallSite`-relative offset of [`CallSite::fresh`].
const FRESH: i32 = core::mem::offset_of!(CallSite, fresh) as i32;

/// `CallSite`-relative offset of [`CallSite::fresh_misses`].
const FRESH_MISSES: i32 = core::mem::offset_of!(CallSite, fresh_misses) as i32;

/// Whether a call site whose callees are mostly fresh closures identifies
/// them by function first ([`CallSite::fresh`]; `KATAAN_JIT_FRESHCALL=0`
/// turns it off, read once per process).
#[must_use]
pub(crate) fn fresh_call_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_FRESHCALL").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// `CallSite`-relative offset of [`CallSite::coll_ctor`].
pub(crate) const COLL_CTOR: i32 = core::mem::offset_of!(CallSite, coll_ctor) as i32;

/// `CallSite`-relative offset of [`CallSite::gen_next`].
pub(crate) const GEN_NEXT: i32 = core::mem::offset_of!(CallSite, gen_next) as i32;

/// The guard misses after which a speculative loop's fast version is no
/// longer entered ([`CallSite::spec_misses`]).
pub(crate) const SPEC_MISS_LIMIT: u64 = 1024;

/// `CallSite`-relative offset of [`CallSite::spec_misses`].
pub(crate) const SPEC_MISSES: i32 = core::mem::offset_of!(CallSite, spec_misses) as i32;

/// An `Op::GetMethod`'s memo: what its last lookup that hit at a
/// prototype level proved (`lookup`, see [`LookupMemo`]), at prototype
/// epoch `stamp`. While the epoch is still `stamp`, a receiver with the
/// lookup's shape and `[[Prototype]]` and no accessors has the method's
/// value at the lookup's address, which the read then loads without the
/// lookup. A lookup that hit an own data property of the receiver is
/// recorded apart (`own`, see [`OwnMemo`]), tried when that misses.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GetMethodMemo {
    /// The lookup.
    pub lookup: LookupMemo,
    /// The prototype epoch at which it was recorded.
    pub stamp: u64,
    /// The last own-property hit (`KATAAN_JIT_OWNMEMO`).
    pub own: OwnMemo,
    /// The last hit for a watched receiver (`KATAAN_JIT_WATCHMEMO`).
    pub watched: WatchedMemo,
}

/// An `Op::GetMethod`'s last hit for a receiver that is
/// [`JIT_FLAG_WATCHED`](crate::object::JIT_FLAG_WATCHED) (a prototype, or
/// the stand-in of a sunk object, watched once made: `jit::sink`, whose
/// method reads all have it for their receiver): the receiver's handle
/// bits (`0` for none), the method value's address and the prototype epoch
/// they were recorded at. Every change to a watched object's layout — its
/// shape, `[[Prototype]]`, accessors, representation — bumps the epoch, as
/// does any move of a heap cell, and a handle's bits name one object for
/// as long as it lives (its generation is in them). So while the epoch is
/// still `stamp`, that very receiver has the layout and chain the lookup
/// memo's hit proved, and the method's value at `value` (read there, so a
/// data property's write is seen): no walk, layout, epoch-recorded chain
/// or accessor check.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct WatchedMemo {
    /// The receiver's handle bits, or `0`.
    pub recv: u64,
    /// The value's address.
    pub value: u64,
    /// The prototype epoch it was recorded at.
    pub stamp: u64,
}

/// Whether an `Op::GetMethod` on a sunk object's stand-in first tries its
/// memo of a watched receiver (`WatchedMemo`; `KATAAN_JIT_WATCHMEMO=0`
/// turns it off, read once per process).
#[must_use]
pub fn watch_memo_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_WATCHMEMO").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// An `Op::GetMethod`'s last lookup that hit an own data property of its
/// receiver — the method of a namespace object, `Math.imul`: the receiver
/// (its handle bits, `0` for none), its shape and the property value's
/// address at prototype epoch `stamp`. The address is the receiver's own
/// slot's — in its cell (which moves only with the epoch), its `extra`
/// part's near spill or its far spill array (which only an added property,
/// a new shape, reallocates) — so for that very receiver with that shape and
/// no accessors, while the epoch stands, the property is still there (its
/// `[[Prototype]]` does not matter: the own property is found first).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OwnMemo {
    /// The receiver's handle bits, or `0`.
    pub recv: u64,
    /// Its shape word.
    pub shape: u64,
    /// The value's address.
    pub value: u64,
    /// The prototype epoch it was recorded at.
    pub stamp: u64,
}

/// Whether an `Op::GetMethod`'s memo records an own data property's hit
/// for its receiver (see [`GetMethodMemo::recv`]; `KATAAN_JIT_OWNMEMO=0`
/// turns it off, read once per process).
#[must_use]
pub(crate) fn own_memo_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_OWNMEMO").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// What a method lookup that hit proved, as a memo keeps it: the site's
/// `props::MethodSite` entry that hit (at a prototype level, through its
/// recorded holder address) said that at its stamp — the prototype epoch
/// the memo records with it — a receiver of layout `shape` whose
/// `[[Prototype]]` is the raw handle `proto` and which has no accessors
/// finds the method's value at the address `value` (exactly the entry's
/// compiled check: `X64Assembler::p_method_lookup`), a data property for
/// a call and a getter for a property read (whichever the memo's site is).
/// That is a fact of the epoch, not of the entry: while the epoch is
/// unchanged no watched object changed layout and no cell moved, so it
/// still holds after the entry is revalidated or replaced. Empty while
/// `shape` is `0` (no shape word is null).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LookupMemo {
    /// The receiver's shape word, or `0`.
    pub shape: u64,
    /// The receiver's `[[Prototype]]` (a raw handle).
    pub proto: u64,
    /// The address of the method's value.
    pub value: u64,
}

impl LookupMemo {
    const fn empty() -> Self {
        Self {
            shape: 0,
            proto: 0,
            value: 0,
        }
    }
}

/// An inlined method call's guard memo: the method lookup that last
/// identified way `w`'s callee (`lookup`) and the callee value it found
/// (`bits`, its captures at `caps`), at prototype epoch `stamp`.
///
/// While the epoch is still `stamp`, a receiver with the lookup's shape and
/// `[[Prototype]]` and no accessors finds the method at the lookup's address
/// (see [`LookupMemo`]); a value there equal to `bits` is the callee the
/// memo identified, its captures at `caps` (as [`IdentMemo`]). So the guard
/// skips both the lookup and the identification.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GuardMemo {
    /// The lookup.
    pub lookup: LookupMemo,
    /// The callee's `NanBox` bits.
    pub bits: u64,
    /// Its captured values.
    pub caps: u64,
    /// The prototype epoch at which it was identified.
    pub stamp: u64,
}

impl GuardMemo {
    /// An empty memo.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            lookup: LookupMemo::empty(),
            bits: 0,
            caps: 0,
            stamp: 0,
        }
    }
}

/// A method-call site `f.call(thisArg, …args)`'s proof, filled by the call
/// helper when the call reached the intrinsic `%Function.prototype.call%`
/// on the VM function `f`, that the `[[Get]]` of `call` on the value `recv`
/// still yields it: while the prototype epoch is `stamp`, `recv` names the
/// same function cell, which (with its auxiliary property object, watched)
/// still owns no `call` and still has the watched `[[Prototype]]` `holder`,
/// whose `call` data property's value sits at `slot` (a value write there
/// changes no layout, so the compiled test also compares `*slot` with
/// `method`). The call is then exactly `Call(recv, thisArg, args)`, which
/// the call sequence makes with `recv` as the callee.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FnCallMemo {
    /// The function's `NanBox` bits, or [`CallSite::EMPTY`].
    pub recv: u64,
    /// The prototype epoch at which it was proved.
    pub stamp: u64,
    /// The address of the holder's `call` value.
    pub slot: *const u64,
    /// The intrinsic's `NanBox` bits.
    pub method: u64,
}

impl FnCallMemo {
    /// An empty memo.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            recv: CallSite::EMPTY,
            stamp: 0,
            slot: core::ptr::null(),
            method: 0,
        }
    }
}

/// A call site's identity memo: the callee **value** (its handle bits) the
/// sequence last identified as the way `target`, with its captures at
/// `caps`, at prototype epoch `stamp`.
///
/// While the epoch is unchanged, equal handle bits name the same heap cell
/// with the same contents: a freed slot's generation is bumped (a slot whose
/// generation would wrap is retired instead), and the ways a cell's contents
/// can move or be replaced under a handle — a cell swap, a compaction, a
/// snapshot restore's capture fill — all bump the epoch. A VM function
/// cell's function id never changes and its captures vector is never
/// resized, so the vector's buffer (`caps`) stays put while the cell lives
/// (when the arena grows, a move of the cell moves only the vector's
/// header). So a value equal to `bits` is the function the way `target` was
/// filled for, its captures at `caps`, and the sequence skips identifying
/// it. Cleared whenever a way is replaced.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CallMemo {
    /// The callee's `NanBox` bits, or [`CallSite::EMPTY`] (no value has
    /// those bits).
    pub bits: u64,
    /// The prototype epoch at which `bits` was identified.
    pub stamp: u64,
    /// The way it was identified as.
    pub target: *const CallTarget,
    /// Its captured values.
    pub caps: *const u64,
    /// For a method call: what the lookup that last found `bits` (through
    /// its entry's recorded holder address) proved at `stamp`, or empty —
    /// the call sequence's own `GuardMemo` (it checks the receiver against
    /// it, then skips the lookup and the identification).
    pub lookup: LookupMemo,
}

impl CallMemo {
    const fn empty() -> Self {
        Self {
            bits: CallSite::EMPTY,
            stamp: 0,
            target: core::ptr::null(),
            caps: core::ptr::null(),
            lookup: LookupMemo::empty(),
        }
    }
}

/// A `new` (or `super(…)`) site's inline constructor cache, filled by
/// `jit_construct_info` for a constructor whose `[[Construct]]` with
/// `new.target` `nt` the two identities fix:
///
/// * a base constructor (`derived == 0`) — a VM function constructor
///   without instance fields — with `new.target` a class constructor whose
///   `prototype` is non-writable and non-configurable (so always the object
///   `proto`), or an ordinary function whose `prototype` data property's
///   value lives at `pslot` and is checked there on every use (it is
///   writable): allocate an ordinary object whose `[[Prototype]]` is `proto`
///   as `this`;
/// * a derived class constructor (`derived == 1`): `this` starts unbound
///   (the TDZ sentinel) and `super(…)` binds it.
///
/// Both constructors' cells and auxiliary property objects are watched, so
/// any change to their own properties (or their `[[Prototype]]`) bumps the
/// prototype epoch. While the epoch is still `stamp`, a construct of the
/// value `ctor` with `new.target` `nt` (equal handle bits: see [`CallMemo`])
/// prepares `this` so and enters the way `target` with the captures at
/// `caps`. Cleared whenever a way is replaced.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ConstructFast {
    /// The constructor's `NanBox` bits, or [`CallSite::EMPTY`].
    pub ctor: u64,
    /// The `new.target`'s `NanBox` bits.
    pub nt: u64,
    /// The prototype epoch at which it was recorded.
    pub stamp: u64,
    /// The raw handle of `nt.prototype` (base constructors).
    pub proto: u64,
    /// `1` for a derived constructor (no allocation), else `0`.
    pub derived: u64,
    /// For a `new.target` whose `prototype` may change (an ordinary
    /// function's, a writable data property): the address of that property's
    /// value in its auxiliary object, valid while the epoch is `stamp` (the
    /// object is watched, see `Object::jit_slot_ptr`), which must still hold
    /// `pbits`. Null when the record's identities fix `proto`.
    pub pslot: *const u64,
    /// The `NanBox` bits of `proto` (the value `pslot` must hold).
    pub pbits: u64,
    /// The way that enters its body.
    pub target: *const CallTarget,
    /// Its captured values.
    pub caps: *const u64,
    /// The constructor's own callee key (`function id | capture count <<
    /// 32`, the way's), when the construct enters its own body; else (it
    /// forwards to a super constructor's) [`CallSite::EMPTY`], which no key
    /// equals. An inlined construct's guard identifies its callee by this
    /// record alone (`emit_inline_guard`).
    pub ident: u64,
}

impl ConstructFast {
    /// An empty cache.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            ctor: CallSite::EMPTY,
            nt: CallSite::EMPTY,
            stamp: 0,
            proto: 0,
            derived: 0,
            pslot: core::ptr::null(),
            pbits: 0,
            target: core::ptr::null(),
            caps: core::ptr::null(),
            ident: CallSite::EMPTY,
        }
    }
}

/// A one-entry identity cache of a compiled op whose result one value fixes
/// while the prototype epoch stands (`Op::SuperCtor`: a constructor's
/// `[[Prototype]]`; `Op::InitFields`: a constructor without instance
/// fields): the op on the value `key` at epoch `stamp` gives `value`. The
/// key's cell and auxiliary object are watched when it is filled.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct IdentMemo {
    /// The operand's `NanBox` bits, or [`CallSite::EMPTY`].
    pub key: u64,
    /// The prototype epoch at which it was recorded.
    pub stamp: u64,
    /// The result.
    pub value: u64,
}

impl IdentMemo {
    /// An empty cache.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            key: CallSite::EMPTY,
            stamp: 0,
            value: 0,
        }
    }
}

impl CallSite {
    /// The key of an empty way.
    pub const EMPTY: u64 = u64::MAX - 1;
    /// Callees a site remembers.
    pub const WAYS: usize = 8;
    /// The later ways' identity memos of a polymorphic inlined site
    /// ([`CallSite::poly`]).
    pub const POLY_MEMOS: usize = crate::ic::CalleeHint::POLY_MAX - 1;

    /// An empty cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            targets: [CallTarget::plain(Self::EMPTY, 0, 0); Self::WAYS],
            next: 0,
            fills: 0,
            memo: [CallMemo::empty(); Self::WAYS],
            fast: ConstructFast::empty(),
            ident: IdentMemo::empty(),
            construct: super::props::ConstructCache::new(),
            fncall: FnCallMemo::empty(),
            poly: [IdentMemo::empty(); Self::POLY_MEMOS],
            guard: [GuardMemo::empty(); crate::ic::CalleeHint::POLY_MAX],
            getm: GetMethodMemo {
                lookup: LookupMemo::empty(),
                stamp: 0,
                own: OwnMemo {
                    recv: 0,
                    shape: 0,
                    value: 0,
                    stamp: 0,
                },
                watched: WatchedMemo {
                    recv: 0,
                    value: 0,
                    stamp: 0,
                },
            },
            spec_misses: 0,
            entry_argc: Self::ENTRY_UNSET,
            entry_pinned: false,
            coll_ctor: u64::MAX,
            gen_next: false,
            iter_reuse: 0,
            fresh_misses: 0,
            fresh: false,
            gnat: super::gen_native::GenMemo::new(),
            keep: KeepBodies::new(),
            xways: XRealmWays::new(),
        }
    }

    /// [`CallSite::fill`] with a way into `body` (whose
    /// [`call_target`](super::JitProto::call_target) `target` is), which
    /// the site then keeps alive (see [`KeepBodies`]) while a way enters
    /// it — unless `body` is the one this site's code belongs to.
    pub fn fill_from(&mut self, target: CallTarget, body: &alloc::rc::Rc<super::JitProto>) {
        self.fill(target);
        self.keep_body(body);
    }

    /// [`CallSite::fill`] with a cross-realm way (see [`XRealmWay`]) for
    /// function key `key` into `rec`'s callee, whose window and inlined
    /// calls' room take `frame` bytes, entered through the trampoline at
    /// `trampoline`. The site keeps `rec` while a way names it.
    pub fn fill_xrealm(&mut self, key: u64, frame: u64, trampoline: u64, rec: XRealmWay) {
        if self.holds(key) {
            return;
        }
        let rec = alloc::rc::Rc::new(rec);
        let mut t = CallTarget::plain(key, trampoline, frame);
        t.hl_code = alloc::rc::Rc::as_ptr(&rec) as u64;
        self.fill(t);
        if self.holds(key) {
            self.xways.0.push(rec);
        }
        self.prune_xways();
    }

    /// Points the cross-realm way `w` at `rec` (its callee recompiled; a
    /// call through the old record in flight keeps what it entered).
    pub fn replace_xrealm(&mut self, w: usize, frame: u64, rec: XRealmWay) {
        let rec = alloc::rc::Rc::new(rec);
        if let Some(t) = self.targets.get_mut(w) {
            t.hl_code = alloc::rc::Rc::as_ptr(&rec) as u64;
            t.frame_bytes = frame;
            self.xways.0.push(rec);
        }
        self.prune_xways();
    }

    /// The cross-realm record way `t` of this site names, if it is a
    /// cross-realm way.
    #[must_use]
    pub fn xway_of(&self, t: &CallTarget) -> Option<&alloc::rc::Rc<XRealmWay>> {
        if t.hl_code == 0 || t.hl_frame != CallTarget::NO_HL {
            return None;
        }
        self.xways
            .0
            .iter()
            .find(|r| alloc::rc::Rc::as_ptr(r) as u64 == t.hl_code)
    }

    /// Lets go of the cross-realm records no way names any more.
    fn prune_xways(&mut self) {
        let targets = self.targets;
        self.xways.0.retain(|r| {
            let p = alloc::rc::Rc::as_ptr(r) as u64;
            targets
                .iter()
                .any(|t| t.key != Self::EMPTY && t.hl_frame == CallTarget::NO_HL && t.hl_code == p)
        });
    }

    /// Keeps `body` alive while a way enters it (see [`KeepBodies`]), and
    /// lets go of the kept bodies no way enters any more.
    pub fn keep_body(&mut self, body: &alloc::rc::Rc<super::JitProto>) {
        let site: *const CallSite = self;
        let targets = self.targets;
        let entered = |b: &super::JitProto| {
            targets
                .iter()
                .any(|t| t.key != Self::EMPTY && (b.code_holds(t.code) || b.code_holds(t.hl_code)))
        };
        self.keep.0.retain(|b| entered(b));
        if !body.owns_site(site)
            && entered(body)
            && !self.keep.0.iter().any(|b| alloc::rc::Rc::ptr_eq(b, body))
        {
            self.keep.0.push(alloc::rc::Rc::clone(body));
        }
    }

    /// [`CallSite::entry_argc`] before any call sequence is emitted.
    pub const ENTRY_UNSET: u32 = u32::MAX;
    /// [`CallSite::entry_argc`] once two call sequences pass different
    /// counts.
    pub const ENTRY_MIXED: u32 = u32::MAX - 1;

    /// Whether the site already holds `key`.
    #[must_use]
    pub fn holds(&self, key: u64) -> bool {
        self.targets.iter().any(|t| t.key == key)
    }

    /// The way holding `key`, if any.
    #[must_use]
    pub fn way_of(&self, key: u64) -> Option<*const CallTarget> {
        self.targets
            .iter()
            .find(|t| t.key == key)
            .map(core::ptr::from_ref)
    }

    /// The fills after which a site whose ways are all taken replaces one
    /// only every [`CallSite::MEGA_REFILL`]th time it is asked: a site
    /// cycling through more callees than it has ways (five classes behind
    /// one `x.run()`) would otherwise replace a way on almost every call
    /// and hit almost never; this way it keeps a stable set (and still
    /// follows a lasting change of callees, slowly).
    pub const FILL_LIMIT: u32 = 16;
    /// See [`CallSite::FILL_LIMIT`].
    pub const MEGA_REFILL: u32 = 64;

    /// Remembers `target` (a no-op when its key is already held).
    pub fn fill(&mut self, target: CallTarget) {
        if self.holds(target.key) {
            return;
        }
        self.fills = self.fills.saturating_add(1);
        if self.fills > Self::FILL_LIMIT
            && self.targets.iter().all(|t| t.key != Self::EMPTY)
            && !self.fills.is_multiple_of(Self::MEGA_REFILL)
        {
            return;
        }
        let way = self.next % Self::WAYS;
        self.targets[way] = target;
        self.memo = [CallMemo::empty(); Self::WAYS];
        self.fast = ConstructFast::empty();
        self.next = (way + 1) % Self::WAYS;
        if !self.xways.0.is_empty() {
            self.prune_xways();
        }
    }
}

impl Default for CallSite {
    fn default() -> Self {
        Self::new()
    }
}

/// [`CallTarget`]'s size.
const TARGET_BYTES: i32 = core::mem::size_of::<CallTarget>() as i32;
const SITE_KEY: i32 = 0;
const SITE_CODE: i32 = 8;
const SITE_FRAME: i32 = 16;
const SITE_HL_CODE: i32 = 24;
const SITE_HL_FRAME: i32 = 32;
const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(CallTarget, key) == SITE_KEY as usize);
    assert!(offset_of!(CallTarget, code) == SITE_CODE as usize);
    assert!(offset_of!(CallTarget, frame_bytes) == SITE_FRAME as usize);
    assert!(offset_of!(CallTarget, hl_code) == SITE_HL_CODE as usize);
    assert!(offset_of!(CallTarget, hl_frame) == SITE_HL_FRAME as usize);
};

/// What [`CalleeHelper`] reports about a callee value: `key` is
/// `function id | capture count << 32` for a VM closure (`u64::MAX`
/// otherwise), and `caps` points at its captured values. `#[repr(C)]` with two
/// integer words, so it comes back in `rax:rdx`.
#[repr(C)]
pub struct CalleeInfo {
    /// `id | n_captures << 32`, or `u64::MAX` for anything but a VM closure.
    pub key: u64,
    /// The closure's captured values (valid until the next allocation).
    pub caps: *const u64,
}

/// The leaf helper the call sequence identifies its callee with: `(ctx,
/// callee) -> CalleeInfo`. Never allocates, never throws.
pub type CalleeHelper = jit_abi!(fn(*mut core::ffi::c_void, u64) -> CalleeInfo);

/// The leaf helper a method call finds its callee with when the inline
/// lookup misses: `(ctx, recv, site, out) -> CalleeInfo` — the method
/// `recv.key` (the [`MethodSite`](super::props::MethodSite)'s key, through its
/// property cache's prototype-chain cache) when it is a VM closure the
/// interpreter's method call would enter directly (its value stored to
/// `*out`), else the not-a-closure key. Never allocates (beyond refilling the
/// caches), never throws, never runs user code.
pub type MethodHelper = jit_abi!(
    fn(*mut core::ffi::c_void, u64, *mut super::props::MethodSite, *mut u64) -> CalleeInfo
);

/// The leaf helper a `new` (or `super(…)`) finds its callee and `this`
/// with: `(ctx, ctor, new_target, out, site) -> CalleeInfo` — for a
/// constructor whose `[[Construct]]` the sequence may run (a VM constructor
/// with no instance fields, or a derived class constructor), the `this` it
/// starts with (the object `OrdinaryCreateFromConstructor` makes, or the
/// unbound sentinel for a derived one), stored to `*out`; else the
/// not-a-closure key, having done nothing. Never throws, never runs user
/// code.
///
/// `site` is the call site's cache: a constructor other than the one it names
/// is reported without creating anything (the sequence then takes the slow
/// path, which constructs it itself).
pub type ConstructHelper =
    jit_abi!(fn(*mut core::ffi::c_void, u64, u64, *mut u64, *const CallSite) -> CalleeInfo);

/// The helper that throws `super(…)`'s "already bound" `ReferenceError`:
/// `(ctx) -> the throw sentinel`, the error pending.
pub type SuperTwiceHelper = jit_abi!(fn(*mut core::ffi::c_void) -> u64);

/// The helper that finishes a `new` whose body returned the heap value
/// `result`, or whose `this` started unbound (a derived constructor):
/// `(ctx, result, this) -> result if it is an object, else this` — for a
/// derived constructor, else the throw sentinel with the `ReferenceError` or
/// `TypeError` pending.
pub type ConstructResultHelper = jit_abi!(fn(*mut core::ffi::c_void, u64, u64) -> u64);

/// The helper a `new` served by the site's [`ConstructFast`] allocates its
/// `this` with: `(ctx, proto) -> the handle bits of a fresh ordinary object
/// whose [[Prototype]] is the raw handle proto`. Never throws, never runs
/// user code.
pub type ConstructAllocHelper = jit_abi!(fn(*mut core::ffi::c_void, u64) -> u64);

/// `CallSite` field offsets for emitted code.
fn site_off(f: usize) -> i32 {
    i32::try_from(f).expect("site offset fits in i32")
}

/// `CallSite`-relative offset of its [`IdentMemo`]'s `key`.
pub(crate) const IDENT_KEY: i32 =
    (core::mem::offset_of!(CallSite, ident) + core::mem::offset_of!(IdentMemo, key)) as i32;

/// `CallSite`-relative offset of its [`IdentMemo`]'s `stamp`.
pub(crate) const IDENT_STAMP: i32 =
    (core::mem::offset_of!(CallSite, ident) + core::mem::offset_of!(IdentMemo, stamp)) as i32;

/// `CallSite`-relative offset of its [`IdentMemo`]'s `value`.
pub(crate) const IDENT_VALUE: i32 =
    (core::mem::offset_of!(CallSite, ident) + core::mem::offset_of!(IdentMemo, value)) as i32;

impl X64Assembler {
    /// To `miss` unless the value at `[rbx + disp]` hits `site`'s
    /// [`IdentMemo`] (the recorded key, at the current prototype epoch); on a
    /// hit `r11` = the site (its result at [`IDENT_VALUE`]). Clobbers `rax`,
    /// `r9`, `r11`.
    pub(crate) fn p_ident_hit(&mut self, site: *const CallSite, disp: i32, miss: Label) {
        use core::mem::offset_of;
        let ident = offset_of!(CallSite, ident);
        self.g_load(r::RAX, r::RBX, disp);
        self.g_movabs(r::R11, site as u64);
        self.g_cmp_mem(r::RAX, r::R11, site_off(ident + offset_of!(IdentMemo, key)));
        self.g_jcc(cc::NE, miss);
        load_proto_epoch(self, r::R9);
        self.g_cmp_mem(
            r::R9,
            r::R11,
            site_off(ident + offset_of!(IdentMemo, stamp)),
        );
        self.g_jcc(cc::NE, miss);
    }
}

impl X64Assembler {
    /// [`Self::p_ident_hit`] for a run-proved identity op of a speculative
    /// loop's fast version (`numeric::plan_op_proofs`): when the value at
    /// `[rbx + disp]` equals the bits in frame slot `[rbp + proof]` (those
    /// the memo hit on earlier in this run of the fast version, where no
    /// Rust code refills the memo or bumps the epoch) it hits without the
    /// memo's checks; else the memo's checks out of line, a hit recording
    /// the value in the slot, a miss to `miss`. On a hit `r11` = the site
    /// when `want_site` (else clobbered). Clobbers `rax`, `r9`, `r11`.
    pub(crate) fn p_ident_proved(
        &mut self,
        site: *const CallSite,
        disp: i32,
        proof: i32,
        miss: Label,
        want_site: bool,
    ) {
        let full = self.new_label();
        let hit = self.new_label();
        self.g_load(r::RAX, r::RBX, disp);
        self.g_cmp_mem(r::RAX, r::RBP, proof);
        self.g_jcc(cc::NE, full);
        self.bind(hit);
        if want_site {
            self.g_movabs(r::R11, site as u64);
        }
        // (`hit` may be bound just before: it stays here.)
        let cold = self.cold_begin_after();
        self.bind(full);
        self.p_ident_hit(site, disp, miss);
        self.g_load(r::RAX, r::RBX, disp);
        self.g_store(r::RBP, proof, r::RAX);
        self.jmp(hit);
        self.cold_end(cold);
    }
}

/// `mov dst, [PROTO_EPOCH]`.
fn load_proto_epoch(a: &mut X64Assembler, dst: u8) {
    a.g_load_abs(dst, crate::object::proto_epoch_addr() as u64);
}

/// The [`ConstructFast`] record (at `[site + fast]`, the site's address in
/// `site`) of a base constructor, already matched at the current epoch,
/// still proves its `proto`: its `pslot`, when set, holds `pbits` (an
/// ordinary function's writable `prototype`). Else to `miss`. Clobbers
/// `rax`.
fn check_construct_proto(a: &mut X64Assembler, site: u8, fast: usize, miss: Label) {
    use core::mem::offset_of;
    let fixed = a.new_label();
    a.g_load(
        r::RAX,
        site,
        site_off(fast + offset_of!(ConstructFast, pslot)),
    );
    a.g_test(r::RAX);
    a.g_jcc(cc::E, fixed);
    a.g_load(r::RAX, r::RAX, 0);
    a.g_cmp_mem(
        r::RAX,
        site,
        site_off(fast + offset_of!(ConstructFast, pbits)),
    );
    a.g_jcc(cc::NE, miss);
    a.bind(fixed);
}

/// Whether `[r11]`'s (a [`CallSite`]'s) [`FnCallMemo`] proves the method
/// call `f.call(…)` on the receiver in `rax` reaches
/// `%Function.prototype.call%` (see its docs); else to `miss`. Clobbers
/// `rax` and `r9`.
pub(crate) fn emit_fncall_check(a: &mut X64Assembler, miss: Label) {
    use core::mem::offset_of;
    let m = offset_of!(CallSite, fncall);
    a.g_cmp_mem(r::RAX, r::R11, site_off(m + offset_of!(FnCallMemo, recv)));
    a.g_jcc(cc::NE, miss);
    load_proto_epoch(a, r::R9);
    a.g_cmp_mem(r::R9, r::R11, site_off(m + offset_of!(FnCallMemo, stamp)));
    a.g_jcc(cc::NE, miss);
    a.g_load(r::RAX, r::R11, site_off(m + offset_of!(FnCallMemo, slot)));
    a.g_load(r::RAX, r::RAX, 0);
    a.g_cmp_mem(r::RAX, r::R11, site_off(m + offset_of!(FnCallMemo, method)));
    a.g_jcc(cc::NE, miss);
}

/// Where a call sequence's callee comes from.
pub(crate) enum CalleeSrc {
    /// A value already in the native-frame slot `[rbp + scratch]` (a computed
    /// method, `Op::CallKey`); identified by the [`CalleeHelper`].
    Frame {
        /// The `rbp`-relative slot.
        scratch: i32,
    },
    /// A constructor register (`Op::Construct`, `new.target` the constructor
    /// itself; `Op::SuperCallArgs`, `new.target` a register), prepared inline
    /// from the site's [`ConstructFast`] (with the [`ConstructAllocHelper`])
    /// or by the [`ConstructHelper`], either of which leaves the call's
    /// `this` in `[rbp + scratch]`.
    Construct {
        /// The constructor register.
        ctor: u16,
        /// The `new.target` register.
        new_target: u16,
        /// The `rbp`-relative scratch slot.
        scratch: i32,
        /// The preparation helper.
        helper: u64,
        /// The [`ConstructAllocHelper`].
        alloc: u64,
        /// The [`ConstructResultHelper`].
        result: u64,
        /// For `super(…)`: the `this` register the result binds (when still
        /// unbound, else the [`SuperTwiceHelper`] `twice` throws).
        bind_this: Option<(u16, u64)>,
    },
    /// A register (`Op::CallValue`); identified by the [`CalleeHelper`].
    Reg(u16),
    /// A method lookup (`Op::CallMethod`) — inline through the site's
    /// [`MethodSite`](super::props::MethodSite), else by the [`MethodHelper`] —
    /// whose value lands in the native-frame slot at `[rbp + scratch]`.
    Method {
        /// The receiver register.
        recv: u16,
        /// The site's chain cache.
        site: *mut super::props::MethodSite,
        /// The `rbp`-relative scratch slot.
        scratch: i32,
        /// The lookup helper.
        helper: u64,
    },
}

/// Where the call sequence finds the interpreter state it maintains — byte
/// offsets computed by the VM with `offset_of!` (`ctx`-relative, or relative to
/// the `Realm` the context's `realm` box points at).
#[derive(Clone, Copy, Debug)]
pub struct CallLayout {
    /// `ctx`: the `*mut JitStack`.
    pub stack: i32,
    /// `ctx`: `call_depth: usize`.
    pub call_depth: i32,
    /// `ctx`: the `Box<Realm>` pointer.
    pub realm: i32,
    /// realm: `vm_total_depth: usize`.
    pub total_depth: i32,
    /// realm: `vm_mark: u64`, whose high half counts the headerless
    /// activations (bumped in place, a dword at `hl + 4`).
    pub hl: i32,
    /// realm: `limits.max_call_depth: usize`.
    pub max_depth: i32,
    /// realm: `multi_realm: bool`.
    pub multi_realm: i32,
    /// realm: `jit_calls_off: bool` — the native call sequences' realm
    /// guard (a realm is being built), where `multi_realm` guards the fast
    /// paths that lean on the main realm's state.
    pub calls_off: i32,
    /// realm: `jit_tagless: bool` — the running realm has no
    /// default-prototype records: the guard of the array and collection
    /// method paths, whose proofs are made on the running realm's records
    /// (`Realm::jit_array_tag`).
    pub tagless: i32,
    /// realm: `str_special: bool`.
    pub str_special: i32,
    /// realm: `vm_mark`, `vm_callee_stack`'s length with the headerless
    /// activations' count in its high half (a native-call header's realm
    /// mark word).
    pub callee_len: i32,
    /// `ctx`: whether the run is hosted (`bool`).
    pub hosted: i32,
    /// `ctx`: whether the context runs in the main realm (`bool`).
    pub main_realm: i32,
    /// realm: whether a new VM closure needs no `[[Prototype]]` record
    /// (`bool`, `Realm::jit_vmfn_plain`).
    pub vmfn_plain: i32,
    /// `ctx`: the address of a register file outside the register stack
    /// that its Rust caller roots (a running generator's, see
    /// `nbvm::gen_fast::run_in_cell`), for the activation entered on it
    /// (`usize`, `0` for none; see `emit_act_ok`).
    pub rooted: i32,
    /// `ctx`: a suspending generator or async body's record
    /// (`jit_tier::Suspension`, a C layout: the resumption pc at `+0`, the
    /// yielded value at `+8`, the sent value's register at `+16`).
    pub susp: i32,
    /// `ctx`: the compiled activations' handler stack's length word
    /// (`TierRuntime::handlers`).
    pub handlers_len: i32,
    /// `ctx`: where the running activation's segment of it starts
    /// (`TierRuntime::base`).
    pub handlers_base: i32,
    /// `ctx`: the handler stack's buffer pointer word and capacity word.
    pub handlers_ptr: i32,
    pub handlers_cap: i32,
    /// realm: `limits.max_handler_depth: usize`.
    pub max_handlers: i32,
    /// A handler entry `(catch_pc: usize, catch_reg: Reg)`: its size and
    /// its two fields' offsets (`Some` only for the 16-byte layout an
    /// inline push writes, see `X64Assembler::emit_push_handler_inline`).
    pub handler_entry: Option<(i32, i32)>,
    /// What the back-edge poll's inline do-nothing test reads (see
    /// `emit_quiet_poll`).
    pub poll: PollLayout,
    /// What a native generator resumption reads (`super::gen_native`).
    pub gens: super::gen_native::GenLayout,
}

/// Where a back-edge poll finds what decides that it has nothing to do (the
/// early return of `jit_tier::jit_helper_backedge`): `realm`-relative
/// `agents_active: bool`, `interrupt: Option<Interrupt>` (or `None` when
/// `None` is not the null word on this build: then every poll calls), the
/// heap's allocation count and the collection threshold; `ctx`-relative the
/// leaving activation's window address and the poll interval.
#[derive(Clone, Copy, Debug)]
pub struct PollLayout {
    pub agents: i32,
    pub interrupt: Option<i32>,
    pub allocs: i32,
    pub threshold: i32,
    pub exit_regs: i32,
    pub interval: i32,
    /// A byte an integer version's overflow bail sets (`numeric::int32`'s
    /// demotion): the next poll then calls, to recompile the body.
    pub demote: i32,
    /// A byte set while the activation that may leave should leave at the
    /// next header of its own it can (`jit_tier::leave_soon`): the
    /// back-edges of loops enclosing an inlined callee's loop
    /// (`numeric::leave_head`) then poll.
    pub leave_soon: i32,
    /// A word a property site's cache path sets (`poly`, its body's
    /// bytecode address): the next poll then calls, to have that body
    /// recompiled. `None`: no site asks.
    pub site_req: Option<i32>,
}

/// Before a back-edge's countdown of a loop at `header` that encloses an
/// inlined callee's loop (`numeric::leave_head`): to `poll` (the poll's
/// inline do-nothing test, then its call) while the activation that may
/// leave waits to leave (`PollLayout::leave_soon`). Emits nothing for any
/// other loop.
pub(crate) fn emit_leave_check(a: &mut X64Assembler, l: &CallLayout, header: usize, poll: Label) {
    if super::numeric::leave_head(header) {
        a.g_cmp_byte_imm(r::R15, l.poll.leave_soon, 0);
        a.g_jcc(cc::NE, poll);
    }
}

/// The back-edge poll's do-nothing test, inline: no agent scheduling, no
/// interrupt handle, no collection due by the allocation count, and not
/// the activation that may leave — `jit_helper_backedge`'s early return,
/// which it repeats (with the rest of the safepoint test) when called. Then
/// the frame's countdown (`[rbp+countdown]`) is reloaded with the poll
/// interval and control goes to `quiet`, with no call (so no receiver-cache
/// reset either); otherwise it falls through to the call. Clobbers `rax`
/// and `r11` only.
pub(crate) fn emit_quiet_poll(a: &mut X64Assembler, l: &CallLayout, countdown: i32, quiet: Label) {
    let p = &l.poll;
    let Some(interrupt) = p.interrupt else { return };
    let call = a.new_label();
    a.g_load(r::R11, r::R15, l.realm);
    a.g_cmp_byte_imm(r::R11, p.agents, 0);
    a.g_jcc(cc::NE, call);
    a.g_load(r::RAX, r::R11, interrupt);
    a.g_test(r::RAX);
    a.g_jcc(cc::NE, call);
    a.g_load(r::RAX, r::R11, p.allocs);
    a.g_cmp_mem(r::RAX, r::R11, p.threshold);
    a.g_jcc(cc::AE, call);
    a.g_cmp_mem(r::RBX, r::R15, p.exit_regs);
    a.g_jcc(cc::E, call);
    a.g_cmp_byte_imm(r::R15, p.demote, 0);
    a.g_jcc(cc::NE, call);
    if let Some(req) = p.site_req {
        a.g_load(r::RAX, r::R15, req);
        a.g_test(r::RAX);
        a.g_jcc(cc::NE, call);
    }
    a.g_load(r::RAX, r::R15, p.interval);
    a.g_store(RBP, countdown, r::RAX);
    a.jmp(quiet);
    a.bind(call);
}

impl X64Assembler {
    /// `[REX] opcode ModRM(mod=10, reg, base) [SIB] disp32` — a register/memory
    /// operand form with a 32-bit displacement off any base register.
    pub(crate) fn g_mem(&mut self, w: bool, opcode: &[u8], reg: u8, base: u8, disp: i32) {
        let start = self.code.len();
        self.g_mem_raw(w, opcode, reg, base, disp);
        if w && opcode == [0x89] {
            self.note_store(base, disp, reg);
        } else if w && opcode == [0x8b] {
            self.note_load(start, reg, base, disp);
        }
    }

    /// [`g_mem`](Self::g_mem)'s encoding (`mod=01` with a `disp8` when the
    /// displacement fits a byte).
    fn g_mem_raw(&mut self, w: bool, opcode: &[u8], reg: u8, base: u8, disp: i32) {
        // (Built in a fixed buffer appended whole, then cut to its length:
        // one store of constant size instead of a push per byte.)
        debug_assert!(opcode.len() <= 4);
        let mut b = [0u8; 16];
        b[0] = 0x40 | (u8::from(w) << 3) | (((reg >> 3) & 1) << 2) | ((base >> 3) & 1);
        let mut n = 1;
        for &o in opcode.iter().take(4) {
            b[n] = o;
            n += 1;
        }
        let short = i8::try_from(disp).ok();
        let mode = if short.is_some() { 0x40 } else { 0x80 };
        b[n] = mode | ((reg & 7) << 3) | (base & 7);
        n += 1;
        if base & 7 == 4 {
            b[n] = 0x24; // SIB: base only (rsp / r12)
            n += 1;
        }
        match short {
            Some(d) => {
                b[n] = d.to_le_bytes()[0];
                n += 1;
            }
            None => {
                b[n..n + 4].copy_from_slice(&disp.to_le_bytes());
                n += 4;
            }
        }
        let len = self.code.len();
        self.code.extend_from_slice(&b);
        self.code.truncate(len + n);
    }

    /// `op rm, reg` in register-direct form (`mod=11`), 64-bit.
    fn g_rr(&mut self, opcode: u8, rm: u8, reg: u8) {
        self.code
            .push(0x48 | (((reg >> 3) & 1) << 2) | ((rm >> 3) & 1));
        self.code.push(opcode);
        self.code.push(0xc0 | ((reg & 7) << 3) | (rm & 7));
    }

    /// `mov dst, [base+disp]`.
    pub(crate) fn g_load(&mut self, dst: u8, base: u8, disp: i32) {
        self.g_mem(true, &[0x8b], dst, base, disp);
    }

    /// `mov dst, [addr]` of a static's address (the prototype epoch's, say):
    /// one load through an absolute `disp32` when the address is below
    /// 2 GiB (a static of a binary loaded low, as non-PIE executables are),
    /// else a `movabs` of the address into `dst` and a load through it.
    /// `KATAAN_JIT_ABSLOAD=0`: always the latter.
    pub(crate) fn g_load_abs(&mut self, dst: u8, addr: u64) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let on =
            *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_ABSLOAD").is_none_or(|v| v != "0"));
        match u32::try_from(addr) {
            Ok(a32) if on && a32 < 0x8000_0000 => {
                // REX.W 8B /r, ModRM mod=00 rm=100, SIB base=101 index=100:
                // `[disp32]`.
                let rex = 0x48 | (((dst >> 3) & 1) << 2);
                self.code
                    .extend_from_slice(&[rex, 0x8b, ((dst & 7) << 3) | 0x04, 0x25]);
                self.code.extend_from_slice(&a32.to_le_bytes());
            }
            _ => {
                self.g_movabs(dst, addr);
                self.g_load(dst, dst, 0);
            }
        }
    }

    /// `mov [base+disp], src`.
    pub(crate) fn g_store(&mut self, base: u8, disp: i32, src: u8) {
        self.g_mem(true, &[0x89], src, base, disp);
    }

    /// `cmp reg, [base+disp]`.
    pub(crate) fn g_cmp_mem(&mut self, reg: u8, base: u8, disp: i32) {
        self.g_mem(true, &[0x3b], reg, base, disp);
    }

    /// `add reg, [base+disp]`.
    pub(crate) fn g_add_mem(&mut self, reg: u8, base: u8, disp: i32) {
        self.g_mem(true, &[0x03], reg, base, disp);
    }

    /// `or reg, [base+disp]` (64-bit).
    pub(crate) fn g_or_mem(&mut self, reg: u8, base: u8, disp: i32) {
        self.g_mem(true, &[0x0b], reg, base, disp);
    }

    /// `lea reg, [base+disp]`.
    pub(crate) fn g_lea(&mut self, reg: u8, base: u8, disp: i32) {
        self.g_mem(true, &[0x8d], reg, base, disp);
    }

    /// `inc qword [base+disp]`.
    pub(crate) fn g_inc_mem(&mut self, base: u8, disp: i32) {
        self.g_mem(true, &[0xff], 0, base, disp);
    }

    /// `dec qword [base+disp]`.
    pub(crate) fn g_dec_mem(&mut self, base: u8, disp: i32) {
        self.g_mem(true, &[0xff], 1, base, disp);
    }

    /// `add qword [base+disp], imm8` (sign-extended).
    pub(crate) fn g_add_mem_imm8(&mut self, base: u8, disp: i32, imm: i32) {
        self.g_mem(true, &[0x83], 0, base, disp);
        self.code.push(imm as i8 as u8);
    }

    /// The inlined activations enclosing the ops emitted next (see
    /// [`InlineCtx`]; `None` outside an inlined body).
    pub(crate) fn set_inline_ctx(&mut self, ctx: Option<InlineCtx>) {
        self.inline_ctx = ctx;
    }

    /// `cmp byte [base+disp], imm8`.
    pub(crate) fn g_cmp_byte_imm(&mut self, base: u8, disp: i32, imm: u8) {
        self.g_mem(false, &[0x80], 7, base, disp);
        self.code.push(imm);
    }

    /// `mov byte [base+disp], imm8`.
    pub(crate) fn g_store_byte_imm(&mut self, base: u8, disp: i32, imm: u8) {
        self.g_mem(false, &[0xc6], 0, base, disp);
        self.code.push(imm);
    }

    /// `mov qword [base+disp], imm32` (sign-extended).
    pub(crate) fn g_store_imm32(&mut self, base: u8, disp: i32, imm: i32) {
        self.g_mem(true, &[0xc7], 0, base, disp);
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    /// `call qword [base+disp]`, without the inline frame hook (see
    /// `inline_frame_hook`): the call sequence runs it before its checks.
    pub(crate) fn g_call_mem_unhooked(&mut self, base: u8, disp: i32) {
        self.spill_before_call();
        self.g_mem(false, &[0xff], 2, base, disp);
        if self.post_call_outlined(false) {
            return;
        }
        self.clear_recv_cache(true);
        self.survive_reload();
        self.reload_after_call();
    }

    /// `mov dst, src`.
    pub(crate) fn g_mov(&mut self, dst: u8, src: u8) {
        self.g_rr(0x89, dst, src);
    }

    /// `add dst, src`.
    pub(crate) fn g_add(&mut self, dst: u8, src: u8) {
        self.g_rr(0x01, dst, src);
    }

    /// `shl reg, 3` (a count of words to bytes).
    pub(crate) fn g_shl3(&mut self, reg: u8) {
        self.code.push(0x48 | ((reg >> 3) & 1));
        self.code.extend_from_slice(&[0xc1, 0xe0 | (reg & 7), 3]);
    }

    /// `shr reg, imm` (64-bit).
    pub(crate) fn g_shr_imm(&mut self, reg: u8, imm: u8) {
        self.code.push(0x48 | ((reg >> 3) & 1));
        self.code.extend_from_slice(&[0xc1, 0xe8 | (reg & 7), imm]);
    }

    /// The part of an inline `===` of two frame slots (`a`, `b`, at least
    /// one not a Number) decided by the words alone, storing the boolean
    /// (`t`/`f`'s bits) into slot `dst` and going to `done`: unless both are
    /// heap values (strings and BigInts compare by contents), `===` is the
    /// words' equality (`NanBox::strict_equals`; no NaN is involved, as not
    /// both are Numbers), and so is the same word between heap values.
    /// Two distinct heap values where either is an object, function or
    /// array (`p_identity_compared`) are unequal too (the realm at
    /// `[r15 + realm_off]`). Falls through, with nothing stored, for two
    /// distinct heap values neither of which is one: the helper's case.
    /// With `way` (`super::recv_cache`'s `(key, cell, layout)` frame slots),
    /// a first operand found an ordinary shaped object without the
    /// host-exotic flag (of the way's layout, if it proves one) fills the
    /// way on the way to `unequal`, as a full walk proved it.
    /// Clobbers `rax`, `rcx`, `rdx`, `rsi`, `r8`-`r11`.
    pub(crate) fn p_strict_eq_identity(
        &mut self,
        realm_off: i32,
        (a, b, dst): (i32, i32, i32),
        (t, f): (u64, u64),
        done: Label,
        way: Option<(i32, i32, Option<u64>)>,
    ) {
        // A heap handle's top 14 bits are all set (sign + the QNAN pattern),
        // so those of two words' AND are exactly when both are handles.
        const HANDLE_TOP: i32 = 0x3fff;
        let same = self.new_label();
        let helper = self.new_label();
        let handles = self.new_label();
        let unequal = self.new_label();
        self.load_argreg(1, a);
        self.load_argreg(2, b);
        self.g_cmp(r::RSI, r::RDX);
        self.g_jcc(cc::E, same);
        self.g_mov(r::RAX, r::RSI);
        self.g_and(r::RAX, r::RDX);
        self.g_shr_imm(r::RAX, 50);
        self.g_cmp_imm(r::RAX, HANDLE_TOP);
        self.g_jcc(cc::E, handles);
        self.bind(unequal);
        self.g_movabs(r::RAX, f);
        self.store_rax(dst);
        self.jmp(done);
        self.bind(same);
        self.g_movabs(r::RAX, t);
        self.store_rax(dst);
        self.jmp(done);
        // Two distinct handles: unequal when either is compared by
        // identity, else the helper's (two Strings, two BigInts, ...).
        let cold = self.cold_begin();
        self.bind(handles);
        let l = super::compute_jit_layout();
        self.p_arena(realm_off, &l.props);
        self.load_rax(a);
        if let Some((key, cell, layout)) = way {
            // (The walk keeps `rax`, the handle; its slot into `rcx`.)
            let other = self.new_label();
            self.p_slot_rooted(l, r::RCX, helper);
            self.p_object_not_exotic(l, other);
            if let Some(s) = layout {
                self.p_cmp_shape(r::RCX, l.off_shape, s, r::R11);
                self.g_jcc(cc::NE, unequal);
            }
            self.g_store(RBP, key, r::RAX);
            self.g_store(RBP, cell, r::RCX);
            self.jmp(unequal);
            self.bind(other);
            self.load_rax(a);
        }
        self.p_identity_compared(unequal, helper);
        self.load_rax(b);
        self.p_identity_compared(unequal, helper);
        self.jmp(helper);
        self.cold_end(cold);
        self.bind(helper);
    }

    /// `cmp a, b`.
    pub(crate) fn g_cmp(&mut self, a: u8, b: u8) {
        self.g_rr(0x39, a, b);
    }

    /// `and dst, src`.
    pub(crate) fn g_and(&mut self, dst: u8, src: u8) {
        self.g_rr(0x21, dst, src);
    }

    /// `test a, a`.
    pub(crate) fn g_test(&mut self, a: u8) {
        self.g_rr(0x85, a, a);
    }

    /// `cmp reg, imm32` (sign-extended).
    pub(crate) fn g_cmp_imm(&mut self, reg: u8, imm: i32) {
        self.code.push(0x48 | ((reg >> 3) & 1));
        self.code.push(0x81);
        self.code.push(0xc0 | (7 << 3) | (reg & 7));
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    /// `movabs reg, imm64`.
    pub(crate) fn g_movabs(&mut self, reg: u8, imm: u64) {
        self.mov_imm64(reg, imm);
    }

    /// `jcc label` (`cond` from [`cc`]).
    pub(crate) fn g_jcc(&mut self, cond: u8, label: Label) {
        self.code.extend_from_slice(&[0x0f, 0x80 | cond]);
        self.emit_rel32(label);
    }

    /// `call rax`.
    pub(crate) fn g_call_rax(&mut self) {
        self.code.extend_from_slice(&[0xff, 0xd0]);
    }

    /// `call label` (rel32).
    pub(crate) fn g_call_label(&mut self, label: Label) {
        self.code.push(0xe8);
        self.emit_rel32(label);
    }
}

/// An object a body's native-call entry makes from the call's arguments
/// ([`emit_native_entry`]), as `call_with_inner` binds it on entry: a rest
/// parameter's array (`rest`: `dst` is the rest parameter's register, `arg`
/// the count of fixed parameters before it;
/// `jit_helper_make_rest(ctx, argc, argv, fixed)`), or the `arguments` object
/// (`dst` is `Op::MakeArguments`'s, `arg` whether it is mapped;
/// `jit_helper_make_arguments(ctx, argc, argv, mapped)`, the callee read
/// from the native-call header just below `argv`).
#[derive(Clone, Copy)]
pub(crate) struct MadeArgs {
    /// The register the object goes in.
    pub dst: usize,
    /// The helper's last argument.
    pub arg: u64,
    /// A rest parameter's array (else the `arguments` object).
    pub rest: bool,
    /// An `arguments` object the body only reads `length` and indices of
    /// (`jit::ScalarArgs`): the entry stores the argument count (a Number)
    /// in its register instead of an object, when the arguments lie right
    /// below the window as the header lays them out (else it makes the
    /// object).
    pub scalar: bool,
    /// The helper's address.
    pub helper: u64,
}

/// Emits a generic body's **native-call entry**: `extern "sysv64" fn(ctx, window,
/// argc, argv, caps, this) -> u64`, the target of the call sequence, at
/// `native` — where the context is already in `r15` (the caller's own,
/// callee-saved), so `ctx` is not read — and at `rust`, out of line, for a
/// caller in Rust, which sets `r15` from `ctx` first. It is the
/// body's own frame prologue followed by exactly the register-window layout
/// `call_with_inner` builds — arguments `0..n_params` (missing ones
/// `undefined`), captures `n_params..`, `this` after them, `new.target` (the
/// header word just below `argv`) in register `new_target` when the body
/// reads it, every other register `undefined` — and then the body itself from
/// pc 0 (`body`), which it falls through to when that is bound next. A body
/// that polls at a back-edge has its poll `countdown` slot set to poll at the
/// first one; any other has none.
///
/// Two more entries skip what a call site that always passes exactly
/// `n_params` arguments does not need (the site picks one when its cache is
/// filled, see [`CallSite::entry_argc`]): `exact` the argument-count test,
/// and `exact_pinned` (a pinned body's only; `None` otherwise) also the
/// save and load of the heap arena (`pin`), for a caller that pins it too —
/// whose `r12`/`r13` already hold the arena at its call, and which loads
/// them afresh after every call, so needs nothing back (the epilogue's
/// restore of the never-saved slots hands it garbage it overwrites).
///
/// And `direct` (`direct_pinned`, the pinned variant), for such a site's
/// headerless call ([`emit_headerless`]): the window is where the call laid
/// the arguments, so nothing is copied. `None` for a body whose activation
/// needs its header (`NativeEntries::direct`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_native_entry(
    a: &mut X64Assembler,
    frame: u32,
    countdown: Option<i8>,
    entry_poll: Option<(u64, u64)>,
    fill: &[bool],
    n_params: usize,
    n_caps: usize,
    new_target: Option<usize>,
    (native, rust): (Label, Label),
    (exact, exact_pinned): (Label, Option<Label>),
    (direct, direct_pinned): (Option<Label>, Option<Label>),
    body: Label,
    inline_ok: Option<(InlineOk, &CallLayout)>,
    made: &[MadeArgs],
) -> Option<()> {
    let undefined = crate::nanbox::NanBox::undefined().to_bits();
    let slot = |i: usize| i32::try_from(i * 8).ok();
    let n_regs = fill.len();
    let pinned = a.new_label();
    let cold = a.cold_begin();
    a.bind(rust);
    a.frame_prologue(frame);
    a.mov_r15_rdi(); // pin ctx
    a.jmp(pinned);
    a.cold_end(cold);
    // `inline_ok`: on entry from a call sequence, the inlined calls'
    // guards' limits (the `InlineSlots::ok` slot) hold but for the depth:
    // the sequence checked the rest with its own (the window on the
    // register stack, one realm), and room for the guards' headers above
    // the window, which it laid out as part of the callee's
    // (`JitProto::native_frame_bytes`) and the entry gives back — the stack
    // top is then the window's end, the room under the limit. (The call
    // sequence leaves the register stack in `r10`.) So the entry checks the
    // depth for the inlined activations only. A Rust caller's entry leaves
    // it all to the first guard.
    let native_prologue = |a: &mut X64Assembler| -> Option<()> {
        match inline_ok {
            Some((io, l)) => {
                let keys = core::mem::take(&mut a.recv_cache_keys);
                a.recv_cache_keys = keys.iter().copied().filter(|&k| k != io.ok).collect();
                a.frame_prologue(frame);
                a.recv_cache_keys = keys;
                // sub qword [r10 + STACK_TOP], room
                a.g_mem(true, &[0x81], 5, r::R10, STACK_TOP);
                a.code
                    .extend_from_slice(&i32::try_from(io.room).ok()?.to_le_bytes());
                if entry_depth_proved() && io.levels <= ENTRY_DEPTH_LEVELS {
                    // The call sequence proved the depth for these levels
                    // too (`emit_enter`): ok = hosted ? 0 : RECV_CACHE_EMPTY.
                    a.g_cmp_byte_imm(r::R15, l.hosted, 1);
                    a.code.extend_from_slice(&[0x4d, 0x19, 0xdb]); // sbb r11, r11
                    a.g_store(RBP, io.ok, r::R11);
                    return Some(());
                }
                // As `emit_limit_checks_deep`'s depth check, `levels - 1`
                // activations above this one.
                // ok = depth < max ? 0 : RECV_CACHE_EMPTY, without a branch.
                const _: () = assert!(super::RECV_CACHE_EMPTY == -1);
                a.g_load(r::R11, r::R15, l.realm);
                a.g_load(r::RAX, r::R11, l.total_depth);
                if io.levels > 1 {
                    a.g_lea(r::RAX, r::RAX, i32::try_from(io.levels - 1).ok()?);
                }
                a.g_cmp_mem(r::RAX, r::R11, l.max_depth);
                a.code.push(0xf5); // cmc: CF = depth >= max
                a.code.extend_from_slice(&[0x4d, 0x19, 0xdb]); // sbb r11, r11
                // (And a hosted run, which the slot proves too: see
                // `emit_inline_guard`.) CF = hosted < 1.
                a.g_cmp_byte_imm(r::R15, l.hosted, 1);
                a.code.extend_from_slice(&[0x48, 0x19, 0xc0]); // sbb rax, rax
                a.code.extend_from_slice(&[0x49, 0x09, 0xc3]); // or r11, rax
                a.g_store(RBP, io.ok, r::R11);
            }
            None => a.frame_prologue(frame),
        }
        Some(())
    };
    let n_params = n_params.min(n_regs);
    let copy = a.new_label();
    let args_done = a.new_label();
    // (Each entry stores its [`ACT_OK`]: a direct one marks a headerless
    // activation, see [`HIDDEN_BYTE`].)
    let hidden = a.hidden_lazy.is_some();
    let act_ok = |a: &mut X64Assembler, direct: bool| {
        let v = if direct && hidden {
            i32::from(HIDDEN_UNCOUNTED) << 16
        } else {
            0
        };
        a.g_store_imm32(RBP, ACT_OK, v);
    };
    a.bind(native);
    native_prologue(a)?;
    a.bind(pinned);
    act_ok(a, false);
    a.mov_rbx_rsi(); // pin the window
    a.pin_enter(); // the caller's `r12`/`r13` (see `pin`)
    if n_params > 0 {
        // rdx = argc, rcx = argv. Fewer arguments than parameters: out of
        // line.
        let short = a.new_label();
        a.g_cmp_imm(r::RDX, i32::try_from(n_params).ok()?);
        a.g_jcc(cc::B, short);
        for i in 0..n_params {
            a.g_load(r::RAX, r::RCX, slot(i)?);
            a.g_store(r::RBX, slot(i)?, r::RAX);
        }
        a.jmp(args_done);
        let cold = a.cold_begin();
        a.bind(short);
        a.g_movabs(r::R11, undefined);
        for i in 0..n_params {
            let missing = a.new_label();
            let store = a.new_label();
            a.g_cmp_imm(r::RDX, i32::try_from(i).ok()?);
            a.g_jcc(cc::BE, missing); // argc <= i
            a.g_load(r::RAX, r::RCX, slot(i)?);
            a.jmp(store);
            a.bind(missing);
            a.g_mov(r::RAX, r::R11);
            a.bind(store);
            a.g_store(r::RBX, slot(i)?, r::RAX);
        }
        a.jmp(args_done);
        a.cold_end(cold);
    } else {
        a.jmp(args_done);
    }
    // The exact-count entries.
    a.bind(exact);
    native_prologue(a)?;
    act_ok(a, false);
    a.mov_rbx_rsi();
    a.pin_enter();
    if let Some(exact_pinned) = exact_pinned {
        a.jmp(copy);
        a.bind(exact_pinned);
        native_prologue(a)?;
        act_ok(a, false);
        a.mov_rbx_rsi();
    }
    a.bind(copy);
    for i in 0..n_params {
        a.g_load(r::RAX, r::RCX, slot(i)?);
        a.g_store(r::RBX, slot(i)?, r::RAX);
    }
    // The direct entries (a headerless call's, see `emit_headerless`): the
    // arguments are in their registers already (the window, `rsi`, is
    // where they were laid out). Last, falling through: the pinned one
    // when there is one (a pinned body's callers mostly pin too).
    if let Some(direct) = direct {
        a.jmp(args_done);
        a.bind(direct);
        native_prologue(a)?;
        act_ok(a, true);
        a.mov_rbx_rsi();
        a.pin_enter();
        if let Some(direct_pinned) = direct_pinned {
            a.jmp(args_done);
            a.bind(direct_pinned);
            native_prologue(a)?;
            act_ok(a, true);
            a.mov_rbx_rsi();
        }
    }
    a.bind(args_done);
    let caps_end = (n_params + n_caps).min(n_regs);
    for (j, i) in (n_params..caps_end).enumerate() {
        a.g_load(r::RAX, r::R8, slot(j)?);
        a.g_store(r::RBX, slot(i)?, r::RAX);
    }
    let this_slot = n_params + n_caps;
    // (Not into a `this` register no op reads: `fill` says so.)
    if this_slot < n_regs && fill[this_slot] {
        a.g_store(r::RBX, slot(this_slot)?, r::R9);
    }
    // The objects made from every argument passed (`argc` in `rdx`, `argv`
    // in `rcx`): a rest parameter's array, stored at once over its
    // parameter register (which the fill below does not touch), then the
    // `arguments` object (with the header's callee), kept in `r9` until the
    // fill is done. Nothing collects while the window is incomplete (an
    // allocation never does); a call may grow the heap arena, which is
    // reloaded.
    let mut args_obj = None;
    for m in made {
        if m.dst >= n_regs || (m.rest != (m.dst < this_slot)) {
            return None;
        }
        let have = a.new_label();
        if m.scalar && !m.rest {
            let eager = a.new_label();
            a.raw(&[0x48, 0x8d, 0x04, 0xd1]); // lea rax, [rcx + rdx*8]
            a.g_cmp(r::RAX, r::RBX);
            a.g_jcc(cc::NE, eager);
            a.raw(&[0xf2, 0x48, 0x0f, 0x2a, 0xc2]); // cvtsi2sd xmm0, rdx
            a.raw(&[0x66, 0x49, 0x0f, 0x7e, 0xc1]); // movq r9, xmm0
            args_obj = Some(m.dst);
            a.jmp(have);
            a.bind(eager);
        }
        a.raw(&[0x51, 0x52]); // push rcx; push rdx (rsp stays 16-aligned)
        a.g_mov(r::RSI, r::RDX);
        a.g_mov(r::RDX, r::RCX);
        a.g_movabs(r::RCX, m.arg);
        a.g_mov(r::RDI, r::R15);
        a.g_movabs(r::RAX, m.helper);
        a.g_call_rax();
        if m.rest {
            a.g_store(r::RBX, slot(m.dst)?, r::RAX);
        } else {
            a.g_mov(r::R9, r::RAX);
            args_obj = Some(m.dst);
        }
        a.raw(&[0x5a, 0x59]); // pop rdx; pop rcx
        a.pin_reload();
        a.bind(have);
    }
    // `new.target` (before the fill below reuses `rcx`; the fill skips it):
    // a construct's header word, else `undefined` (see `HDR_CONSTRUCT`).
    let nt = new_target.filter(|&nt| nt > this_slot && nt < n_regs);
    if nt.is_some() {
        let plain = a.new_label();
        a.g_movabs(r::R10, crate::nanbox::NanBox::undefined().to_bits());
        // test byte [rcx - 9], 0x80 (the count word's top byte)
        a.g_mem(false, &[0xf6], 0, r::RCX, -9);
        a.raw(&[0x80]);
        a.g_jcc(cc::E, plain);
        a.g_load(r::R10, r::RCX, -8);
        a.bind(plain);
    }
    // Every other register starts `undefined` — but one the body writes
    // before any read of it needs no store (`prologue::entry_fill`).
    let rest = this_slot + 1;
    let needed: alloc::vec::Vec<usize> = (rest..n_regs)
        .filter(|&i| fill[i] && Some(i) != nt)
        .collect();
    if !needed.is_empty() {
        let count = n_regs - rest;
        a.g_movabs(r::RAX, undefined);
        // Straight-line stores, or a four-store loop for a large window: a
        // `rep stosq` costs a few dozen cycles to start, more than the whole
        // fill of a typical window.
        if needed.len() <= 64 {
            for &i in &needed {
                a.g_store(r::RBX, slot(i)?, r::RAX);
            }
        } else {
            let quads = count / 4;
            let lp = a.new_label();
            a.g_lea(r::RDI, r::RBX, slot(rest)?);
            a.g_lea(r::RCX, r::RBX, slot(rest + quads * 4)?);
            a.bind(lp);
            for k in 0..4 {
                a.g_store(r::RDI, slot(k)?, r::RAX);
            }
            a.g_lea(r::RDI, r::RDI, 32);
            a.g_cmp(r::RDI, r::RCX);
            a.g_jcc(cc::B, lp);
            for i in rest + quads * 4..n_regs {
                a.g_store(r::RBX, slot(i)?, r::RAX);
            }
        }
    }
    if let Some(nt) = nt {
        a.g_store(r::RBX, slot(nt)?, r::R10);
    }
    if let Some(dst) = args_obj {
        a.g_store(r::RBX, slot(dst)?, r::R9);
    }
    if let Some(countdown) = countdown {
        a.mov_frame8_imm32(countdown, 1); // poll at the first back-edge
    }
    if let Some((word, helper)) = entry_poll {
        // Count the call down; at zero, ask the helper (which may have the
        // function recompiled for its later calls, and sets the next
        // countdown). The window is laid out: the helper runs no JavaScript
        // and allocates nothing on the heap.
        let poll = a.new_label();
        a.g_movabs(r::R11, word);
        a.g_dec_mem(r::R11, 0);
        a.g_jcc(cc::E, poll);
        let back = a.new_label();
        a.bind(back);
        a.jmp(body);
        let cold = a.cold_begin();
        a.bind(poll);
        a.g_mov(r::RDI, r::R15);
        a.g_mov(r::RSI, r::R11);
        a.g_movabs(r::RAX, helper);
        a.call_rax();
        a.jmp(back);
        a.cold_end(cold);
        return Some(());
    }
    a.jmp(body);
    Some(())
}

/// The most inlined activations a body's native entry takes the depth limit
/// as proved for (`InlineSlots::levels` is at most this).
const ENTRY_DEPTH_LEVELS: usize = 3;

/// Whether a call sequence checks the depth limit for the callee's inlined
/// activations too ([`ENTRY_DEPTH_LEVELS`] above the callee), so that the
/// callee's native entry sets its inlined guards' `ok` slot from the hosted
/// flag alone; `KATAAN_JIT_ENTRYDEPTH=0` has the entry check the depth itself
/// (read once per process).
fn entry_depth_proved() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_ENTRYDEPTH").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether a body with `try` regions opens and closes its handler-stack
/// segment in line when natively entered (`emit_handler_entry_inline`;
/// `KATAAN_JIT_HFRAME=0` calls the helper instead, read once per process).
#[must_use]
pub fn inline_hframe_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_HFRAME").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether a `new C()` site with no arguments whose constructor was last a
/// default `Map` / `Set` constructor makes the collection through the lean
/// helper (`jit_helper_new_coll`) before its call sequence
/// (`KATAAN_JIT_NEWCOLL=0` turns it off, read once per process).
#[must_use]
pub(crate) fn new_coll_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_NEWCOLL").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether a method call site that last resumed a VM generator's `next`
/// tries the lean resumption helper before its call sequence
/// (`KATAAN_JIT_GENCALL=0` turns it off, read once per process).
#[must_use]
pub(crate) fn gen_call_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_GENCALL").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether a compiled `yield` / `await` records its suspension in line
/// rather than through `jit_helper_suspend` (`KATAAN_JIT_GENSUSP=0` turns it
/// off, read once per process).
#[must_use]
pub(crate) fn inline_suspend_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_GENSUSP").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// [`emit_handler_entry`]'s segment, opened and closed in line: the entry's
/// frame keeps the caller's segment base while the body (`inner`, entered
/// with every argument register as it came) runs in a segment of its own
/// from the handler stack's top; then whatever the body left in its
/// segment is dropped and the caller's base restored, as
/// `jit_tier::jit_helper_handler_frame` does. With `from_rdi` the context
/// comes in `rdi` (a Rust caller's entry, or the call sequence's stub that
/// passes it there), else it is already in `r15` (a headerless call's
/// direct entry, whose `rdi` is not the context). Clobbers `rax` and `rcx`
/// (no argument register).
pub(crate) fn emit_handler_entry_inline(
    a: &mut X64Assembler,
    l: &CallLayout,
    inner: Label,
    from_rdi: bool,
) {
    a.code.push(0x55); // push rbp
    a.code.extend_from_slice(&[0x48, 0x89, 0xe5]); // mov rbp, rsp
    a.code.extend_from_slice(&[0x41, 0x57]); // push r15
    a.code.push(0x53); // push rbx
    a.sub_rsp_imm8(16);
    if from_rdi {
        a.mov_r15_rdi();
    }
    a.g_load(r::RAX, r::R15, l.handlers_base);
    a.g_store(RBP, -24, r::RAX);
    a.g_load(r::RAX, r::R15, l.handlers_len);
    a.g_store(r::R15, l.handlers_base, r::RAX);
    a.g_call_label(inner);
    // len = min(len, base); base = the caller's.
    a.g_load(r::RCX, r::R15, l.handlers_base);
    a.g_cmp_mem(r::RCX, r::R15, l.handlers_len);
    let keep = a.new_label();
    a.g_jcc(cc::AE, keep);
    a.g_store(r::R15, l.handlers_len, r::RCX);
    a.bind(keep);
    a.g_load(r::RCX, RBP, -24);
    a.g_store(r::R15, l.handlers_base, r::RCX);
    a.code.extend_from_slice(&[0x48, 0x8d, 0x65, 0xf0]); // lea rsp, [rbp-16]
    a.code.push(0x5b); // pop rbx
    a.code.extend_from_slice(&[0x41, 0x5f]); // pop r15
    a.code.push(0x5d); // pop rbp
    a.code.push(0xc3); // ret
}

/// Emits the native-call entry of a body with `try` regions: the same
/// signature as `emit_native_entry`'s, calling that entry (`inner`) inside a
/// segment of the context's handler stack of its own. `helper` is the
/// `GenericHelpers::handler_frame` helper: `helper(ctx, 0, _)` opens the
/// segment and returns the caller's, `helper(ctx, 1, saved)` drops whatever
/// the body left in its segment (a throw that escaped it leaves its handlers
/// behind) and restores the caller's. The interpreter-entered activation gets
/// this from its Rust caller (`jit_tier::run_compiled_at`); a body entered
/// natively makes it itself.
pub(crate) fn emit_handler_entry(a: &mut X64Assembler, helper: u64, inner: Label, l: &CallLayout) {
    if inline_hframe_enabled() {
        emit_handler_entry_inline(a, l, inner, true);
        return;
    }
    // Slots below the prologue's saved `r15`/`rbx`: the six arguments, the
    // caller's segment and the result.
    const ARGS: [u8; 6] = [r::RDI, r::RSI, r::RDX, r::RCX, r::R8, r::R9];
    let slot = |i: i32| -24 - 8 * i;
    // (Its own frame, which no activation runs in: no `HIDDEN_BYTE`.)
    let hidden = a.hidden_lazy.take();
    a.frame_prologue(64);
    for (i, &reg) in ARGS.iter().enumerate() {
        a.g_store(RBP, slot(i as i32), reg);
    }
    // rdi = ctx already.
    a.g_movabs(r::RSI, 0);
    a.g_movabs(r::RAX, helper);
    a.g_call_rax();
    a.g_store(RBP, slot(6), r::RAX);
    for (i, &reg) in ARGS.iter().enumerate() {
        a.g_load(reg, RBP, slot(i as i32));
    }
    a.g_call_label(inner);
    a.g_store(RBP, slot(7), r::RAX);
    a.g_load(r::RDI, RBP, slot(0));
    a.g_movabs(r::RSI, 1);
    a.g_load(r::RDX, RBP, slot(6));
    a.g_movabs(r::RAX, helper);
    a.g_call_rax();
    a.g_load(r::RAX, RBP, slot(7));
    a.frame_epilogue();
    a.hidden_lazy = hidden;
}

/// `rbp`'s register number.
const RBP: u8 = 5;

/// What a body with inlined calls' native entry needs to start with their
/// guards' limits checked (see `emit_native_entry`).
#[derive(Clone, Copy)]
pub(crate) struct InlineOk {
    /// The `InlineSlots::ok` slot.
    pub ok: i32,
    /// The bytes the guards ask for above the window.
    pub room: usize,
    /// `InlineSlots::levels`.
    pub levels: usize,
}

/// One call site's emission inputs (see `emit_call`).
pub(crate) struct CallEmit<'a> {
    /// The register the result goes to.
    pub dst: u16,
    /// Where the callee comes from.
    pub callee: CalleeSrc,
    /// The `this` register, or `None` for `undefined` (`Op::CallValue`);
    /// ignored for [`CalleeSrc::Construct`] (`this` is the new object).
    pub this: Option<u16>,
    /// The argument registers.
    pub args: &'a [u16],
    /// Further arguments after `args`, read from memory (a spread call's
    /// array elements, `Op::CallSpreadPlain`); only without enclosing
    /// pending inlined activations.
    pub spread: Option<SpreadArgs>,
    /// The site's cache.
    pub site: *const CallSite,
    /// The VM state layout.
    pub layout: &'a CallLayout,
    /// Where a throw goes.
    pub throw_exit: Label,
    /// Where anything the sequence does not handle goes (the site's helper).
    pub slow: Label,
    /// Where execution continues after the call.
    pub done: Label,
}

/// Where a call sequence finds the arguments that follow its argument
/// registers when their count is known only at run time (a spread call over
/// a plain array's elements): `[rbp + ptr]` is the address of the first,
/// and register `len` holds how many there are as a raw integer, both set
/// just before the sequence (nothing it runs before copying them can move
/// the heap). The site then always enters its targets at their general
/// entry (see [`CallSite::entry_argc`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpreadArgs {
    /// The `rbp`-relative slot holding the elements' address.
    pub ptr: i32,
    /// The register holding their count.
    pub len: u16,
}

/// The native-frame slot (`rbp`-relative) of what the running activation's
/// entry decided, one byte each:
///
/// * byte 0: whether it may make native calls at all — `0` when its register
///   window is on the register stack (so the GC roots it) and it runs inside
///   a call (`call_depth != 0`), else `1`. Both facts are fixed for an
///   activation's whole life (only Rust code moves the register stack's top
///   or the call depth, and it restores both before it returns into compiled
///   code), so the entry decides them once;
/// * byte 1: what falling off the end of the body returns, as the
///   difference from `undefined` — `0` (`undefined` itself) for a body a
///   native call entered, whose caller would only map the fall-off sentinel
///   to it, and the sentinel's difference ([`FALLOFF_DELTA`]) for one the
///   interpreter entered, which tells the two apart.
///
/// A native-call entry stores `0` (its caller's call sequence laid the window
/// out, from an activation that passed the test); the interpreter's entry
/// tests (see [`emit_act_ok`]).
pub(crate) const ACT_OK: i32 = -32;

/// The byte of [`ACT_OK`]'s slot (its third) that says whether the running
/// activation is a **headerless** one ([`emit_headerless`]) and whether it
/// counts in the realm's hidden-activation count yet (the high half of
/// `vm_mark`): `0` for any other activation, [`HIDDEN_UNCOUNTED`] as its
/// direct entry stores it, [`HIDDEN_COUNTED`] once counted.
///
/// The count only matters to a record of a visible activation made while
/// the headerless one runs — a native-call header, or the realm's record of
/// an activation Rust code enters — which compares it with its
/// predecessor's to tell whether something unrecorded lies between them
/// (a legacy `f.caller` then answers `null`). Such a record is only ever
/// made by Rust code running inside the activation (or above it) or by a
/// call sequence of its body pushing a header; a headerless activation
/// above it counts itself in turn. So the body counts itself lazily, right
/// before its first `call` of Rust code ([`X64Assembler::hidden_hook`],
/// emitted by every `call_rax`) or header push, and its epilogue takes the
/// count back if it made it ([`X64Assembler::hidden_unhook`]): a call of a
/// callee that runs no Rust code — a recursive `fib` — costs no
/// read-modify-write of the count at all.
pub(crate) const HIDDEN_BYTE: i32 = ACT_OK + 2;
/// [`HIDDEN_BYTE`] in a headerless activation not counted yet.
pub(crate) const HIDDEN_UNCOUNTED: u8 = 1;
/// [`HIDDEN_BYTE`] in a headerless activation that counts.
pub(crate) const HIDDEN_COUNTED: u8 = 2;

/// Whether headerless activations are counted lazily ([`HIDDEN_BYTE`];
/// `KATAAN_JIT_LAZYHID=0` counts each at its call instead, read once per
/// process).
pub(crate) fn lazy_hidden_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_LAZYHID").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// `jit_falloff_bits - undefined`, which byte 1 of [`ACT_OK`] holds for an
/// interpreter-entered activation.
const FALLOFF_DELTA: i32 = {
    let d = crate::nanbox::NanBox::jit_falloff_bits()
        .wrapping_sub(crate::nanbox::NanBox::undefined().to_bits());
    assert!(d > 0 && d < 256);
    d as i32
};

/// The interpreter's entry into a body: sets [`ACT_OK`] for the activation.
/// Clobbers `rax` and `r10` only.
///
/// A register file off the register stack counts as rooted when it is the
/// one its Rust caller announced (`CallLayout::rooted`).
pub(crate) fn emit_act_ok(a: &mut X64Assembler, l: &CallLayout) {
    let bad = a.new_label();
    let off_stack = a.new_label();
    let depth = a.new_label();
    a.g_store_imm32(RBP, ACT_OK, (FALLOFF_DELTA << 8) | 1);
    a.g_load(r::R10, r::R15, l.stack);
    a.g_cmp_mem(r::RBX, r::R10, STACK_TOP);
    a.g_jcc(cc::AE, off_stack);
    a.g_cmp_mem(r::RBX, r::R10, STACK_BASE);
    a.g_jcc(cc::B, off_stack);
    a.bind(depth);
    a.g_load(r::RAX, r::R15, l.call_depth);
    a.g_test(r::RAX);
    a.g_jcc(cc::E, bad);
    a.g_store_imm32(RBP, ACT_OK, FALLOFF_DELTA << 8);
    a.jmp(bad);
    a.bind(off_stack);
    a.g_cmp_mem(r::RBX, r::R15, l.rooted);
    a.g_jcc(cc::E, depth);
    a.bind(bad);
}

/// [`emit_act_ok`]'s outcome for an entry known to qualify (a native
/// generator resumption's, `super::gen_native`): the activation may make
/// native calls.
pub(crate) fn emit_act_ok_known(a: &mut X64Assembler) {
    a.g_store_imm32(RBP, ACT_OK, FALLOFF_DELTA << 8);
}

/// Falling off the end of a body: `rax` = what its entry says that returns
/// (see [`ACT_OK`]). Clobbers `r11`.
pub(crate) fn emit_falloff_value(a: &mut X64Assembler) {
    // movzx eax, byte [rbp + ACT_OK + 1]
    a.g_mem(false, &[0x0f, 0xb6], r::RAX, RBP, ACT_OK + 1);
    a.g_movabs(r::R11, crate::nanbox::NanBox::undefined().to_bits());
    a.g_rr(0x01, r::RAX, r::R11); // add rax, r11
}

/// The limits a native call (or an inlined one's guard) checks before it
/// lays out an activation, jumping to `fail` when one does not hold: the
/// activation may make native calls ([`ACT_OK`]), no realm being built, and
/// the realm's call depth under the limit. (A call site holds a callee of its
/// own body's realm only, which runs in no other.) (The context's own `call_depth` is never
/// above the realm's `vm_total_depth`, which every activation counts, so its
/// limit is implied.) And native-stack room: `rsp` at or above the
/// thread's limit address ([`JitStack::sp_limit`]), the bound a count cannot
/// give (the native stack a thread has, and an activation's frame, vary).
/// Leaves `r10` = the register stack, `r9` = the realm;
/// clobbers `rax`. The activation is `extra` levels above the next one
/// (`extra` activations not yet counted in the depth come first).
fn emit_limit_checks_deep(a: &mut X64Assembler, l: &CallLayout, extra: i32, fail: Label) {
    a.g_cmp_byte_imm(RBP, ACT_OK, 0);
    a.g_jcc(cc::NE, fail);
    a.g_load(r::R9, r::R15, l.realm);
    a.g_cmp_byte_imm(r::R9, l.calls_off, 0);
    a.g_jcc(cc::NE, fail);
    a.g_load(r::RAX, r::R9, l.total_depth);
    if extra > 0 {
        a.g_lea(r::RAX, r::RAX, extra);
    }
    a.g_cmp_mem(r::RAX, r::R9, l.max_depth);
    a.g_jcc(cc::AE, fail);
    a.g_load(r::R10, r::R15, l.stack);
    a.g_cmp_mem(r::RSP, r::R10, STACK_SP_LIMIT);
    a.g_jcc(cc::B, fail);
}

/// The byte of [`ACT_OK`]'s slot (its fourth) that says the running
/// activation's call sequences proved the limits they share
/// ([`emit_limit_checks_shared`]): `0` from every entry (each stores the
/// whole slot), `1` once proved.
pub(crate) const LIMITS_BYTE: i32 = ACT_OK + 3;

/// Whether a call sequence in a plainly lazy window skips its test of the
/// pending marker where it has just set it ([`PlainLazy`];
/// `KATAAN_JIT_MARKSKIP=0` tests it anyway, read once per process).
fn plain_mark_skip_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_MARKSKIP").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// The most inlined activations a call sequence may count in the depth with
/// its callee's ([`InlineCtx`] has at most three levels, pending or
/// materialized).
const MAX_INLINE_LEVELS: i32 = 3;

/// Whether a body's call sequences share their limit proofs
/// ([`emit_limit_checks_shared`]; `KATAAN_JIT_LIMSHARE=0` checks them all
/// at every call, read once per process).
pub(crate) fn shared_limits_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_LIMSHARE").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// [`emit_limit_checks_deep`] for a call sequence, whose activation is
/// `proved` levels below the deepest one it lays out (its callee's
/// inlined activations), sharing what it proves with the activation's
/// other call sequences: three of the checks hold for the activation's
/// whole life once one call passed them — [`ACT_OK`] is decided at entry;
/// `rsp` is the same at every call site of the body (and the thread's
/// stack limit fixed while it runs); and the realm's depth, which every
/// call restores before it returns, is at most the activation's own plus
/// the [`MAX_INLINE_LEVELS`] of its inlined activations materialized or
/// pending at any site, so one check for that many levels covers every
/// site. The first sequence to pass makes the full checks (the depth for
/// the most levels: a site needing fewer may go to `fail` a few levels
/// early, where the interpreter's call makes the exact check) and notes the
/// proof in [`LIMITS_BYTE`]; later ones test that byte and check only the
/// realm guard, which a callee may have changed (`calls_off`). Leaves `r10`
/// = the register stack, `r9` = the realm;
/// clobbers `rax`.
fn emit_limit_checks_shared(a: &mut X64Assembler, l: &CallLayout, proved: i32, fail: Label) {
    if !shared_limits_enabled() {
        emit_limit_checks_deep(a, l, proved, fail);
        return;
    }
    let full = a.new_label();
    let done = a.new_label();
    a.g_cmp_byte_imm(RBP, LIMITS_BYTE, 1);
    a.g_jcc(cc::NE, full);
    a.g_load(r::R9, r::R15, l.realm);
    a.g_cmp_byte_imm(r::R9, l.calls_off, 0);
    a.g_jcc(cc::NE, fail);
    a.g_load(r::R10, r::R15, l.stack);
    let cold = a.cold_begin_after();
    a.bind(full);
    emit_limit_checks_deep(a, l, MAX_INLINE_LEVELS + proved, fail);
    a.g_store_byte_imm(RBP, LIMITS_BYTE, 1);
    a.jmp(done);
    a.cold_end(cold);
    a.bind(done);
}

/// [`emit_limit_checks_deep`] for an activation directly above the running
/// one.
pub(crate) fn emit_limit_checks(a: &mut X64Assembler, l: &CallLayout, fail: Label) {
    emit_limit_checks_deep(a, l, 0, fail);
}

/// A proper tail call's depth test (`GenericOp::CallValue::tail`): to
/// `deep` once the realm's call depth is half its limit or more, where the
/// call stops being an ordinary nested one. Clobbers `rax` and `r9`.
pub(crate) fn emit_tail_depth_check(a: &mut X64Assembler, l: &CallLayout, deep: Label) {
    a.g_load(r::R9, r::R15, l.realm);
    a.g_load(r::RAX, r::R9, l.total_depth);
    a.g_rr(0x01, r::RAX, r::RAX); // add rax, rax
    a.g_cmp_mem(r::RAX, r::R9, l.max_depth);
    a.g_jcc(cc::AE, deep);
}

/// To `slow` unless the walked receiver (its heap slot in `rcx`) has no
/// accessors: no `extra` part, or an empty accessor list (as the method
/// lookup requires). Clobbers `r9`.
pub(crate) fn emit_no_accessors(a: &mut X64Assembler, slow: Label) {
    let jl = super::compute_jit_layout();
    let no_acc = a.new_label();
    a.g_load(r::R9, r::RCX, jl.props.off_extra);
    a.g_test(r::R9);
    a.g_jcc(cc::E, no_acc);
    a.g_load(r::R9, r::R9, jl.props.extra_rare);
    a.g_test(r::R9);
    a.g_jcc(cc::E, no_acc);
    a.g_load(r::R9, r::R9, jl.props.rare_acc_len);
    a.g_test(r::R9);
    a.g_jcc(cc::NE, slow);
    a.bind(no_acc);
}

/// Records in the [`LookupMemo`] at `[base + off]` what the method lookup
/// that just hit proved (its `props::MethodSite` entry in `rdi`, which hit
/// through its recorded holder address at the current epoch). Clobbers
/// `rdx`.
fn emit_lookup_fill(a: &mut X64Assembler, base: u8, off: i32) {
    use super::props::entry_off;
    use core::mem::offset_of;
    let f = |x: usize| off + site_off(x);
    a.g_load(r::RDX, r::RDI, entry_off::SHAPE);
    a.g_store(base, f(offset_of!(LookupMemo, shape)), r::RDX);
    a.g_load(r::RDX, r::RDI, entry_off::PROTO);
    a.g_store(base, f(offset_of!(LookupMemo, proto)), r::RDX);
    a.g_load(r::RDX, r::RDI, entry_off::VALUE);
    a.g_store(base, f(offset_of!(LookupMemo, value)), r::RDX);
}

/// `Op::GetMethod`'s read of the method at `[recv_base + recv_disp]`
/// through `method`'s chain cache, as `X64Assembler::p_method_lookup` makes
/// it (the method value in `rax` on a hit, else to `miss`), first through
/// the call site `site`'s [`GetMethodMemo`]: a receiver of the memo's
/// layout at the memo's epoch, without accessors, has the method at the
/// memo's address. A lookup that hits at a prototype level refills the
/// memo. With `proof` (`super::gelim`'s `(bits, value)` slots), the same
/// receiver as the last in-line hit's since the last call takes the value
/// that hit found. Clobbers what the lookup does.
pub(crate) fn emit_get_method(
    a: &mut X64Assembler,
    realm_off: i32,
    recv: (u8, i32),
    method: *const super::props::MethodSite,
    site: *const CallSite,
    miss: Label,
    (way, proof, watched): (
        Option<super::recv_cache::GetMethodWay>,
        Option<(i32, i32)>,
        bool,
    ),
) {
    use core::mem::offset_of;
    let jl = super::compute_jit_layout();
    let m = |f: usize| site_off(offset_of!(CallSite, getm) + f);
    let lk = |f: usize| m(offset_of!(GetMethodMemo, lookup) + f);
    let wm = |f: usize| m(offset_of!(GetMethodMemo, watched) + f);
    let lookup = a.new_label();
    let have = a.new_label();
    // The read's proof (`super::gelim`, `(bits, value)` slots): the same
    // receiver value as the last in-line hit with no call since has the
    // same method, as the body stores no property of the key in line.
    let proven = a.new_label();
    if let Some((bits, value)) = proof {
        let full = a.new_label();
        a.g_load(r::RAX, recv.0, recv.1);
        a.g_cmp_mem(r::RAX, RBP, bits);
        a.g_jcc(cc::NE, full);
        a.g_load(r::RAX, RBP, value);
        a.jmp(proven);
        a.bind(full);
    }
    // A receiver that keeps being the same watched object (`watched`: a sunk
    // object's method read, whose receiver is its site's stand-in): the memo
    // of its last hit, with no walk (see `WatchedMemo`).
    if watched {
        let walk = a.new_label();
        a.g_load(r::RAX, recv.0, recv.1);
        a.g_movabs(r::R11, site as u64);
        a.g_cmp_mem(r::RAX, r::R11, wm(offset_of!(WatchedMemo, recv)));
        a.g_jcc(cc::NE, walk);
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, wm(offset_of!(WatchedMemo, stamp)));
        a.g_jcc(cc::NE, walk);
        a.g_load(r::R9, r::R11, wm(offset_of!(WatchedMemo, value)));
        a.g_load(r::RAX, r::R9, 0);
        a.jmp(have);
        a.bind(walk);
    }
    // The receiver through its receiver-cache way (see `GetMethodWay`): a
    // hit takes the walked slot from it; a walk fills it.
    let walked = a.new_label();
    if let Some(w) = way
        && w.check
    {
        let walk = a.new_label();
        a.g_load(r::RAX, recv.0, recv.1);
        a.g_cmp_mem(r::RAX, RBP, w.key);
        a.g_jcc(cc::NE, walk);
        a.g_load(r::RCX, RBP, w.cell);
        a.jmp(walked);
        a.bind(walk);
    }
    a.p_walk_plain(jl, realm_off, recv, miss);
    if let Some(w) = way
        && w.fill
    {
        if let Some(s) = w.layout {
            a.p_cmp_shape(r::RCX, jl.off_shape, s, r::R11);
            a.g_jcc(cc::NE, walked);
        }
        a.g_store(RBP, w.key, r::RAX);
        a.g_store(RBP, w.cell, r::RCX);
    }
    a.bind(walked);
    a.g_movabs(r::R11, site as u64);
    a.g_load(r::RAX, r::RCX, jl.off_shape);
    a.g_cmp_mem(r::RAX, r::R11, lk(offset_of!(LookupMemo, shape)));
    a.g_jcc(cc::NE, lookup);
    a.g_load(r::RAX, r::RCX, jl.props.off_proto);
    a.g_cmp_mem(r::RAX, r::R11, lk(offset_of!(LookupMemo, proto)));
    a.g_jcc(cc::NE, lookup);
    load_proto_epoch(a, r::R9);
    a.g_cmp_mem(r::R9, r::R11, m(offset_of!(GetMethodMemo, stamp)));
    a.g_jcc(cc::NE, lookup);
    emit_no_accessors(a, lookup);
    let own = own_memo_enabled();
    a.g_load(r::R9, r::R11, lk(offset_of!(LookupMemo, value)));
    a.g_load(r::RAX, r::R9, 0);
    // (A watched receiver's hit — its slot in `rcx`, the site in `r11`, the
    // value's address in `r9` and the value in `rax`, kept — recorded for
    // it: `WatchedMemo`.)
    let fill_watched = |a: &mut X64Assembler| {
        if watched {
            a.p_test_byte_imm(r::RCX, jl.props.off_jit_flags, super::props::FLAG_WATCHED);
            a.g_jcc(cc::E, have);
            a.g_store(r::R11, wm(offset_of!(WatchedMemo, value)), r::R9);
            a.g_load(r::R9, recv.0, recv.1);
            a.g_store(r::R11, wm(offset_of!(WatchedMemo, recv)), r::R9);
            load_proto_epoch(a, r::R9);
            a.g_store(r::R11, wm(offset_of!(WatchedMemo, stamp)), r::R9);
        }
    };
    fill_watched(a);
    a.jmp(have);
    // (Out of line: the lookup, from the walked receiver in `rcx`, leaves
    // its entry in `r11` and `rsi` nonzero when the memo may record it.)
    let cold = a.cold_begin();
    a.bind(lookup);
    let o = |f: usize| m(offset_of!(GetMethodMemo, own) + f);
    let full = a.new_label();
    if own {
        // The last own-property hit's, for this very receiver.
        a.g_movabs(r::R11, site as u64);
        a.g_load(r::RAX, recv.0, recv.1);
        a.g_cmp_mem(r::RAX, r::R11, o(offset_of!(OwnMemo, recv)));
        a.g_jcc(cc::NE, full);
        a.g_load(r::RAX, r::RCX, jl.off_shape);
        a.g_cmp_mem(r::RAX, r::R11, o(offset_of!(OwnMemo, shape)));
        a.g_jcc(cc::NE, full);
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, o(offset_of!(OwnMemo, stamp)));
        a.g_jcc(cc::NE, full);
        emit_no_accessors(a, full);
        a.g_load(r::R9, r::R11, o(offset_of!(OwnMemo, value)));
        a.g_load(r::RAX, r::R9, 0);
        fill_watched(a);
        a.jmp(have);
    }
    a.bind(full);
    a.p_method_lookup_walked(jl, realm_off, method, miss, None);
    let own_hit = a.new_label();
    a.g_test(r::RSI);
    a.g_jcc(cc::E, if own { own_hit } else { have });
    a.g_mov(r::RDI, r::R11);
    a.g_movabs(r::R11, site as u64);
    emit_lookup_fill(a, r::R11, lk(0));
    load_proto_epoch(a, r::R9);
    a.g_store(r::R11, m(offset_of!(GetMethodMemo, stamp)), r::R9);
    a.jmp(have);
    if own {
        // An own data property's hit (the entry in `r11` of depth `0`, the
        // value's address in `r9`, the receiver's slot in `rcx`): recorded
        // for this receiver.
        a.bind(own_hit);
        a.p_entry_depth_zero(have);
        a.g_movabs(r::RDX, site as u64);
        a.g_store(r::RDX, o(offset_of!(OwnMemo, value)), r::R9);
        a.g_load(r::R9, r::RCX, jl.off_shape);
        a.g_store(r::RDX, o(offset_of!(OwnMemo, shape)), r::R9);
        a.g_load(r::R9, recv.0, recv.1);
        a.g_store(r::RDX, o(offset_of!(OwnMemo, recv)), r::R9);
        load_proto_epoch(a, r::R9);
        a.g_store(r::RDX, o(offset_of!(OwnMemo, stamp)), r::R9);
        a.jmp(have);
    }
    a.cold_end(cold);
    a.bind(have);
    if let Some((bits, value)) = proof {
        a.g_store(RBP, value, r::RAX);
        a.g_load(r::R9, recv.0, recv.1);
        a.g_store(RBP, bits, r::R9);
    }
    a.bind(proven);
}

/// A method call's memo check through the ways' [`CallMemo::lookup`]s,
/// with the receiver's walked heap slot in `rcx` (kept): the way whose
/// lookup records the receiver's layout, at the current epoch, with the
/// method at the lookup's address still that memo's callee value — then
/// the value into `[rbp + scratch]`, `r11` = the way, `r8` = the captures,
/// and on to `identified` (exactly what the lookup and the memo check would
/// find). Otherwise to `slow`. Clobbers `rax`, `rdx`, `rdi`, `r9`, `r11`.
fn emit_call_fast(
    a: &mut X64Assembler,
    site: *const CallSite,
    scratch: i32,
    slow: Label,
    identified: Label,
) {
    use core::mem::offset_of;
    let jl = super::compute_jit_layout();
    let m = |w: usize, f: usize| {
        site_off(offset_of!(CallSite, memo) + w * core::mem::size_of::<CallMemo>() + f)
    };
    let found: alloc::vec::Vec<Label> = (0..CallSite::WAYS).map(|_| a.new_label()).collect();
    let lk = |w: usize, f: usize| m(w, offset_of!(CallMemo, lookup) + f);
    a.dbg_mark("c-fast");
    a.g_load(r::RAX, r::RCX, jl.off_shape);
    a.g_load(r::RDX, r::RCX, jl.props.off_proto);
    a.g_movabs(r::R11, site as u64);
    for (w, &f) in found.iter().enumerate() {
        let next = a.new_label();
        a.g_cmp_mem(r::RAX, r::R11, lk(w, offset_of!(LookupMemo, shape)));
        a.g_jcc(cc::NE, next);
        a.g_cmp_mem(r::RDX, r::R11, lk(w, offset_of!(LookupMemo, proto)));
        a.g_jcc(cc::E, f);
        a.bind(next);
        // (A site of fresh closures, past its first way: no memo names the
        // callee value.)
        if w == 0 && fresh_call_enabled() {
            a.g_cmp_byte_imm(r::R11, FRESH, 0);
            a.g_jcc(cc::NE, slow);
        }
    }
    a.jmp(slow);
    // (Past the first, the ways' paths are out of line.)
    let mut cold = None;
    for (w, &f) in found.iter().enumerate() {
        if w == 1 && call_cold_enabled() {
            cold = Some(a.cold_begin());
        }
        a.bind(f);
        a.dbg_mark("c-found");
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, m(w, offset_of!(CallMemo, stamp)));
        a.g_jcc(cc::NE, slow);
        // No accessors on the receiver (as the lookup requires).
        emit_no_accessors(a, slow);
        a.g_load(r::R9, r::R11, lk(w, offset_of!(LookupMemo, value)));
        a.g_load(r::RAX, r::R9, 0);
        a.g_cmp_mem(r::RAX, r::R11, m(w, offset_of!(CallMemo, bits)));
        a.g_jcc(cc::NE, slow);
        a.g_store(RBP, scratch, r::RAX);
        a.g_load(r::R8, r::R11, m(w, offset_of!(CallMemo, caps)));
        a.g_load(r::R11, r::R11, m(w, offset_of!(CallMemo, target)));
        a.jmp(identified);
    }
    if let Some(cold) = cold {
        a.cold_end(cold);
    }
}

/// Whether a method call sequence has what runs when its first way's memo
/// does not hold — the other ways' paths, the chain-cache lookup and the
/// memo check after it — out of line (`KATAAN_JIT_CALLCOLD=0` disables).
/// Read once.
fn call_cold_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_CALLCOLD").is_none_or(|v| v != "0"))
}

/// A body's **shared callee identification** (`KATAAN_JIT_IDENTSUB`): what a
/// call sequence runs out of line when no way's memo names the callee value
/// ([`CallMemo`]) — decode it (`p_callee_info`), find the site's way for
/// its function, and memoize it there — as one subroutine per body (and
/// method-ness, realm offset and arena pinning) that each site's cold path
/// calls, instead of ~700 bytes of it per site.
///
/// Entry [`decode`](Self::decode) takes the callee value in `rax`, entry
/// [`have`](Self::have) the decoded key and captures in `rax`/`rdx` and the
/// callee value in `r9`; both the site in `r11` (and, for a method call,
/// the lookup's entry in `rdi` and its memo flag in `rsi`, as the in-line
/// sequence). It returns with CF set for the slow path, else clear with
/// `r11` the way and `r8` the captures (`identified`'s state). It keeps the
/// site and the callee value in two stack words of its own meanwhile.
#[derive(Clone, Copy)]
pub(crate) struct IdentSub {
    method: bool,
    realm_off: i32,
    pin: Option<super::pin::PinArena>,
    pub(crate) decode: Label,
    pub(crate) have: Label,
}

/// Whether call sequences share their out-of-line callee identification
/// ([`IdentSub`]; `KATAAN_JIT_IDENTSUB=0` disables). Read once.
fn ident_sub_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_IDENTSUB").is_none_or(|v| v != "0"))
}

/// Whether an inlined method call's guard has its lookup and callee
/// identification (what runs when none of its fast path's memos holds) out
/// of line, so its fast path runs straight on into the inlined body
/// (`KATAAN_JIT_GUARDCOLD=0` disables). Read once.
fn guard_cold_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GUARDCOLD").is_none_or(|v| v != "0"))
}

/// A call site's call of its [`IdentSub`] `entry` (the site in `r11`; for
/// [`IdentSub::have`] the callee value loaded from `callee` into `r9`), then
/// the slow path or `identified`.
fn ident_sub_call(
    a: &mut X64Assembler,
    e: &CallEmit<'_>,
    entry: Label,
    callee: Option<(u8, i32)>,
    identified: Label,
) {
    a.g_movabs(r::R11, e.site as u64);
    if let Some((base, disp)) = callee {
        a.g_load(r::R9, base, disp);
    }
    a.g_call_label(entry);
    a.g_jcc(cc::B, e.slow);
    a.jmp(identified);
}

impl X64Assembler {
    /// The body's [`IdentSub`] for these parameters (made once; placed by
    /// [`place_ident_subs`](Self::place_ident_subs)).
    fn ident_sub(&mut self, method: bool, realm_off: i32) -> IdentSub {
        let pin = self.pin();
        if let Some(s) = self
            .ident_subs
            .iter()
            .find(|s| s.method == method && s.realm_off == realm_off && s.pin == pin)
        {
            return *s;
        }
        let s = IdentSub {
            method,
            realm_off,
            pin,
            decode: self.new_label(),
            have: self.new_label(),
        };
        self.ident_subs.push(s);
        s
    }

    /// Places every [`IdentSub`] the body asked for (after its code, where
    /// nothing falls through into them).
    pub(crate) fn place_ident_subs(&mut self) {
        use core::mem::offset_of;
        let subs = core::mem::take(&mut self.ident_subs);
        if subs.is_empty() {
            return;
        }
        let jl = super::compute_jit_layout();
        let memo = |w: usize| offset_of!(CallSite, memo) + w * core::mem::size_of::<CallMemo>();
        let memo_bits = |w: usize| site_off(memo(w) + offset_of!(CallMemo, bits));
        let memo_stamp = site_off(memo(0) + offset_of!(CallMemo, stamp));
        let memo_target = site_off(memo(0) + offset_of!(CallMemo, target));
        let memo_caps = site_off(memo(0) + offset_of!(CallMemo, caps));
        let memo_lookup = site_off(memo(0) + offset_of!(CallMemo, lookup));
        // The stack words: the callee value at `[rsp]`, the site above it.
        const CALLEE: i32 = 0;
        const SITE: i32 = 8;
        let pin = self.pin();
        for sub in subs {
            self.set_pin(sub.pin);
            let (body, hit, slow) = (self.new_label(), self.new_label(), self.new_label());
            // push r11; push rax / r9
            self.bind(sub.decode);
            self.last_store = None;
            self.code.extend_from_slice(&[0x41, 0x53, 0x50]);
            self.p_callee_info(jl, sub.realm_off);
            self.jmp(body);
            self.bind(sub.have);
            self.last_store = None;
            self.code.extend_from_slice(&[0x41, 0x53, 0x41, 0x51]);
            self.bind(body);
            // r11 = the matching way (r10 = its memo, addressed as way 0's).
            self.g_load(r::R11, r::RSP, SITE);
            self.g_mem(true, &[0x83], 7, r::R11, SITE_KEY); // cmp qword [r11], -2
            self.code.push(0xfe);
            self.g_jcc(cc::E, slow);
            let mut way_hits = alloc::vec::Vec::with_capacity(CallSite::WAYS);
            for way in 0..CallSite::WAYS {
                if way > 0 {
                    self.g_lea(r::R11, r::R11, TARGET_BYTES);
                }
                self.g_cmp_mem(r::RAX, r::R11, SITE_KEY);
                let h = self.new_label();
                self.g_jcc(cc::E, h);
                way_hits.push(h);
            }
            self.jmp(slow);
            for (way, h) in way_hits.into_iter().enumerate() {
                self.bind(h);
                let w = i32::try_from(way).expect("way");
                self.g_lea(
                    r::R10,
                    r::R11,
                    memo_bits(way) - memo_bits(0) - w * TARGET_BYTES,
                );
                self.jmp(hit);
            }
            self.bind(hit);
            self.g_mov(r::R8, r::RDX); // captures, for the callee's entry
            if fresh_call_enabled() {
                // (As the in-line sequence: `emit_call`.)
                let store = self.new_label();
                self.g_load(r::R9, r::RSP, SITE);
                self.g_cmp_byte_imm(r::R9, FRESH, 0);
                self.g_jcc(cc::NE, store);
                self.g_load(r::R9, r::R10, memo_bits(0));
                self.g_cmp_mem(r::R9, r::RSP, CALLEE);
                self.g_jcc(cc::E, store);
                self.g_cmp_imm(r::R9, CallSite::EMPTY as i64 as i32);
                self.g_jcc(cc::E, store);
                self.g_load(r::R9, r::RSP, SITE);
                self.g_inc_mem(r::R9, FRESH_MISSES);
                self.g_mem(true, &[0x83], 7, r::R9, FRESH_MISSES); // cmp qword [r9+misses], LIMIT
                self.code.push(FRESH_LIMIT as u8);
                self.g_jcc(cc::B, store);
                self.g_store_byte_imm(r::R9, FRESH, 1);
                self.bind(store);
            }
            // Memoize the callee in its way's memo (see `CallMemo`).
            self.g_load(r::R9, r::RSP, CALLEE);
            self.g_store(r::R10, memo_bits(0), r::R9);
            load_proto_epoch(self, r::R9);
            self.g_store(r::R10, memo_stamp, r::R9);
            self.g_store(r::R10, memo_target, r::R11);
            self.g_store(r::R10, memo_caps, r::R8);
            if sub.method {
                let keep = self.new_label();
                let filled = self.new_label();
                self.g_test(r::RSI);
                self.g_jcc(cc::NE, keep);
                self.g_store_imm32(
                    r::R10,
                    memo_lookup + site_off(offset_of!(LookupMemo, shape)),
                    0,
                );
                self.jmp(filled);
                self.bind(keep);
                emit_lookup_fill(self, r::R10, memo_lookup);
                self.bind(filled);
            }
            // lea rsp, [rsp + 16]; clc; ret
            self.code
                .extend_from_slice(&[0x48, 0x8d, 0x64, 0x24, 0x10, 0xf8, 0xc3]);
            // The slow path: lea rsp, [rsp + 16]; stc; ret
            self.bind(slow);
            self.code
                .extend_from_slice(&[0x48, 0x8d, 0x64, 0x24, 0x10, 0xf9, 0xc3]);
        }
        self.set_pin(pin);
    }
}

/// Emits the native call sequence of one call site (see the module docs). On
/// any guard failure it jumps to `e.slow`, having changed nothing.
pub(crate) fn emit_call(a: &mut X64Assembler, e: &CallEmit<'_>) -> Option<()> {
    use crate::nanbox::NanBox;
    let l = e.layout;
    let reg = |x: u16| i32::from(x) * 8;
    let jl = super::compute_jit_layout();
    use core::mem::offset_of;
    // Way `w`'s memo fields (see `CallMemo`).
    let memo = |w: usize| offset_of!(CallSite, memo) + w * core::mem::size_of::<CallMemo>();
    let memo_bits = |w: usize| site_off(memo(w) + offset_of!(CallMemo, bits));
    let memo_stamp = |w: usize| site_off(memo(w) + offset_of!(CallMemo, stamp));
    let memo_target = |w: usize| site_off(memo(w) + offset_of!(CallMemo, target));
    let memo_caps = |w: usize| site_off(memo(w) + offset_of!(CallMemo, caps));
    let memo_lookup = |w: usize| site_off(memo(w) + offset_of!(CallMemo, lookup));
    // A method call's lookup leaves its entry in rdi, and rsi nonzero when
    // the memo may record it (see `p_method_lookup_from`).
    let method = matches!(e.callee, CalleeSrc::Method { .. });
    // The identification after a memo miss, out of line: a call of the
    // body's shared subroutine (`IdentSub`), when on.
    // (Not at a site of fresh closures, or one that met some: there the
    // identification is the common path, which a call would slow.)
    // SAFETY: the site is the compiled function's own, alive while it is
    // compiled, and only Rust code on this thread writes it.
    #[allow(unsafe_code)]
    let fresh = unsafe { (*e.site).fresh || (*e.site).fresh_misses > 0 };
    let ident = (ident_sub_enabled() && !fresh && !matches!(e.callee, CalleeSrc::Construct { .. }))
        .then(|| a.ident_sub(method, l.realm));
    // `identified`: the way is in r11 and the captures in r8 already (a memo
    // hit, or a constructor the site's `fast` cache prepared).
    let identified = a.new_label();
    // (A method call's lookup past its memos' fast path is out of line:
    // `call_cold_enabled`.)
    let mut slow_cold = None;
    // The memo check for the callee value in `rax` (see `CallMemo`): the
    // value one of the ways' memos names, at the current prototype epoch —
    // then r11 = the way, r8 = the captures and on to `identified`; else on,
    // `rax` unchanged. Only way 0's memo (the monomorphic site's path) is
    // tested inline: the rest, and all that follows a miss up to
    // `identified`, is out of line — a cold region the returned mark ends.
    let memo_check = |a: &mut X64Assembler| -> super::ColdMark {
        let decode = a.new_label();
        let found = a.new_label();
        let others = a.new_label();
        // Way 0's memo falls through (the monomorphic site's path).
        a.g_movabs(r::R11, e.site as u64);
        a.g_cmp_mem(r::RAX, r::R11, memo_bits(0));
        a.g_jcc(cc::NE, others);
        a.bind(found);
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, memo_stamp(0));
        a.g_jcc(cc::NE, decode);
        a.g_load(r::R8, r::R11, memo_caps(0));
        if method {
            let skip = a.new_label();
            a.g_test(r::RSI);
            a.g_jcc(cc::E, skip);
            emit_lookup_fill(a, r::R11, memo_lookup(0));
            a.bind(skip);
        }
        a.g_load(r::R11, r::R11, memo_target(0));
        a.jmp(identified);
        let cold = a.cold_begin();
        a.bind(others);
        // A site that never took a callee (one serving a built-in) has no
        // way to find it in: ways fill from the first and are never emptied.
        const _: () = assert!(CallSite::EMPTY as i64 == -2);
        a.g_mem(true, &[0x83], 7, r::R11, SITE_KEY); // cmp qword [r11], -2
        a.code.push(0xfe);
        a.g_jcc(cc::E, e.slow);
        // (A site of fresh closures identifies the callee at once.)
        if fresh_call_enabled() {
            a.g_cmp_byte_imm(r::R11, FRESH, 0);
            a.g_jcc(cc::NE, decode);
        }
        for w in 1..CallSite::WAYS {
            let next = a.new_label();
            a.g_cmp_mem(r::RAX, r::R11, memo_bits(w));
            a.g_jcc(cc::NE, next);
            // r11 = way `w`'s memo, addressed as way 0's.
            a.g_lea(r::R11, r::R11, memo_bits(w) - memo_bits(0));
            a.jmp(found);
            a.bind(next);
        }
        a.bind(decode);
        cold
    };
    a.dbg_mark("c-callee");
    // 1. Which function is the callee? (rax = key, rdx = captures)
    // `load_callee(reg)` reloads its value into `reg` afterwards.
    let (callee_base, callee_disp, cold) = match e.callee {
        CalleeSrc::Frame { scratch } => {
            a.g_load(r::RAX, RBP, scratch);
            let cold = memo_check(a);
            match ident {
                Some(sub) => ident_sub_call(a, e, sub.decode, None, identified),
                None => a.p_callee_info(jl, l.realm),
            }
            (RBP, scratch, Some(cold))
        }
        CalleeSrc::Reg(c) => {
            a.g_load(r::RAX, r::RBX, reg(c));
            let cold = memo_check(a);
            match ident {
                Some(sub) => ident_sub_call(a, e, sub.decode, None, identified),
                None => a.p_callee_info(jl, l.realm),
            }
            (r::RBX, reg(c), Some(cold))
        }
        CalleeSrc::Method {
            recv,
            site,
            scratch,
            helper,
        } => {
            // The site's chain cache, inline (hosted runs only, as the helper);
            // a miss asks the helper, which refills it.
            let lookup = a.new_label();
            let have = a.new_label();
            a.g_cmp_byte_imm(r::R15, l.hosted, 0);
            a.g_jcc(cc::E, lookup);
            // The receiver's heap slot; the memos' entries first (see
            // `CallMemo::entry`), then the chain cache.
            a.p_walk_plain(jl, l.realm, (r::RBX, reg(recv)), lookup);
            let slow = a.new_label();
            emit_call_fast(a, e.site, scratch, slow, identified);
            if call_cold_enabled() && !fresh {
                slow_cold = Some(a.cold_begin());
            }
            a.bind(slow);
            a.p_method_lookup_walked(jl, l.realm, site, lookup, None);
            a.g_mov(r::RDI, r::R11);
            a.g_store(RBP, scratch, r::RAX);
            let cold = memo_check(a);
            match ident {
                Some(sub) => ident_sub_call(a, e, sub.decode, None, identified),
                None => {
                    a.p_callee_info(jl, l.realm);
                    a.jmp(have);
                }
            }
            a.bind(lookup);
            a.g_mov(r::RDI, r::R15);
            a.g_load(r::RSI, r::RBX, reg(recv));
            a.g_movabs(r::RDX, site as u64);
            a.g_lea(r::RCX, RBP, scratch);
            a.g_movabs(r::RAX, helper);
            a.call_rax();
            // (No entry to memoize.)
            a.g_movabs(r::RSI, 0);
            match ident {
                Some(sub) => ident_sub_call(a, e, sub.have, Some((RBP, scratch)), identified),
                None => a.bind(have),
            }
            (RBP, scratch, Some(cold))
        }
        CalleeSrc::Construct {
            ctor,
            new_target,
            scratch,
            helper,
            alloc,
            ..
        } => {
            // The site's `fast` cache (see `ConstructFast`): the same
            // constructor and `new.target` values at the same prototype epoch.
            let fast = offset_of!(CallSite, fast);
            let prep = a.new_label();
            a.g_load(r::RAX, r::RBX, reg(ctor));
            a.g_movabs(r::R11, e.site as u64);
            a.g_cmp_mem(
                r::RAX,
                r::R11,
                site_off(fast + offset_of!(ConstructFast, ctor)),
            );
            a.g_jcc(cc::NE, prep);
            if new_target != ctor {
                a.g_load(r::RAX, r::RBX, reg(new_target));
                a.g_cmp_mem(
                    r::RAX,
                    r::R11,
                    site_off(fast + offset_of!(ConstructFast, nt)),
                );
                a.g_jcc(cc::NE, prep);
            }
            load_proto_epoch(a, r::R9);
            a.g_cmp_mem(
                r::R9,
                r::R11,
                site_off(fast + offset_of!(ConstructFast, stamp)),
            );
            a.g_jcc(cc::NE, prep);
            let by_helper = a.new_label();
            let made = a.new_label();
            let base = a.new_label();
            // A derived constructor starts with `this` unbound.
            a.g_cmp_byte_imm(
                r::R11,
                site_off(fast + offset_of!(ConstructFast, derived)),
                0,
            );
            a.g_jcc(cc::E, base);
            a.g_movabs(r::RAX, NanBox::tdz().to_bits());
            a.jmp(made);
            a.bind(base);
            check_construct_proto(a, r::R11, fast, prep);
            a.g_load(
                r::RSI,
                r::R11,
                site_off(fast + offset_of!(ConstructFast, proto)),
            );
            a.p_alloc_object(jl, l.realm, by_helper);
            a.jmp(made);
            a.bind(by_helper);
            a.g_mov(r::RDI, r::R15);
            a.g_movabs(r::RAX, alloc);
            a.call_rax();
            // That allocation may have grown the heap (or collected), moving
            // every cell — the constructor's own, whose inline captures
            // `caps` points into, among them — and bumping the epoch: then
            // the record's `caps` is stale, so the helper identifies the
            // callee afresh (making its own `this`; this one is garbage).
            a.g_movabs(r::R11, e.site as u64);
            load_proto_epoch(a, r::R9);
            a.g_cmp_mem(
                r::R9,
                r::R11,
                site_off(fast + offset_of!(ConstructFast, stamp)),
            );
            a.g_jcc(cc::NE, prep);
            a.bind(made);
            a.g_store(RBP, scratch, r::RAX);
            a.g_movabs(r::R11, e.site as u64);
            a.g_load(
                r::R8,
                r::R11,
                site_off(fast + offset_of!(ConstructFast, caps)),
            );
            a.g_load(
                r::R11,
                r::R11,
                site_off(fast + offset_of!(ConstructFast, target)),
            );
            a.jmp(identified);
            a.bind(prep);
            a.g_mov(r::RDI, r::R15);
            a.g_load(r::RSI, r::RBX, reg(ctor));
            a.g_load(r::RDX, r::RBX, reg(new_target));
            a.g_lea(r::RCX, RBP, scratch);
            a.g_movabs(r::R8, e.site as u64);
            a.g_movabs(r::RAX, helper);
            a.call_rax();
            (r::RBX, reg(ctor), None)
        }
    };
    // (Out of line, the shared subroutine's: `IdentSub`; its stubs above
    // went on to `identified` or the slow path.)
    match cold {
        Some(cold) if ident.is_some() => a.cold_end(cold),
        _ => {
            // r11 = the matching way (and, to memoize the callee in, r10 = its
            // memo, addressed as way 0's).
            a.g_movabs(r::R11, e.site as u64);
            // (No way to match at a site that never took a callee, as above.)
            a.g_mem(true, &[0x83], 7, r::R11, SITE_KEY); // cmp qword [r11], -2
            a.code.push(0xfe);
            a.g_jcc(cc::E, e.slow);
            let hit = a.new_label();
            let memoize = !matches!(e.callee, CalleeSrc::Construct { .. });
            let mut way_hits = alloc::vec::Vec::with_capacity(CallSite::WAYS);
            for way in 0..CallSite::WAYS {
                if way > 0 {
                    a.g_lea(r::R11, r::R11, TARGET_BYTES);
                }
                a.g_cmp_mem(r::RAX, r::R11, SITE_KEY);
                if memoize {
                    let h = a.new_label();
                    a.g_jcc(cc::E, h);
                    way_hits.push(h);
                } else {
                    a.g_jcc(cc::E, hit);
                }
            }
            a.jmp(e.slow);
            for (way, h) in way_hits.into_iter().enumerate() {
                a.bind(h);
                a.g_movabs(
                    r::R10,
                    e.site as u64 + (memo_bits(way) - memo_bits(0)) as u64,
                );
                a.jmp(hit);
            }
            a.bind(hit);
            a.g_mov(r::R8, r::RDX); // captures, for the callee's entry
            if memoize && fresh_call_enabled() {
                // (A site of fresh closures still refills its way's memo — a
                // closure called again right away hits it — but counts no more.)
                // At any other, a way whose memo named another value counts as a
                // fresh closure (see `CallSite::fresh`).
                let store = a.new_label();
                a.g_movabs(r::R9, e.site as u64);
                a.g_cmp_byte_imm(r::R9, FRESH, 0);
                a.g_jcc(cc::NE, store);
                a.g_load(r::R9, r::R10, memo_bits(0));
                a.g_cmp_mem(r::R9, callee_base, callee_disp);
                a.g_jcc(cc::E, store);
                a.g_cmp_imm(r::R9, CallSite::EMPTY as i64 as i32);
                a.g_jcc(cc::E, store);
                a.g_movabs(r::R9, e.site as u64);
                a.g_inc_mem(r::R9, FRESH_MISSES);
                a.g_mem(true, &[0x83], 7, r::R9, FRESH_MISSES); // cmp qword [r9+misses], LIMIT
                a.code.push(FRESH_LIMIT as u8);
                a.g_jcc(cc::B, store);
                a.g_store_byte_imm(r::R9, FRESH, 1);
                a.bind(store);
            }
            if memoize {
                // Memoize the callee in its way's memo (see `CallMemo`).
                a.g_load(r::R9, callee_base, callee_disp);
                a.g_store(r::R10, memo_bits(0), r::R9);
                load_proto_epoch(a, r::R9);
                a.g_store(r::R10, memo_stamp(0), r::R9);
                a.g_store(r::R10, memo_target(0), r::R11);
                a.g_store(r::R10, memo_caps(0), r::R8);
                if method {
                    let keep = a.new_label();
                    let filled = a.new_label();
                    a.g_test(r::RSI);
                    a.g_jcc(cc::NE, keep);
                    a.g_store_imm32(
                        r::R10,
                        memo_lookup(0) + site_off(offset_of!(LookupMemo, shape)),
                        0,
                    );
                    a.jmp(filled);
                    a.bind(keep);
                    emit_lookup_fill(a, r::R10, memo_lookup(0));
                    a.bind(filled);
                }
            }
            if let Some(cold) = cold {
                a.jmp(identified);
                a.cold_end(cold);
            }
        }
    }
    // (The method lookup's region goes on after the memo check's way-0
    // path, which ends in a jump to `identified`.)
    if let Some(cold) = slow_cold {
        a.cold_end(cold);
    }
    a.bind(identified);
    // In an inlined body (`InlineCtx`): when every enclosing activation is
    // still pending, the sequence pushes their headers along with its own
    // and pops them with it, leaving them pending; else whatever is still
    // pending is pushed first by its stub (the callee's header goes above
    // it; the stub preserves every register) and the plain sequence
    // follows.
    let ictx = a.inline_ctx.clone().filter(|c| !c.acts.is_empty());
    let entered = a.new_label();
    if let Some(c) = &ictx {
        let plain = a.new_label();
        let hook = a.new_label();
        // (Plainly lazy ones are pending from here, and may stay so past
        // the call: `PlainLazy::seq`. `r10` is free here: the limit checks
        // load it before anything reads it, and the slow path reads none.)
        // (Where the store set the innermost marker, `c.pend`, the test
        // of it is skipped: it holds the stub's address.)
        let marked = a.new_label();
        let skip =
            plain_mark_skip_enabled() && a.plain_lazy.last().is_some_and(|p| p.pend == c.pend);
        a.plain_lazy_store_marked(Some(r::R10), skip.then_some(marked));
        a.plain_lazy_seq();
        a.g_mem(true, &[0x83], 7, RBP, c.pend); // cmp qword [rbp+pend], -1
        a.code.push(0xff);
        a.g_jcc(cc::E, plain);
        a.bind(marked);
        for &save in &c.saves {
            // (An inner activation pending over a materialized outer one:
            // its stub pushes it, and any other still pending.)
            a.g_cmp_store_zero_skip(save, hook);
        }
        emit_enter(a, e, (callee_base, callee_disp), &c.acts)?;
        a.jmp(entered);
        a.bind(hook);
        a.hidden_hook();
        a.g_mem(false, &[0xff], 2, RBP, c.pend); // call [rbp+pend]
        a.bind(plain);
    } else {
        a.inline_frame_hook();
    }
    emit_enter(a, e, (callee_base, callee_disp), &[])?;
    a.bind(entered);
    // 8. The outcome: a throw, falling off the end (`undefined`), or a value.
    emit_outcome(a, e)
}

/// Records how a call sequence being emitted for `site` enters its targets
/// (see [`CallSite::entry_argc`]).
fn note_entry(site: *const CallSite, argc: usize, pinned: bool) {
    // SAFETY: `site` is one of the call caches of the body being compiled
    // (an `UnsafeCell` the compiled body will own), which nothing else
    // references until that body exists: its emission is the only access.
    #[allow(unsafe_code)]
    let site = unsafe { &mut *site.cast_mut() };
    let argc = u32::try_from(argc).unwrap_or(CallSite::ENTRY_MIXED);
    let first = site.entry_argc == CallSite::ENTRY_UNSET;
    site.entry_argc = match site.entry_argc {
        CallSite::ENTRY_UNSET => argc,
        n if n == argc => n,
        _ => CallSite::ENTRY_MIXED,
    };
    site.entry_pinned = pinned && (first || site.entry_pinned);
}

/// An inlined activation enclosing a call site, as that site's sequence
/// pushes it when it is still pending ([`InlineCtx`]): what its stub
/// ([`emit_inline_stub`]) would push.
#[derive(Clone, Debug)]
pub(crate) struct PendingAct {
    /// The `rbp`-relative slot of its callee value.
    pub callee: i32,
    /// The inlined call's argument registers.
    pub args: alloc::vec::Vec<u16>,
    /// A `new`'s constructor register (its `new.target`).
    pub new_target: Option<u16>,
    /// Whether the inlined callee is a sloppy ordinary function, whose
    /// activation a legacy `f.caller` / `f.arguments` may look for
    /// (`crate::legacy_reach`): a headerless call from its body leaves it
    /// pending only while [`JitStack::legacy`] is off.
    pub legacy: bool,
}

/// The inlined activations enclosing an op (`super::inline`), outer first,
/// with the slots that say whether they are all still pending: `pend` (not
/// `RECV_CACHE_EMPTY` while the innermost one is) and, with two levels,
/// the inner level's `save` (`0` once the outer one is materialized; see
/// [`NestedSlots`]).
#[derive(Clone, Debug)]
pub(crate) struct InlineCtx {
    /// The enclosing activations, outer first.
    pub acts: alloc::vec::Vec<PendingAct>,
    /// [`InlineSlots::pend`].
    pub pend: i32,
    /// The inner levels' [`NestedSlots::save`] slots (none with one
    /// level): every one nonzero while all of them are still pending.
    pub saves: alloc::vec::Vec<i32>,
}

/// Steps 2 to 7 of [`emit_call`] from `identified` (the way in `r11`, the
/// captures in `r8`, the callee value at `callee`): the limit checks, the
/// header, the call and the pop, `rax` the callee's result. With `acts`
/// (the enclosing inlined activations, all pending), their headers are
/// pushed below the callee's in the same commit (and counted in the depth,
/// checked for them too) exactly as their stubs would have pushed them, and
/// popped with it: they are on the stack, linked and counted for as long as
/// the callee runs, which is the only time anything can observe them, and
/// pending again after.
fn emit_enter(
    a: &mut X64Assembler,
    e: &CallEmit<'_>,
    (callee_base, callee_disp): (u8, i32),
    acts: &[PendingAct],
) -> Option<()> {
    use crate::nanbox::NanBox;
    let l = e.layout;
    let reg = |x: u16| i32::from(x) * 8;
    let argc = e.args.len();
    let hdr = |i: usize| i32::try_from(i * 8).ok();
    // The pending activations' header offsets from the stack top, and the
    // callee header's.
    let mut offs = alloc::vec::Vec::with_capacity(acts.len());
    let mut below = 0usize;
    for act in acts {
        offs.push(hdr(below)?);
        below += FRAME_HEADER + act.args.len();
    }
    let below_b = hdr(below)?;
    let levels = i32::try_from(acts.len()).ok()?;
    if e.spread.is_some() && !acts.is_empty() {
        return None;
    }
    // (A run-time argument count enters at the general entry.)
    let noted = if e.spread.is_some() { usize::MAX } else { argc };
    note_entry(e.site, noted, a.pinned());
    a.dbg_mark("c-limits");
    // 2. The activation may make native calls (`ACT_OK`), one realm, and
    //    room under the depth limit (for the pending activations too).
    //    (With `entry_depth_proved`, room for `ENTRY_DEPTH_LEVELS` more:
    //    the callee's inlined activations, whose limits its native entry
    //    then takes as checked.)
    let proved = if entry_depth_proved() {
        ENTRY_DEPTH_LEVELS as i32
    } else {
        0
    };
    debug_assert!(levels <= MAX_INLINE_LEVELS);
    emit_limit_checks_shared(a, l, proved, e.slow);
    // 2b. A headerless call, when the way allows one (see `emit_headerless`);
    //     else (to `header`, out of line) the call with its header.
    //     From an inlined body whose activations are all pending, they stay
    //     pending: like the callee, nothing records them (`hl_from_inlined`).
    let popped = a.new_label();
    let saved = a.call_saved_top.filter(|_| {
        !a.call_hdr_only && e.spread.is_none() && (acts.is_empty() || hl_from_inlined_enabled())
    });
    let mut cold = None;
    if let Some(saved) = saved {
        let header = a.new_label();
        emit_headerless(a, e, saved, header, acts)?;
        cold = Some(a.cold_begin());
        a.bind(header);
    }
    // (A headerless activation counts itself before its headers record
    // the count: `HIDDEN_BYTE`.)
    a.hidden_hook();
    // 3. Room for the headers, the arguments and the callee's window:
    //    rcx = the first header, rsi = window, rax = new top. (From a
    //    headerless try, `rcx` is the top already.)
    if saved.is_none() {
        a.g_load(r::RCX, r::R10, STACK_TOP);
    }
    a.g_lea(r::RSI, r::RCX, hdr(below + FRAME_HEADER + argc)?);
    if let Some(sp) = e.spread {
        a.g_load(r::RDX, r::RBX, reg(sp.len));
        a.g_shl3(r::RDX);
        a.g_add(r::RSI, r::RDX);
    }
    a.g_mov(r::RAX, r::RSI);
    a.g_add_mem(r::RAX, r::R11, SITE_FRAME);
    a.g_cmp_mem(r::RAX, r::R10, STACK_LIMIT);
    a.g_jcc(cc::A, e.slow);
    a.dbg_mark("c-header");
    // 4. The pending activations' headers (as `emit_inline_stub`), then the
    //    callee's, rcx moved up to it.
    a.g_load(r::RDX, r::R10, STACK_FRAMES);
    if !acts.is_empty() {
        a.g_load(r::RDI, r::R9, l.callee_len);
    }
    for (k, act) in acts.iter().enumerate() {
        let o = offs[k];
        if k > 0 {
            a.g_lea(r::RDX, r::RCX, offs[k - 1]);
        }
        a.g_store(r::RCX, o, r::RDX);
        a.g_load(r::RDX, RBP, act.callee);
        a.g_store(r::RCX, o + 8, r::RDX);
        a.g_store(r::RCX, o + 16, r::RDI);
        a.g_store_imm32(
            r::RCX,
            o + 24,
            argc_word(act.args.len(), act.new_target.is_some())?,
        );
        if let Some(nt) = act.new_target {
            a.g_load(r::RDX, r::RBX, reg(nt));
            a.g_store(r::RCX, o + 32, r::RDX);
        }
        for (i, &ar) in act.args.iter().enumerate() {
            a.g_load(r::RDX, r::RBX, reg(ar));
            a.g_store(r::RCX, o + hdr(FRAME_HEADER + i)?, r::RDX);
        }
    }
    if let Some(&last) = offs.last() {
        a.g_lea(r::RDX, r::RCX, last);
        a.g_lea(r::RCX, r::RCX, below_b);
    }
    a.g_store(r::RCX, 0, r::RDX);
    a.g_load(r::RDX, callee_base, callee_disp);
    a.g_store(r::RCX, 8, r::RDX);
    a.g_load(r::RDX, r::R9, l.callee_len);
    a.g_store(r::RCX, 16, r::RDX);
    if let CalleeSrc::Construct { new_target, .. } = e.callee {
        match e.spread {
            // The run-time count, with the construct mark as `argc_word`
            // makes it (sign-extended).
            Some(sp) => {
                a.g_load(r::RDX, r::RBX, reg(sp.len));
                a.g_lea(r::RDX, r::RDX, i32::try_from(argc).ok()?);
                a.g_movabs(r::RDI, 0xffff_ffff_8000_0000);
                a.g_rr(0x09, r::RDX, r::RDI); // or rdx, rdi
                a.g_store(r::RCX, 24, r::RDX);
            }
            None => a.g_store_imm32(r::RCX, 24, argc_word(argc, true)?),
        }
        a.g_load(r::RDX, r::RBX, reg(new_target));
        a.g_store(r::RCX, 32, r::RDX);
    } else if let Some(sp) = e.spread {
        a.g_load(r::RDX, r::RBX, reg(sp.len));
        a.g_lea(r::RDX, r::RDX, i32::try_from(argc).ok()?);
        a.g_store(r::RCX, 24, r::RDX);
    } else {
        a.g_store_imm32(r::RCX, 24, argc_word(argc, false)?);
    }
    for (i, &ar) in e.args.iter().enumerate() {
        a.g_load(r::RDX, r::RBX, reg(ar));
        a.g_store(r::RCX, hdr(FRAME_HEADER + i)?, r::RDX);
    }
    if let Some(sp) = e.spread {
        // The elements, up to the window (`rsi`): rdi = from, r9 = to;
        // then r9 the realm again.
        let top = a.new_label();
        let end = a.new_label();
        a.g_load(r::RDI, RBP, sp.ptr);
        a.g_lea(r::R9, r::RCX, hdr(FRAME_HEADER + argc)?);
        a.bind(top);
        a.g_cmp(r::R9, r::RSI);
        a.g_jcc(cc::AE, end);
        a.g_load(r::RDX, r::RDI, 0);
        a.g_store(r::R9, 0, r::RDX);
        a.g_lea(r::RDI, r::RDI, 8);
        a.g_lea(r::R9, r::R9, 8);
        a.jmp(top);
        a.bind(end);
        a.g_load(r::R9, r::R15, l.realm);
    }
    // 5. Commit: the activation is on the stack and counted.
    a.g_store(r::R10, STACK_FRAMES, r::RCX);
    a.g_store(r::R10, STACK_TOP, r::RAX);
    if acts.is_empty() {
        a.g_inc_mem(r::R9, l.total_depth);
    } else {
        a.g_add_mem_imm8(r::R9, l.total_depth, levels + 1);
    }
    a.dbg_mark("c-entry");
    // 6. entry(ctx, window, argc, argv, caps, this), `ctx` in `r15`.
    match e.spread {
        // (A construct's header word carries its mark: the count again.)
        Some(sp) if matches!(e.callee, CalleeSrc::Construct { .. }) => {
            a.g_load(r::RDX, r::RBX, reg(sp.len));
            a.g_lea(r::RDX, r::RDX, i32::try_from(argc).ok()?);
        }
        Some(_) => a.g_load(r::RDX, r::RCX, 24),
        None => a.g_movabs(r::RDX, argc as u64),
    }
    a.g_lea(r::RCX, r::RCX, hdr(FRAME_HEADER)?);
    match (&e.callee, e.this) {
        (CalleeSrc::Construct { scratch, .. }, _) => a.g_load(r::R9, RBP, *scratch),
        (_, Some(t)) => a.g_load(r::R9, r::RBX, reg(t)),
        (_, None) => a.g_movabs(r::R9, NanBox::undefined().to_bits()),
    }
    // (No inline frame hook: it ran at `identified`, and nothing since
    // called.)
    a.g_call_mem_unhooked(r::R11, SITE_CODE);
    a.dbg_mark("c-pop");
    // 7. Pop the activation (the callee restored everything it changed),
    //    and the pending ones' headers under it.
    a.g_load(r::R10, r::R15, l.stack);
    a.g_load(r::RCX, r::R10, STACK_FRAMES);
    if !acts.is_empty() {
        a.g_lea(r::RCX, r::RCX, -below_b);
    }
    a.g_store(r::R10, STACK_TOP, r::RCX);
    a.g_load(r::RDX, r::RCX, 0);
    a.g_store(r::R10, STACK_FRAMES, r::RDX);
    a.g_load(r::R9, r::R15, l.realm);
    if acts.is_empty() {
        a.g_dec_mem(r::R9, l.total_depth);
    } else {
        a.g_add_mem_imm8(r::R9, l.total_depth, -(levels + 1));
    }
    if let Some(cold) = cold {
        a.jmp(popped);
        a.cold_end(cold);
    }
    a.bind(popped);
    Some(())
}

/// Whether call sequences may call a way headerless (`emit_headerless`;
/// `KATAAN_JIT_HDRLESS=0` turns it off, read once per process).
#[must_use]
pub(crate) fn headerless_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_HDRLESS").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// A **headerless** call (from [`emit_enter`]'s step 2, with no pending
/// activations and a static argument count): for a way whose callee's
/// activation needs no native-call header (`CallTarget::hl_frame`: not a
/// sloppy ordinary function while the legacy `f.caller` / `f.arguments`
/// may look for it (`crate::legacy_reach`), nor one reading `new.target`, and called with exactly its
/// parameter count), the arguments go straight into the parameter
/// registers of the callee's window, laid out at the stack top, and the
/// callee is entered at its direct entry, which copies none. The stack top
/// before the call is kept in the frame slot `saved`, and the pop restores
/// it (the header chain is left as it was: nothing links to this
/// activation, which only the realm's hidden count in `vm_mark` notes, see
/// [`CallLayout::hl`]). Any other way, or one with no room, goes to
/// `header`, with nothing changed. Leaves `rax` the callee's result.
///
/// A body entered so reads its arguments only from its parameter
/// registers (no native-call header's reader looks for it), and the GC
/// roots its window, between the stack's base and top, as any other.
fn emit_headerless(
    a: &mut X64Assembler,
    e: &CallEmit<'_>,
    saved: i32,
    header: Label,
    acts: &[PendingAct],
) -> Option<()> {
    use crate::nanbox::NanBox;
    let l = e.layout;
    let reg = |x: u16| i32::from(x) * 8;
    // rcx = the window (the stack top), rax = its end. A way without a
    // direct entry asks for more room than any stack has.
    a.g_load(r::RCX, r::R10, STACK_TOP);
    if acts.iter().any(|x| x.legacy) {
        // (A sloppy pending activation stays unrecorded only while no
        // legacy read can look for it.)
        a.g_cmp_byte_imm(r::R10, STACK_LEGACY, 0);
        a.g_jcc(cc::NE, header);
    }
    a.g_mov(r::RAX, r::RCX);
    a.g_add_mem(r::RAX, r::R11, SITE_HL_FRAME);
    a.g_cmp_mem(r::RAX, r::R10, STACK_LIMIT);
    a.g_jcc(cc::A, header);
    a.dbg_mark("c-hl");
    for (i, &ar) in e.args.iter().enumerate() {
        a.g_load(r::RDX, r::RBX, reg(ar));
        a.g_store(r::RCX, i32::try_from(i * 8).ok()?, r::RDX);
    }
    a.g_store(RBP, saved, r::RCX);
    a.g_store(r::R10, STACK_TOP, r::RAX);
    // (The pending activations count in the depth too, as their headers
    // would: `emit_enter`'s limit checks made room for them.)
    let levels = i32::try_from(acts.len()).ok()?;
    if acts.is_empty() {
        a.g_inc_mem(r::R9, l.total_depth);
    } else {
        a.g_add_mem_imm8(r::R9, l.total_depth, levels + 1);
    }
    // (Counted by the callee itself when it must be: `HIDDEN_BYTE`.)
    let eager = !lazy_hidden_enabled();
    if eager {
        a.g_mem(false, &[0xff], 0, r::R9, l.hl + 4); // inc dword: one more hidden
    }
    // direct(ctx, window, _, _, caps, this), `ctx` in `r15`, the stack in
    // `r10` (for the entry's inlined calls' room).
    a.g_mov(r::RSI, r::RCX);
    match (&e.callee, e.this) {
        (CalleeSrc::Construct { scratch, .. }, _) => a.g_load(r::R9, RBP, *scratch),
        (_, Some(t)) => a.g_load(r::R9, r::RBX, reg(t)),
        (_, None) => a.g_movabs(r::R9, NanBox::undefined().to_bits()),
    }
    // (The header path's call is emitted after this one, from the same
    // state: what the post-call code consumes is put back for it.)
    let survive = a.recv_survive.clone();
    a.g_call_mem_unhooked(r::R11, SITE_HL_CODE);
    a.recv_survive = survive;
    a.dbg_mark("c-hlpop");
    a.g_load(r::R10, r::R15, l.stack);
    a.g_load(r::RCX, RBP, saved);
    a.g_store(r::R10, STACK_TOP, r::RCX);
    a.g_load(r::R9, r::R15, l.realm);
    if acts.is_empty() {
        a.g_dec_mem(r::R9, l.total_depth);
    } else {
        a.g_add_mem_imm8(r::R9, l.total_depth, -(levels + 1));
    }
    if eager {
        a.g_mem(false, &[0xff], 1, r::R9, l.hl + 4); // dec dword
    }
    Some(())
}

/// Whether a call from an inlined body whose activations are all still
/// pending may be headerless (`emit_enter`; `KATAAN_JIT_HLINL=0` turns it
/// off, read once per process). The pending activations then stay pending
/// across the call — unrecorded, like the callee itself, so a legacy
/// `f.caller` read inside it sees past them as past any headerless
/// activation (the realm's hidden count, which the callee bumps, differs) —
/// and count in the depth for as long as it runs. A sloppy one only while
/// no legacy read is reachable ([`JitStack::legacy`]).
pub(crate) fn hl_from_inlined_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_HLINL").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Step 8 of [`emit_call`]: the callee's result in `rax` (a throw, falling
/// off the end, or a value) to `e.dst`, then on to `e.done`.
fn emit_outcome(a: &mut X64Assembler, e: &CallEmit<'_>) -> Option<()> {
    use crate::nanbox::NanBox;
    let reg = |x: u16| i32::from(x) * 8;
    let store = a.new_label();
    a.p_cmp_throw_rax();
    a.g_jcc(cc::E, e.throw_exit);
    if let CalleeSrc::Construct {
        scratch,
        result,
        bind_this,
        ..
    } = e.callee
    {
        // `[[Construct]]`'s result: an object the body returned, else `this`.
        // Only a heap value can be an object (`undefined`, what falling off the
        // end returns, is not one). A derived constructor's (`this` started unbound)
        // is validated by the helper too.
        let this = a.new_label();
        let check = a.new_label();
        let have = a.new_label();
        a.p_cmp_handle_floor(r::RAX);
        a.g_jcc(cc::B, this);
        // An ordinary object (what a constructor returns when it returns
        // its `this`: a derived one's is the result) is the result as it
        // is; any other heap value is the helper's to classify.
        let jl = super::compute_jit_layout();
        a.g_mov(r::R9, r::RAX);
        a.p_arena(e.layout.realm, &jl.props);
        a.g_mov(r::RAX, r::R9);
        a.p_slot_rooted(jl, r::RCX, check);
        a.cmp_byte_at_rcx_imm(jl.off_cell_tag, jl.cell_object_disc);
        a.g_jcc(cc::E, have);
        a.bind(check);
        a.g_mov(r::RDI, r::R15);
        a.g_mov(r::RSI, r::RAX);
        a.g_load(r::RDX, RBP, scratch);
        a.g_movabs(r::RAX, result);
        a.call_rax();
        a.p_cmp_throw_rax();
        a.g_jcc(cc::E, e.throw_exit);
        a.jmp(have);
        a.bind(this);
        a.g_load(r::RCX, RBP, scratch);
        a.g_movabs(r::R11, NanBox::tdz().to_bits());
        a.g_cmp(r::RCX, r::R11);
        a.g_jcc(cc::E, check);
        a.g_mov(r::RAX, r::RCX);
        a.bind(have);
        if let Some((this_reg, twice)) = bind_this {
            // `super(…)` binds `this` once.
            let bind = a.new_label();
            a.g_load(r::RCX, r::RBX, reg(this_reg));
            a.g_movabs(r::R11, NanBox::tdz().to_bits());
            a.g_cmp(r::RCX, r::R11);
            a.g_jcc(cc::E, bind);
            a.g_mov(r::RDI, r::R15);
            a.g_movabs(r::RAX, twice);
            a.call_rax();
            a.jmp(e.throw_exit);
            a.bind(bind);
            a.g_store(r::RBX, reg(this_reg), r::RAX);
        }
    }
    // (A body a native call entered returns `undefined` when it falls off
    // its end, not the interpreter's sentinel: see `ACT_OK`.)
    a.bind(store);
    a.g_store(r::RBX, reg(e.dst), r::RAX);
    a.jmp(e.done);
    Some(())
}

/// The native-frame slots of a body's inlined calls (`super::inline`), all
/// `rbp`-relative. An inlined activation's native-call header is pushed only
/// when Rust code is about to run inside it (lazily: see
/// [`emit_inline_guard`]), so `pend` and `hdr` describe one of three states:
/// none active (both `RECV_CACHE_EMPTY`), one pending (`pend` = the address
/// of its materialization stub), one materialized (`hdr` = its header).
#[derive(Clone, Copy)]
pub(crate) struct InlineSlots {
    /// The pending activation's materialization stub, or empty.
    pub pend: i32,
    /// The materialized activation's header, or empty.
    pub hdr: i32,
    /// The active activation's callee value (the header's second word).
    pub callee: i32,
    /// Whether the guards' limit checks hold, in a hosted run (anything but
    /// `RECV_CACHE_EMPTY`): set by a guard that made them, and emptied with
    /// the receiver cache's keys — by the prologue and after every call,
    /// the only places the facts they check (the caller's window on the
    /// register stack, one realm, the depths, the stack top) can change.
    pub ok: i32,
    /// The most arguments any of the body's inlined calls passes (the room
    /// the checks ask for).
    pub max_argc: usize,
    /// For a body whose inlined calls inline calls of their own (two
    /// levels: `inline::Candidate::nested`), the inner level's slots
    /// ([`InlineSlots::inner`]); every guard's checks then ask for room and
    /// depth for both levels' activations.
    pub nested: Option<NestedSlots>,
    /// For a body with a third level (an inner level's own inlined
    /// `super(…)`, `inline::Candidate::nested`), that level's slots
    /// ([`InlineSlots::level`]), kept as the second level's are: its
    /// activation runs inside the second level's, which may still be
    /// pending (and the first under it) when its guard hits.
    pub nested2: Option<NestedSlots>,
    /// In an inner level's view ([`InlineSlots::inner`]): where its
    /// activation keeps what `pend` held when its guard hit (see
    /// [`NestedSlots::save`]).
    pub save: Option<i32>,
}

/// The inner level's own slots of a body with two levels of inlined calls
/// (`rbp`-relative). An inner activation runs inside an outer one, which
/// may still be pending when the inner guard hits: `pend` (the slot every
/// `call` tests) then names the inner stub, which materializes the outer
/// activation first.
#[derive(Clone, Copy)]
pub(crate) struct NestedSlots {
    /// `RECV_CACHE_EMPTY` while no inner activation is active; else what
    /// `pend` held when its guard hit ??? the outer activation's stub, or `0`
    /// when that one was already materialized (or has been since).
    pub save: i32,
    /// The materialized inner activation's header, or empty.
    pub hdr: i32,
    /// The active inner activation's callee value.
    pub callee: i32,
}

impl InlineSlots {
    /// How many inlined activations can be active at once.
    pub(crate) fn levels(&self) -> usize {
        1 + usize::from(self.nested.is_some()) + usize::from(self.nested2.is_some())
    }

    /// The view an inner-level guard, stub or leave uses: its own header and
    /// callee slots, the shared `pend` and `ok`.
    #[must_use]
    pub(crate) fn inner(&self) -> Option<Self> {
        let n = self.nested?;
        Some(Self {
            hdr: n.hdr,
            callee: n.callee,
            save: Some(n.save),
            ..*self
        })
    }

    /// The view of the inlining level `level` (`1`, the outer one: `self`;
    /// `2`: [`InlineSlots::inner`]; `3`: the third level's own header and
    /// callee slots, with its `save`).
    #[must_use]
    pub(crate) fn level(&self, level: u8) -> Option<Self> {
        match level {
            0 | 1 => Some(*self),
            2 => self.inner(),
            3 => {
                let n = self.nested2?;
                Some(Self {
                    hdr: n.hdr,
                    callee: n.callee,
                    save: Some(n.save),
                    ..*self
                })
            }
            _ => None,
        }
    }
}

/// One inlined call's guard (`Op::InlineGuard`, see `super::inline`).
pub(crate) struct InlineEmit<'a> {
    /// The boolean result register.
    pub dst: u16,
    /// The callee key the inlined body was compiled for.
    pub key: u64,
    /// Where the callee comes from: [`CalleeSrc::Reg`] or
    /// [`CalleeSrc::Method`] (whose `helper` is unused: a lookup the site's
    /// chain cache cannot answer is the call's to make).
    pub callee: CalleeSrc,
    /// The call's argument registers.
    pub args: &'a [u16],
    /// The first capture register of the inlined body.
    pub caps: u16,
    /// How many captures.
    pub n_caps: u16,
    /// The VM state layout.
    pub layout: &'a CallLayout,
    /// The body's inline slots.
    pub slots: InlineSlots,
    /// This site's materialization stub ([`emit_inline_stub`]).
    pub stub: Label,
    /// The guarded call's cache, whose [`IdentMemo`] (unused by a call op)
    /// memoizes the callee value last identified as `key` with its
    /// captures (as [`CallMemo`] does for the call sequence).
    pub memo: *const CallSite,
    /// The call is a property read's inherited getter (`callee` the
    /// [`CalleeSrc::Method`] lookup of the read): a data property is a miss.
    pub getter: bool,
    /// With `getter`: the call is a property write's inherited setter
    /// instead (the lookup of the write's site finds the accessor's setter,
    /// see `MethodSite::fill_set`).
    pub setter: bool,
    /// The receiver cache's way for a method's receiver
    /// (`super::recv_cache`), if the guard is one of its sites.
    pub way: Option<RecvWay>,
    /// A construct site's constructor and `new.target` registers (the same
    /// for a `new`): the guard then requires the call's [`ConstructFast`]
    /// record for them and makes `this` as it says — allocated for a base
    /// constructor, unbound for a derived one — into the register after the
    /// captures (`n_caps` counts it).
    pub new_target: Option<(u16, u16)>,
    /// With `new_target`: the callee (`key`'s function) is a derived class
    /// constructor. A [`ConstructFast`] record for a way of `key` then has
    /// `derived` `1` (else `0`): its fill takes it from that very function
    /// (`nbvm::jit_tier::fill_construct_fast`), so the guard compiles in
    /// which `this` it makes.
    pub derived: bool,
    /// A `super(…)` site's `this` register (the caller's, which its result
    /// binds): the guard then also requires it unbound (else the call op
    /// runs the super constructor and throws).
    pub super_this: Option<u16>,
    /// For a `new`: the helper that allocates `this` when the heap's free
    /// list is empty ([`ConstructAllocHelper`]; `None`: that is a miss), and
    /// the receiver-cache way the fresh object fills.
    pub new_alloc: Option<u64>,
    pub new_way: Option<RecvWay>,
    /// Where the guard's `JumpIfFalse` would branch, when the emitter fuses
    /// that test into the guard (it emits nothing for it): a miss then
    /// jumps there itself, out of line, and a hit falls through into the
    /// inlined body. `dst` is written either way, unless `dst_dead`.
    pub fused_miss: Option<Label>,
    /// The guard's whole code is already out of line (a run-proved guard's
    /// identification, in the caller's cold region): its fused miss stays
    /// where it is (cold regions do not nest).
    pub in_cold: bool,
    /// For a `new` with no `new_alloc` helper: where the allocation of
    /// `this` goes when the heap's free list is empty (or marking runs),
    /// instead of `miss` — a speculative loop's fast version leaves for the
    /// guard in its plain copy there without counting a guard miss
    /// (`SPEC_MISSES`: the callee was identified).
    pub alloc_miss: Option<Label>,
    /// No code reads `dst`: only the guard and its fused test name it,
    /// and every version emits that test as nothing (nothing enters there),
    /// so neither the hit nor the miss stores it.
    pub dst_dead: bool,
    /// The activation's pending marker is left unset (a speculative loop's
    /// fast version: `numeric::NumGen::lazy_pend`).
    pub lazy_pend: bool,
    /// A polymorphic site's way (`Op::InlineGuard::poly`: the index in the
    /// low byte, the number of ways in the high one, `0` when monomorphic).
    /// Each way memoizes its own callee value (way 0 in `ident`, the others
    /// in [`CallSite::poly`]), and a value one of the later ways' memos
    /// holds is a miss for the earlier ones without identifying it. The
    /// first way leaves the callee value it found in `slots.callee` (on a
    /// lookup miss, `undefined`, which no way identifies); the later ways
    /// take it from there ([`CalleeSrc::Frame`]).
    pub poly: u16,
    /// A polymorphic site's first way: per later way `w`, where its guard
    /// takes a callee its own way identified (`poly_entry`), and whether
    /// that way's inlined body loads captures. When the first way's guard
    /// memos find way `w`'s callee (`emit_guard_fast`), it goes there
    /// directly, with the callee in `slots.callee` and its captures'
    /// pointer in `r8`, instead of missing into way `w`'s guard (whose
    /// identification of that value is the memo's). Empty: miss as usual.
    pub poly_direct: &'a [Option<(Label, bool)>],
    /// A polymorphic site's later way: the label its guard binds where the
    /// callee is identified as its way's (`poly_direct`).
    pub poly_entry: Option<Label>,
    /// A method or accessor guard reached only from an earlier method or
    /// accessor guard's hit on the same receiver register, through ops that
    /// run no Rust code and leave that register alone (a constant, a copy,
    /// the receiver's own coercibility check, the hit's fused test): what
    /// that hit checked and only Rust code changes still holds — the
    /// limits and the host (the `ok` slot it set), and the receiver's lack
    /// of own accessors. So this guard checks neither again.
    pub after_hit: bool,
    /// With `after_hit`: that earlier guard was a method call's, whose hit
    /// proves the receiver has no own accessors (an accessor guard's may
    /// have hit an own accessor, see [`own_acc_enabled`]), so this guard
    /// does not check for them again either.
    pub acc_known: bool,
    /// The guard's **proof** slots (`rbp`-relative): the callee value it
    /// last identified, with its limits checked, and that value's
    /// captures' pointer. The first is one of the receiver cache's keys,
    /// emptied by the prologue and after every call, so while it holds a
    /// value nothing that identification, those checks or the pointer
    /// depend on can have changed (the epoch, the heap, the stack, the
    /// depths, the realm: only Rust code changes them), and the same
    /// value is the same callee (a function value's identity and captures
    /// are fixed): it is identified by one compare. A plain call of a
    /// register's value only (`CalleeSrc::Reg`, monomorphic, not a `new`).
    pub proved: Option<(i32, i32)>,
    /// A monomorphic accessor or method guard's **proof** slots
    /// ([`MethodProof`]): the receiver value it last identified the callee
    /// on through its memo, with that receiver's heap slot and layout.
    pub mproved: Option<MethodProof>,
    /// A sunk `new` (`super::sink`): its memo and the register that keeps
    /// the stand-in. The guard then allocates nothing: `this` (and that
    /// register) get the stand-in, the prototype the record names, when
    /// the memo vouches for it at the current epoch (else a miss).
    pub sink: Option<(*const super::sink::SinkMemo, u16)>,
    /// A monomorphic construct guard's **proof** slots ([`ConstructProof`]).
    pub cproved: Option<ConstructProof>,
    /// Per way of the call site's memo, the way's **memo proof** slot
    /// (`rbp`-relative, one of the receiver cache's keys; see
    /// `super::gelim`), when the body stores no property of the guard's key
    /// in line: while it is not empty, the way's `GuardMemo` was checked
    /// at the current prototype epoch with its holder's value its callee,
    /// and neither has changed since.
    pub wproof: &'a [Option<i32>],
    /// Registers to keep, as `(register, rbp-relative save slot)`: the
    /// guard's code that may clobber them stores them first and reloads
    /// them after (a speculative region's integer version's int registers,
    /// `numeric::NumGen::int_save`). With a proof that needs no captures,
    /// only the guard's identification does (the proved path touches
    /// `rax` alone); else the whole guard. A miss leaves with them saved.
    pub keep: &'a [(u8, i32)],
    /// A polymorphic method site's first way: the callee keys of its later
    /// ways (empty otherwise). A callee that is none of the ways' then
    /// gets the site's **other** memo (see [`InlineEmit::other_memo`]).
    pub poly_keys: &'a [u64],
    /// A `new` of a base constructor whose body starts with a straight
    /// fresh add run ([`PreInit`]): the guard tries to allocate `this`
    /// already holding the run's values.
    pub pre_init: Option<&'a PreInit>,
}

/// An inlined `new`'s **pre-initialised** allocation
/// (`KATAAN_JIT_PREINIT`, see [`preinit_enabled`]), outside promoted loops
/// (whose versions would each emit the guard): the constructor body,
/// from its guard on, is copies between registers and then a straight run
/// of fresh adds to `this` (`recv_cache::fresh_adds`), whose values are
/// already in their registers at the guard. The guard then makes the object
/// directly in the run's last layout with those values
/// ([`X64Assembler::p_alloc_object_preinit`], which checks first all the
/// run's adds would), does the copies and resumes after the run; when a
/// check fails it allocates as usual and the body runs, its adds included.
/// (An exit to the interpreter between the guard and the run finds the
/// object complete: the run's stores then write the values it holds into
/// its own plain data properties, which leaves it as it is.)
#[derive(Debug)]
pub(crate) struct PreInit {
    /// The chain's sites (the run's first): the proof of the world
    /// outside the object, as the run's first add would check it.
    pub sites: alloc::vec::Vec<*const super::props::MethodSite>,
    /// The largest slot any add of the chain makes.
    pub max_slot: u32,
    /// The run's adds: compiled-in transition, value displacement, proven a
    /// Number.
    pub run: alloc::vec::Vec<(super::props::BakedAdd, i32, bool)>,
    /// The copies between the guard and the run, `(dst, src)` in order.
    pub moves: alloc::vec::Vec<(u16, u16)>,
    /// Where the body resumes after the run (bound by the emitter).
    pub resume: Label,
}

/// Whether an inlined `new` allocates `this` pre-initialised with its
/// constructor's straight run of adds ([`PreInit`];
/// `KATAAN_JIT_PREINIT=0` turns it off).
#[must_use]
pub(crate) fn preinit_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_PREINIT").is_none_or(|v| v != "0"))
}

/// Whether an inlined `new`'s guard drops the checks and reloads its
/// allocation path repeats (`KATAAN_JIT_CTORTRIM=0`: keeps them):
/// * a `new c(…)` (the constructor register is its own `new.target`)
///   compares the constructor with the [`ConstructFast`] record's once —
///   that site's record is only ever filled for a construct whose
///   `new.target` is the constructor itself, so its two fields are equal;
/// * the record's site address, still in `r11` from the identification,
///   is not loaded again, nor the constructor's value for its proof;
/// * a pre-initialised allocation keeps the realm in one register and the
///   captures' pointer in `r8` across its checks
///   ([`X64Assembler::p_alloc_object_preinit`]), so neither is reloaded.
#[must_use]
pub(crate) fn ctor_trim_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_CTORTRIM").is_none_or(|v| v != "0"))
}

/// Whether an inlined accessor call's guard takes the getter (or setter)
/// its memo recorded without reading it again at the holder
/// (`KATAAN_JIT_ACCMEMO=0`: it compares the holder's). A memo records only
/// a lookup through its entry's holder address at a prototype level, a
/// watched object, and an accessor's functions change only with its
/// object's key epoch (`Object::define_accessor` replacing one, an add or
/// a removal, which may also move the list), a layout change that bumps
/// the prototype epoch for a watched object; a cell move bumps it too.
/// Compiled code stores data properties only. So while the epoch is the
/// memo's stamp, the accessor at the memo's address still holds the memo's
/// function: the read compares nothing (a data property's value, which
/// compiled code may store, is still compared).
#[must_use]
pub(crate) fn acc_memo_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_ACCMEMO").is_none_or(|v| v != "0"))
}

/// Whether an inlined accessor's guard takes a receiver's **own** accessor
/// through its site's memo (`props::MethodSite::fill_own_acc`;
/// `KATAAN_JIT_OWNACC=0`: such a receiver is a miss, as the lookup's
/// entries record only receivers without own accessors).
#[must_use]
pub fn own_acc_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_OWNACC").is_none_or(|v| v != "0"))
}

/// An accessor guard's own-accessor path (`own_acc_enabled`), at the head
/// of its lookup (the walked receiver's slot in `rcx`): a receiver without
/// own accessors goes on to the lookup; one with them is the site's
/// `OwnAccMemo` receiver (the same bits: the same live object) at the
/// memo's key epoch (the same accessor list), whose getter (or a write's
/// setter) goes to `got` in `rax`, with `rsi` zero (no guard memo records
/// it); anything else to `miss`. Clobbers `rax`, `r9`, `r11`.
fn emit_own_acc(
    a: &mut X64Assembler,
    e: &InlineEmit<'_>,
    (recv, site): (u16, *const super::props::MethodSite),
    miss: Label,
    got: Label,
) {
    let jl = super::compute_jit_layout();
    let (o_recv, o_epoch, o_get, o_set) = super::props::MethodSite::own_acc_offsets();
    let none = a.new_label();
    a.g_load(r::R9, r::RCX, jl.props.off_extra);
    a.g_test(r::R9);
    a.g_jcc(cc::E, none);
    a.g_load(r::R9, r::R9, jl.props.extra_rare);
    a.g_test(r::R9);
    a.g_jcc(cc::E, none);
    a.g_load(r::R9, r::R9, jl.props.rare_acc_len);
    a.g_test(r::R9);
    a.g_jcc(cc::E, none);
    a.g_movabs(r::R11, site as u64);
    a.g_load(r::RAX, r::RBX, i32::from(recv) * 8);
    a.g_cmp_mem(r::RAX, r::R11, o_recv);
    a.g_jcc(cc::NE, miss);
    a.p_load32(r::RAX, r::RCX, jl.props.off_epoch);
    a.g_cmp_mem(r::RAX, r::R11, o_epoch);
    a.g_jcc(cc::NE, miss);
    a.g_load(r::RAX, r::R11, if e.setter { o_set } else { o_get });
    a.g_movabs(r::RSI, 0);
    a.jmp(got);
    a.bind(none);
}

/// Whether a polymorphic method site's first way remembers a receiver
/// layout whose method is none of the ways' (`KATAAN_JIT_POLYMISS=0`: no).
#[must_use]
pub(crate) fn poly_miss_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_POLYMISS").is_none_or(|v| v != "0"))
}

/// The most further guard memos a way keeps ([`InlineEmit::alt_memos`]).
const GUARD_ALTS: usize = 2;

/// Whether an inlined method call's guard keeps further memos per way
/// ([`InlineEmit::alt_memo`]); `KATAAN_JIT_GUARD2=0` turns it off (read
/// once per process).
pub(crate) fn guard_alt_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GUARD2").is_none_or(|v| v != "0"))
}

impl InlineEmit<'_> {
    /// Way `w`'s **further** guard memos, by their indices in
    /// [`CallSite::guard`] (those the site's ways and its other memo leave
    /// unused, dealt to the ways from the end): a way whose callee several
    /// receiver layouts reach (the classes that inherit one method) keeps
    /// the last few layouts, so a loop over objects of a few classes does
    /// not refill the one memo on every call. A fill shifts the memos down
    /// by one, the first into the second and so on, before it fills the
    /// first ([`emit_guard_fill`]); each holds only what the first held, so
    /// way `w`'s callee, under the same proofs.
    fn alt_memos(&self, w: usize, ways: usize) -> alloc::vec::Vec<usize> {
        if !guard_alt_enabled() || !matches!(self.callee, CalleeSrc::Method { .. }) || ways == 0 {
            return alloc::vec::Vec::new();
        }
        (ways + 1..crate::ic::CalleeHint::POLY_MAX)
            .rev()
            .enumerate()
            .filter(|&(k, _)| k % ways == w)
            .map(|(_, i)| i)
            .take(GUARD_ALTS)
            .collect()
    }

    /// A polymorphic method site's **other** memo, by its index in
    /// [`CallSite::guard`] (the one after its ways'), kept by its first
    /// way's guard: a [`GuardMemo`] whose lookup found a callee value
    /// (`bits`) that is none of the ways' functions (`caps` unused). While
    /// the epoch is still its stamp and the holder still holds that value,
    /// a receiver of its layout calls none of the ways' functions — a miss
    /// of every way, which the first way's guard then takes at once,
    /// leaving `undefined` for the later ways (which identify no such
    /// value) instead of looking the method up and decoding it in each.
    /// (A miss is always correct: the call op calls whatever the receiver
    /// has. Hence no accessor check: an own accessor is the call's too.)
    fn other_memo(&self) -> Option<usize> {
        let (way, ways) = (usize::from(self.poly & 0xff), usize::from(self.poly >> 8));
        (poly_miss_enabled()
            && way == 0
            && (2..crate::ic::CalleeHint::POLY_MAX).contains(&ways)
            && self.poly_keys.len() + 1 == ways
            && !self.getter
            && !self.setter
            && self.new_target.is_none()
            && matches!(self.callee, CalleeSrc::Method { .. }))
        .then_some(ways)
    }
    /// The guard's method proof, when it takes one: a monomorphic method
    /// or accessor guard without a receiver-cache way (whose fills the
    /// proved path would skip), no captures and no other proof.
    fn mproof(&self) -> Option<MethodProof> {
        self.mproved.filter(|_| {
            self.poly >> 8 <= 1
                && self.way.is_none()
                && self.new_target.is_none()
                && self.n_caps == 0
                && self.proved.is_none()
                && matches!(self.callee, CalleeSrc::Method { .. })
        })
    }
}

/// A run-proved guard's callee copy (`(from, to)`: its proof's slot, the
/// callee slot), which a leave or call in its lazily pending body makes
/// (`X64Assembler::lazy_pend_store`).
pub(crate) type CalleeCopy = Option<(i32, i32)>;

/// A lazily pending activation (`X64Assembler::push_lazy_pend`): its
/// materialization stub, its marker's slot, its callee copy and, for an
/// inner level, its `save` slot (which, made pending, holds the enclosing
/// level's stub: [`InlineSlots::save`]).
pub(crate) type LazyPend = (Label, i32, CalleeCopy, Option<i32>);

/// A **plainly lazy** pending activation: an inlined call whose guard, in
/// code that may call (not a speculative loop's fast version, whose own
/// scheme is [`LazyPend`]), leaves its pending marker unset. Its body is a
/// straight window (no loop, entry, handler or catch: no back-edge poll,
/// nothing to leave or resume at), so the emitter knows, at every `call`
/// and call sequence in it, which activations are lazily pending: there
/// [`X64Assembler::plain_lazy_store`] makes them pending first (unless
/// they are materialized already), and the out-of-line stubs of its ops
/// take the window along ([`X64Assembler::plain_lazy_now`]). A guard then
/// stores nothing, and the leave of a window no call sequence left pending
/// only checks whether the activation was materialized
/// ([`emit_inline_leave_plain`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlainLazy {
    /// Its materialization stub.
    pub stub: Label,
    /// The shared pending marker's slot.
    pub pend: i32,
    /// An inner level's `save` slot ([`InlineSlots::save`]).
    pub save: Option<i32>,
    /// Its header's slot (set once materialized).
    pub hdr: i32,
    /// A call sequence in its window left it pending across its call
    /// (`InlineCtx`): the marker may still be set at its leave.
    pub seq: bool,
}

/// A method guard's proof (`InlineEmit::mproved`, `rbp`-relative slots):
/// the receiver value whose lookup its memo answered (`bits`, one of the
/// receiver cache's keys: emptied by the prologue and after every call),
/// that receiver's heap slot (`slot`; `0` while a full identification has
/// not hit the memo) and its layout then (`shape`). While `bits` holds a
/// value, no Rust code has run since that identification, so nothing it
/// checked but what compiled code itself changes can differ: the
/// receiver's `[[Prototype]]`, its own accessors and flags, the prototype
/// epoch (bumped by Rust code only), the heap (no cell moves or is reused)
/// and the realm, the stack and the depths (the limits are checked).
/// Compiled code may change the receiver's layout (an inline add) and a
/// data property's value, so the proved path compares the layout and the
/// memo's holder value; the same receiver value then has the same callee.
#[derive(Clone, Copy)]
pub(crate) struct MethodProof {
    /// The receiver's `NanBox` bits.
    pub bits: i32,
    /// Its heap slot's address, or `0`.
    pub slot: i32,
    /// Its layout word.
    pub shape: i32,
}

/// A construct guard's proof (`InlineEmit::cproved`, `rbp`-relative
/// slots): the constructor value (`ctor`, one of the receiver cache's keys:
/// emptied by the prologue and after every call) and `new.target` value
/// (`nt`) it last made `this` for through the call's [`ConstructFast`]
/// record without calling (an inline allocation, or none for a derived
/// constructor), and the constructor's captures' pointer (`caps`). While
/// `ctor` holds a value no Rust code has run since, so the identification
/// (by the call's memo), the limits and the record it checked all still
/// hold: the record is written by Rust code only, and the epoch it
/// compares only bumped there. Only the `prototype` value the record
/// reads for an ordinary function's `new.target`, which compiled code may
/// store, is checked again (`check_construct_proto`).
#[derive(Clone, Copy)]
pub(crate) struct ConstructProof {
    /// The constructor's `NanBox` bits.
    pub ctor: i32,
    /// The `new.target`'s.
    pub nt: i32,
    /// The constructor's captures' pointer.
    pub caps: i32,
}

/// A receiver-cache way as one site uses it (see `super::recv_cache::SitePlan`).
#[derive(Clone, Copy)]
pub(crate) struct RecvWay {
    /// The `rbp`-relative slot of the way's key (the receiver's bits).
    pub key: i32,
    /// The `rbp`-relative slot of the way's heap slot address.
    pub cell: i32,
    /// The site compares the receiver with the way first.
    pub check: bool,
    /// The site fills the way after a walk.
    pub fill: bool,
    /// The way still holds the receiver (no compare).
    pub known: bool,
    /// The layout every other site of the way compiles in, if they all do
    /// (`super::recv_cache::shape_ways`): the walk fills the way only with
    /// an object of that layout, so the way keeps proving it.
    pub shape: Option<u64>,
}

/// Emits an inlined call's guard: identifies the callee exactly as
/// [`emit_call`] does (the method through the site's chain cache, then the
/// closure cell, memoized), and when it is `e.key`'s function and the call
/// sequence's limits allow the activation, makes it pending — the callee's
/// captures loaded into its registers, `e.dst` set to `true`. Otherwise sets
/// `e.dst` to `false`, having changed nothing else. Makes no call.
///
/// A pending activation is what the call sequence's would be but for its
/// native-call header and depth counts, which only Rust code can observe:
/// every `call` the body makes first runs the pending activation's stub
/// ([`X64Assembler::inline_frame_hook`]), which pushes them exactly as the
/// call sequence would have at the call. Nothing in between can change what
/// they would be (the arguments are the caller's registers, which the
/// inlined body never writes; the stack top and depths move only in Rust
/// code), and the limits are checked here, so the activation is the call's.
/// (A native call sequence in the body pushes them itself, under its own
/// header, for as long as its callee runs: see [`InlineCtx`].)
pub(crate) fn emit_inline_guard(a: &mut X64Assembler, e: &InlineEmit<'_>) -> Option<()> {
    use crate::nanbox::NanBox;
    use core::mem::offset_of;
    let l = e.layout;
    let reg = |x: u16| i32::from(x) * 8;
    let hdr = |i: usize| i32::try_from(i * 8).ok();
    let argc = e.args.len();
    let jl = super::compute_jit_layout();
    let (way, ways) = (usize::from(e.poly & 0xff), usize::from(e.poly >> 8));
    let memo_of = |w: usize| {
        if w == 0 {
            offset_of!(CallSite, ident)
        } else {
            offset_of!(CallSite, poly) + (w - 1) * core::mem::size_of::<IdentMemo>()
        }
    };
    if ways > 1 + CallSite::POLY_MEMOS || way >= ways.max(1) {
        return None;
    }
    let ident = memo_of(way);
    let memo_key = site_off(ident + offset_of!(IdentMemo, key));
    let memo_stamp = site_off(ident + offset_of!(IdentMemo, stamp));
    let memo_caps = site_off(ident + offset_of!(IdentMemo, value));
    let miss = a.new_label();
    // (A polymorphic site's first way leaves `undefined` for the later
    // ways when its lookup misses.)
    let chain_first = ways > 1 && way == 0 && matches!(e.callee, CalleeSrc::Method { .. });
    let lookup_miss = if chain_first { a.new_label() } else { miss };
    let done = a.new_label();
    let identified = a.new_label();
    // 0. The callee value this guard proved since the last call: the
    //    same callee, its limits checked.
    let proved = e
        .proved
        .filter(|_| ways <= 1 && e.new_target.is_none() && matches!(e.callee, CalleeSrc::Reg(_)));
    let proven = a.new_label();
    // (Kept around the identification only: see `keep`.)
    let keep_full = proved.is_some() && e.n_caps == 0 && matches!(e.callee, CalleeSrc::Reg(_));
    let save = |a: &mut X64Assembler| {
        for &(g, d) in e.keep {
            a.g_store(RBP, d, g);
        }
    };
    let reload = |a: &mut X64Assembler| {
        for &(g, d) in e.keep {
            a.g_load(g, RBP, d);
        }
    };
    if !keep_full {
        save(a);
    }
    // (The full guard out of line, when no other region is: the proved
    // callee then falls through to the body.)
    let mut full_cold = None;
    if let (Some((bits, caps)), &CalleeSrc::Reg(c)) = (proved, &e.callee) {
        let full = a.new_label();
        a.g_load(r::RAX, r::RBX, reg(c));
        a.g_cmp_mem(r::RAX, RBP, bits);
        a.g_jcc(cc::NE, full);
        a.g_store(RBP, e.slots.callee, r::RAX);
        if !keep_full {
            a.g_load(r::R8, RBP, caps);
        }
        if a.cold_binds.is_none() && e.poly_entry.is_none() {
            full_cold = Some(a.cold_begin());
        } else {
            a.jmp(proven);
        }
        a.bind(full);
        if keep_full {
            save(a);
        }
    }
    // 0b. A method guard's proof (see `MethodProof`): the same receiver,
    //     in the same layout, whose holder still holds the callee.
    let mproved = e.mproof();
    let mproven = a.new_label();
    if let (Some(p), &CalleeSrc::Method { recv, .. }) = (mproved, &e.callee) {
        let full = a.new_label();
        let lk =
            |f: usize| site_off(offset_of!(CallSite, guard) + offset_of!(GuardMemo, lookup) + f);
        a.g_load(r::RAX, r::RBX, reg(recv));
        a.g_cmp_mem(r::RAX, RBP, p.bits);
        a.g_jcc(cc::NE, full);
        a.g_load(r::RCX, RBP, p.slot);
        a.p_object_not_exotic(jl, full);
        a.g_load(r::RAX, r::RCX, jl.off_shape);
        a.g_cmp_mem(r::RAX, RBP, p.shape);
        a.g_jcc(cc::NE, full);
        a.g_movabs(r::R11, e.memo as u64);
        let bits = site_off(offset_of!(CallSite, guard) + offset_of!(GuardMemo, bits));
        if e.getter && acc_memo_enabled() {
            // (An accessor's function changes only with its holder's
            // layout: see `acc_memo_enabled`.)
            a.g_load(r::RAX, r::R11, bits);
        } else {
            a.g_load(r::R9, r::R11, lk(offset_of!(LookupMemo, value)));
            a.g_load(r::RAX, r::R9, 0);
            a.g_cmp_mem(r::RAX, r::R11, bits);
            a.g_jcc(cc::NE, full);
        }
        a.g_store(RBP, e.slots.callee, r::RAX);
        a.jmp(mproven);
        a.bind(full);
        // (The proof is void until a full identification records it again:
        // its receiver too, or that receiver's next run here would take
        // the proved path with no heap slot — the identification of
        // another receiver that misses the memo records neither.)
        a.g_store_imm32(RBP, p.slot, 0);
        a.store_empty(p.bits);
    }
    // 0c. A construct guard's proof (see `ConstructProof`): the same
    //     constructor and `new.target` values.
    let cproved = e
        .cproved
        .filter(|_| ways <= 1 && e.proved.is_none() && matches!(e.callee, CalleeSrc::Reg(_)));
    let cproven = a.new_label();
    if let (Some(p), Some((ctor, nt)), &CalleeSrc::Reg(c)) = (cproved, e.new_target, &e.callee) {
        let full = a.new_label();
        if nt != ctor {
            a.g_load(r::RAX, r::RBX, reg(nt));
            a.g_cmp_mem(r::RAX, RBP, p.nt);
            a.g_jcc(cc::NE, full);
        }
        a.g_load(r::RAX, r::RBX, reg(c));
        a.g_cmp_mem(r::RAX, RBP, p.ctor);
        a.g_jcc(cc::NE, full);
        a.g_store(RBP, e.slots.callee, r::RAX);
        a.g_load(r::R8, RBP, p.caps);
        a.jmp(cproven);
        a.bind(full);
    }
    // 1. The caller's window on the register stack, one realm, room under
    //    both depth limits and for the header and the arguments (as
    //    `emit_call`), and a hosted run (the method lookups' memos are a
    //    hosted realm's) — unless no call since a guard checked them.
    //    (An unhosted run checks again each time: a plain call's guard
    //    needs no host, but must not prove one.)
    //    (Nor after an earlier method guard's hit on this receiver with no
    //    Rust code run since, `after_hit`: that guard checked them.)
    a.dbg_mark(if e.after_hit {
        "g-after-hit"
    } else {
        "g-limits"
    });
    if !e.after_hit {
        let checked = a.new_label();
        // (The checks out of line, when on: few guards make them, see
        // `lim_cold_enabled`.)
        let cold = if lim_cold(a) {
            let check = a.new_label();
            cmp_empty(a, e.slots.ok);
            a.g_jcc(cc::E, check);
            let cold = a.cold_begin_after();
            a.bind(check);
            Some(cold)
        } else {
            a.g_load(r::RAX, RBP, e.slots.ok);
            a.g_cmp_imm(r::RAX, super::RECV_CACHE_EMPTY);
            a.g_jcc(cc::NE, checked);
            None
        };
        let method = matches!(e.callee, CalleeSrc::Method { .. } | CalleeSrc::Frame { .. });
        if method {
            a.g_cmp_byte_imm(r::R15, l.hosted, 0);
            a.g_jcc(cc::E, lookup_miss);
        }
        // (With two levels, room and depth for both activations, either of
        // which this one may be: a guard that cannot tell takes the call.)
        let levels = e.slots.levels();
        // (Shared with the body's call sequences, `emit_limit_checks_shared`,
        // which prove as many levels as any guard needs.)
        let above = i32::try_from(levels - 1).ok()?;
        if above <= MAX_INLINE_LEVELS {
            emit_limit_checks_shared(a, l, 0, lookup_miss);
        } else {
            emit_limit_checks_deep(a, l, above, lookup_miss);
        }
        a.g_load(r::RAX, r::R10, STACK_TOP);
        a.g_lea(
            r::RAX,
            r::RAX,
            hdr(levels * (FRAME_HEADER + argc.max(e.slots.max_argc)))?,
        );
        a.g_cmp_mem(r::RAX, r::R10, STACK_LIMIT);
        a.g_jcc(cc::A, lookup_miss);
        if !method {
            a.g_cmp_byte_imm(r::R15, l.hosted, 0);
            a.g_jcc(cc::E, checked);
        }
        a.g_store_imm32(RBP, e.slots.ok, 0);
        if let Some(cold) = cold {
            a.jmp(checked);
            a.cold_end(cold);
        }
        a.bind(checked);
    }
    // 2. The callee value, into the `callee` slot (and rax).
    // (A method guard's lookup and identification, past its fast path's
    // memos, are out of line: `guard_cold_enabled`.)
    let mut slow_cold = None;
    match e.callee {
        CalleeSrc::Reg(c) => a.g_load(r::RAX, r::RBX, reg(c)),
        // A later way's: the value the first way's guard found.
        CalleeSrc::Frame { scratch } if way > 0 => a.g_load(r::RAX, RBP, scratch),
        CalleeSrc::Method { recv, site, .. } => {
            let got = a.new_label();
            let getter = e.getter.then_some(got);
            match e.way {
                // The receiver's heap slot from its way, else walked (and
                // the way filled).
                Some(w) => {
                    let walk = a.new_label();
                    let walked = a.new_label();
                    if w.known {
                        a.g_load(r::RCX, RBP, w.cell);
                    } else {
                        if w.check {
                            a.g_load(r::RAX, r::RBX, reg(recv));
                            a.g_cmp_mem(r::RAX, RBP, w.key);
                            a.g_jcc(cc::NE, walk);
                            a.g_load(r::RCX, RBP, w.cell);
                            a.jmp(walked);
                        }
                        a.bind(walk);
                        a.p_walk_plain(jl, l.realm, (r::RBX, reg(recv)), lookup_miss);
                        if w.fill && a.pinned() {
                            // (A pinned walk leaves the value in `rax`, which
                            // the layout compare keeps.)
                            let skip = a.new_label();
                            if let Some(shape) = w.shape {
                                a.p_cmp_shape(r::RCX, jl.off_shape, shape, r::R11);
                                a.g_jcc(cc::NE, skip);
                            }
                            a.g_store(RBP, w.key, r::RAX);
                            a.g_store(RBP, w.cell, r::RCX);
                            a.bind(skip);
                        } else if w.fill {
                            let skip = a.new_label();
                            if let Some(shape) = w.shape {
                                a.g_load(r::RAX, r::RCX, jl.off_shape);
                                a.g_movabs(r::R11, shape);
                                a.g_cmp(r::RAX, r::R11);
                                a.g_jcc(cc::NE, skip);
                            }
                            a.g_load(r::RAX, r::RBX, reg(recv));
                            a.g_store(RBP, w.key, r::RAX);
                            a.g_store(RBP, w.cell, r::RCX);
                            a.bind(skip);
                            if w.shape.is_some() {
                                a.g_load(r::RAX, r::RBX, reg(recv));
                            }
                        }
                    }
                    a.bind(walked);
                }
                None => a.p_walk_plain(jl, l.realm, (r::RBX, reg(recv)), lookup_miss),
            }
            // The guard memos first (the receiver's slot in rcx), then the
            // lookup, which leaves its entry in rdi (and rsi nonzero when
            // a memo may record it, see `p_method_lookup_from`).
            let slow = a.new_label();
            let other = e
                .other_memo()
                .filter(|_| chain_first)
                .map(|o| (o, lookup_miss));
            emit_guard_fast(a, e, (way, ways.max(1)), (slow, other), identified, miss)?;
            if guard_cold_enabled() {
                slow_cold = Some(a.cold_begin());
            }
            a.bind(slow);
            a.dbg_mark("g-lookup");
            if e.getter && own_acc_enabled() {
                emit_own_acc(a, e, (recv, site), lookup_miss, got);
            }
            a.p_accessor_lookup_walked(jl, l.realm, site, lookup_miss, getter, e.setter);
            if e.getter {
                a.jmp(lookup_miss); // a data property
                a.bind(got);
            }
            a.g_mov(r::RDI, r::R11);
        }
        _ => return None,
    }
    a.g_store(RBP, e.slots.callee, r::RAX);
    a.dbg_mark("g-ident");
    // 3. Its function: the memo (the same value at the same prototype
    //    epoch, see `CallMemo`), else the cell, memoized when it is `key`'s.
    //    But a `new` (or `super(…)`) of a register's value is `key`'s
    //    function when the call's `ConstructFast` record — which the guard
    //    requires anyway — holds for this constructor (and `new.target`) at
    //    this epoch and names `key` as the constructor's own
    //    (`ConstructFast::ident`): one check, which also gives the captures
    //    and leaves `this` to make (`emit_inline_new_this`, `checked`).
    let by_record = e.new_target.is_some() && ways <= 1 && matches!(e.callee, CalleeSrc::Reg(_));
    if let (true, Some(ctor)) = (by_record, e.new_target) {
        emit_construct_record_check(a, e, ctor, miss);
    } else {
        let decode = a.new_label();
        a.g_movabs(r::R11, e.memo as u64);
        a.g_cmp_mem(r::RAX, r::R11, memo_key);
        a.g_jcc(cc::NE, decode);
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, memo_stamp);
        a.g_jcc(cc::NE, decode);
        a.g_load(r::R8, r::R11, memo_caps);
        let looked_up = matches!(e.callee, CalleeSrc::Method { .. });
        if looked_up {
            emit_guard_fill(a, e, way);
        }
        a.jmp(identified);
        a.bind(decode);
        a.dbg_mark("g-decode");
        // (A value a later way memoizes is that way's.)
        for w in way + 1..ways {
            let other = a.new_label();
            let m = memo_of(w);
            a.g_cmp_mem(r::RAX, r::R11, site_off(m + offset_of!(IdentMemo, key)));
            a.g_jcc(cc::NE, other);
            load_proto_epoch(a, r::R9);
            a.g_cmp_mem(r::R9, r::R11, site_off(m + offset_of!(IdentMemo, stamp)));
            if looked_up {
                // (Way `w`'s memo, for the next time.)
                a.g_jcc(cc::NE, other);
                a.g_load(r::R8, r::R11, site_off(m + offset_of!(IdentMemo, value)));
                emit_guard_fill(a, e, w);
                a.jmp(miss);
            } else {
                a.g_jcc(cc::E, miss);
            }
            a.bind(other);
        }
        a.p_callee_info(jl, l.realm);
        a.g_movabs(r::R11, e.key);
        a.g_cmp(r::RAX, r::R11);
        if let Some(other) = e.other_memo().filter(|_| chain_first) {
            // (A callee none of the ways' is the other memo's.)
            let own = a.new_label();
            a.g_jcc(cc::E, own);
            for &k in e.poly_keys {
                a.g_movabs(r::R11, k);
                a.g_cmp(r::RAX, r::R11);
                a.g_jcc(cc::E, miss);
            }
            emit_other_fill(a, e, other);
            a.jmp(lookup_miss);
            a.bind(own);
        } else {
            a.g_jcc(cc::NE, miss);
        }
        a.g_mov(r::R8, r::RDX);
        a.g_movabs(r::R11, e.memo as u64);
        a.g_load(r::RAX, RBP, e.slots.callee);
        a.g_store(r::R11, memo_key, r::RAX);
        load_proto_epoch(a, r::R9);
        a.g_store(r::R11, memo_stamp, r::R9);
        a.g_store(r::R11, memo_caps, r::R8);
        if looked_up {
            emit_guard_fill(a, e, way);
        }
    }
    if let Some(cold) = slow_cold {
        a.jmp(identified);
        a.cold_end(cold);
    }
    a.bind(identified);
    // (Where the first way's guard brings a callee its memos identified as
    // this way's: see `poly_direct`.)
    if let Some(l) = e.poly_entry {
        a.bind(l);
    }
    a.dbg_mark("g-proof");
    if let Some((bits, caps)) = proved {
        a.g_load(r::RAX, RBP, e.slots.callee);
        a.g_store(RBP, bits, r::RAX);
        a.g_store(RBP, caps, r::R8);
        if keep_full {
            reload(a);
        }
        if let Some(cold) = full_cold {
            a.jmp(proven);
            a.cold_end(cold);
        }
        a.bind(proven);
    }
    if let (Some(p), &CalleeSrc::Method { recv, .. }) = (mproved, &e.callee) {
        // (Proved only by an identification through the memo, which
        // recorded the receiver's slot and layout.)
        let skip = a.new_label();
        a.g_cmp_store_zero_skip(p.slot, skip);
        a.g_load(r::RAX, r::RBX, reg(recv));
        a.g_store(RBP, p.bits, r::RAX);
        a.bind(skip);
        a.bind(mproven);
    }
    // 4. A `new`: `this`, as the call's `[[Construct]]` would make it.
    let n_caps = e.n_caps - u16::from(e.new_target.is_some());
    if let Some(t) = e.super_this {
        a.g_load(r::RAX, r::RBX, reg(t));
        a.g_movabs(r::R11, NanBox::tdz().to_bits());
        a.g_cmp(r::RAX, r::R11);
        a.g_jcc(cc::NE, miss);
    }
    let this = e.caps.checked_add(n_caps)?;
    // (A pre-initialised `this` goes on to its own copy of step 5.)
    let pre_hit = e.pre_init.map(|_| a.new_label());
    if let Some(ctor) = e.new_target {
        emit_inline_new_this(
            a,
            e,
            ctor,
            this,
            (miss, pre_hit),
            (by_record, cproved, false),
        )?;
    }
    if let (Some(_), Some(ctor)) = (cproved, e.new_target) {
        let made = a.new_label();
        a.jmp(made);
        a.bind(cproven);
        if let Some(t) = e.super_this {
            a.g_load(r::RAX, r::RBX, reg(t));
            a.g_movabs(r::R11, NanBox::tdz().to_bits());
            a.g_cmp(r::RAX, r::R11);
            a.g_jcc(cc::NE, miss);
        }
        emit_inline_new_this(a, e, ctor, this, (miss, pre_hit), (true, None, true))?;
        a.bind(made);
    }
    a.dbg_mark("g-pend");
    // 5. Pending, its captures in the inlined body's registers. (An inner
    //    level's activation keeps what `pend` held: the outer one's stub,
    //    or `0` when that one is materialized.)
    let dst_dead = e.dst_dead && e.fused_miss.is_some();
    let pend = |a: &mut X64Assembler| -> Option<()> {
        if let Some(save) = e.slots.save.filter(|_| !e.lazy_pend) {
            let keep = a.new_label();
            a.g_load(r::RAX, RBP, e.slots.pend);
            a.g_cmp_imm(r::RAX, super::RECV_CACHE_EMPTY);
            a.g_jcc(cc::NE, keep);
            a.g_movabs(r::RAX, 0);
            a.bind(keep);
            a.g_store(RBP, save, r::RAX);
        }
        if !e.lazy_pend {
            a.g_lea_label(r::RAX, e.stub);
            a.g_store(RBP, e.slots.pend, r::RAX);
        }
        for i in 0..n_caps {
            a.g_load(r::RAX, r::R8, hdr(usize::from(i))?);
            a.g_store(r::RBX, reg(e.caps.checked_add(i)?), r::RAX);
        }
        if !dst_dead {
            a.g_movabs(r::RAX, NanBox::boolean(true).to_bits());
            a.g_store(r::RBX, reg(e.dst), r::RAX);
        }
        Some(())
    };
    pend(a)?;
    a.jmp(done);
    // A pre-initialised `this` (`PreInit`): the same, then the body's
    // copies up to its run, and on after the run. (No registers to keep:
    // the emitter's condition.)
    if let (Some(p), Some(hit)) = (e.pre_init, pre_hit) {
        a.bind(hit);
        a.dbg_mark("g-preinit");
        pend(a)?;
        for &(d, s) in &p.moves {
            a.g_load(r::RAX, r::RBX, reg(s));
            a.g_store(r::RBX, reg(d), r::RAX);
        }
        a.jmp(p.resume);
    }
    // (Fused: the miss is out of line and takes the test's branch itself;
    // the jump over it is dropped once it is.)
    let cold = e.fused_miss.filter(|_| !e.in_cold).map(|_| a.cold_begin());
    if chain_first {
        a.bind(lookup_miss);
        a.g_movabs(r::RAX, NanBox::undefined().to_bits());
        a.g_store(RBP, e.slots.callee, r::RAX);
    }
    a.bind(miss);
    a.dbg_mark("g-miss");
    if !dst_dead {
        a.g_movabs(r::RAX, NanBox::boolean(false).to_bits());
        a.g_store(r::RBX, reg(e.dst), r::RAX);
    }
    if keep_full && e.fused_miss.is_none() {
        reload(a);
    }
    if let Some(to) = e.fused_miss {
        a.jmp(to);
    }
    if let Some(cold) = cold {
        a.cold_end(cold);
    }
    a.bind(done);
    if !keep_full {
        reload(a);
    }
    Some(())
}

/// Whether the construct guard `e` (its constructor and `new.target`
/// registers `(ctor, nt)`) is a plain `new c(…)` whose [`ConstructFast`]
/// record compares the constructor once (see [`ctor_trim_enabled`]): the
/// construct op's own sequence and the interpreter's refills record it with
/// the constructor as `new.target`, so the record's `nt` is its `ctor`.
fn plain_new(e: &InlineEmit<'_>, (ctor, nt): (u16, u16)) -> bool {
    ctor == nt && e.super_this.is_none() && ctor_trim_enabled()
}

/// Step 3 of [`emit_inline_guard`] for a construct (`e.new_target`, the
/// constructor and `new.target` registers `(ctor, nt)`; the constructor's
/// value in `rax`): the call's [`ConstructFast`] record holds — this
/// constructor and `new.target`, the current prototype epoch — and names
/// `e.key` as the constructor's own function (`ConstructFast::ident`).
/// The constructor value is then `key`'s function, its captures at the
/// record's `caps` (into `r8`), and the construct's `this` is the record's
/// to make. Else to `miss`. Leaves the call site's address in `r11`.
fn emit_construct_record_check(
    a: &mut X64Assembler,
    e: &InlineEmit<'_>,
    (ctor, nt): (u16, u16),
    miss: Label,
) {
    use core::mem::offset_of;
    let f = |o: usize| site_off(offset_of!(CallSite, fast) + o);
    a.g_movabs(r::R11, e.memo as u64);
    a.g_cmp_mem(r::RAX, r::R11, f(offset_of!(ConstructFast, ctor)));
    a.g_jcc(cc::NE, miss);
    // (A `new c(…)`'s record has `nt == ctor`: see `ctor_trim_enabled`.)
    if !plain_new(e, (ctor, nt)) {
        if nt != ctor {
            a.g_load(r::RAX, r::RBX, i32::from(nt) * 8);
        }
        a.g_cmp_mem(r::RAX, r::R11, f(offset_of!(ConstructFast, nt)));
        a.g_jcc(cc::NE, miss);
    }
    load_proto_epoch(a, r::R9);
    a.g_cmp_mem(r::R9, r::R11, f(offset_of!(ConstructFast, stamp)));
    a.g_jcc(cc::NE, miss);
    a.g_movabs(r::RAX, e.key);
    a.g_cmp_mem(r::RAX, r::R11, f(offset_of!(ConstructFast, ident)));
    a.g_jcc(cc::NE, miss);
    a.g_load(r::R8, r::R11, f(offset_of!(ConstructFast, caps)));
}

/// The guard memos' check of an inlined method call's guard
/// ([`GuardMemo`]), with the receiver's walked heap slot in `rcx` (kept):
/// for each of the site's `ways` ways' memos that records the receiver's
/// layout and still holds, the method value at the memo's holder address is
/// the way's callee when it equals the memo's — then, into `e.slots.callee`
/// (and `rax`), to `identified` with its captures in `r8` for this guard's
/// own way `own`, else to `miss` (a later way's guard identifies it).
/// Otherwise to `slow` — but with `other` (the site's other memo's index,
/// see [`InlineEmit::other_memo`], and the guard's miss that leaves
/// `undefined` for the later ways), a receiver that memo records and
/// that still holds goes there. Clobbers `rax`, `rdx`, `rdi`, `r8`, `r9`,
/// `r11`.
fn emit_guard_fast(
    a: &mut X64Assembler,
    e: &InlineEmit<'_>,
    (own, ways): (usize, usize),
    (slow, other): (Label, Option<(usize, Label)>),
    identified: Label,
    miss: Label,
) -> Option<()> {
    use core::mem::offset_of;
    let jl = super::compute_jit_layout();
    let g = |w: usize, f: usize| {
        site_off(offset_of!(CallSite, guard) + w * core::mem::size_of::<GuardMemo>() + f)
    };
    // (memo index, way, its label): each way's memo, then the second
    // memos (`InlineEmit::alt_memo`).
    let memos: alloc::vec::Vec<(usize, usize)> = (0..ways)
        .map(|w| (w, w))
        .chain((0..ways).flat_map(|w| e.alt_memos(w, ways).into_iter().map(move |m| (m, w))))
        .collect();
    let found: alloc::vec::Vec<Label> = memos.iter().map(|_| a.new_label()).collect();
    let lk = |w: usize, f: usize| g(w, offset_of!(GuardMemo, lookup) + f);
    a.dbg_mark("g-fast");
    a.g_load(r::RAX, r::RCX, jl.off_shape);
    a.g_load(r::RDX, r::RCX, jl.props.off_proto);
    a.g_movabs(r::R11, e.memo as u64);
    for (&(m, _), &f) in memos.iter().zip(&found) {
        let next = a.new_label();
        a.g_cmp_mem(r::RAX, r::R11, lk(m, offset_of!(LookupMemo, shape)));
        a.g_jcc(cc::NE, next);
        a.g_cmp_mem(r::RDX, r::R11, lk(m, offset_of!(LookupMemo, proto)));
        a.g_jcc(cc::E, f);
        a.bind(next);
    }
    if let Some((o, none)) = other {
        a.dbg_mark("g-other");
        a.g_cmp_mem(r::RAX, r::R11, lk(o, offset_of!(LookupMemo, shape)));
        a.g_jcc(cc::NE, slow);
        a.g_cmp_mem(r::RDX, r::R11, lk(o, offset_of!(LookupMemo, proto)));
        a.g_jcc(cc::NE, slow);
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, g(o, offset_of!(GuardMemo, stamp)));
        a.g_jcc(cc::NE, slow);
        a.g_load(r::R9, r::R11, lk(o, offset_of!(LookupMemo, value)));
        a.g_load(r::R9, r::R9, 0);
        a.g_cmp_mem(r::R9, r::R11, g(o, offset_of!(GuardMemo, bits)));
        a.g_jcc(cc::E, none);
    }
    a.jmp(slow);
    for (&(m, w), &f) in memos.iter().zip(&found) {
        a.bind(f);
        a.dbg_mark("g-found");
        // The way's memo proof (`gelim`): its stamp and its holder's value
        // were checked since the last call, and nothing since can have
        // changed them — the callee is the memo's. (Only the first memo's:
        // a second memo is always checked, and proves nothing.)
        let wproof = e.wproof.get(w).copied().flatten().filter(|_| m == w);
        let mut proof_cold = None;
        let proven = a.new_label();
        if let Some(q) = wproof {
            let check = a.new_label();
            a.cmp_frame_imm8(q, -1);
            a.g_jcc(cc::E, check);
            if !e.acc_known {
                emit_no_accessors(a, slow);
            }
            a.g_load(r::RAX, r::R11, g(m, offset_of!(GuardMemo, bits)));
            a.jmp(proven);
            if a.cold_binds.is_none() {
                proof_cold = Some(a.cold_begin());
            }
            a.bind(check);
        }
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, g(m, offset_of!(GuardMemo, stamp)));
        a.g_jcc(cc::NE, slow);
        // No accessors on the receiver (as the lookup requires) — as an
        // earlier guard's hit found, with no Rust code run since
        // (`after_hit`: only Rust code adds an accessor).
        if !e.acc_known {
            emit_no_accessors(a, slow);
        }
        // (A data property for a call, a getter for a read: the memo's
        // lookup was this guard's. An accessor's function changes only
        // with its holder's layout, which the epoch covers: see
        // `acc_memo_enabled`.)
        if e.getter && acc_memo_enabled() {
            a.g_load(r::RAX, r::R11, g(m, offset_of!(GuardMemo, bits)));
        } else {
            a.g_load(r::R9, r::R11, lk(m, offset_of!(LookupMemo, value)));
            a.g_load(r::RAX, r::R9, 0);
            a.g_cmp_mem(r::RAX, r::R11, g(m, offset_of!(GuardMemo, bits)));
            a.g_jcc(cc::NE, slow);
        }
        if let Some(q) = wproof {
            a.g_store_imm32(RBP, q, 0);
            a.jmp(proven);
        }
        if let Some(cold) = proof_cold {
            a.cold_end(cold);
        }
        a.bind(proven);
        a.g_store(RBP, e.slots.callee, r::RAX);
        if w == own {
            // (The captures' pointer, for an inlined body that has some.)
            let n_caps = e.n_caps - u16::from(e.new_target.is_some());
            if n_caps > 0 || e.proved.is_some() {
                a.g_load(r::R8, r::R11, g(m, offset_of!(GuardMemo, caps)));
            }
            // (What a proof records: see `MethodProof`.)
            if let Some(p) = e.mproof() {
                a.g_store(RBP, p.slot, r::RCX);
                a.g_load(r::R9, r::RCX, jl.off_shape);
                a.g_store(RBP, p.shape, r::R9);
            }
            a.jmp(identified);
        } else if let Some(&Some((entry, caps))) = e.poly_direct.get(w) {
            // Way `w`'s callee: into its guard, as identified there (this
            // guard's miss, which it skips, only stores `false`).
            a.dbg_mark("g-direct");
            if caps {
                a.g_load(r::R8, r::R11, g(m, offset_of!(GuardMemo, caps)));
            }
            if !(e.dst_dead && e.fused_miss.is_some()) {
                a.g_movabs(r::R9, crate::nanbox::NanBox::boolean(false).to_bits());
                a.g_store(r::RBX, i32::from(e.dst) * 8, r::R9);
            }
            a.jmp(entry);
        } else {
            a.jmp(miss);
        }
    }
    Some(())
}

/// Records way `w`'s guard memo ([`GuardMemo`]) after a method lookup that
/// hit (its entry in `rdi`, `rsi` nonzero when the memo may record it)
/// identified the callee value in `e.slots.callee` as that way's, with its
/// captures in `r8`; nothing when `rsi` is zero. Keeps `r8`; clobbers
/// `rax`, `r9`, `r11`.
fn emit_guard_fill(a: &mut X64Assembler, e: &InlineEmit<'_>, w: usize) {
    use core::mem::offset_of;
    let g = |f: usize| {
        site_off(offset_of!(CallSite, guard) + w * core::mem::size_of::<GuardMemo>() + f)
    };
    let skip = a.new_label();
    a.g_test(r::RSI);
    a.g_jcc(cc::E, skip);
    a.g_movabs(r::R11, e.memo as u64);
    // (The way's memos shifted down by one, word by word: `alt_memos`.)
    let mut chain = alloc::vec![w];
    chain.extend(e.alt_memos(w, usize::from(e.poly >> 8).max(1)));
    let words = core::mem::size_of::<GuardMemo>() / 8;
    let at = |i: usize, k: usize| {
        site_off(offset_of!(CallSite, guard) + i * core::mem::size_of::<GuardMemo>() + k * 8)
    };
    for pair in chain.windows(2).rev() {
        for k in 0..words {
            a.g_load(r::RAX, r::R11, at(pair[0], k));
            a.g_store(r::R11, at(pair[1], k), r::RAX);
        }
    }
    emit_lookup_fill(a, r::R11, g(offset_of!(GuardMemo, lookup)));
    a.g_load(r::RAX, RBP, e.slots.callee);
    a.g_store(r::R11, g(offset_of!(GuardMemo, bits)), r::RAX);
    a.g_store(r::R11, g(offset_of!(GuardMemo, caps)), r::R8);
    load_proto_epoch(a, r::R9);
    a.g_store(r::R11, g(offset_of!(GuardMemo, stamp)), r::R9);
    // (The way's memo proof, if any, is for the memo as it was: void.)
    if let Some(q) = e.wproof.get(w).copied().flatten() {
        a.store_empty(q);
    }
    a.bind(skip);
}

/// Records the site's other memo (index `o`, see
/// [`InlineEmit::other_memo`]) after a method lookup that hit (its entry
/// in `rdi`, `rsi` nonzero when a memo may record it) found the callee
/// value in `e.slots.callee`, none of the ways' functions; nothing when
/// `rsi` is zero. Clobbers `rax`, `rdx`, `r9`, `r11`.
fn emit_other_fill(a: &mut X64Assembler, e: &InlineEmit<'_>, o: usize) {
    use core::mem::offset_of;
    let g = |f: usize| {
        site_off(offset_of!(CallSite, guard) + o * core::mem::size_of::<GuardMemo>() + f)
    };
    let skip = a.new_label();
    a.g_test(r::RSI);
    a.g_jcc(cc::E, skip);
    a.g_movabs(r::R11, e.memo as u64);
    emit_lookup_fill(a, r::R11, g(offset_of!(GuardMemo, lookup)));
    a.g_load(r::RAX, RBP, e.slots.callee);
    a.g_store(r::R11, g(offset_of!(GuardMemo, bits)), r::RAX);
    load_proto_epoch(a, r::R9);
    a.g_store(r::R11, g(offset_of!(GuardMemo, stamp)), r::R9);
    a.bind(skip);
}

/// An inlined construct's `this` (`emit_inline_guard`, `e.new_target` the
/// constructor and `new.target` registers `(ctor, nt)`): the call's
/// [`ConstructFast`] record must hold for this constructor and
/// `new.target`, at the current prototype epoch, for a constructor whose
/// way is `e.key`'s. For a derived class constructor the construct is then
/// exactly "run the body with `this` unbound" (it allocates nothing): `this`
/// is the TDZ sentinel. For a base constructor it is exactly "allocate an
/// ordinary object whose `[[Prototype]]` is `proto`
/// (`new.target.prototype`, which the record proves fixed), then run the
/// body" (`OrdinaryCreateFromConstructor` observes nothing else) — and
/// the object is allocated (`p_alloc_object`, else `e.new_alloc`'s helper,
/// else a miss), into register `this` (and `e.new_way`). Otherwise to
/// `miss`, having changed nothing observable (the call op makes the
/// construct). Keeps `r8` (the captures' pointer). `proven`: the guard's
/// [`ConstructProof`] holds (no Rust code ran since this site's last full
/// check, see `emit_inline_new_this_made`).
fn emit_inline_new_this(
    a: &mut X64Assembler,
    e: &InlineEmit<'_>,
    (ctor, nt): (u16, u16),
    this: u16,
    (miss, pre_hit): (Label, Option<Label>),
    (checked, proof, proven): (bool, Option<ConstructProof>, bool),
) -> Option<()> {
    use core::mem::offset_of;
    let reg = |x: u16| i32::from(x) * 8;
    let fast = offset_of!(CallSite, fast);
    let f = |o: usize| site_off(fast + o);
    // (`checked`: the record's checks hold — the proved path, see
    // `ConstructProof`, or the guard's identification by the record,
    // `emit_construct_record_check`, which left the site in `r11`. With
    // `proof`, the proof is recorded when `this` is made without a call.)
    let trim = ctor_trim_enabled();
    let record = |a: &mut X64Assembler| {
        if let Some(p) = proof {
            a.g_load(r::R9, r::RBX, reg(ctor));
            a.g_store(RBP, p.ctor, r::R9);
            if nt != ctor || !trim {
                a.g_load(r::R9, r::RBX, reg(nt));
            }
            a.g_store(RBP, p.nt, r::R9);
            a.g_store(RBP, p.caps, r::R8);
        }
    };
    if checked {
        // (A derived constructor's needs nothing of the record. The
        // identification by the record left its site in `r11`, unless a
        // `super(…)`'s check of `this` or another way's entry came since:
        // see `emit_inline_guard`.)
        let site_kept =
            trim && !proven && e.super_this.is_none() && e.poly_entry.is_none() && e.poly >> 8 <= 1;
        if !e.derived && !site_kept {
            a.g_movabs(r::R11, e.memo as u64);
        }
        return emit_inline_new_this_made(a, e, this, (miss, pre_hit), record, proven);
    }
    a.g_movabs(r::R11, e.memo as u64);
    a.g_load(r::RAX, r::RBX, reg(ctor));
    a.g_cmp_mem(r::RAX, r::R11, f(offset_of!(ConstructFast, ctor)));
    a.g_jcc(cc::NE, miss);
    if !plain_new(e, (ctor, nt)) {
        if nt != ctor {
            a.g_load(r::RAX, r::RBX, reg(nt));
        }
        a.g_cmp_mem(r::RAX, r::R11, f(offset_of!(ConstructFast, nt)));
        a.g_jcc(cc::NE, miss);
    }
    load_proto_epoch(a, r::R9);
    a.g_cmp_mem(r::R9, r::R11, f(offset_of!(ConstructFast, stamp)));
    a.g_jcc(cc::NE, miss);
    a.g_load(r::R9, r::R11, f(offset_of!(ConstructFast, target)));
    a.g_test(r::R9);
    a.g_jcc(cc::E, miss);
    a.g_movabs(r::RAX, e.key);
    a.g_cmp_mem(
        r::RAX,
        r::R9,
        i32::try_from(offset_of!(CallTarget, key)).ok()?,
    );
    a.g_jcc(cc::NE, miss);
    emit_inline_new_this_made(a, e, this, (miss, pre_hit), record, false)
}

/// [`emit_inline_new_this`] once the record holds (`r11` the call site, but
/// for a derived constructor, which needs nothing of it):
/// `this` unbound for a derived constructor, else allocated; `record` runs
/// where it is made without a call (keeping `rax`, `rcx`, `r8`, `r11`).
fn emit_inline_new_this_made(
    a: &mut X64Assembler,
    e: &InlineEmit<'_>,
    this: u16,
    (miss, pre_hit): (Label, Option<Label>),
    record: impl Fn(&mut X64Assembler),
    proven: bool,
) -> Option<()> {
    use core::mem::offset_of;
    let reg = |x: u16| i32::from(x) * 8;
    let fast = offset_of!(CallSite, fast);
    let f = |o: usize| site_off(fast + o);
    // (The record is a way of `e.key`'s: its `derived` is the function's,
    // see `InlineEmit::derived`.)
    if e.derived {
        record(a);
        a.g_movabs(r::RAX, crate::nanbox::NanBox::tdz().to_bits());
        a.g_store(r::RBX, reg(this), r::RAX);
        return Some(());
    }
    check_construct_proto(a, r::R11, fast, miss);
    if let Some((memo, preg)) = e.sink {
        // A sunk object (`super::sink`): no allocation. The memo vouches for
        // the record's prototype at this epoch; the stand-in (the prototype
        // itself) goes into `this` and the site's own register.
        let m = |o: usize| i32::try_from(o).ok();
        if super::sink::cell_enabled() {
            return emit_sunk_this(a, e, (memo, preg), this, miss, record, proven);
        }
        a.g_load(r::RSI, r::R11, f(offset_of!(ConstructFast, proto)));
        a.g_movabs(r::R9, memo as u64);
        a.g_cmp_mem(r::RSI, r::R9, m(offset_of!(super::sink::SinkMemo, proto))?);
        a.g_jcc(cc::NE, miss);
        load_proto_epoch(a, r::RSI);
        a.g_cmp_mem(r::RSI, r::R9, m(offset_of!(super::sink::SinkMemo, stamp))?);
        a.g_jcc(cc::NE, miss);
        // (The stand-in's word, emptied by a compaction, which also bumps
        // the epoch.)
        a.g_load(r::RAX, r::R9, m(offset_of!(super::sink::SinkMemo, word))?);
        a.g_load(r::RAX, r::RAX, 0);
        a.g_test(r::RAX);
        a.g_jcc(cc::E, miss);
        a.g_store(r::RBX, reg(this), r::RAX);
        a.g_store(r::RBX, reg(preg), r::RAX);
        // (The way of `this` holds what the register does: the stand-in.)
        // (A prototype that is no plain shaped object is a miss: later
        // sites may take the way as filled.)
        if let Some(w) = e.new_way {
            a.p_walk_plain(
                super::compute_jit_layout(),
                e.layout.realm,
                (r::RBX, reg(this)),
                miss,
            );
            a.g_load(r::RAX, r::RBX, reg(this));
            a.g_store(RBP, w.key, r::RAX);
            a.g_store(RBP, w.cell, r::RCX);
            a.g_movabs(r::R11, e.memo as u64);
        }
        a.g_load(r::R8, r::R11, f(offset_of!(ConstructFast, caps)));
        record(a);
        return Some(());
    }
    a.g_load(r::RSI, r::R11, f(offset_of!(ConstructFast, proto)));
    if let (Some(p), Some(hit)) = (e.pre_init, pre_hit) {
        // `this` made in the run's last layout, its values in place
        // (`PreInit`); else, nothing changed, the plain allocation below.
        let plain = a.new_label();
        a.dbg_mark("g-prealloc");
        a.p_alloc_object_preinit(
            super::compute_jit_layout(),
            e.layout.realm,
            (&p.sites, p.max_slot, proven),
            &p.run,
            plain,
        );
        if let Some(w) = e.new_way {
            a.g_store(RBP, w.key, r::RAX);
            a.g_store(RBP, w.cell, r::RCX);
        }
        a.g_store(r::RBX, reg(this), r::RAX);
        // (A lean allocation kept the captures' pointer in `r8`.)
        if !ctor_trim_enabled() {
            a.g_movabs(r::R11, e.memo as u64);
            a.g_load(r::R8, r::R11, f(offset_of!(ConstructFast, caps)));
        }
        record(a);
        a.jmp(hit);
        a.bind(plain);
        // (The checks clobbered `r8` and `r11`; `rsi` is kept.)
        a.g_movabs(r::R11, e.memo as u64);
        a.g_load(r::R8, r::R11, f(offset_of!(ConstructFast, caps)));
    }
    let made = a.new_label();
    let by_helper = a.new_label();
    a.p_alloc_object(
        super::compute_jit_layout(),
        e.layout.realm,
        if e.new_alloc.is_some() {
            by_helper
        } else {
            e.alloc_miss.unwrap_or(miss)
        },
    );
    // (`rcx`: the fresh object's heap slot.)
    if let Some(w) = e.new_way {
        a.g_store(RBP, w.key, r::RAX);
        a.g_store(RBP, w.cell, r::RCX);
    }
    // (A pre-initialised site's proof vouches for that path's checks of
    // the world outside the object too: only that path records it. The
    // guard is emitted once, outside any promoted loop, so no other copy
    // of it records the proof without them.)
    if e.pre_init.is_none() {
        record(a);
    }
    if let Some(alloc) = e.new_alloc {
        a.jmp(made);
        // The free list is empty: the allocation the call's sequence would
        // make (`rsi` kept), which may collect — before the activation,
        // as there. The captures' pointer is reloaded from the memo.
        a.bind(by_helper);
        a.g_mov(r::RDI, r::R15);
        a.g_movabs(r::RAX, alloc);
        a.call_rax();
        // Growing the heap (or collecting) moves every cell and bumps the
        // epoch, leaving the memo's captures' pointer stale: then miss (the
        // object just made is garbage, unobservable).
        a.g_movabs(r::R11, e.memo as u64);
        load_proto_epoch(a, r::R9);
        a.g_cmp_mem(r::R9, r::R11, f(offset_of!(ConstructFast, stamp)));
        a.g_jcc(cc::NE, miss);
        // Nothing moved, so the object's heap slot is where its index
        // says: the way holds it as the inline allocation's does — when no
        // incremental marking runs, as there (the fresh adds after it need
        // nothing from the write barrier).
        if let Some(w) = e.new_way {
            let skip = a.new_label();
            a.g_load(r::R9, r::R15, e.layout.realm);
            a.g_cmp_byte_imm(r::R9, super::compute_jit_layout().props.marking, 0);
            a.g_jcc(cc::NE, skip);
            a.p_fresh_cell(super::compute_jit_layout(), e.layout.realm);
            a.g_store(RBP, w.key, r::RAX);
            a.g_store(RBP, w.cell, r::RCX);
            a.bind(skip);
        }
        a.bind(made);
        a.g_movabs(r::R11, e.memo as u64);
        a.g_load(r::R8, r::R11, f(offset_of!(ConstructFast, caps)));
    }
    a.g_store(r::RBX, reg(this), r::RAX);
    Some(())
}

/// The sunk object's `this` (`emit_inline_new_this_made` for a site of
/// `super::sink`, `r11` the call site): no allocation. The memo vouches for
/// the record's prototype at this epoch; the stand-in goes into `this`, the
/// site's own register `preg` and the way of `this`, with its heap slot.
///
/// The stand-in and its heap slot come from the memo's copies
/// ([`super::sink::SinkMemo::cell_stamp`]) while they are of this epoch,
/// else from its word and a walk, which then refill them. With `proven` (the
/// site's [`ConstructProof`] holds: no Rust code ran since a full check of
/// this guard passed and recorded the proof, so the memo and its copies are
/// as that check found them) nothing is checked again. Keeps `r8` (the
/// captures' pointer, loaded from the record); `r11` ends as `e.memo`
/// (but under [`ctor_trim_enabled`], where nothing after needs it, it may
/// hold anything, and `r8` is the pointer it came in with).
fn emit_sunk_this(
    a: &mut X64Assembler,
    e: &InlineEmit<'_>,
    (memo, preg): (*const super::sink::SinkMemo, u16),
    this: u16,
    miss: Label,
    record: impl Fn(&mut X64Assembler),
    proven: bool,
) -> Option<()> {
    use super::sink::SinkMemo;
    use core::mem::offset_of;
    let reg = |x: u16| i32::from(x) * 8;
    let f = |o: usize| site_off(offset_of!(CallSite, fast) + o);
    let m = |o: usize| i32::try_from(o).ok();
    let have = a.new_label();
    let trim = ctor_trim_enabled();
    a.g_movabs(r::R9, memo as u64);
    if proven {
        a.g_load(r::RAX, r::R9, m(offset_of!(SinkMemo, standin))?);
        a.g_load(r::RCX, r::R9, m(offset_of!(SinkMemo, cell))?);
    } else {
        a.g_load(r::RSI, r::R11, f(offset_of!(ConstructFast, proto)));
        a.g_cmp_mem(r::RSI, r::R9, m(offset_of!(SinkMemo, proto))?);
        a.g_jcc(cc::NE, miss);
        load_proto_epoch(a, r::RSI);
        a.g_cmp_mem(r::RSI, r::R9, m(offset_of!(SinkMemo, stamp))?);
        a.g_jcc(cc::NE, miss);
        let fill = a.new_label();
        a.g_cmp_mem(r::RSI, r::R9, m(offset_of!(SinkMemo, cell_stamp))?);
        a.g_jcc(cc::NE, fill);
        a.g_load(r::RAX, r::R9, m(offset_of!(SinkMemo, standin))?);
        a.g_load(r::RCX, r::R9, m(offset_of!(SinkMemo, cell))?);
        // The copies' refill (once per epoch), out of line when it can be:
        // the stand-in's word (emptied by a compaction, which also bumps
        // the epoch), walked to its heap slot (a prototype that is no plain
        // shaped object is a miss: later sites may take the way as filled).
        let cold = a.cold_binds.is_none().then(|| a.cold_begin());
        if cold.is_none() {
            a.jmp(have);
        }
        a.bind(fill);
        a.g_load(r::RAX, r::R9, m(offset_of!(SinkMemo, word))?);
        a.g_load(r::RAX, r::RAX, 0);
        a.g_test(r::RAX);
        a.g_jcc(cc::E, miss);
        a.g_store(r::RBX, reg(this), r::RAX);
        a.p_walk_plain(
            super::compute_jit_layout(),
            e.layout.realm,
            (r::RBX, reg(this)),
            miss,
        );
        a.g_load(r::RAX, r::RBX, reg(this));
        a.g_movabs(r::R9, memo as u64);
        a.g_store(r::R9, m(offset_of!(SinkMemo, standin))?, r::RAX);
        a.g_store(r::R9, m(offset_of!(SinkMemo, cell))?, r::RCX);
        load_proto_epoch(a, r::RSI);
        a.g_store(r::R9, m(offset_of!(SinkMemo, cell_stamp))?, r::RSI);
        if trim {
            // (The walk clobbered the captures' pointer.)
            a.g_movabs(r::R11, e.memo as u64);
            a.g_load(r::R8, r::R11, f(offset_of!(ConstructFast, caps)));
        }
        a.jmp(have);
        if let Some(c) = cold {
            a.cold_end(c);
        }
    }
    a.bind(have);
    a.g_store(r::RBX, reg(this), r::RAX);
    a.g_store(r::RBX, reg(preg), r::RAX);
    // (The way of `this` holds what the register does: the stand-in.)
    if let Some(w) = e.new_way {
        a.g_store(RBP, w.key, r::RAX);
        a.g_store(RBP, w.cell, r::RCX);
    }
    // (Trimmed: `r8` still holds the captures' pointer it came in with.)
    if !trim {
        a.g_movabs(r::R11, e.memo as u64);
        a.g_load(r::R8, r::R11, f(offset_of!(ConstructFast, caps)));
    }
    record(a);
    Some(())
}

/// Emits an inlined call's materialization stub: called (by
/// [`X64Assembler::inline_frame_hook`]) with the call's activation pending,
/// it pushes the native-call header and the arguments (the caller's
/// registers `args`; `new_target` the register a `new`'s header records)
/// and bumps the depth counts exactly as [`emit_call`] does, records the
/// header and clears `pend`. Preserves every register.
pub(crate) fn emit_inline_stub(
    a: &mut X64Assembler,
    l: &CallLayout,
    s: &InlineSlots,
    args: &[u16],
    new_target: Option<u16>,
) -> Option<()> {
    let reg = |x: u16| i32::from(x) * 8;
    let hdr = |i: usize| i32::try_from(i * 8).ok();
    a.dbg_mark("stub");
    // push rax, rcx, rdx, r9, r10.
    a.raw(&[0x50, 0x51, 0x52, 0x41, 0x51, 0x41, 0x52]);
    if let Some(save) = s.save {
        // An inner level's: the outer activation, if still pending, first
        // (its stub preserves every register).
        let outer_done = a.new_label();
        a.g_cmp_store_zero_skip(save, outer_done);
        a.g_mem(false, &[0xff], 2, RBP, save); // call [rbp+save]
        a.g_store_imm32(RBP, save, 0);
        a.bind(outer_done);
    }
    a.g_load(r::R10, r::R15, l.stack);
    a.g_load(r::R9, r::R15, l.realm);
    a.g_load(r::RCX, r::R10, STACK_TOP);
    a.g_lea(r::RAX, r::RCX, hdr(FRAME_HEADER + args.len())?);
    a.g_load(r::RDX, r::R10, STACK_FRAMES);
    a.g_store(r::RCX, 0, r::RDX);
    a.g_load(r::RDX, RBP, s.callee);
    a.g_store(r::RCX, 8, r::RDX);
    a.g_load(r::RDX, r::R9, l.callee_len);
    a.g_store(r::RCX, 16, r::RDX);
    a.g_store_imm32(r::RCX, 24, argc_word(args.len(), new_target.is_some())?);
    if let Some(nt) = new_target {
        a.g_load(r::RDX, r::RBX, reg(nt));
        a.g_store(r::RCX, 32, r::RDX);
    }
    for (i, &ar) in args.iter().enumerate() {
        a.g_load(r::RDX, r::RBX, reg(ar));
        a.g_store(r::RCX, hdr(FRAME_HEADER + i)?, r::RDX);
    }
    a.g_store(r::R10, STACK_FRAMES, r::RCX);
    a.g_store(r::R10, STACK_TOP, r::RAX);
    a.g_inc_mem(r::R9, l.total_depth);
    a.g_store(RBP, s.hdr, r::RCX);
    a.g_store_imm32(RBP, s.pend, super::RECV_CACHE_EMPTY);
    // pop r10, r9, rdx, rcx, rax; ret.
    a.raw(&[0x41, 0x5a, 0x41, 0x59, 0x5a, 0x59, 0x58, 0xc3]);
    Some(())
}

/// Emits an inlined activation's end (`Op::InlineLeave`), or the end of one
/// a throw left (at the body's throw exit, where none may be active): a
/// pending one is dropped; a materialized one's header is popped and the
/// depth counts restored, as the call sequence does after its callee
/// returns. Preserves `rax`.
pub(crate) fn emit_inline_leave(a: &mut X64Assembler, l: &CallLayout, s: &InlineSlots) {
    a.dbg_mark("leave");
    if leave_cold(a) {
        return emit_inline_leave_cold(a, l, s);
    }
    let materialized = a.new_label();
    let done = a.new_label();
    if let Some(save) = s.save {
        // An inner level's: none active (only at the throw exit), pending
        // (`pend` back to what it held), or materialized (popped).
        let pending = a.new_label();
        let fin = a.new_label();
        a.g_load(r::RCX, RBP, save);
        a.g_cmp_imm(r::RCX, super::RECV_CACHE_EMPTY);
        a.g_jcc(cc::E, done);
        a.g_load(r::RDX, RBP, s.hdr);
        a.g_cmp_imm(r::RDX, super::RECV_CACHE_EMPTY);
        a.g_jcc(cc::E, pending);
        a.g_load(r::R10, r::R15, l.stack);
        a.g_store(r::R10, STACK_TOP, r::RDX);
        a.g_load(r::RDX, r::RDX, 0);
        a.g_store(r::R10, STACK_FRAMES, r::RDX);
        a.g_load(r::R9, r::R15, l.realm);
        a.g_dec_mem(r::R9, l.total_depth);
        a.g_store_imm32(RBP, s.hdr, super::RECV_CACHE_EMPTY);
        a.jmp(fin);
        a.bind(pending);
        let restore = a.new_label();
        a.g_test(r::RCX);
        a.g_jcc(cc::NE, restore);
        a.g_movabs(r::RCX, super::RECV_CACHE_EMPTY as u64);
        a.bind(restore);
        a.g_store(RBP, s.pend, r::RCX);
        a.bind(fin);
        a.g_store_imm32(RBP, save, super::RECV_CACHE_EMPTY);
        a.bind(done);
        return;
    }
    a.g_load(r::RCX, RBP, s.pend);
    a.g_cmp_imm(r::RCX, super::RECV_CACHE_EMPTY);
    a.g_jcc(cc::E, materialized);
    a.g_store_imm32(RBP, s.pend, super::RECV_CACHE_EMPTY);
    a.jmp(done);
    a.bind(materialized);
    a.g_load(r::RCX, RBP, s.hdr);
    a.g_cmp_imm(r::RCX, super::RECV_CACHE_EMPTY);
    a.g_jcc(cc::E, done);
    a.g_load(r::R10, r::R15, l.stack);
    a.g_store(r::R10, STACK_TOP, r::RCX);
    a.g_load(r::RDX, r::RCX, 0);
    a.g_store(r::R10, STACK_FRAMES, r::RDX);
    a.g_load(r::R9, r::R15, l.realm);
    a.g_dec_mem(r::R9, l.total_depth);
    a.g_store_imm32(RBP, s.hdr, super::RECV_CACHE_EMPTY);
    a.bind(done);
}

/// Whether an inlined activation's end has what its common case skips — a
/// materialized activation's pop, a pending one's drop — out of line, so
/// that case runs straight through with no taken branch
/// (`KATAAN_JIT_LEAVECOLD=0` disables). Read once.
fn leave_cold_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LEAVECOLD").is_none_or(|v| v != "0"))
}

/// [`leave_cold_enabled`], for an end emitted in the main stream (not in a
/// cold region or the out-of-line tail, which stay as they were).
fn leave_cold(a: &X64Assembler) -> bool {
    leave_cold_enabled() && a.cold_binds.is_none() && !a.ool_tail
}

/// Whether an inlined call's guard has its limit checks — made only by the
/// first guard to run since a call (or the prologue), a few in a hundred —
/// out of line, so a guard that finds them made runs straight on
/// (`KATAAN_JIT_LIMCOLD=0` disables). Read once.
fn lim_cold_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LIMCOLD").is_none_or(|v| v != "0"))
}

/// [`lim_cold_enabled`], for a guard emitted in the main stream.
fn lim_cold(a: &X64Assembler) -> bool {
    lim_cold_enabled() && a.cold_binds.is_none() && !a.ool_tail
}

/// `cmp qword [rbp + d], RECV_CACHE_EMPTY`.
fn cmp_empty(a: &mut X64Assembler, d: i32) {
    a.g_mem(true, &[0x83], 7, RBP, d);
    a.code.push(0xff);
}

/// A materialized inlined activation's pop ([`emit_inline_leave`]): its
/// header (at `s.hdr`) off the stack, one activation fewer, `hdr` emptied.
/// Clobbers `rcx`, `rdx`, `r9`, `r10`.
fn emit_leave_pop(a: &mut X64Assembler, l: &CallLayout, s: &InlineSlots) {
    a.g_load(r::RCX, RBP, s.hdr);
    a.g_load(r::R10, r::R15, l.stack);
    a.g_store(r::R10, STACK_TOP, r::RCX);
    a.g_load(r::RDX, r::RCX, 0);
    a.g_store(r::R10, STACK_FRAMES, r::RDX);
    a.g_load(r::R9, r::R15, l.realm);
    a.g_dec_mem(r::R9, l.total_depth);
    a.g_store_imm32(RBP, s.hdr, super::RECV_CACHE_EMPTY);
}

/// `rcx` (what an inner level's `save` held: an outer activation's stub,
/// or `0`) as `pend` takes it back: `0` becomes `RECV_CACHE_EMPTY`, with no
/// branch. Clobbers `rdx`.
fn save_to_pend(a: &mut X64Assembler) {
    a.raw(&[0x48, 0x83, 0xf9, 0x01]); // cmp rcx, 1 (CF: rcx == 0)
    a.raw(&[0x48, 0x19, 0xd2]); // sbb rdx, rdx
    a.raw(&[0x48, 0x09, 0xd1]); // or rcx, rdx
}

/// [`emit_inline_leave`] with what its common case — an activation neither
/// pending nor materialized (a lazily pending one's guard left `pend`
/// alone), or an inner level's pending one — skips out of line
/// ([`leave_cold_enabled`]): the same states, the same work.
fn emit_inline_leave_cold(a: &mut X64Assembler, l: &CallLayout, s: &InlineSlots) {
    let done = a.new_label();
    let popped = a.new_label();
    if let Some(save) = s.save {
        // An inner level's: none active (only at the throw exit), pending
        // (`pend` back to what it held), or materialized (popped).
        let fin = a.new_label();
        a.g_load(r::RCX, RBP, save);
        a.g_cmp_imm(r::RCX, super::RECV_CACHE_EMPTY);
        a.g_jcc(cc::E, done);
        cmp_empty(a, s.hdr);
        a.g_jcc(cc::NE, popped);
        save_to_pend(a);
        a.g_store(RBP, s.pend, r::RCX);
        a.bind(fin);
        a.g_store_imm32(RBP, save, super::RECV_CACHE_EMPTY);
        let cold = a.cold_begin_after();
        a.bind(popped);
        emit_leave_pop(a, l, s);
        a.jmp(fin);
        a.cold_end(cold);
        a.bind(done);
        return;
    }
    let pending = a.new_label();
    cmp_empty(a, s.pend);
    a.g_jcc(cc::NE, pending);
    cmp_empty(a, s.hdr);
    a.g_jcc(cc::NE, popped);
    let cold = a.cold_begin_after();
    a.bind(pending);
    a.g_store_imm32(RBP, s.pend, super::RECV_CACHE_EMPTY);
    a.jmp(done);
    a.bind(popped);
    emit_leave_pop(a, l, s);
    a.jmp(done);
    a.cold_end(cold);
    a.bind(done);
}

/// [`emit_inline_leave`] for a plainly lazy activation ([`PlainLazy`]) whose
/// window no call sequence left pending across its call: the marker is
/// empty here (every `call` that set it ran the stub, which empties it),
/// so the activation was either never made pending (nothing to do) or
/// materialized (its header popped as [`emit_inline_leave`] pops it; an
/// inner level's `save` emptied, as it is when not active). Preserves
/// `rax`.
pub(crate) fn emit_inline_leave_plain(a: &mut X64Assembler, l: &CallLayout, s: &InlineSlots) {
    a.dbg_mark("leave-l");
    let done = a.new_label();
    a.g_mem(true, &[0x83], 7, RBP, s.hdr); // cmp qword [rbp+hdr], -1
    a.code.push(0xff);
    if leave_cold(a) {
        // (The pop out of line: the activation is rarely materialized.)
        let popped = a.new_label();
        a.g_jcc(cc::NE, popped);
        let cold = a.cold_begin_after();
        a.bind(popped);
        emit_leave_pop(a, l, s);
        if let Some(save) = s.save {
            a.g_store_imm32(RBP, save, super::RECV_CACHE_EMPTY);
        }
        a.jmp(done);
        a.cold_end(cold);
        a.bind(done);
        return;
    }
    a.g_jcc(cc::E, done);
    a.g_load(r::RCX, RBP, s.hdr);
    a.g_load(r::R10, r::R15, l.stack);
    a.g_store(r::R10, STACK_TOP, r::RCX);
    a.g_load(r::RDX, r::RCX, 0);
    a.g_store(r::R10, STACK_FRAMES, r::RDX);
    a.g_load(r::R9, r::R15, l.realm);
    a.g_dec_mem(r::R9, l.total_depth);
    a.g_store_imm32(RBP, s.hdr, super::RECV_CACHE_EMPTY);
    if let Some(save) = s.save {
        a.g_store_imm32(RBP, save, super::RECV_CACHE_EMPTY);
    }
    a.bind(done);
}

/// [`emit_inline_leave`] in a speculative loop's fast version, which makes
/// no call: the activation its guard made pending is still pending (only a
/// call materializes one), so it is dropped — `pend` emptied, or for an
/// inner level's given back what it held when the guard hit (the outer
/// activation's stub, or `0` when that one was materialized before the loop
/// was entered, which leaves none pending), its `save` emptied.
pub(crate) fn emit_inline_leave_pending(a: &mut X64Assembler, s: &InlineSlots) {
    a.dbg_mark("leave-p");
    if let Some(save) = s.save {
        let restore = a.new_label();
        a.g_load(r::RCX, RBP, save);
        a.g_test(r::RCX);
        a.g_jcc(cc::NE, restore);
        a.g_movabs(r::RCX, super::RECV_CACHE_EMPTY as u64);
        a.bind(restore);
        a.g_store(RBP, s.pend, r::RCX);
        a.g_store_imm32(RBP, save, super::RECV_CACHE_EMPTY);
    } else {
        a.g_store_imm32(RBP, s.pend, super::RECV_CACHE_EMPTY);
    }
}

impl X64Assembler {
    /// Makes every later `call` first run a pending inlined activation's
    /// materialization stub, whose address is in `[rbp + slot]` (`None`: no
    /// hook), and the frame prologue empty the slots `clear`.
    pub(crate) fn set_inline_pend(&mut self, slot: Option<i32>, clear: alloc::vec::Vec<i32>) {
        self.inline_pend = slot;
        self.inline_clear = clear;
    }

    /// Before Rust code runs in a body a headerless call may enter (or a
    /// call sequence pushes a native-call header): a headerless activation
    /// not counted yet counts itself (see [`HIDDEN_BYTE`]), out of line.
    /// Changes no register (the flags it does).
    pub(crate) fn hidden_hook(&mut self) {
        let Some((realm, hl)) = self.hidden_lazy else {
            return;
        };
        let count = self.new_label();
        let back = self.new_label();
        self.g_cmp_byte_imm(RBP, HIDDEN_BYTE, HIDDEN_UNCOUNTED);
        self.g_jcc(cc::E, count);
        self.bind(back);
        let cold = self.cold_begin_after();
        self.bind(count);
        self.code.push(0x50); // push rax
        self.g_load(r::RAX, r::R15, realm);
        self.g_mem(false, &[0xff], 0, r::RAX, hl + 4); // inc dword: one more hidden
        self.code.push(0x58); // pop rax
        self.g_store_byte_imm(RBP, HIDDEN_BYTE, HIDDEN_COUNTED);
        self.jmp(back);
        self.cold_end(cold);
    }

    /// At the body's epilogue (`rax` its result, kept): a headerless
    /// activation that counted itself ([`hidden_hook`](Self::hidden_hook))
    /// takes the count back. Changes no register but `r11` (and the flags).
    pub(crate) fn hidden_unhook(&mut self) {
        let Some((realm, hl)) = self.hidden_lazy else {
            return;
        };
        let uncount = self.new_label();
        let back = self.new_label();
        self.g_cmp_byte_imm(RBP, HIDDEN_BYTE, HIDDEN_COUNTED);
        self.g_jcc(cc::E, uncount);
        self.bind(back);
        let cold = self.cold_begin_after();
        self.bind(uncount);
        self.g_load(r::R11, r::R15, realm);
        self.g_mem(false, &[0xff], 1, r::R11, hl + 4); // dec dword
        self.jmp(back);
        self.cold_end(cold);
    }

    /// Before a `call` in a body that inlines calls: `if [rbp + pend] !=
    /// empty { call [rbp + pend] }` (see [`emit_inline_guard`]). Changes no
    /// register.
    pub(crate) fn inline_frame_hook(&mut self) {
        // (Lazily pending activations are pending from here: their
        // markers first, outermost first, `rax` kept.)
        if !self.lazy_pend.is_empty() {
            for (x, d) in self.lazy_args.clone() {
                self.movsd_mem_x(d, x);
            }
            let levels: alloc::vec::Vec<LazyPend> = self.lazy_pend.clone();
            self.lazy_pend_store(&levels);
        }
        self.plain_lazy_store();
        if let Some(d) = self.inline_pend {
            // cmp qword [rbp+d], -1 ; je past ; call qword [rbp+d] ; past:
            self.g_mem(true, &[0x83], 7, RBP, d);
            self.code.push(0xff);
            self.code.extend_from_slice(&[0x74, 0x00]);
            let at = self.code.len();
            self.g_mem(false, &[0xff], 2, RBP, d);
            // (The call's length: 4 or 7 bytes, by its displacement's.)
            self.code[at - 1] = u8::try_from(self.code.len() - at).unwrap_or(0);
        }
    }

    /// Makes the code emitted next lie in one more (inner) plainly lazy
    /// activation (see [`PlainLazy`]).
    pub(crate) fn push_plain_lazy(&mut self, p: PlainLazy) {
        self.plain_lazy.push(p);
    }

    /// Keeps only the outermost `n` plainly lazy activations of the code
    /// emitted next (`0`: none).
    pub(crate) fn truncate_plain_lazy(&mut self, n: usize) {
        self.plain_lazy.truncate(n);
    }

    /// The plainly lazy activations the code emitted next lies in (an
    /// out-of-line stub of an op emitted now takes them along:
    /// [`set_plain_lazy`](Self::set_plain_lazy)).
    pub(crate) fn plain_lazy_now(&self) -> alloc::vec::Vec<PlainLazy> {
        self.plain_lazy.clone()
    }

    /// Makes the code emitted next lie in the plainly lazy activations
    /// `levels` (an out-of-line stub's op's, [`plain_lazy_now`]).
    pub(crate) fn set_plain_lazy(&mut self, levels: alloc::vec::Vec<PlainLazy>) {
        self.plain_lazy = levels;
    }

    /// Whether the innermost plainly lazy activation's window had a call
    /// sequence leave the activations pending across its call (its leave
    /// then may find the marker set: [`emit_inline_leave`], not
    /// [`emit_inline_leave_plain`]). Pops it.
    pub(crate) fn pop_plain_lazy(&mut self) -> Option<PlainLazy> {
        self.plain_lazy.pop()
    }

    /// Before Rust code runs in plainly lazy activations (a `call`, or a
    /// call sequence's test of the marker): makes pending, as their guards
    /// would have, the ones not yet materialized — every register kept
    /// (the flags are not). Materialization goes outermost first, so the
    /// materialized ones (`hdr` set) are the outermost few: from the first
    /// that is not, each level's `pend` (shared: the innermost stub wins)
    /// is its stub, an inner level's `save` the enclosing one's stub, or
    /// `0` when that one is materialized. Nothing when the innermost one
    /// is materialized already (all are).
    pub(crate) fn plain_lazy_store(&mut self) {
        self.plain_lazy_store_with(None);
    }

    /// [`plain_lazy_store`](Self::plain_lazy_store), clobbering `scratch`
    /// (when given, a free register) instead of saving and restoring `rax`
    /// around its use.
    pub(crate) fn plain_lazy_store_with(&mut self, scratch: Option<u8>) {
        self.plain_lazy_store_marked(scratch, None);
    }

    /// [`plain_lazy_store_with`](Self::plain_lazy_store_with), going on at
    /// `marked` (when given, with a `scratch` register) instead of after
    /// the store when it set the innermost activation's marker.
    pub(crate) fn plain_lazy_store_marked(&mut self, scratch: Option<u8>, marked: Option<Label>) {
        let marked = marked.filter(|_| scratch.is_some());
        let levels = self.plain_lazy.clone();
        let n = levels.len();
        if n == 0 {
            return;
        }
        let tmp = scratch.unwrap_or(r::RAX);
        let done = self.new_label();
        if scratch.is_none() {
            self.code.push(0x50); // push rax
        }
        // cmp qword [rbp + hdr], -1 (`RECV_CACHE_EMPTY`)
        let hdr_empty = |a: &mut Self, d: i32| {
            a.g_mem(true, &[0x83], 7, RBP, d);
            a.code.push(0xff);
        };
        hdr_empty(self, levels[n - 1].hdr);
        self.g_jcc(cc::NE, done);
        let starts: alloc::vec::Vec<Label> = (0..n).map(|_| self.new_label()).collect();
        for k in (0..n - 1).rev() {
            hdr_empty(self, levels[k].hdr);
            self.g_jcc(cc::NE, starts[k + 1]);
        }
        for (j, &start) in starts.iter().enumerate() {
            self.bind(start);
            for k in j..n {
                if let Some(save) = levels[k].save {
                    if k == j {
                        self.g_store_imm32(RBP, save, 0);
                    } else {
                        self.g_lea_label(tmp, levels[k - 1].stub);
                        self.g_store(RBP, save, tmp);
                    }
                }
            }
            self.g_lea_label(tmp, levels[n - 1].stub);
            self.g_store(RBP, levels[n - 1].pend, tmp);
            self.jmp(marked.unwrap_or(done));
        }
        self.bind(done);
        if scratch.is_none() {
            self.code.push(0x58); // pop rax
        }
        self.last_store = None;
    }

    /// Marks every open plainly lazy activation as having had a call
    /// sequence leave it pending across its call (see [`PlainLazy::seq`]).
    pub(crate) fn plain_lazy_seq(&mut self) {
        for p in &mut self.plain_lazy {
            p.seq = true;
        }
    }

    /// Makes the code emitted next lie in one more (inner) lazily pending
    /// activation (see the `lazy_pend` field), with its arguments still in
    /// SSE registers (`(xmm, register-file disp)`, see the `lazy_args`
    /// field).
    pub(crate) fn push_lazy_pend(&mut self, p: LazyPend, args: &[(u8, i32)]) {
        self.lazy_pend.push(p);
        self.lazy_args.extend_from_slice(args);
        self.lazy_args_at.push(args.len());
    }

    /// Keeps only the outermost `n` lazily pending activations of the code
    /// emitted next (`0`: none).
    pub(crate) fn truncate_lazy_pend(&mut self, n: usize) {
        while self.lazy_pend.len() > n {
            self.lazy_pend.pop();
            let k = self.lazy_args_at.pop().unwrap_or(0);
            let len = self.lazy_args.len().saturating_sub(k);
            self.lazy_args.truncate(len);
        }
    }

    /// Per lazily pending activation of `levels` (outermost first), as its
    /// guard would have left it made pending: `[rbp + d] = &stub`, an inner
    /// level's `save` first set to the enclosing level's stub — every
    /// register and the flags kept (`push rax; lea rax, [rip + stub]; mov
    /// [rbp + d], rax; pop rax`). With `copy` (`(from, to)`), the
    /// activation's callee value first, from a run-proved guard's slot into
    /// the callee slot (`numeric::plan_run_proofs`).
    pub(crate) fn lazy_pend_store(&mut self, levels: &[LazyPend]) {
        self.code.push(0x50);
        let mut outer: Option<Label> = None;
        for &(stub, d, copy, save) in levels {
            if let Some((from, to)) = copy {
                self.g_load(r::RAX, RBP, from);
                self.g_store(RBP, to, r::RAX);
            }
            if let (Some(save), Some(o)) = (save, outer) {
                self.g_lea_label(r::RAX, o);
                self.g_store(RBP, save, r::RAX);
            }
            self.g_lea_label(r::RAX, stub);
            self.g_store(RBP, d, r::RAX);
            outer = Some(stub);
        }
        self.code.push(0x58);
    }

    /// `cmp qword [rbp+disp], 0; je skip`.
    fn g_cmp_store_zero_skip(&mut self, disp: i32, skip: Label) {
        self.g_mem(true, &[0x83], 7, RBP, disp);
        self.code.push(0x00);
        self.g_jcc(cc::E, skip);
    }

    /// `lea reg, [rip + label]`.
    pub(crate) fn g_lea_label(&mut self, reg: u8, label: Label) {
        self.code.push(0x48 | ((reg >> 3) & 1) << 2);
        self.code.push(0x8d);
        self.code.push(0x05 | ((reg & 7) << 3));
        self.emit_rel32(label);
    }
}
