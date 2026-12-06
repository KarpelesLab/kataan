//! Symmetric ciphers for `node:crypto` (`createCipheriv` /
//! `createDecipheriv`): AES, ARIA, Camellia and SM4 in ECB / CBC / CTR /
//! CFB / CFB8 / OFB, AES / ARIA in GCM, 3DES in ECB / CBC / CFB / OFB,
//! ChaCha20 and ChaCha20-Poly1305.
//!
//! The modes are streamed here over `purecrypto`'s block primitives so
//! `update()` hands output back as OpenSSL does: whole blocks at once for the
//! padded modes (a decrypting one holding the last block back until
//! `final()` strips its padding), every byte immediately for the stream and
//! AEAD modes. GCM's GHASH is computed here in constant time (carry-less
//! multiplication by integer multiplies with holes) so a message of any size
//! streams through without buffering.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use purecrypto::cipher::{
    Aes128, Aes192, Aes256, Aria128, Aria192, Aria256, BlockCipher, BlockCipher64, Camellia128,
    Camellia192, Camellia256, ChaCha20, Poly1305, Sm4, TdesEde2, TdesEde3,
};
use purecrypto::zeroize::Zeroize;

use super::{NodeError, R, arg, bytes, opt_bytes, string, usize_arg, wrap};
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;

/// A keyed block cipher.
enum Blk {
    Aes128(Box<Aes128>),
    Aes192(Box<Aes192>),
    Aes256(Box<Aes256>),
    Aria128(Box<Aria128>),
    Aria192(Box<Aria192>),
    Aria256(Box<Aria256>),
    Camellia128(Box<Camellia128>),
    Camellia192(Box<Camellia192>),
    Camellia256(Box<Camellia256>),
    Sm4(Box<Sm4>),
    Tdes3(Box<TdesEde3>),
    Tdes2(Box<TdesEde2>),
}

/// Runs `$body` with `$c` bound to the 16-byte-block cipher in `$b`, or
/// `$c64` to the 8-byte one.
macro_rules! with_blk {
    ($b:expr, $c:ident => $body:expr, $c64:ident => $body64:expr) => {
        match $b {
            Blk::Aes128($c) => $body,
            Blk::Aes192($c) => $body,
            Blk::Aes256($c) => $body,
            Blk::Aria128($c) => $body,
            Blk::Aria192($c) => $body,
            Blk::Aria256($c) => $body,
            Blk::Camellia128($c) => $body,
            Blk::Camellia192($c) => $body,
            Blk::Camellia256($c) => $body,
            Blk::Sm4($c) => $body,
            Blk::Tdes3($c64) => $body64,
            Blk::Tdes2($c64) => $body64,
        }
    };
}

impl Blk {
    fn bs(&self) -> usize {
        match self {
            Blk::Tdes3(_) | Blk::Tdes2(_) => 8,
            _ => 16,
        }
    }

    /// Encrypts one block (`b.len() == self.bs()`) in place.
    fn enc(&self, b: &mut [u8]) {
        with_blk!(self,
            c => {
                if let Ok(b) = <&mut [u8; 16]>::try_from(b) {
                    c.encrypt_block(b);
                }
            },
            c => {
                if let Ok(b) = <&mut [u8; 8]>::try_from(b) {
                    c.encrypt_block(b);
                }
            }
        );
    }

    /// Decrypts one block in place.
    fn dec(&self, b: &mut [u8]) {
        with_blk!(self,
            c => {
                if let Ok(b) = <&mut [u8; 16]>::try_from(b) {
                    c.decrypt_block(b);
                }
            },
            c => {
                if let Ok(b) = <&mut [u8; 8]>::try_from(b) {
                    c.decrypt_block(b);
                }
            }
        );
    }

    fn enc16(&self, b: u128) -> u128 {
        let mut x = b.to_be_bytes();
        self.enc(&mut x);
        u128::from_be_bytes(x)
    }
}

/// The block cipher families.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Aes,
    Aria,
    Camellia,
    Sm4,
    Tdes3,
    Tdes2,
}

/// Modes of operation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ModeId {
    Ecb,
    Cbc,
    Ctr,
    Cfb,
    Cfb8,
    Ofb,
    Gcm,
    ChaCha20,
    ChaChaPoly,
}

/// A resolved cipher name: family, key length, mode.
#[derive(Clone, Copy)]
struct Spec {
    family: Option<Family>,
    key_len: usize,
    mode: ModeId,
    /// The canonical (lower-case) name `getCipherInfo` reports.
    name: &'static str,
    nid: u32,
}

impl Spec {
    fn iv_len(self) -> usize {
        match self.mode {
            ModeId::Ecb => 0,
            ModeId::Gcm | ModeId::ChaChaPoly => 12,
            _ if matches!(self.family, Some(Family::Tdes3 | Family::Tdes2)) => 8,
            _ => 16,
        }
    }

    fn block_size(self) -> usize {
        match self.mode {
            ModeId::Ecb | ModeId::Cbc => {
                if matches!(self.family, Some(Family::Tdes3 | Family::Tdes2)) {
                    8
                } else {
                    16
                }
            }
            _ => 1,
        }
    }

    fn mode_name(self) -> &'static str {
        match self.mode {
            ModeId::Ecb => "ecb",
            ModeId::Cbc => "cbc",
            ModeId::Ctr => "ctr",
            ModeId::Cfb | ModeId::Cfb8 => "cfb",
            ModeId::Ofb => "ofb",
            ModeId::Gcm => "gcm",
            ModeId::ChaCha20 => "stream",
            ModeId::ChaChaPoly => "chacha20-poly1305",
        }
    }
}

/// Every cipher name accepted, as `(name, family, key bytes, mode, nid)`.
/// The names are those Node's `getCiphers()` lists.
const CIPHERS: &[(&str, Option<Family>, usize, ModeId, u32)] = {
    use Family::*;
    use ModeId::*;
    &[
        ("aes-128-cbc", Some(Aes), 16, Cbc, 419),
        ("aes-128-cfb", Some(Aes), 16, Cfb, 421),
        ("aes-128-cfb8", Some(Aes), 16, Cfb8, 653),
        ("aes-128-ctr", Some(Aes), 16, Ctr, 904),
        ("aes-128-ecb", Some(Aes), 16, Ecb, 418),
        ("aes-128-gcm", Some(Aes), 16, Gcm, 895),
        ("aes-128-ofb", Some(Aes), 16, Ofb, 420),
        ("aes-192-cbc", Some(Aes), 24, Cbc, 423),
        ("aes-192-cfb", Some(Aes), 24, Cfb, 425),
        ("aes-192-cfb8", Some(Aes), 24, Cfb8, 654),
        ("aes-192-ctr", Some(Aes), 24, Ctr, 905),
        ("aes-192-ecb", Some(Aes), 24, Ecb, 422),
        ("aes-192-gcm", Some(Aes), 24, Gcm, 898),
        ("aes-192-ofb", Some(Aes), 24, Ofb, 424),
        ("aes-256-cbc", Some(Aes), 32, Cbc, 427),
        ("aes-256-cfb", Some(Aes), 32, Cfb, 429),
        ("aes-256-cfb8", Some(Aes), 32, Cfb8, 655),
        ("aes-256-ctr", Some(Aes), 32, Ctr, 906),
        ("aes-256-ecb", Some(Aes), 32, Ecb, 426),
        ("aes-256-gcm", Some(Aes), 32, Gcm, 901),
        ("aes-256-ofb", Some(Aes), 32, Ofb, 428),
        ("aes128", Some(Aes), 16, Cbc, 419),
        ("aes192", Some(Aes), 24, Cbc, 423),
        ("aes256", Some(Aes), 32, Cbc, 427),
        ("aria-128-cbc", Some(Aria), 16, Cbc, 1066),
        ("aria-128-cfb", Some(Aria), 16, Cfb, 1067),
        ("aria-128-cfb8", Some(Aria), 16, Cfb8, 1080),
        ("aria-128-ctr", Some(Aria), 16, Ctr, 1069),
        ("aria-128-ecb", Some(Aria), 16, Ecb, 1065),
        ("aria-128-gcm", Some(Aria), 16, Gcm, 1123),
        ("aria-128-ofb", Some(Aria), 16, Ofb, 1068),
        ("aria-192-cbc", Some(Aria), 24, Cbc, 1071),
        ("aria-192-cfb", Some(Aria), 24, Cfb, 1072),
        ("aria-192-cfb8", Some(Aria), 24, Cfb8, 1083),
        ("aria-192-ctr", Some(Aria), 24, Ctr, 1074),
        ("aria-192-ecb", Some(Aria), 24, Ecb, 1070),
        ("aria-192-gcm", Some(Aria), 24, Gcm, 1124),
        ("aria-192-ofb", Some(Aria), 24, Ofb, 1073),
        ("aria-256-cbc", Some(Aria), 32, Cbc, 1076),
        ("aria-256-cfb", Some(Aria), 32, Cfb, 1077),
        ("aria-256-cfb8", Some(Aria), 32, Cfb8, 1086),
        ("aria-256-ctr", Some(Aria), 32, Ctr, 1079),
        ("aria-256-ecb", Some(Aria), 32, Ecb, 1075),
        ("aria-256-gcm", Some(Aria), 32, Gcm, 1125),
        ("aria-256-ofb", Some(Aria), 32, Ofb, 1078),
        ("aria128", Some(Aria), 16, Cbc, 1066),
        ("aria192", Some(Aria), 24, Cbc, 1071),
        ("aria256", Some(Aria), 32, Cbc, 1076),
        ("camellia-128-cbc", Some(Camellia), 16, Cbc, 751),
        ("camellia-128-cfb", Some(Camellia), 16, Cfb, 757),
        ("camellia-128-cfb8", Some(Camellia), 16, Cfb8, 763),
        ("camellia-128-ctr", Some(Camellia), 16, Ctr, 963),
        ("camellia-128-ecb", Some(Camellia), 16, Ecb, 754),
        ("camellia-128-ofb", Some(Camellia), 16, Ofb, 766),
        ("camellia-192-cbc", Some(Camellia), 24, Cbc, 752),
        ("camellia-192-cfb", Some(Camellia), 24, Cfb, 758),
        ("camellia-192-cfb8", Some(Camellia), 24, Cfb8, 764),
        ("camellia-192-ctr", Some(Camellia), 24, Ctr, 964),
        ("camellia-192-ecb", Some(Camellia), 24, Ecb, 755),
        ("camellia-192-ofb", Some(Camellia), 24, Ofb, 767),
        ("camellia-256-cbc", Some(Camellia), 32, Cbc, 753),
        ("camellia-256-cfb", Some(Camellia), 32, Cfb, 759),
        ("camellia-256-cfb8", Some(Camellia), 32, Cfb8, 765),
        ("camellia-256-ctr", Some(Camellia), 32, Ctr, 965),
        ("camellia-256-ecb", Some(Camellia), 32, Ecb, 756),
        ("camellia-256-ofb", Some(Camellia), 32, Ofb, 768),
        ("camellia128", Some(Camellia), 16, Cbc, 751),
        ("camellia192", Some(Camellia), 24, Cbc, 752),
        ("camellia256", Some(Camellia), 32, Cbc, 753),
        ("chacha20", None, 32, ChaCha20, 1019),
        ("chacha20-poly1305", None, 32, ChaChaPoly, 1018),
        ("des-ede", Some(Tdes2), 16, Ecb, 32),
        ("des-ede-cbc", Some(Tdes2), 16, Cbc, 43),
        ("des-ede-cfb", Some(Tdes2), 16, Cfb, 60),
        ("des-ede-ecb", Some(Tdes2), 16, Ecb, 32),
        ("des-ede-ofb", Some(Tdes2), 16, Ofb, 62),
        ("des-ede3", Some(Tdes3), 24, Ecb, 33),
        ("des-ede3-cbc", Some(Tdes3), 24, Cbc, 44),
        ("des-ede3-cfb", Some(Tdes3), 24, Cfb, 61),
        ("des-ede3-cfb8", Some(Tdes3), 24, Cfb8, 659),
        ("des-ede3-ecb", Some(Tdes3), 24, Ecb, 33),
        ("des-ede3-ofb", Some(Tdes3), 24, Ofb, 63),
        ("des3", Some(Tdes3), 24, Cbc, 44),
        ("id-aes128-GCM", Some(Aes), 16, Gcm, 895),
        ("id-aes192-GCM", Some(Aes), 24, Gcm, 898),
        ("id-aes256-GCM", Some(Aes), 32, Gcm, 901),
        ("sm4", Some(Sm4), 16, Cbc, 1134),
        ("sm4-cbc", Some(Sm4), 16, Cbc, 1134),
        ("sm4-cfb", Some(Sm4), 16, Cfb, 1137),
        ("sm4-ctr", Some(Sm4), 16, Ctr, 1139),
        ("sm4-ecb", Some(Sm4), 16, Ecb, 1133),
        ("sm4-ofb", Some(Sm4), 16, Ofb, 1135),
    ]
};

/// The name `getCipherInfo` reports for `name` (OpenSSL's short name of
/// its NID: aliases resolve, the AES-GCM ones are `id-aesN-gcm`).
fn canonical(name: &'static str) -> &'static str {
    match name {
        "aes128" => "aes-128-cbc",
        "aes192" => "aes-192-cbc",
        "aes256" => "aes-256-cbc",
        "aria128" => "aria-128-cbc",
        "aria192" => "aria-192-cbc",
        "aria256" => "aria-256-cbc",
        "camellia128" => "camellia-128-cbc",
        "camellia192" => "camellia-192-cbc",
        "camellia256" => "camellia-256-cbc",
        "des3" => "des-ede3-cbc",
        "sm4" => "sm4-cbc",
        "des-ede-ecb" => "des-ede",
        "des-ede3-ecb" => "des-ede3",
        "aes-128-gcm" | "id-aes128-GCM" => "id-aes128-gcm",
        "aes-192-gcm" | "id-aes192-GCM" => "id-aes192-gcm",
        "aes-256-gcm" | "id-aes256-GCM" => "id-aes256-gcm",
        other => other,
    }
}

fn spec(name: &str) -> Option<Spec> {
    let c = CIPHERS.iter().find(|c| c.0.eq_ignore_ascii_case(name))?;
    Some(Spec {
        family: c.1,
        key_len: c.2,
        mode: c.3,
        name: canonical(c.0),
        nid: c.4,
    })
}

fn blk(family: Family, key: &[u8]) -> Option<Blk> {
    Some(match (family, key.len()) {
        (Family::Aes, 16) => Blk::Aes128(Box::new(Aes128::new(key.try_into().ok()?))),
        (Family::Aes, 24) => Blk::Aes192(Box::new(Aes192::new(key.try_into().ok()?))),
        (Family::Aes, 32) => Blk::Aes256(Box::new(Aes256::new(key.try_into().ok()?))),
        (Family::Aria, 16) => Blk::Aria128(Box::new(Aria128::new(key.try_into().ok()?))),
        (Family::Aria, 24) => Blk::Aria192(Box::new(Aria192::new(key.try_into().ok()?))),
        (Family::Aria, 32) => Blk::Aria256(Box::new(Aria256::new(key.try_into().ok()?))),
        (Family::Camellia, 16) => {
            Blk::Camellia128(Box::new(Camellia128::new(key.try_into().ok()?)))
        }
        (Family::Camellia, 24) => {
            Blk::Camellia192(Box::new(Camellia192::new(key.try_into().ok()?)))
        }
        (Family::Camellia, 32) => {
            Blk::Camellia256(Box::new(Camellia256::new(key.try_into().ok()?)))
        }
        (Family::Sm4, 16) => Blk::Sm4(Box::new(Sm4::new(key.try_into().ok()?))),
        (Family::Tdes3, 24) => Blk::Tdes3(Box::new(TdesEde3::new(key.try_into().ok()?))),
        (Family::Tdes2, 16) => Blk::Tdes2(Box::new(TdesEde2::new(key.try_into().ok()?))),
        _ => return None,
    })
}

// ------------------------------------------------------------------ GHASH

/// The low 64 bits of the carry-less product of `x` and `y`, by integer
/// multiplication of the operands split into four interleaved bit classes
/// (each class's partial sums fit in the 3-bit holes between its bits, so
/// no carry crosses into a bit that is kept). Constant time.
fn bmul64(x: u64, y: u64) -> u64 {
    const M0: u64 = 0x1111_1111_1111_1111;
    const M1: u64 = M0 << 1;
    const M2: u64 = M0 << 2;
    const M3: u64 = M0 << 3;
    let (x0, x1, x2, x3) = (x & M0, x & M1, x & M2, x & M3);
    let (y0, y1, y2, y3) = (y & M0, y & M1, y & M2, y & M3);
    let m = u64::wrapping_mul;
    let z0 = m(x0, y0) ^ m(x1, y3) ^ m(x2, y2) ^ m(x3, y1);
    let z1 = m(x0, y1) ^ m(x1, y0) ^ m(x2, y3) ^ m(x3, y2);
    let z2 = m(x0, y2) ^ m(x1, y1) ^ m(x2, y0) ^ m(x3, y3);
    let z3 = m(x0, y3) ^ m(x1, y2) ^ m(x2, y1) ^ m(x3, y0);
    (z0 & M0) | (z1 & M1) | (z2 & M2) | (z3 & M3)
}

/// The full 128-bit carry-less product of two 64-bit polynomials.
fn clmul64(x: u64, y: u64) -> u128 {
    let lo = bmul64(x, y);
    let hi = bmul64(x.reverse_bits(), y.reverse_bits()).reverse_bits() >> 1;
    (u128::from(hi) << 64) | u128::from(lo)
}

/// Multiplication in GCM's GF(2^128) (blocks as big-endian `u128`s, the
/// first bit of a block being the coefficient of x^0).
fn gf_mul(x: u128, y: u128) -> u128 {
    // Bit-reflect into natural order, multiply, reduce by
    // x^128 + x^7 + x^2 + x + 1, reflect back.
    let (a, b) = (x.reverse_bits(), y.reverse_bits());
    let (a0, a1) = (a as u64, (a >> 64) as u64);
    let (b0, b1) = (b as u64, (b >> 64) as u64);
    let lo = clmul64(a0, b0);
    let hi = clmul64(a1, b1);
    let mid = clmul64(a0, b1) ^ clmul64(a1, b0);
    let p_lo = lo ^ (mid << 64);
    let p_hi = hi ^ (mid >> 64);
    let fold = |t: u128| t ^ (t << 1) ^ (t << 2) ^ (t << 7);
    let over = (p_hi >> 127) ^ (p_hi >> 126) ^ (p_hi >> 121);
    (p_lo ^ fold(p_hi) ^ fold(over)).reverse_bits()
}

/// A streaming GHASH: whole blocks fold into `acc`, a partial one waits in
/// `buf` until more data or [`Ghash::pad`].
#[derive(Clone)]
struct Ghash {
    h: u128,
    acc: u128,
    buf: [u8; 16],
    n: usize,
}

impl Ghash {
    fn new(h: u128) -> Self {
        Ghash {
            h,
            acc: 0,
            buf: [0; 16],
            n: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        if self.n > 0 {
            let k = data.len().min(16 - self.n);
            self.buf[self.n..self.n + k].copy_from_slice(&data[..k]);
            self.n += k;
            data = &data[k..];
            if self.n < 16 {
                return;
            }
            self.acc = gf_mul(self.acc ^ u128::from_be_bytes(self.buf), self.h);
            self.n = 0;
        }
        let mut chunks = data.chunks_exact(16);
        for c in &mut chunks {
            let mut b = [0u8; 16];
            b.copy_from_slice(c);
            self.acc = gf_mul(self.acc ^ u128::from_be_bytes(b), self.h);
        }
        let rest = chunks.remainder();
        self.buf[..rest.len()].copy_from_slice(rest);
        self.n = rest.len();
    }

    /// Zero-pads and folds a pending partial block.
    fn pad(&mut self) {
        if self.n > 0 {
            self.buf[self.n..].fill(0);
            self.acc = gf_mul(self.acc ^ u128::from_be_bytes(self.buf), self.h);
            self.n = 0;
        }
    }
}

impl Drop for Ghash {
    fn drop(&mut self) {
        self.h = 0;
        self.acc = 0;
        self.buf.zeroize();
    }
}

// ------------------------------------------------------------------ state

/// An authenticated mode's running state.
enum Aead {
    Gcm {
        ghash: Box<Ghash>,
        /// E_K(J0), XORed into the tag.
        ek_j0: u128,
        /// The counter block for the next keystream block.
        ctr: u128,
    },
    ChaChaPoly {
        poly: Box<Poly1305>,
    },
}

/// The running state of a `Cipheriv` / `Decipheriv`.
pub(super) struct CipherState {
    spec: Spec,
    blk: Option<Blk>,
    chacha: Option<Box<ChaCha20>>,
    /// ChaCha's 12-byte nonce and next block counter.
    nonce: [u8; 12],
    counter: u32,
    decrypt: bool,
    padding: bool,
    /// Buffered input of the padded modes.
    buf: Vec<u8>,
    /// The chaining register (CBC: last ciphertext block; CFB: shift
    /// register; OFB: last output block; CTR: counter block).
    reg: Vec<u8>,
    /// The unused tail of the current keystream block.
    ks: Vec<u8>,
    ks_pos: usize,
    aead: Option<Aead>,
    aad_len: u64,
    ct_len: u64,
    /// Whether data has been processed (AAD must come first).
    started: bool,
    /// The tag: computed by `final()` (encrypting) or set by
    /// `setAuthTag()` (decrypting).
    tag: Option<Vec<u8>>,
    tag_len: usize,
}

impl Drop for CipherState {
    fn drop(&mut self) {
        self.buf.zeroize();
        self.reg.zeroize();
        self.ks.zeroize();
        self.nonce.zeroize();
    }
}

impl CipherState {
    /// Advances the keystream by one block into `self.ks`.
    fn refill(&mut self) {
        match self.spec.mode {
            ModeId::Ctr => {
                let mut b = self.reg.clone();
                if let Some(k) = &self.blk {
                    k.enc(&mut b);
                }
                // Big-endian increment of the whole counter block (OpenSSL's
                // CTR mode).
                for x in self.reg.iter_mut().rev() {
                    *x = x.wrapping_add(1);
                    if *x != 0 {
                        break;
                    }
                }
                self.ks = b;
            }
            ModeId::Ofb => {
                if let Some(k) = &self.blk {
                    k.enc(&mut self.reg);
                }
                self.ks.clone_from(&self.reg);
            }
            ModeId::Gcm => {
                if let (Some(k), Some(Aead::Gcm { ctr, .. })) = (&self.blk, &mut self.aead) {
                    let b = k.enc16(*ctr);
                    // inc32: only the low 32 bits count.
                    let low = (*ctr as u32).wrapping_add(1);
                    *ctr = (*ctr & !0xffff_ffffu128) | u128::from(low);
                    self.ks = b.to_be_bytes().to_vec();
                }
            }
            ModeId::ChaCha20 | ModeId::ChaChaPoly => {
                if let Some(c) = &self.chacha {
                    self.ks = c.block(&self.nonce, self.counter).to_vec();
                    self.counter = self.counter.wrapping_add(1);
                }
            }
            _ => {}
        }
        self.ks_pos = 0;
    }

    /// XORs the keystream into `data` (CTR / OFB / GCM / ChaCha).
    fn keystream(&mut self, data: &mut [u8]) {
        for b in data.iter_mut() {
            if self.ks_pos >= self.ks.len() {
                self.refill();
            }
            *b ^= self.ks[self.ks_pos];
            self.ks_pos += 1;
        }
    }

    /// Full-block CFB (the segment size is the block size), byte by byte.
    fn cfb(&mut self, data: &mut [u8]) {
        let Some(k) = &self.blk else { return };
        let bs = k.bs();
        for b in data.iter_mut() {
            if self.ks_pos >= bs {
                self.ks.clone_from(&self.reg);
                k.enc(&mut self.ks);
                self.ks_pos = 0;
            }
            let c = if self.decrypt {
                let c = *b;
                *b ^= self.ks[self.ks_pos];
                c
            } else {
                *b ^= self.ks[self.ks_pos];
                *b
            };
            self.reg[self.ks_pos] = c;
            self.ks_pos += 1;
        }
    }

    /// CFB with 8-bit segments.
    fn cfb8(&mut self, data: &mut [u8]) {
        let Some(k) = &self.blk else { return };
        for b in data.iter_mut() {
            let mut t = self.reg.clone();
            k.enc(&mut t);
            let c = if self.decrypt {
                let c = *b;
                *b ^= t[0];
                c
            } else {
                *b ^= t[0];
                *b
            };
            self.reg.rotate_left(1);
            if let Some(last) = self.reg.last_mut() {
                *last = c;
            }
            t.zeroize();
        }
    }

    /// ECB / CBC over whole blocks of `data` (in place).
    fn blocks(&mut self, data: &mut [u8]) {
        let Some(k) = &self.blk else { return };
        let bs = k.bs();
        for b in data.chunks_exact_mut(bs) {
            match (self.spec.mode, self.decrypt) {
                (ModeId::Ecb, false) => k.enc(b),
                (ModeId::Ecb, true) => k.dec(b),
                (_, false) => {
                    for (x, r) in b.iter_mut().zip(&self.reg) {
                        *x ^= r;
                    }
                    k.enc(b);
                    self.reg.copy_from_slice(b);
                }
                (_, true) => {
                    let c = b.to_vec();
                    k.dec(b);
                    for (x, r) in b.iter_mut().zip(&self.reg) {
                        *x ^= r;
                    }
                    self.reg = c;
                }
            }
        }
    }

    /// Feeds ciphertext into the AEAD authenticator.
    fn auth_ct(&mut self, ct: &[u8]) {
        if !self.started {
            self.started = true;
            match &mut self.aead {
                Some(Aead::Gcm { ghash, .. }) => ghash.pad(),
                Some(Aead::ChaChaPoly { poly }) => pad16(poly, self.aad_len),
                None => {}
            }
        }
        self.ct_len += ct.len() as u64;
        match &mut self.aead {
            Some(Aead::Gcm { ghash, .. }) => ghash.update(ct),
            Some(Aead::ChaChaPoly { poly }) => poly.update(ct),
            None => {}
        }
    }

    fn update(&mut self, input: &[u8]) -> Vec<u8> {
        match self.spec.mode {
            ModeId::Ecb | ModeId::Cbc => {
                let bs = self.blk.as_ref().map_or(16, Blk::bs);
                self.buf.extend_from_slice(input);
                let n = self.buf.len();
                let take = if self.decrypt && self.padding {
                    // Hold the last whole block back for `final()`.
                    if n == 0 { 0 } else { (n - 1) / bs * bs }
                } else {
                    n / bs * bs
                };
                let mut out: Vec<u8> = self.buf.drain(..take).collect();
                self.blocks(&mut out);
                out
            }
            ModeId::Ctr | ModeId::Ofb | ModeId::ChaCha20 => {
                let mut out = input.to_vec();
                self.keystream(&mut out);
                out
            }
            ModeId::Cfb => {
                let mut out = input.to_vec();
                self.cfb(&mut out);
                out
            }
            ModeId::Cfb8 => {
                let mut out = input.to_vec();
                self.cfb8(&mut out);
                out
            }
            ModeId::Gcm | ModeId::ChaChaPoly => {
                let mut out = input.to_vec();
                if self.decrypt {
                    self.auth_ct(input);
                    self.keystream(&mut out);
                } else {
                    self.keystream(&mut out);
                    let ct = out.clone();
                    self.auth_ct(&ct);
                }
                out
            }
        }
    }

    /// The final block(s); `Err` for a padding / length / tag failure.
    fn finish(&mut self) -> Result<Vec<u8>, NodeError> {
        match self.spec.mode {
            ModeId::Ecb | ModeId::Cbc => {
                let bs = self.blk.as_ref().map_or(16, Blk::bs);
                let wrong_len = || {
                    NodeError::ossl(
                        "ERR_OSSL_WRONG_FINAL_BLOCK_LENGTH",
                        "1C80006B",
                        "Provider routines",
                        "wrong final block length",
                    )
                };
                if !self.padding {
                    if self.buf.is_empty() {
                        return Ok(Vec::new());
                    }
                    return Err(wrong_len());
                }
                if self.decrypt {
                    if self.buf.len() != bs {
                        return Err(wrong_len());
                    }
                    let mut b = core::mem::take(&mut self.buf);
                    self.blocks(&mut b);
                    let p = usize::from(b[bs - 1]);
                    let ok = p >= 1 && p <= bs && b[bs - p..].iter().all(|&x| usize::from(x) == p);
                    if !ok {
                        b.zeroize();
                        return Err(NodeError::ossl(
                            "ERR_OSSL_BAD_DECRYPT",
                            "1C800064",
                            "Provider routines",
                            "bad decrypt",
                        ));
                    }
                    b.truncate(bs - p);
                    Ok(b)
                } else {
                    let mut b = core::mem::take(&mut self.buf);
                    let p = bs - b.len() % bs;
                    b.resize(b.len() + p, p as u8);
                    self.blocks(&mut b);
                    Ok(b)
                }
            }
            ModeId::Gcm | ModeId::ChaChaPoly => {
                if !self.started {
                    self.auth_ct(&[]);
                }
                let tag = self.compute_tag();
                if self.decrypt {
                    let ok = self.tag.as_ref().is_some_and(|t| {
                        let mut d = 0u8;
                        for (a, b) in t.iter().zip(&tag) {
                            d |= a ^ b;
                        }
                        d == 0 && !t.is_empty() && t.len() <= tag.len()
                    });
                    if !ok {
                        return Err(NodeError::plain(
                            "Unsupported state or unable to authenticate data",
                        ));
                    }
                } else {
                    self.tag = Some(tag[..self.tag_len.min(16)].to_vec());
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn compute_tag(&mut self) -> Vec<u8> {
        let (aad_bits, ct_bits) = (self.aad_len * 8, self.ct_len * 8);
        match self.aead.take() {
            Some(Aead::Gcm {
                mut ghash, ek_j0, ..
            }) => {
                ghash.pad();
                let mut lens = [0u8; 16];
                lens[..8].copy_from_slice(&aad_bits.to_be_bytes());
                lens[8..].copy_from_slice(&ct_bits.to_be_bytes());
                ghash.update(&lens);
                (ghash.acc ^ ek_j0).to_be_bytes().to_vec()
            }
            Some(Aead::ChaChaPoly { mut poly }) => {
                pad16(&mut poly, self.ct_len);
                let mut lens = [0u8; 16];
                lens[..8].copy_from_slice(&self.aad_len.to_le_bytes());
                lens[8..].copy_from_slice(&self.ct_len.to_le_bytes());
                poly.update(&lens);
                poly.finish().to_vec()
            }
            None => Vec::new(),
        }
    }
}

/// Zero-pads Poly1305's input after `len` bytes to a 16-byte boundary.
fn pad16(poly: &mut Poly1305, len: u64) {
    let r = (len % 16) as usize;
    if r != 0 {
        poly.update(&[0u8; 16][..16 - r]);
    }
}

fn invalid_key(cx: &mut Ctx<'_>) -> NanBox {
    NodeError::range("ERR_CRYPTO_INVALID_KEYLEN", "Invalid key length").throw(cx)
}

fn invalid_iv(cx: &mut Ctx<'_>) -> NanBox {
    NodeError::type_err("ERR_CRYPTO_INVALID_IV", "Invalid initialization vector").throw(cx)
}

/// `cipherNew(name, key, iv, decrypt, authTagLength)` → a cipher object.
fn cipher_new(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let name = string(cx, arg(a, 0))?;
    let Some(spec) = spec(&name) else {
        return Err(NodeError::err("ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher").throw(cx));
    };
    let mut key = bytes(cx, arg(a, 1))?;
    let iv = opt_bytes(cx, arg(a, 2))?;
    let decrypt = cx.to_boolean(arg(a, 3));
    let tag_len = match cx.type_of(arg(a, 4)) {
        "number" => usize_arg(cx, arg(a, 4))?,
        _ => 16,
    };
    if key.len() != spec.key_len {
        key.zeroize();
        return Err(invalid_key(cx));
    }
    let iv_ok = match (spec.mode, &iv) {
        (ModeId::Ecb, None) => true,
        (ModeId::Ecb, Some(v)) => v.is_empty(),
        (ModeId::Gcm, Some(v)) => !v.is_empty(),
        (ModeId::ChaChaPoly, Some(v)) => (1..=12).contains(&v.len()),
        (_, Some(v)) => v.len() == spec.iv_len(),
        (_, None) => false,
    };
    if !iv_ok {
        key.zeroize();
        return Err(invalid_iv(cx));
    }
    let iv = iv.unwrap_or_default();
    let st = new_state(spec, &key, iv, decrypt, tag_len);
    key.zeroize();
    match st {
        Some(st) => Ok(wrap(cx, RefCell::new(st))),
        None => Err(invalid_key(cx)),
    }
}

/// A fresh cipher state (`None` for a key the cipher cannot take).
fn new_state(
    spec: Spec,
    key: &[u8],
    iv: Vec<u8>,
    decrypt: bool,
    tag_len: usize,
) -> Option<CipherState> {
    let mut st = CipherState {
        spec,
        blk: None,
        chacha: None,
        nonce: [0; 12],
        counter: 0,
        decrypt,
        padding: true,
        buf: Vec::new(),
        reg: iv.clone(),
        ks: Vec::new(),
        ks_pos: 0,
        aead: None,
        aad_len: 0,
        ct_len: 0,
        started: false,
        tag: None,
        tag_len,
    };
    match spec.family {
        Some(f) => {
            let b = blk(f, key)?;
            let bs = b.bs();
            st.ks_pos = bs;
            if spec.mode == ModeId::Gcm {
                let h = b.enc16(0);
                let j0 = if iv.len() == 12 {
                    let mut j = [0u8; 16];
                    j[..12].copy_from_slice(&iv);
                    j[15] = 1;
                    u128::from_be_bytes(j)
                } else {
                    let mut g = Ghash::new(h);
                    g.update(&iv);
                    g.pad();
                    let mut lens = [0u8; 16];
                    lens[8..].copy_from_slice(&((iv.len() as u64) * 8).to_be_bytes());
                    g.update(&lens);
                    g.acc
                };
                let ek_j0 = b.enc16(j0);
                let low = (j0 as u32).wrapping_add(1);
                st.aead = Some(Aead::Gcm {
                    ghash: Box::new(Ghash::new(h)),
                    ek_j0,
                    ctr: (j0 & !0xffff_ffffu128) | u128::from(low),
                });
                st.ks_pos = 0;
                st.ks = Vec::new();
            }
            st.blk = Some(b);
        }
        None => {
            let k = <&[u8; 32]>::try_from(key).ok()?;
            let c = Box::new(ChaCha20::new(k));
            if spec.mode == ModeId::ChaCha20 {
                st.counter = u32::from_le_bytes([iv[0], iv[1], iv[2], iv[3]]);
                st.nonce.copy_from_slice(&iv[4..16]);
            } else {
                // A short nonce is left-padded with zeros (OpenSSL).
                st.nonce[12 - iv.len()..].copy_from_slice(&iv);
                let mut pk = c.block(&st.nonce, 0);
                let mut k32 = [0u8; 32];
                k32.copy_from_slice(&pk[..32]);
                st.aead = Some(Aead::ChaChaPoly {
                    poly: Box::new(Poly1305::new(&k32)),
                });
                pk.zeroize();
                k32.zeroize();
                st.counter = 1;
            }
            st.chacha = Some(c);
        }
    }
    Some(st)
}

/// One-shot CBC encryption / decryption with PKCS#7 padding (`None` on a
/// bad key, IV or padding) — for password-protected keys.
pub(super) fn cbc(
    name: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    decrypt: bool,
) -> Option<Vec<u8>> {
    let s = spec(name)?;
    if s.mode != ModeId::Cbc || iv.len() != s.iv_len() || key.len() != s.key_len {
        return None;
    }
    let mut st = new_state(s, key, iv.to_vec(), decrypt, 16)?;
    let mut out = st.update(data);
    out.extend(st.finish().ok()?);
    Some(out)
}

fn with_state<T>(
    cx: &mut Ctx<'_>,
    h: NanBox,
    f: impl FnOnce(&mut CipherState) -> T,
) -> Result<T, NanBox> {
    match cx.native_state::<RefCell<CipherState>>(h) {
        Some(s) => Ok(f(&mut s.borrow_mut())),
        None => Err(NodeError::err("ERR_CRYPTO_INVALID_STATE", "Invalid state").throw(cx)),
    }
}

/// `cipherUpdate(c, data)` → output bytes.
fn cipher_update(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let data = bytes(cx, arg(a, 1))?;
    let out = with_state(cx, arg(a, 0), |s| s.update(&data))?;
    Ok(cx.new_uint8_array(out))
}

/// `cipherFinal(c)` → the last output bytes (throws on a padding or
/// authentication failure).
fn cipher_final(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    match with_state(cx, arg(a, 0), CipherState::finish)? {
        Ok(out) => Ok(cx.new_uint8_array(out)),
        Err(e) => Err(e.throw(cx)),
    }
}

/// `cipherSetAAD(c, aad)` → whether it was accepted (before any data).
fn cipher_set_aad(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let aad = bytes(cx, arg(a, 1))?;
    let ok = with_state(cx, arg(a, 0), |s| {
        if s.started {
            return false;
        }
        s.aad_len += aad.len() as u64;
        match &mut s.aead {
            Some(Aead::Gcm { ghash, .. }) => {
                ghash.update(&aad);
                true
            }
            Some(Aead::ChaChaPoly { poly }) => {
                poly.update(&aad);
                true
            }
            None => false,
        }
    })?;
    Ok(cx.boolean(ok))
}

/// `cipherGetAuthTag(c)` → the tag computed by `final()`, or `undefined`.
fn cipher_get_tag(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let t = with_state(
        cx,
        arg(a, 0),
        |s| {
            if s.decrypt { None } else { s.tag.clone() }
        },
    )?;
    Ok(match t {
        Some(t) => cx.new_uint8_array(t),
        None => cx.undefined(),
    })
}

/// `cipherSetAuthTag(c, tag)`.
fn cipher_set_tag(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let tag = bytes(cx, arg(a, 1))?;
    with_state(cx, arg(a, 0), |s| s.tag = Some(tag))?;
    Ok(cx.undefined())
}

/// `cipherSetPadding(c, on)`.
fn cipher_set_padding(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let on = cx.to_boolean(arg(a, 1));
    with_state(cx, arg(a, 0), |s| s.padding = on)?;
    Ok(cx.undefined())
}

/// `ciphers()` → the `getCiphers()` list.
fn ciphers(cx: &mut Ctx<'_>, _a: &[NanBox]) -> R {
    let v: Vec<NanBox> = CIPHERS.iter().map(|c| cx.string(c.0)).collect();
    Ok(cx.new_array(v))
}

/// `cipherInfo(nameOrNid)` → `[name, nid, blockSize, ivLength, keyLength,
/// mode]` or `null`.
fn cipher_info(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let v = arg(a, 0);
    let spec = if cx.type_of(v) == "number" {
        let nid = cx.to_number(v)? as u32;
        CIPHERS.iter().find(|c| c.4 == nid).and_then(|c| spec(c.0))
    } else {
        let n: String = string(cx, v)?;
        spec(&n)
    };
    let Some(s) = spec else {
        return Ok(cx.null());
    };
    let parts = vec![
        cx.string(s.name),
        cx.number(f64::from(s.nid)),
        cx.number(s.block_size() as f64),
        cx.number(s.iv_len() as f64),
        cx.number(s.key_len as f64),
        cx.string(s.mode_name()),
    ];
    Ok(cx.new_array(parts))
}

pub(super) const PRIMS: &[(&str, fn(&mut Ctx<'_>, &[NanBox]) -> R)] = &[
    ("cipherNew", cipher_new),
    ("cipherUpdate", cipher_update),
    ("cipherFinal", cipher_final),
    ("cipherSetAAD", cipher_set_aad),
    ("cipherGetAuthTag", cipher_get_tag),
    ("cipherSetAuthTag", cipher_set_tag),
    ("cipherSetPadding", cipher_set_padding),
    ("ciphers", ciphers),
    ("cipherInfo", cipher_info),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghash_matches_reference() {
        // Bit-serial reference multiply (SP 800-38D Algorithm 1).
        fn reference(x: u128, y: u128) -> u128 {
            let r: u128 = 0xe1 << 120;
            let (mut z, mut v) = (0u128, y);
            for i in 0..128 {
                if (x >> (127 - i)) & 1 == 1 {
                    z ^= v;
                }
                v = if v & 1 == 1 { (v >> 1) ^ r } else { v >> 1 };
            }
            z
        }
        let mut s = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
        for _ in 0..200 {
            s = s
                .wrapping_mul(0x2545_f491_4f6c_dd1d_9e37_79b9_7f4a_7c15)
                .rotate_left(17)
                ^ 0x55;
            let t = s.rotate_left(64) ^ 0xdead_beef;
            assert_eq!(gf_mul(s, t), reference(s, t));
        }
        assert_eq!(
            gf_mul(u128::MAX, u128::MAX),
            reference(u128::MAX, u128::MAX)
        );
    }
}
