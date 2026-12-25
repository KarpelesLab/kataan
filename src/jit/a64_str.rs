//! The aarch64 baseline body's string fast paths, as the x86-64 tier's:
//!
//! * a `String.prototype` method call on a plain string cell (`s.slice(a,
//!   b)`, `s.indexOf(x)`, `s.charAt(i)`, … every key with a
//!   `native_call::str_call_code`) whose site proves the built-in
//!   (`MethodSite::set_str_proof`, made for the running realm by
//!   `jit_helper_str_proof`) is called straight through
//!   `jit_helper_str_call`, with no lookup and no general call; a decline
//!   is the general call's, with nothing done;
//! * `s.charCodeAt(i)` under that proof on a flat all-ASCII string (a leaf,
//!   a short string held in its node or an append buffer's string whose
//!   UTF-16 length memo equals its byte length) with `i` a Number whose
//!   truncation is below the length: that byte, with no call at all
//!   (anything else is the direct call above);
//! * a string's `.length` (`Op::ArrayLen`) when its node memoizes it.
//!
//! The proof is of the running realm's own built-in, on its
//! `%String.prototype%`, so the run must be hosted, in no realm being built
//! (the realm guard, `CallLayout::calls_off`) and with no special string
//! prototype state (`Realm::str_special`), exactly the x86-64 tier's guards.

use super::Label;
use super::a64::A64Assembler;
use super::a64::Cond;
use super::a64_generic::{CTX, Helpers, Layout, QNAN_R, REGS, slot};
use super::props::entry_off as E;
use crate::nanbox::NanBox;
use crate::nbvm::{Op, Reg};

/// The string layout the inline paths read (from the shared probes).
#[derive(Clone, Copy)]
pub(crate) struct StrA64 {
    /// A `Cell::Str`'s tag and rope pointer; the rope node layout.
    pub cell_str_disc: u8,
    pub off_str_rope: i32,
    pub rope: crate::rope::RopeLayout,
    /// `Realm`-relative: the "special string prototype state" byte
    /// (`CallLayout::str_special`).
    pub str_special: i32,
    /// The prototype epoch's address.
    pub proto_epoch: u64,
}

impl StrA64 {
    /// The process's layout.
    pub(crate) fn probe(str_special: i32) -> Self {
        let jl = super::compute_jit_layout();
        Self {
            cell_str_disc: jl.cell_str_disc,
            off_str_rope: jl.off_str_rope,
            rope: jl.rope,
            str_special,
            proto_epoch: crate::object::proto_epoch_addr() as u64,
        }
    }
}

/// Whether a `CallMethod` of `key` with `args` gets the direct string call
/// (`KATAAN_JIT_STRCALL=0` turns it off, as on x86-64): its code.
pub(super) fn call_code(key: &str, args: &[Reg]) -> Option<u8> {
    crate::nbvm::native_call::str_call_code(key)
        .filter(|_| args.len() <= 2 && super::str_call_enabled())
}

/// The calls whose first argument the op right before made with a lending
/// regular expression literal and which nothing else enters (no branch
/// lands on them): their direct call hands the object back to the realm's
/// lending pool once the one-step algorithm ran (`STR_CALL_LENT`, as the
/// x86-64 tier's `regexp_lent`).
pub(super) fn lent(ops: &[Op], entries: &[usize]) -> alloc::vec::Vec<bool> {
    let mut target = alloc::vec![false; ops.len() + 1];
    for op in ops {
        if let Op::Jump { target: t }
        | Op::JumpIfFalse { target: t, .. }
        | Op::PushHandler { target: t, .. } = op
            && let Some(b) = target.get_mut(*t)
        {
            *b = true;
        }
    }
    for &e in entries {
        if let Some(b) = target.get_mut(e) {
            *b = true;
        }
    }
    (0..ops.len())
        .map(|i| {
            i > 0
                && !target[i]
                && match (&ops[i - 1], &ops[i]) {
                    (
                        Op::NewRegExp {
                            dst, lend: true, ..
                        },
                        Op::CallMethod { key, args, .. },
                    ) => {
                        matches!(key.as_str(), "replace" | "match")
                            && args.first() == Some(dst)
                            && !args[1..].contains(dst)
                    }
                    _ => false,
                }
        })
        .collect()
}

/// To `other` unless the run may take the site's string-method proof:
/// hosted, in no realm being built, with no special string prototype
/// state. Leaves `x11` = the realm.
fn run_guards(a: &mut A64Assembler, l: &Layout, s: &StrA64, other: Label) {
    a.ldrb(10, CTX, i64::from(l.hosted));
    a.cbz(10, other);
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(l.multi_realm));
    a.cbnz(10, other);
    a.ldrb(10, 11, i64::from(s.str_special));
    a.cbnz(10, other);
}

/// The site's proof (at `ms`): falls through when the prototype epoch is
/// the proof's and the method still the proved one; a stale epoch goes to
/// `stale`, another value to `other`. Clobbers `x10`, `x12`, `x13`.
fn proof(a: &mut A64Assembler, s: &StrA64, ms: u64, (stale, other): (Label, Label)) {
    a.mov_imm(12, ms);
    a.mov_imm(10, s.proto_epoch);
    a.ldr(10, 10, 0);
    a.ldr(13, 12, i64::from(E::PROOF_STAMP));
    a.cmp(10, 13);
    a.b_cond(Cond::Ne, stale);
    a.ldr(13, 12, i64::from(E::PROOF_PTR));
    a.ldr(13, 13, 0);
    a.ldr(10, 12, i64::from(E::PROOF_METHOD));
    a.cmp(10, 13);
    a.b_cond(Cond::Ne, other);
}

/// From the string cell whose slot is `x14`: `x13` = its bytes and `x12`
/// = its byte length, when every byte is one ASCII unit (a leaf, a short
/// string held in its node, or an append buffer's string, whose UTF-16
/// length memo equals its byte length); else to `miss`. Clobbers `x10`,
/// `x15`.
fn flat_ascii(a: &mut A64Assembler, s: &StrA64, miss: Label) {
    let r = &s.rope;
    let not_leaf = a.new_label();
    let not_small = a.new_label();
    let have = a.new_label();
    a.ldr(15, 14, i64::from(s.off_str_rope));
    a.ldrb(10, 15, i64::from(r.tag));
    a.cmp_imm(10, i64::from(r.leaf_tag));
    a.b_cond(Cond::Ne, not_leaf);
    a.ldr(12, 15, i64::from(r.leaf_len));
    a.ldr(10, 15, i64::from(r.leaf_u16));
    a.cmp(12, 10);
    a.b_cond(Cond::Ne, miss);
    a.ldr(13, 15, i64::from(r.leaf_ptr));
    a.b(have);
    // A short string held in its node: its UTF-16 length memo (a byte,
    // never a length while unknown) equals its byte length exactly when it
    // is all ASCII.
    a.bind(not_leaf);
    a.cmp_imm(10, i64::from(r.small_tag));
    a.b_cond(Cond::Ne, not_small);
    a.ldrb(12, 15, i64::from(r.small_len));
    a.ldrb(10, 15, i64::from(r.small_u16));
    a.cmp(12, 10);
    a.b_cond(Cond::Ne, miss);
    a.add_imm(13, 15, i64::from(r.small_buf));
    a.b(have);
    a.bind(not_small);
    a.cmp_imm(10, i64::from(r.build_tag));
    a.b_cond(Cond::Ne, miss);
    a.ldr(12, 15, i64::from(r.build_len));
    a.ldr(10, 15, i64::from(r.build_u16));
    a.cmp(12, 10);
    a.b_cond(Cond::Ne, miss);
    a.ldr(13, 15, i64::from(r.build_buf));
    a.ldr(13, 13, i64::from(r.build_data));
    a.bind(have);
}

/// The `.length` of the cell whose slot is `x14` when it is a string: a
/// leaf, a short string held in its node, a concatenation or an append
/// buffer's string whose UTF-16 length is memoized has `x12` = that and
/// goes to `got`; any other string to `slow`; anything else falls through
/// with `x14` intact. Clobbers `x10`, `x15`.
pub(super) fn len(a: &mut A64Assembler, l: &Layout, s: &StrA64, (slow, got): (Label, Label)) {
    let r = &s.rope;
    let other = a.new_label();
    let not_leaf = a.new_label();
    let not_small = a.new_label();
    let not_concat = a.new_label();
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(s.cell_str_disc));
    a.b_cond(Cond::Ne, other);
    a.ldr(15, 14, i64::from(s.off_str_rope));
    a.ldrb(10, 15, i64::from(r.tag));
    // (A 64-bit memo is unknown while all ones.)
    let memo = |a: &mut A64Assembler, off: i32| {
        a.ldr(12, 15, i64::from(off));
        a.cmp_imm(12, -1);
        a.b_cond(Cond::Eq, slow);
        a.b(got);
    };
    a.cmp_imm(10, i64::from(r.leaf_tag));
    a.b_cond(Cond::Ne, not_leaf);
    memo(a, r.leaf_u16);
    // A short string held in its node: a one-byte memo (0xff unknown).
    a.bind(not_leaf);
    a.cmp_imm(10, i64::from(r.small_tag));
    a.b_cond(Cond::Ne, not_small);
    a.ldrb(12, 15, i64::from(r.small_u16));
    a.cmp_imm(12, 0xff);
    a.b_cond(Cond::Eq, slow);
    a.b(got);
    a.bind(not_small);
    a.cmp_imm(10, i64::from(r.concat_tag));
    a.b_cond(Cond::Ne, not_concat);
    memo(a, r.concat_u16);
    a.bind(not_concat);
    a.cmp_imm(10, i64::from(r.build_tag));
    a.b_cond(Cond::Ne, slow);
    memo(a, r.build_u16);
    a.bind(other);
}

/// A string method call at a `CallMethod` site (see the module docs):
/// `op` (its registers `recv`, `args`, `dst`; `code` its
/// `native_call::str_call_code`, with the lending flag), whose method site
/// is at `ms`. The answer stored to `dst` and on to `after`; a throw to
/// `thrown`; anything not served falls through, with nothing done.
/// `walk` is the body's: `x14` = the arena slot of the handle in `x9`,
/// else to its label. At a `CallWithMethod` site, `callee` is the register
/// of the method already read: it must be the very built-in the proof
/// found (and a proof made again is tried at once).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_call(
    a: &mut A64Assembler,
    (l, s, h): (&Layout, &StrA64, &Helpers),
    (op, n_regs): (&Op, usize),
    (callee, recv, args, dst): (Option<Reg>, Reg, &[Reg], Reg),
    (key, code): (&str, u8),
    ms: u64,
    (after, thrown): (Label, Label),
    walk: &dyn Fn(&mut A64Assembler, Label),
) {
    let general = a.new_label();
    let prove = a.new_label();
    let direct = a.new_label();
    let retry = a.new_label();
    a.bind(retry);
    run_guards(a, l, s, general);
    match callee {
        None => proof(a, s, ms, (prove, general)),
        Some(f) => {
            // The method read is the proof's built-in; else a proof of
            // this epoch is the answer (another method), and a stale one
            // is made again.
            let proven = a.new_label();
            a.mov_imm(12, ms);
            a.ldr(9, REGS, slot(f));
            a.ldr(10, 12, i64::from(E::PROOF_METHOD));
            a.cmp(9, 10);
            a.b_cond(Cond::Eq, proven);
            a.mov_imm(10, s.proto_epoch);
            a.ldr(10, 10, 0);
            a.ldr(13, 12, i64::from(E::PROOF_STAMP));
            a.cmp(10, 13);
            a.b_cond(Cond::Ne, prove);
            a.b(general);
            a.bind(proven);
        }
    }
    a.ldr(9, REGS, slot(recv));
    walk(a, general);
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(s.cell_str_disc));
    a.b_cond(Cond::Ne, general);
    if let (None, "charCodeAt", &[x]) = (callee, key, args) {
        // The index: a Number, truncated; a NaN, anything else or out of
        // range (negative: above any length, unsigned) is the direct
        // call's.
        flat_ascii(a, s, direct);
        a.ldr(0, REGS, slot(x));
        a.and(10, 0, QNAN_R);
        a.cmp(10, QNAN_R);
        a.b_cond(Cond::Eq, direct);
        a.fmov_from_x(0, 0);
        a.fcvtzs(0, 0);
        a.cmp(0, 12);
        a.b_cond(Cond::Hs, direct);
        a.add(13, 13, 0);
        a.ldrb(0, 13, 0);
        a.scvtf(0, 0);
        a.str_d(0, REGS, slot(dst));
        a.b(after);
    }
    a.bind(direct);
    a.mov(0, CTX);
    a.mov(1, REGS);
    a.mov_imm(2, n_regs as u64);
    a.mov_imm(3, core::ptr::from_ref(op) as u64);
    a.mov_imm(4, ms);
    a.mov_imm(5, u64::from(code));
    a.call_abs(h.str_call);
    a.cbz(0, after);
    a.mov_imm(9, NanBox::jit_throw_bits());
    a.cmp(0, 9);
    a.b_cond(Cond::Eq, thrown);
    a.b(general);
    // A stale proof: made again for the running realm, then the general
    // call (the next one takes it).
    a.bind(prove);
    a.mov(0, CTX);
    a.ldr(1, REGS, slot(recv));
    a.mov_imm(2, ms);
    a.mov_imm(3, 0);
    a.call_abs(h.str_proof);
    if callee.is_some() {
        a.cbnz(0, retry);
    }
    a.bind(general);
}

/// `src === lit` (`!==`, `==`, `!=`; `loose` for the latter two) for a
/// literal of at most `SMALL_CAP` bytes, as the x86-64 tier's
/// `Op::StrEqConst` arm: a string held in its node (`Node::Small`) compared
/// byte for byte (WTF-8 is canonical, so the bytes decide; the node's bytes
/// past its length are zero, so a word ending inside its buffer is compared
/// whole), a leaf or an append buffer's string of another byte length
/// unequal, and for `===` any non-string unequal; to `eq` or `ne` by the
/// comparison (before any negation), to `slow` for anything else (a
/// concatenation, a loose compare with a non-string), nothing done.
/// `walk` is the body's. Clobbers `x9..x15`.
pub(super) fn eq_const(
    a: &mut A64Assembler,
    (l, s): (&Layout, &StrA64),
    (src, lit, loose): (Reg, &[u8], bool),
    (eq, ne, slow): (Label, Label, Label),
    walk: &dyn Fn(&mut A64Assembler, Label),
) {
    let r = &s.rope;
    let n = lit.len();
    let not_str = if loose { slow } else { ne };
    let not_small = a.new_label();
    let not_leaf = a.new_label();
    a.ldr(9, REGS, slot(src));
    a.mov_imm(10, NanBox::handle(0).to_bits());
    a.cmp(9, 10);
    a.b_cond(Cond::Lo, not_str);
    walk(a, slow);
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(s.cell_str_disc));
    a.b_cond(Cond::Ne, not_str);
    a.ldr(11, 14, i64::from(s.off_str_rope));
    a.ldrb(10, 11, i64::from(r.tag));
    a.cmp_imm(10, i64::from(r.small_tag));
    a.b_cond(Cond::Ne, not_small);
    a.ldrb(10, 11, i64::from(r.small_len));
    a.cmp_imm(10, n as i64);
    a.b_cond(Cond::Ne, ne);
    // The bytes: whole words while they end inside the buffer (zero
    // padded past the text), then four, two and one at a time.
    let mut at = 0usize;
    while at < n {
        let d = i64::from(r.small_buf) + at as i64;
        let rest = n - at;
        let mut word = [0u8; 8];
        let take = if rest >= 8 || at + 8 <= crate::rope::SMALL_CAP {
            8
        } else if rest >= 4 {
            4
        } else if rest >= 2 {
            2
        } else {
            1
        };
        let k = take.min(rest);
        word[..k].copy_from_slice(&lit[at..at + k]);
        let w = u64::from_le_bytes(word);
        match take {
            8 => a.ldr(10, 11, d),
            4 => a.ldr_w(10, 11, d),
            2 => a.ldrh(10, 11, d),
            _ => a.ldrb(10, 11, d),
        }
        if w == 0 {
            a.cbnz(10, ne);
        } else {
            a.mov_imm(12, w);
            a.cmp(10, 12);
            a.b_cond(Cond::Ne, ne);
        }
        at += take;
    }
    a.b(eq);
    // A longer flat string: unequal by its length, else (never in
    // practice) the general compare.
    a.bind(not_small);
    a.cmp_imm(10, i64::from(r.leaf_tag));
    a.b_cond(Cond::Ne, not_leaf);
    a.ldr(10, 11, i64::from(r.leaf_len));
    a.cmp_imm(10, n as i64);
    a.b_cond(Cond::Ne, ne);
    a.b(slow);
    a.bind(not_leaf);
    a.cmp_imm(10, i64::from(r.build_tag));
    a.b_cond(Cond::Ne, slow);
    a.ldr(10, 11, i64::from(r.build_len));
    a.cmp_imm(10, n as i64);
    a.b_cond(Cond::Ne, ne);
    a.b(slow);
}
