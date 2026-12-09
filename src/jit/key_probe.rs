//! `o[k]` with a String key, from the String-key slot memo with no call
//! (`crate::realm::key_memo`): "the text of rope R is slot S of layout L".
//!
//! `jit_helper_get_elem` probes the memo first, so a dictionary read with a
//! memoized key (`for (…) s += d[ks[i]]`) was a helper call around a
//! one-entry lookup. The compiled read makes the same probe inline: the key
//! String's rope address picks the entry (the memo's own index), which must
//! name that rope and the receiver's layout; the receiver must be a shaped
//! ordinary object without the exotic flag or accessors, and no String may
//! have an auxiliary object (`Realm::str_special`), as `key_memo_probe`
//! requires. An entry holds its layout and a weak reference to its rope, so
//! neither address can be reused while it stands: a hit is exact. Anything
//! else is the ordinary path's (whose helper probes again and may record).
//!
//! The text memo (`crate::realm::text_memo`) answers for a key by its text,
//! so equal keys made fresh (`o['k' + i]`) hit too, and it also knows keys
//! **absent** from a receiver's whole chain. [`X64Assembler::tp_probe`]
//! makes its probe inline for a key held in its rope node (`Node::Small`,
//! at most the memo's text limit): the node's buffer is the text's padded
//! words (bytes past the length are zero), hashed as `Text::index` hashes
//! them; the entry must hold that text and the receiver's layout, and, for
//! an absent entry, the receiver's `[[Prototype]]` and the current
//! prototype epoch (every object of the chain is watched, so the epoch moves
//! when any of them changes). Only Rust code records an entry or bumps the
//! epoch.

use super::call_seq::{cc, r};
use super::{JitLayout, Label, X64Assembler};
use crate::realm::{KeyMemoLayout, KeyTextLayout, SwitchMemoLayout};

/// What the probe needs besides the heap layout.
#[derive(Clone, Copy, Debug)]
pub(super) struct KeyProbe {
    /// The memo's entry layout (see `realm::key_memo`).
    memo: KeyMemoLayout,
    /// `CAP - 1`.
    mask: i32,
    /// A shape's address as the memo records it (`Rc::as_ptr`) less its
    /// word as an object holds it (`super::shape_word`).
    shape_delta: i32,
    /// The text memo's entry layout and index computation.
    text: KeyTextLayout,
    /// A string `switch` memo's way layout and way computation.
    switch: SwitchMemoLayout,
}

impl KeyProbe {
    /// Derives the probe's layout.
    pub(super) fn new() -> Self {
        let (memo, mask) = crate::realm::jit_key_memo_layout();
        let s = crate::shape::Shape::root().add("k");
        let shape_delta = (alloc::rc::Rc::as_ptr(&s) as u64).wrapping_sub(super::shape_word(&s));
        Self {
            memo,
            mask,
            shape_delta: i32::try_from(shape_delta as i64).expect("an Rc's value offset"),
            text: crate::realm::jit_key_text_layout(),
            switch: crate::realm::jit_switch_memo_layout(),
        }
    }
}

impl X64Assembler {
    /// A string `switch`'s memo, inline (`crate::realm::SwitchMemo`'s ways
    /// at `ways`, laid out as `kp.switch` says): when the register at
    /// `src_disp` holds a String held in its rope node (`Node::Small`) whose
    /// text one of its two ways records, `rax` = that way's answer and on to
    /// `done`; else to `miss`. A way names a text exactly (three padded
    /// words and the length), so a match is exact. Clobbers `rax`, `rcx`,
    /// `rdx`, `r9`–`r11` (what a helper call may).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn p_switch_memo(
        &mut self,
        l: &JitLayout,
        kp: &KeyProbe,
        realm_off: i32,
        src_disp: i32,
        ways: u64,
        miss: Label,
        done: Label,
    ) {
        let s = &kp.switch;
        let rl = l.rope;
        let w = |k: i32| rl.small_buf + 8 * k;
        // The value's heap slot (a register's handle is live), a String's,
        // held in its node, short enough.
        self.p_arena(realm_off, &l.props);
        self.g_load(r::RAX, r::RBX, src_disp);
        self.p_cmp_handle_floor(r::RAX);
        self.g_jcc(cc::B, miss);
        self.p_slot_rooted(l, r::R9, miss);
        self.g_cmp_byte_imm(r::R9, l.off_cell_tag, l.cell_str_disc);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::R11, r::R9, l.off_str_rope);
        self.g_cmp_byte_imm(r::R11, rl.tag, rl.small_tag);
        self.g_jcc(cc::NE, miss);
        // eax = its length. (No need to test it against the longest text a
        // way holds: a longer one matches no way's length.)
        // movzx eax, byte [r11 + small_len]
        self.code.extend_from_slice(&[0x41, 0x0f, 0xb6, 0x83]);
        self.code.extend_from_slice(&rl.small_len.to_le_bytes());
        // rdx = the text's hash (`str_switch::switch_hash`): (w0 ^ len) *
        // mul, with r10 = w0.
        self.g_load(r::R10, r::R11, w(0));
        self.g_mov(r::RDX, r::R10);
        self.code.extend_from_slice(&[0x48, 0x31, 0xc2]); // xor rdx, rax
        self.g_movabs(r::R9, s.mul);
        self.code.extend_from_slice(&[0x49, 0x0f, 0xaf, 0xd1]); // imul rdx, r9
        // The way at `rcx` holds the text when its first word and its
        // length are the node's and, past 8 bytes, its other two words.
        let check = |a: &mut Self, fail: Label| {
            a.g_cmp_mem(r::R10, r::RCX, s.words);
            a.g_jcc(cc::NE, fail);
            a.g_mem(false, &[0x3b], r::RAX, r::RCX, s.len); // cmp eax, [len]
            a.g_jcc(cc::NE, fail);
            let hit = a.new_label();
            a.code.extend_from_slice(&[0x83, 0xf8, 0x08]); // cmp eax, 8
            a.g_jcc(cc::BE, hit);
            for k in 1..3 {
                a.g_load(r::R9, r::R11, w(k));
                a.g_cmp_mem(r::R9, r::RCX, s.words + 8 * k);
                a.g_jcc(cc::NE, fail);
            }
            a.bind(hit);
            a.g_load(r::RAX, r::RCX, s.bits);
            a.jmp(done);
        };
        // The first way: the hash's top five bits.
        let way = |a: &mut Self, shift: u8| {
            a.g_mov(r::RCX, r::RDX);
            a.g_shr_imm(r::RCX, shift);
            if shift < 59 {
                a.code.extend_from_slice(&[0x83, 0xe1, 0x1f]); // and ecx, 31
            }
            a.code.extend_from_slice(&[0x48, 0xc1, 0xe1, s.size_log2]); // shl rcx, log2(size)
            a.g_movabs(r::R9, ways);
            a.g_add(r::RCX, r::R9);
        };
        way(self, 59);
        let second = self.new_label();
        check(self, second);
        // The second: the next five.
        self.bind(second);
        way(self, 54);
        check(self, miss);
    }

    /// `rax` = the memoized slot of the String in register `key_disp` in the
    /// layout of the object whose heap slot is `rcx` (a shaped ordinary
    /// object without the exotic flag or accessors: the caller checked),
    /// with the heap arena as the receiver walk left it; else to `miss`.
    /// Clobbers `r9`, `r11`.
    pub(super) fn kp_slot(
        &mut self,
        l: &JitLayout,
        kp: &KeyProbe,
        realm_off: i32,
        key_disp: i32,
        miss: Label,
    ) {
        // The key's heap slot (a register's handle is live), a String's.
        self.g_load(r::RAX, r::RBX, key_disp);
        self.p_cmp_handle_floor(r::RAX);
        self.g_jcc(cc::B, miss);
        self.p_slot_rooted(l, r::R9, miss);
        self.g_cmp_byte_imm(r::R9, l.off_cell_tag, l.cell_str_disc);
        self.g_jcc(cc::NE, miss);
        // r11 = its rope's address (`Rope::addr`).
        self.g_load(r::R11, r::R9, l.off_str_rope);
        self.g_lea(r::R11, r::R11, l.rope.tag);
        // r9 = its entry: `entries + ((p >> 4 ^ p >> 14) & mask) * size`.
        self.g_mov(r::R9, r::R11);
        self.code.extend_from_slice(&[0x49, 0xc1, 0xe9, 0x04]); // shr r9, 4
        self.g_mov(r::RAX, r::R11);
        self.code.extend_from_slice(&[0x48, 0xc1, 0xe8, 0x0e]); // shr rax, 14
        self.code.extend_from_slice(&[0x49, 0x31, 0xc1]); // xor r9, rax
        self.code.extend_from_slice(&[0x49, 0x81, 0xe1]); // and r9, mask
        self.code.extend_from_slice(&kp.mask.to_le_bytes());
        self.code.extend_from_slice(&[0x4d, 0x69, 0xc9]); // imul r9, r9, size
        self.code.extend_from_slice(&kp.memo.size.to_le_bytes());
        self.g_load(r::RAX, r::R15, realm_off);
        self.g_load(r::RAX, r::RAX, kp.memo.entries);
        self.g_test(r::RAX);
        self.g_jcc(cc::E, miss);
        self.g_add(r::R9, r::RAX);
        // The entry is the rope's and the receiver's layout's.
        self.g_cmp_mem(r::R11, r::R9, kp.memo.rope);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::RAX, r::RCX, l.off_shape);
        self.g_lea(r::RAX, r::RAX, kp.shape_delta);
        self.g_cmp_mem(r::RAX, r::R9, kp.memo.shape);
        self.g_jcc(cc::NE, miss);
        // mov eax, [r9 + slot]
        self.code.extend_from_slice(&[0x41, 0x8b, 0x81]);
        self.code.extend_from_slice(&kp.memo.slot.to_le_bytes());
    }
    /// The text memo's answer for the String in register `key_disp` on the
    /// object whose heap slot is `rcx` (a shaped ordinary object without
    /// the exotic flag or accessors, and no String has an auxiliary object:
    /// the caller checked), with the heap arena as the receiver walk left
    /// it: falls through with `eax` = the key's slot in the receiver's
    /// layout (an own data property); goes to `absent` (when given, else
    /// `miss`) when the key is on no object of the receiver's chain; else
    /// (an inherited accessor's entry included) to `miss`. Clobbers `rax`, `r8`, `r9`, `r11`.
    pub(super) fn tp_probe(
        &mut self,
        l: &JitLayout,
        kp: &KeyProbe,
        realm_off: i32,
        key_disp: i32,
        absent: Option<Label>,
        miss: Label,
    ) {
        self.tp_probe_own(l, kp, realm_off, key_disp, absent, None, miss);
    }

    /// [`tp_probe`](Self::tp_probe), whose own-accessor entry (the key no
    /// data key of the layout, `text_memo::OWN_ACC`) goes to `own` when
    /// given (with `eax` = that entry's slot word), else is a miss.
    #[allow(clippy::too_many_arguments)]
    fn tp_probe_own(
        &mut self,
        l: &JitLayout,
        kp: &KeyProbe,
        realm_off: i32,
        key_disp: i32,
        absent: Option<Label>,
        own: Option<Label>,
        miss: Label,
    ) {
        let t = &kp.text;
        let rl = l.rope;
        let w = |k: i32| rl.small_buf + 8 * k;
        // The key's heap slot (a register's handle is live), a String's,
        // held in its node, short enough.
        self.g_load(r::RAX, r::RBX, key_disp);
        self.p_cmp_handle_floor(r::RAX);
        self.g_jcc(cc::B, miss);
        self.p_slot_rooted(l, r::R9, miss);
        self.g_cmp_byte_imm(r::R9, l.off_cell_tag, l.cell_str_disc);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::R11, r::R9, l.off_str_rope);
        self.g_cmp_byte_imm(r::R11, rl.tag, rl.small_tag);
        self.g_jcc(cc::NE, miss);
        // movzx eax, byte [r11 + small_len]; cmp eax, text_max; ja miss
        self.code.extend_from_slice(&[0x41, 0x0f, 0xb6, 0x83]);
        self.code.extend_from_slice(&rl.small_len.to_le_bytes());
        self.code.extend_from_slice(&[0x83, 0xf8, t.text_max]);
        self.g_jcc(cc::A, miss);
        // r8 = the entry's index (`Text::index`): (w0 ^ rol(w1) ^ rol(w2)
        // ^ len) * mul >> 32 & mask.
        self.g_load(r::R8, r::R11, w(1));
        self.code.extend_from_slice(&[0x49, 0xc1, 0xc0, t.rot.0]); // rol r8, rot1
        self.g_load(r::R9, r::R11, w(2));
        self.code.extend_from_slice(&[0x49, 0xc1, 0xc1, t.rot.1]); // rol r9, rot2
        self.code.extend_from_slice(&[0x4d, 0x31, 0xc8]); // xor r8, r9
        self.g_mem(true, &[0x33], r::R8, r::R11, w(0)); // xor r8, [w0]
        self.code.extend_from_slice(&[0x49, 0x31, 0xc0]); // xor r8, rax
        self.g_movabs(r::R9, t.mul);
        self.code.extend_from_slice(&[0x4d, 0x0f, 0xaf, 0xc1]); // imul r8, r9
        self.g_shr_imm(r::R8, 32);
        self.code.extend_from_slice(&[0x41, 0x81, 0xe0]); // and r8d, mask
        self.code.extend_from_slice(&t.mask.to_le_bytes());
        self.code.extend_from_slice(&[0x4d, 0x69, 0xc0]); // imul r8, r8, size
        self.code.extend_from_slice(&t.size.to_le_bytes());
        self.g_load(r::R9, r::R15, realm_off);
        self.g_load(r::R9, r::R9, t.entries);
        self.g_test(r::R9);
        self.g_jcc(cc::E, miss);
        self.g_add(r::R8, r::R9);
        // The entry holds this text ...
        for k in 0..3 {
            self.g_load(r::R9, r::R11, w(k));
            self.g_cmp_mem(r::R9, r::R8, t.words + 8 * k);
            self.g_jcc(cc::NE, miss);
        }
        self.g_mem(false, &[0x3b], r::RAX, r::R8, t.len); // cmp eax, [len]
        self.g_jcc(cc::NE, miss);
        // ... and the receiver's layout.
        self.g_load(r::R9, r::RCX, l.off_shape);
        self.g_lea(r::R9, r::R9, kp.shape_delta);
        self.g_cmp_mem(r::R9, r::R8, t.shape);
        self.g_jcc(cc::NE, miss);
        self.g_mem(false, &[0x8b], r::RAX, r::R8, t.slot); // mov eax, [slot]
        let present = self.new_label();
        let other = self.new_label();
        self.code.extend_from_slice(&[0x83, 0xf8, 0xff]); // cmp eax, -1
        self.g_jcc(cc::NE, other);
        // An absent entry: the receiver's `[[Prototype]]` and the epoch.
        let absent = absent.unwrap_or(miss);
        self.g_load(r::R9, r::RCX, l.props.off_proto);
        self.g_cmp_mem(r::R9, r::R8, t.proto);
        self.g_jcc(cc::NE, miss);
        self.g_load_abs(r::R9, crate::object::proto_epoch_addr() as u64);
        self.g_cmp_mem(r::R9, r::R8, t.stamp);
        self.g_jcc(cc::NE, miss);
        self.jmp(absent);
        // An inherited accessor's entry (the Rust probe's alone): a miss;
        // an own accessor's, `own` (else a miss).
        self.bind(other);
        self.code
            .extend_from_slice(&[0x83, 0xf8, t.proto_acc.to_le_bytes()[0]]); // cmp eax, -2
        self.g_jcc(cc::E, miss);
        self.code
            .extend_from_slice(&[0x83, 0xf8, t.own_acc.to_le_bytes()[0]]); // cmp eax, -3
        self.g_jcc(cc::E, own.unwrap_or(miss));
        self.bind(present);
    }

    /// [`tp_probe`](Self::tp_probe) for a receiver that may have accessors
    /// (`KATAAN_JIT_GETKEY`; the caller checked the rest of what
    /// `tp_probe` requires): the memo's answer for its layout holds unless
    /// the receiver has an accessor of the key's name, so the receiver's
    /// accessor names (at most [`ACC_SCAN`] of them, else a miss) are
    /// compared with the key's text, a match being the key's own accessor:
    /// to `own` with `rax` = its getter's bits (`undefined` for none), or
    /// without `own` a miss (the ordinary path's). Falls through with `eax`
    /// = the slot, else to `absent` or `miss` as `tp_probe` does. Clobbers
    /// `rax`, `rdx`, `rsi`, `rdi`, `r8`–`r11` (what a helper call may),
    /// keeping `rcx`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn tp_probe_acc(
        &mut self,
        l: &JitLayout,
        kp: &KeyProbe,
        realm_off: i32,
        key_disp: i32,
        absent: Label,
        own: Option<Label>,
        miss: Label,
    ) {
        let rl = l.rope;
        let p = &l.props;
        let found_absent = self.new_label();
        let found_own = self.new_label();
        let names = self.new_label();
        self.tp_probe_own(
            l,
            kp,
            realm_off,
            key_disp,
            Some(found_absent),
            Some(found_own),
            miss,
        );
        // r10d = the slot, or -1 for an absent entry, or the own-accessor
        // entry's -3; r11 = the key's node.
        self.bind(found_own);
        self.code.extend_from_slice(&[0x41, 0x89, 0xc2]); // mov r10d, eax
        self.jmp(names);
        self.bind(found_absent);
        self.code
            .extend_from_slice(&[0x41, 0xba, 0xff, 0xff, 0xff, 0xff]); // mov r10d, -1
        self.bind(names);
        // r8 = the accessor count, r9 = the first entry (a receiver here has
        // its `extra` part and its rare part: the caller found accessors).
        self.g_load(r::R9, r::RCX, p.off_extra);
        self.g_load(r::R9, r::R9, p.extra_rare);
        self.g_load(r::R8, r::R9, p.rare_acc_len);
        self.code.extend_from_slice(&[0x49, 0x83, 0xf8, ACC_SCAN]); // cmp r8, ACC_SCAN
        self.g_jcc(cc::A, miss);
        self.g_load(r::R9, r::R9, p.rare_acc_ptr);
        // edx = the key's length.
        self.code.extend_from_slice(&[0x41, 0x0f, 0xb6, 0x93]); // movzx edx, byte [r11 + len]
        self.code.extend_from_slice(&rl.small_len.to_le_bytes());
        let entry = self.new_label();
        let next = self.new_label();
        let bytes = self.new_label();
        let pass = self.new_label();
        self.bind(entry);
        self.code.extend_from_slice(&[0x4d, 0x85, 0xc0]); // test r8, r8
        self.g_jcc(cc::E, pass);
        // A name of the key's length: compared byte by byte (both are
        // storage keys: equal texts are equal bytes).
        self.g_cmp_mem(r::RDX, r::R9, p.acc_name_len);
        self.g_jcc(cc::NE, next);
        self.g_load(r::RSI, r::R9, p.acc_name_ptr);
        self.code.extend_from_slice(&[0x31, 0xff]); // xor edi, edi
        self.bind(bytes);
        let matched = self.new_label();
        self.code.extend_from_slice(&[0x48, 0x39, 0xd7]); // cmp rdi, rdx
        self.g_jcc(cc::AE, matched); // every byte equal: the key's own accessor
        self.code.extend_from_slice(&[0x0f, 0xb6, 0x04, 0x3e]); // movzx eax, byte [rsi + rdi]
        self.code.extend_from_slice(&[0x41, 0x3a, 0x84, 0x3b]); // cmp al, [r11 + rdi + buf]
        self.code.extend_from_slice(&rl.small_buf.to_le_bytes());
        self.g_jcc(cc::NE, next);
        self.code.extend_from_slice(&[0x48, 0xff, 0xc7]); // inc rdi
        self.jmp(bytes);
        self.bind(next);
        self.g_lea(r::R9, r::R9, p.acc_stride);
        self.code.extend_from_slice(&[0x49, 0xff, 0xc8]); // dec r8
        self.jmp(entry);
        // No accessor of the key's name: the memo's answer (for an
        // own-accessor entry, none: a miss).
        self.bind(pass);
        self.code.extend_from_slice(&[0x44, 0x89, 0xd0]); // mov eax, r10d
        self.code.extend_from_slice(&[0x83, 0xf8, 0xff]); // cmp eax, -1
        self.g_jcc(cc::E, absent);
        self.code
            .extend_from_slice(&[0x83, 0xf8, kp.text.own_acc.to_le_bytes()[0]]); // cmp eax, -3
        self.g_jcc(cc::E, miss);
        let past = self.new_label();
        self.jmp(past);
        self.bind(matched);
        match own {
            Some(own) => {
                self.g_load(r::RAX, r::R9, p.acc_getter);
                self.jmp(own);
            }
            None => self.jmp(miss),
        }
        self.bind(past);
    }
}

/// The most accessors [`X64Assembler::tp_probe_acc`] compares names with.
const ACC_SCAN: u8 = 4;
