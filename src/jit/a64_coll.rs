//! The aarch64 baseline body's `Map`/`Set` method calls with no call: the
//! x86-64 tier's inline lookup and update (`coll`: `X64Assembler::
//! coll_lookup` / `coll_update`, see that module's docs for what each step
//! relies on) for `m.get(k)`, `m.has(k)` / `s.has(k)`, `m.set(k, v)`,
//! `s.add(k)` and `.delete(k)`, under the same site proof (`CollProof`,
//! remade by `jit_helper_str_proof` while the site may still try).
//!
//! On a strong collection of the proof's kind with the default
//! `[[Prototype]]` (so no own property): a collection without a hash index
//! and with at most `COLL_SCAN_MAX` entries is scanned (an entry whose key
//! has the key's very bits, `-0` as `+0`; a String key held in its node
//! compared with each String entry by its text); one with an index is
//! probed in line as `Realm::coll_probe_lean` probes it (a Number key, not
//! a NaN, or a String key held in its node, hashed as
//! `Realm::collection_key_hash` does). An update then does what
//! `Realm::collection_set` / `collection_delete` do: a found entry's value
//! replaced (`set`), left (`add`) or made a tombstone (`delete`); a missing
//! key appended in the entries' spare capacity (and, for an indexed
//! collection, indexed at the empty slot the probe ended on when the index
//! need not grow), each write only when the write barrier has nothing to do
//! for it. Anything else goes to the out-of-line probe or write
//! (`jit_helper_coll_lookup` / `jit_helper_coll_write`, which run no code),
//! whose miss is the site's lean helper and then the interpreter's call,
//! with nothing done.
//!
//! A body with a `get` after a `has` (or a `set` after a `get`) of one key
//! register keeps x86-64's lookup memo in its frame ([`MEMO_RECV`]): a
//! lookup on a `Map` notes its receiver, key and entry, and the later site
//! answers from it (or updates that entry in place) with no scan or probe.

use super::Label;
use super::a64::{A64Assembler, Cond, Shift};
use super::a64_generic::{CTX, Helpers, Layout, QNAN_R, REGS, slot};
use super::coll::CollWrite;
use crate::nanbox::NanBox;

/// The collection layout the inline paths read (from the shared probes:
/// `coll::coll_layout`, the index's and the rope node's layouts).
#[derive(Clone, Copy)]
pub(crate) struct CollA64 {
    pub c: super::coll::CollLayout,
    /// `Realm`-relative: the running realm's collection tag byte.
    pub coll_tag: i32,
    /// Index-relative: its slot buffer's pointer and slot count words, when
    /// an indexed collection is probed in line; and its `used` / `gone`
    /// counts.
    pub index_slots: Option<(i32, i32)>,
    pub index_counts: (i32, i32),
    /// Whether an indexed `set` / `add` inserts in line, and whether an
    /// update a scan does not serve goes to `jit_helper_coll_write`.
    pub insert: bool,
    pub write: bool,
    /// A `Cell::Str`'s tag and rope pointer; the rope node layout.
    pub cell_str_disc: u8,
    pub off_str_rope: i32,
    pub rope: crate::rope::RopeLayout,
    /// `MethodSite`-relative: its `CollProof`'s `stamp`, `ptr`, `method`,
    /// `is_set`, `tries`.
    pub site: [i32; 5],
    /// The prototype epoch's address.
    pub proto_epoch: u64,
}

impl CollA64 {
    /// The process's layout, or `None` when an entry is not the two words
    /// the code indexes by (`entries + 16 * i`).
    pub(crate) fn probe() -> Option<Self> {
        let c = *super::coll::coll_layout();
        if c.entry_size != 16 {
            return None;
        }
        let jl = super::compute_jit_layout();
        let small = |v: usize| i32::try_from(v).ok();
        let index_slots = match crate::realm::jit_coll_index_layout() {
            Some((p, n)) if super::coll::hash_enabled() => Some((small(p)?, small(n)?)),
            _ => None,
        };
        let (used, gone) = crate::realm::jit_coll_index_counts();
        Some(Self {
            c,
            coll_tag: jl.props.coll_tag,
            index_slots,
            index_counts: (small(used)?, small(gone)?),
            insert: super::coll::insert_enabled(),
            write: super::coll::write_enabled(),
            cell_str_disc: jl.cell_str_disc,
            off_str_rope: jl.off_str_rope,
            rope: jl.rope,
            site: super::MethodSite::coll_offsets(),
            proto_epoch: crate::object::proto_epoch_addr() as u64,
        })
    }
}

/// What an inline call does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// `get` (`true`) or `has`.
    Lookup(bool),
    /// `set`, `add` or `delete`.
    Write(CollWrite),
}

impl Kind {
    /// The inline call `key(args)` makes, with its key and value registers
    /// (`set`'s value; else the key).
    pub(super) fn of(key: &str, args: &[crate::nbvm::Reg]) -> Option<(Self, u16, u16)> {
        match (key, args) {
            ("get", &[k]) => Some((Kind::Lookup(true), k, k)),
            ("has", &[k]) => Some((Kind::Lookup(false), k, k)),
            ("set", &[k, v]) => Some((Kind::Write(CollWrite::MapSet), k, v)),
            ("add", &[k]) => Some((Kind::Write(CollWrite::SetAdd), k, k)),
            ("delete", &[k]) => Some((Kind::Write(CollWrite::Delete), k, k)),
            _ => None,
        }
    }
}

/// The receiver's arena slot (live through the inline paths).
const S: u8 = 14;
/// The key's bits (`-0` as `+0`).
const K: u8 = 5;
/// The entry found (scan cursor), and the entries left to scan.
const E: u8 = 6;
const N: u8 = 7;
/// The collection's index.
const IX: u8 = 8;
/// The heap arena's slot pointer and length.
const HP: u8 = 12;
const HL: u8 = 13;
/// A String key's rope node.
const KN: u8 = 15;
/// The hash probe's folded hash bits, slot position, mask and slot buffer.
const H32: u8 = 2;
const POS: u8 = 3;
const MASK: u8 = 4;
const SLOTS: u8 = 1;

/// The body's `Map` lookup memo (`coll::CollMemo`), `fp`-relative: the
/// receiver's bits (`0`, which no collection's are, while empty), the key's
/// bits as the program passed them and the entry found (`0`: none has the
/// key). The receiver word is emptied at every entry and after every call
/// (`A64Assembler::clear_after_calls`): only Rust code, behind a call, can
/// reallocate a collection's entries, index it, free or reuse its slot or
/// change its `[[Prototype]]`; the inline writes empty it themselves.
pub(super) const MEMO_RECV: i64 = 48;
const MEMO_KEY: i64 = 56;
const MEMO_ENTRY: i64 = 64;

/// `NanBox::handle(0)`: a value is a heap handle iff it is, unsigned, at
/// least this.
const FLOOR: u64 = NanBox::handle(0).to_bits();

/// `x11` = the realm, `HP` / `HL` = its arena.
fn arena(a: &mut A64Assembler, l: &Layout) {
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(HP, 11, i64::from(l.heap_ptr));
    a.ldr(HL, 11, i64::from(l.heap_len));
}

/// `dst` = the arena slot of the (rooted) heap handle in `src`, else (its
/// index out of bounds) to `miss`. Needs [`arena`]; clobbers `scratch`.
fn walk(a: &mut A64Assembler, l: &Layout, (src, dst, scratch): (u8, u8, u8), miss: Label) {
    a.mov_w(dst, src);
    a.cmp(dst, HL);
    a.b_cond(Cond::Hs, miss);
    a.mov_imm(scratch, l.stride as u64);
    a.mul(dst, dst, scratch);
    a.add(dst, dst, HP);
}

/// To `miss` unless storing the value in `v` into the cell whose slot is
/// `cont` needs nothing from the write barrier (`Realm::write_barrier`, as
/// the x86-64 tier's `p_barrier_check`): a non-handle value, or no
/// incremental marking running and either a young container, one its next
/// minor collection rescans whole, or an old target. Needs [`arena`]
/// (`HP` / `HL`); clobbers `x9..x11`.
pub(super) fn barrier(a: &mut A64Assembler, l: &Layout, (v, cont): (u8, u8), miss: Label) {
    let done = a.new_label();
    let old = crate::gc::OLD_AGE;
    a.mov_imm(10, FLOOR);
    a.cmp(v, 10);
    a.b_cond(Cond::Lo, done);
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(l.marking));
    a.cbnz(10, miss);
    a.ldrb(10, cont, i64::from(l.off_slot_age));
    a.cmp_imm(10, i64::from(old));
    a.b_cond(Cond::Lo, done);
    a.ldrb(10, cont, i64::from(l.off_slot_dirty));
    a.mov_imm(9, u64::from(crate::heap::JIT_DIRTY_WHOLE));
    a.tst(10, 9);
    a.b_cond(Cond::Ne, done);
    // The target (rooted: the value being stored): its age.
    walk(a, l, (v, 9, 10), miss);
    a.ldrb(10, 9, i64::from(l.off_slot_age));
    a.cmp_imm(10, i64::from(old));
    a.b_cond(Cond::Lo, miss);
    a.bind(done);
}

/// The inline call (see the module docs) at a `CallMethod` site whose
/// method site is at `ms`, its registers `(recv, key, val, dst)`: entered
/// with `x14` the receiver's slot (a `Map`/`Set` cell, its tag checked),
/// `x11` the realm and `x12` / `x13` the arena, as the body's walk leaves
/// them. The result stored to `dst` and on to `after`; anything not served
/// to `lean` (the site's lean helper), with nothing done. `memo`: when the
/// body keeps the lookup memo ([`MEMO_RECV`]), how this site uses it
/// (`coll::MEMO_CHECK` / `MEMO_FILL`; any write empties it). `callee`: at
/// a `CallWithMethod` site, the register of the method already read, which
/// must be the proof's built-in itself (then any strong collection of its
/// kind is served, a subclass instance's too: the lookup is not the
/// call's).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit(
    a: &mut A64Assembler,
    l: &Layout,
    c: &CollA64,
    h: &Helpers,
    kind: Kind,
    (callee, recv, key, val, dst): (Option<u16>, u16, u16, u16, u16),
    ms: u64,
    (lean, after): (Label, Label),
    memo: Option<u8>,
) {
    let cl = &c.c;
    let [stamp, ptr, method, is_set, tries] = c.site.map(i64::from);
    let checked = a.new_label();
    let retry = a.new_label();
    let stale = a.new_label();
    let probe = a.new_label();
    let found = a.new_label();
    let absent = a.new_label();
    let hashed = a.new_label();
    let w = match kind {
        Kind::Write(w) => Some(w),
        Kind::Lookup(_) => None,
    };
    // The run: hosted, with default-prototype records.
    a.ldrb(10, CTX, i64::from(l.hosted));
    a.cbz(10, lean);
    a.ldrb(10, 11, i64::from(l.tagless));
    a.cbnz(10, lean);
    a.b(checked);
    // (After a proof was made: the receiver walked again.)
    a.bind(retry);
    a.ldr(9, REGS, slot(recv));
    a.mov_imm(10, FLOOR);
    a.cmp(9, 10);
    a.b_cond(Cond::Lo, lean);
    arena(a, l);
    walk(a, l, (9, S, 10), lean);
    a.ldrb(10, S, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(cl.disc));
    a.b_cond(Cond::Ne, lean);
    a.bind(checked);
    // A strong collection (with the default `[[Prototype]]` unless the
    // method was read) ...
    a.ldrb(10, S, i64::from(cl.is_weak));
    a.cbnz(10, lean);
    if callee.is_none() {
        a.ldrb(10, 11, i64::from(c.coll_tag));
        a.ldrb(9, S, i64::from(cl.default_proto));
        a.cmp(10, 9);
        a.b_cond(Cond::Ne, lean);
    }
    a.mov_imm(0, ms);
    if let Some(f) = callee {
        // ... the method read the built-in the proof names (else a proof
        // of this epoch is the answer, another method; a stale one is made
        // again) ...
        let proven = a.new_label();
        a.ldr(9, REGS, slot(f));
        a.ldr(10, 0, method);
        a.cmp(9, 10);
        a.b_cond(Cond::Eq, proven);
        a.mov_imm(10, c.proto_epoch);
        a.ldr(10, 10, 0);
        a.ldr(9, 0, stamp);
        a.cmp(10, 9);
        a.b_cond(Cond::Ne, stale);
        a.b(lean);
        a.bind(proven);
    } else {
        // ... under the proof, at the current epoch, with the built-in
        // still in the prototype's slot ...
        a.mov_imm(10, c.proto_epoch);
        a.ldr(10, 10, 0);
        a.ldr(9, 0, stamp);
        a.cmp(10, 9);
        a.b_cond(Cond::Ne, stale);
        a.ldr(9, 0, ptr);
        a.ldr(9, 9, 0);
        a.ldr(10, 0, method);
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, lean);
    }
    // ... of the receiver's kind (a method read of the other kind is the
    // call's `TypeError`).
    a.ldrb(10, S, i64::from(cl.is_set));
    a.ldr(9, 0, is_set);
    a.cmp(10, 9);
    a.b_cond(Cond::Ne, if callee.is_some() { lean } else { stale });
    // The memo's answer, under the proof of `Map` kind (the receiver's): a
    // lookup's, or the entry a `set` updates in place.
    let use_memo = |flag: u8| memo.is_some_and(|m| m & flag != 0);
    let check = use_memo(super::coll::MEMO_CHECK)
        && matches!(kind, Kind::Lookup(_) | Kind::Write(CollWrite::MapSet));
    if check {
        let miss = a.new_label();
        a.cbnz(9, miss);
        a.ldr(9, REGS, slot(recv));
        a.ldr(10, super::a64::FP, MEMO_RECV);
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, miss);
        a.ldr(9, REGS, slot(key));
        a.ldr(10, super::a64::FP, MEMO_KEY);
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, miss);
        a.ldr(E, super::a64::FP, MEMO_ENTRY);
        if w.is_none() {
            a.cbz(E, absent);
        }
        a.cbnz(E, found);
        a.bind(miss);
    }
    // (A change to any collection's entries empties the memo.)
    if memo.is_some() && w.is_some() {
        a.str(super::a64::ZR, super::a64::FP, MEMO_RECV);
    }
    // The key's bits, `-0` as `+0`.
    a.ldr(K, REGS, slot(key));
    a.mov_imm(10, NanBox::number(-0.0).to_bits());
    a.cmp(K, 10);
    a.mov_imm(10, NanBox::number(0.0).to_bits());
    a.csel(K, 10, K, Cond::Eq);
    // An indexed collection: probed in line (a `delete`, or with no
    // layout, out of line); else a scan of at most `COLL_SCAN_MAX`.
    let indexed = match (c.index_slots, w) {
        (None, _) | (_, Some(CollWrite::Delete)) => probe,
        (Some(_), Some(_)) if !c.insert => probe,
        _ => hashed,
    };
    a.ldr(10, S, i64::from(cl.index));
    a.cbnz(10, indexed);
    a.ldr(N, S, i64::from(cl.entries_len));
    a.cmp_imm(N, crate::realm::COLL_SCAN_MAX as i64);
    a.b_cond(Cond::Hi, probe);
    a.ldr(E, S, i64::from(cl.entries_ptr));
    scan(a, l, c, (found, absent, probe));
    a.b(absent);
    // The answers.
    let result = |a: &mut A64Assembler, bits: u64| {
        a.mov_imm(0, bits);
        a.str(0, REGS, slot(dst));
        a.b(after);
    };
    let this = |a: &mut A64Assembler| {
        a.ldr(0, REGS, slot(recv));
        a.str(0, REGS, slot(dst));
        a.b(after);
    };
    let (true_bits, false_bits) = (
        NanBox::boolean(true).to_bits(),
        NanBox::boolean(false).to_bits(),
    );
    match kind {
        Kind::Lookup(get) => {
            if indexed == hashed {
                a.bind(hashed);
                hash_probe(a, l, c, (found, absent, probe));
            }
            // A lookup's answer noted in the memo (the entry, or `0`), for
            // a `Map`.
            let fill = use_memo(super::coll::MEMO_FILL);
            let note = |a: &mut A64Assembler, entry: u8| {
                let skip = a.new_label();
                a.mov_imm(10, ms);
                a.ldr(9, 10, is_set);
                a.cbnz(9, skip);
                a.ldr(9, REGS, slot(recv));
                a.str(9, super::a64::FP, MEMO_RECV);
                a.ldr(9, REGS, slot(key));
                a.str(9, super::a64::FP, MEMO_KEY);
                a.str(entry, super::a64::FP, MEMO_ENTRY);
                a.bind(skip);
            };
            a.bind(absent);
            if fill {
                note(a, super::a64::ZR);
            }
            result(
                a,
                if get {
                    NanBox::undefined().to_bits()
                } else {
                    false_bits
                },
            );
            a.bind(found);
            if fill {
                note(a, E);
            }
            if get {
                a.ldr(0, E, i64::from(cl.entry_val));
                a.str(0, REGS, slot(dst));
                a.b(after);
            } else {
                result(a, true_bits);
            }
            // The helper's probe: `Map.get` (0), `Map.has` (1), `Set.has`
            // (2), the proof's kind plus one for a `has`.
            a.bind(probe);
            a.mov(0, CTX);
            a.ldr(1, REGS, slot(recv));
            a.ldr(2, REGS, slot(key));
            a.mov_imm(10, ms);
            a.ldr(3, 10, is_set);
            a.add_imm(3, 3, i64::from(!get));
            a.call_abs(h.coll_lookup);
        }
        Kind::Write(w) => {
            let set = w == CollWrite::MapSet;
            if indexed == hashed {
                // Nothing for the barrier first (an append the barrier has
                // work for is the helper's at once), then the probe; a key
                // it lacks appended and indexed.
                let ins = a.new_label();
                a.bind(hashed);
                if set {
                    a.ldr(1, REGS, slot(val));
                    barrier(a, l, (1, S), probe);
                }
                barrier(a, l, (K, S), probe);
                hash_probe(a, l, c, (found, ins, probe));
                a.bind(ins);
                insert_indexed(a, c, (set, val), probe);
                this(a);
            }
            a.bind(absent);
            if w == CollWrite::Delete {
                result(a, false_bits);
            } else {
                // Appended in the entries' spare capacity.
                a.ldr(9, S, i64::from(cl.entries_len));
                a.ldr(10, S, i64::from(cl.entries_cap));
                a.cmp(9, 10);
                a.b_cond(Cond::Hs, probe);
                if set {
                    a.ldr(1, REGS, slot(val));
                    barrier(a, l, (1, S), probe);
                }
                barrier(a, l, (K, S), probe);
                append(a, cl, (set, val));
                this(a);
            }
            a.bind(found);
            match w {
                CollWrite::SetAdd => this(a),
                CollWrite::MapSet => {
                    a.ldr(1, REGS, slot(val));
                    barrier(a, l, (1, S), probe);
                    a.str(1, E, i64::from(cl.entry_val));
                    this(a);
                }
                CollWrite::Delete => {
                    // A tombstone in place (no heap value: nothing for the
                    // barrier), one live entry fewer.
                    a.mov_imm(9, NanBox::hole().to_bits());
                    a.str(9, E, i64::from(cl.entry_key));
                    a.str(9, E, i64::from(cl.entry_val));
                    a.ldr_w(9, S, i64::from(cl.live));
                    a.sub_imm(9, 9, 1);
                    a.str_w(9, S, i64::from(cl.live));
                    result(a, true_bits);
                }
            }
            a.bind(probe);
            if !c.write {
                a.b(lean);
                stale_path(a, (ms, tries), h, (retry, stale, lean), recv);
                return;
            }
            // The helper's write: the value, the key for an `add`, a hole
            // for a `delete`.
            a.mov(0, CTX);
            a.ldr(1, REGS, slot(recv));
            a.ldr(2, REGS, slot(key));
            match w {
                CollWrite::MapSet => a.ldr(3, REGS, slot(val)),
                CollWrite::SetAdd => a.ldr(3, REGS, slot(key)),
                CollWrite::Delete => a.mov_imm(3, NanBox::hole().to_bits()),
            }
            a.call_abs(h.coll_write);
        }
    }
    // (Either helper: a hole is not served.)
    a.mov_imm(9, NanBox::hole().to_bits());
    a.cmp(0, 9);
    a.b_cond(Cond::Eq, lean);
    a.str(0, REGS, slot(dst));
    a.b(after);
    stale_path(a, (ms, tries), h, (retry, stale, lean), recv);
}

/// A stale proof (from `stale`, `x0` the method site at `ms`): made again
/// while the site may still try, then the call retried (`retry`); else to
/// `lean`.
fn stale_path(
    a: &mut A64Assembler,
    (ms, tries): (u64, i64),
    h: &Helpers,
    (retry, stale, lean): (Label, Label, Label),
    recv: u16,
) {
    a.bind(stale);
    a.ldr(9, 0, tries);
    a.cmp_imm(9, super::coll::COLL_TRIES as i64);
    a.b_cond(Cond::Hs, lean);
    a.mov(0, CTX);
    a.ldr(1, REGS, slot(recv));
    a.mov_imm(2, ms);
    a.mov_imm(3, 0);
    a.call_abs(h.str_proof);
    a.cbnz(0, retry);
    a.b(lean);
}

/// The entry for the key `K` (the value `val`'s, or for a `Set` the key)
/// pushed at `entries[len]`, below the capacity: one entry and one live
/// entry more. Clobbers `x1`, `x9`, `x10`.
fn append(a: &mut A64Assembler, cl: &super::coll::CollLayout, (set, val): (bool, u16)) {
    a.ldr(9, S, i64::from(cl.entries_len));
    a.ldr(10, S, i64::from(cl.entries_ptr));
    a.add_shifted(10, 10, 9, Shift::Lsl, 4);
    a.str(K, 10, i64::from(cl.entry_key));
    if set {
        a.ldr(1, REGS, slot(val));
        a.str(1, 10, i64::from(cl.entry_val));
    } else {
        a.str(K, 10, i64::from(cl.entry_val));
    }
    a.add_imm(9, 9, 1);
    a.str(9, S, i64::from(cl.entries_len));
    a.ldr_w(9, S, i64::from(cl.live));
    a.add_imm(9, 9, 1);
    a.str_w(9, S, i64::from(cl.live));
}

/// After [`hash_probe`] found no entry for the key (`POS` the empty slot it
/// ended on, `H32` the folded hash): the entry appended and indexed there
/// as `Realm::coll_fast` would do it, when the index need not grow first
/// (`CollIndex::insert_at`'s test), the entries have spare capacity and
/// the position packs in 32 bits; else to `miss`, nothing done. Clobbers
/// `x0`, `x1`, `x9..x11`.
fn insert_indexed(a: &mut A64Assembler, c: &CollA64, (set, val): (bool, u16), miss: Label) {
    let cl = &c.c;
    let Some((sp, sl)) = c.index_slots else {
        a.b(miss);
        return;
    };
    let (used, gone) = c.index_counts;
    // (used + gone + 1) * 2 <= the slot count.
    a.ldr(9, IX, i64::from(used));
    a.ldr(10, IX, i64::from(gone));
    a.add(9, 9, 10);
    a.add_imm(9, 9, 1);
    a.add(9, 9, 9);
    a.ldr(10, IX, i64::from(sl));
    a.cmp(9, 10);
    a.b_cond(Cond::Hi, miss);
    a.ldr(9, S, i64::from(cl.entries_len));
    a.ldr(10, S, i64::from(cl.entries_cap));
    a.cmp(9, 10);
    a.b_cond(Cond::Hs, miss);
    a.mov_imm(10, 0x7fff_0000);
    a.cmp(9, 10);
    a.b_cond(Cond::Hs, miss);
    // The slot: hash32 << 32 | (position + 1).
    a.add_imm(11, 9, 1);
    a.lsl_imm(0, H32, 32);
    a.orr(0, 0, 11);
    a.ldr(10, IX, i64::from(sp));
    a.str_idx(0, 10, POS);
    a.ldr(10, IX, i64::from(used));
    a.add_imm(10, 10, 1);
    a.str(10, IX, i64::from(used));
    append(a, cl, (set, val));
}

/// To `other` unless the String whose slot is in `s` is held in its rope
/// node, at most `KEY_MAX` bytes: then `s` = the node. Clobbers `x10`.
fn small_str(a: &mut A64Assembler, l: &Layout, c: &CollA64, s: u8, (other, miss): (Label, Label)) {
    a.ldrb(10, s, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(c.cell_str_disc));
    a.b_cond(Cond::Ne, other);
    a.ldr(s, s, i64::from(c.off_str_rope));
    a.ldrb(10, s, i64::from(c.rope.tag));
    a.cmp_imm(10, i64::from(c.rope.small_tag));
    a.b_cond(Cond::Ne, miss);
    a.ldrb(10, s, i64::from(c.rope.small_len));
    a.cmp_imm(10, i64::from(super::coll::KEY_MAX));
    a.b_cond(Cond::Hi, miss);
}

/// To `ne` unless the rope nodes `x` and `KN` (both held in their node)
/// have the same text: their lengths, then their three padded words.
/// Clobbers `x9`, `x10`.
fn same_text(a: &mut A64Assembler, c: &CollA64, x: u8, ne: Label) {
    a.ldrb(9, x, i64::from(c.rope.small_len));
    a.ldrb(10, KN, i64::from(c.rope.small_len));
    a.cmp(9, 10);
    a.b_cond(Cond::Ne, ne);
    for k in 0..3 {
        let d = i64::from(c.rope.small_buf) + 8 * k;
        a.ldr(9, x, d);
        a.ldr(10, KN, d);
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, ne);
    }
}

/// The scan (`coll::X64Assembler::coll_scan`'s): for the key's bits in
/// `K`, the `N` entries from `E`, to `found` with `E` the entry whose key
/// is the key, falling through when none is, to `probe` when an entry or
/// the key is compared out of line. Clobbers `x0`, `x9..x11`, `KN`.
fn scan(
    a: &mut A64Assembler,
    l: &Layout,
    c: &CollA64,
    (found, absent, probe): (Label, Label, Label),
) {
    let cl = &c.c;
    let rl = c.rope;
    let size = i64::from(cl.entry_size);
    let by_bits = a.new_label();
    let texts = a.new_label();
    let other = a.new_label();
    // Not a heap value, or compared by identity: the bits decide.
    a.mov_imm(10, FLOOR);
    a.cmp(K, 10);
    a.b_cond(Cond::Lo, by_bits);
    walk(a, l, (K, KN, 10), probe);
    small_str(a, l, c, KN, (other, probe));
    a.b(texts);
    a.bind(other);
    for disc in [l.cell_object_disc, l.vmfn_disc, l.cell_array_disc] {
        a.cmp_imm(10, i64::from(disc));
        a.b_cond(Cond::Eq, by_bits);
    }
    a.b(probe);
    // The bits scan.
    let lp = a.new_label();
    a.bind(by_bits);
    a.cbz(N, absent);
    a.bind(lp);
    a.ldr(10, E, i64::from(cl.entry_key));
    a.cmp(10, K);
    a.b_cond(Cond::Eq, found);
    a.add_imm(E, E, size);
    a.sub_imm(N, N, 1);
    a.cbnz(N, lp);
    a.b(absent);
    // The texts scan: each entry's key the same bits, or a String with the
    // same text.
    let tlp = a.new_label();
    let next = a.new_label();
    let flat = a.new_label();
    a.bind(texts);
    a.cbz(N, absent);
    a.bind(tlp);
    a.ldr(0, E, i64::from(cl.entry_key));
    a.cmp(0, K);
    a.b_cond(Cond::Eq, found);
    a.mov_imm(10, FLOOR);
    a.cmp(0, 10);
    a.b_cond(Cond::Lo, next); // (a tombstone's hole too)
    walk(a, l, (0, 0, 10), probe);
    a.ldrb(10, 0, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(c.cell_str_disc));
    a.b_cond(Cond::Ne, next);
    a.ldr(0, 0, i64::from(c.off_str_rope));
    a.ldrb(10, 0, i64::from(rl.tag));
    a.cmp_imm(10, i64::from(rl.small_tag));
    a.b_cond(Cond::Ne, flat);
    same_text(a, c, 0, next);
    a.b(found);
    // An entry String not held in its node: a flat one of another length
    // is another text; anything else is the helper's.
    a.bind(flat);
    let have = a.new_label();
    for (tag, len) in [(rl.leaf_tag, rl.leaf_len), (rl.build_tag, rl.build_len)] {
        let no = a.new_label();
        a.cmp_imm(10, i64::from(tag));
        a.b_cond(Cond::Ne, no);
        a.ldr(11, 0, i64::from(len));
        a.b(have);
        a.bind(no);
    }
    a.b(probe);
    a.bind(have);
    a.ldrb(9, KN, i64::from(rl.small_len));
    a.cmp(11, 9);
    a.b_cond(Cond::Eq, probe);
    a.bind(next);
    a.add_imm(E, E, size);
    a.sub_imm(N, N, 1);
    a.cbnz(N, tlp);
}

/// The probe of an indexed collection (`coll::X64Assembler::
/// coll_hash_probe`'s, as `Realm::coll_probe_lean` makes it): for the key's
/// bits in `K` (`-0` already `+0`), a Number key (not a NaN) or a String
/// key held in its node hashed as `Realm::collection_key_hash` hashes it,
/// the slots probed as `CollIndex::find` probes them: to `found` with `E`
/// the entry whose key is the key, to `absent` when none is (`POS` then the
/// empty slot the probe ended on, `H32` the folded hash, `IX` the index;
/// `absent` with an empty table too), to `probe` for anything else.
/// Clobbers `x0..x4`, `x9..x11`, `IX`, `KN`.
fn hash_probe(
    a: &mut A64Assembler,
    l: &Layout,
    c: &CollA64,
    (found, absent, probe): (Label, Label, Label),
) {
    const MUL: u64 = 0x9E37_79B9_7F4A_7C15;
    let Some((sp, sl)) = c.index_slots else {
        a.b(probe);
        return;
    };
    let rl = c.rope;
    let string = a.new_label();
    let mix = a.new_label();
    a.ldr(IX, S, i64::from(c.c.index));
    // The key: a heap value (a String), else a Number (not a NaN), else
    // the helper's.
    a.mov_imm(10, FLOOR);
    a.cmp(K, 10);
    a.b_cond(Cond::Hs, string);
    a.and(10, K, QNAN_R);
    a.cmp(10, QNAN_R);
    a.b_cond(Cond::Eq, probe);
    // (Its bits shifted left once, the sign dropped: above +Inf's is a NaN.)
    a.lsl_imm(10, K, 1);
    a.mov_imm(11, 0xffe0_0000_0000_0000);
    a.cmp(10, 11);
    a.b_cond(Cond::Hi, probe);
    // `coll_num_hash`: the bits themselves (a `-0` already `+0`).
    a.mov(POS, K);
    a.b(mix);
    // A String held in its node: `coll_str_hash`'s words, then the mix.
    a.bind(string);
    walk(a, l, (K, KN, 10), probe);
    small_str(a, l, c, KN, (probe, probe));
    a.mov_imm(11, MUL);
    a.eor(POS, 11, 10);
    for k in 0..3i64 {
        // Word `k` while the length is past `8k`.
        a.cmp_imm(10, 8 * k);
        a.b_cond(Cond::Ls, mix);
        a.ldr(9, KN, i64::from(rl.small_buf) + 8 * k);
        a.eor(POS, POS, 9);
        a.mul(POS, POS, 11);
        a.ror_imm(POS, POS, 64 - 29);
    }
    // `coll_mix`, then `fold` (`H32`) and `home` (`POS`).
    a.bind(mix);
    for m in [0xff51_afd7_ed55_8ccd_u64, 0xc4ce_b9fe_1a85_ec53] {
        a.eor_shifted(POS, POS, POS, Shift::Lsr, 33);
        a.mov_imm(9, m);
        a.mul(POS, POS, 9);
    }
    a.eor_shifted(POS, POS, POS, Shift::Lsr, 33);
    a.lsr_imm(H32, POS, 32);
    a.eor_w(H32, H32, POS);
    a.mov_imm(9, 0x9E37_79B9);
    a.mul(POS, H32, 9);
    a.mov_w(POS, POS);
    // An empty table finds nothing; else the home slot, masked.
    a.ldr(MASK, IX, i64::from(sl));
    a.cbz(MASK, absent);
    a.sub_imm(MASK, MASK, 1);
    a.and(POS, POS, MASK);
    a.ldr(SLOTS, IX, i64::from(sp));
    // The probe: an empty slot ends it, a removed one is passed over, a
    // slot of the same hash bits names a candidate entry.
    let lp = a.new_label();
    let next = a.new_label();
    a.bind(lp);
    a.ldr_idx(10, SLOTS, POS);
    a.cbz(10, absent);
    a.cmp_imm(10, -1); // (`GONE`)
    a.b_cond(Cond::Eq, next);
    a.lsr_imm(11, 10, 32);
    a.cmp_w(11, H32);
    a.b_cond(Cond::Ne, next);
    // `E` = the entry at the slot's position (below the entry count).
    a.mov_w(11, 10);
    a.sub_imm(11, 11, 1);
    a.ldr(9, S, i64::from(c.c.entries_len));
    a.cmp(11, 9);
    a.b_cond(Cond::Hs, next);
    a.ldr(9, S, i64::from(c.c.entries_ptr));
    a.add_shifted(E, 9, 11, Shift::Lsl, 4);
    a.ldr(0, E, i64::from(c.c.entry_key));
    a.cmp(0, K);
    a.b_cond(Cond::Eq, found);
    // A String key: an entry String held in its node of the same text (an
    // entry of any other kind is another key; an entry String not in its
    // node is the helper's). A Number equals only an entry of its bits.
    a.mov_imm(11, FLOOR);
    a.cmp(K, 11);
    a.b_cond(Cond::Lo, next);
    a.cmp(0, 11);
    a.b_cond(Cond::Lo, next);
    walk(a, l, (0, 0, 9), probe);
    a.ldrb(9, 0, i64::from(l.off_cell_tag));
    a.cmp_imm(9, i64::from(c.cell_str_disc));
    a.b_cond(Cond::Ne, next);
    a.ldr(0, 0, i64::from(c.off_str_rope));
    a.ldrb(9, 0, i64::from(rl.tag));
    a.cmp_imm(9, i64::from(rl.small_tag));
    a.b_cond(Cond::Ne, probe);
    same_text(a, c, 0, next);
    a.b(found);
    a.bind(next);
    a.add_imm(POS, POS, 1);
    a.and(POS, POS, MASK);
    a.b(lp);
}
