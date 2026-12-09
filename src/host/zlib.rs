//! The native half of `node:zlib` (ROADMAP §4.5): streaming deflate / zlib /
//! gzip / brotli engines over the pure-Rust `compcol` codecs, called only by
//! the engine-owned module source `js/zlib.js`, which owns Node's API shape
//! (option validation, the `Transform` classes, the convenience functions,
//! error objects).
//!
//! The primitives are installed on the module registry's host object the
//! first time `require('zlib')` / `import 'node:zlib'` evaluates the (lazy)
//! module, so a program that never touches it pays nothing.
//!
//! An engine is a plain JS object carrying its codec as native state. One
//! `write(engine, bytes, flush, limit)` call feeds a whole chunk and returns
//! every byte it produced, applying a zlib flush mode (`Z_NO_FLUSH` …
//! `Z_BLOCK`) at the end; a failure comes back as `[message, code, errno]`
//! for the JS side to raise as Node does. The engine reproduces what zlib
//! decides around the codec: header checks with zlib's messages (`incorrect
//! header check`, `unknown compression method`, `invalid window size`),
//! concatenated gzip members (a zero byte after a member ends the input, as
//! in Node), trailing bytes after a zlib / raw / brotli stream ignored,
//! `Unzip`'s sniffing of the gzip magic, preset dictionaries (`Missing
//! dictionary` / `Bad dictionary`) and `unexpected end of file` when a
//! finishing write leaves the stream incomplete.
//!
//! What `compcol` has no knob for is accepted and ignored: brotli's `mode`,
//! `lgwin`, `lgblock`, size hint and the other parameters besides `quality`
//! (itself capped at [`MAX_BROTLI_QUALITY`]), and a brotli flush (the
//! encoder emits its data at the end).

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use std::collections::HashMap;

use compcol::{
    Decoder as _, Encoder as _, Error, Flush, Progress, Status, brotli, deflate, gzip, zlib,
};

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;

// Node's mode numbers (`zlib.constants.DEFLATE` …).
const DEFLATE: u8 = 1;
const INFLATE: u8 = 2;
const GZIP: u8 = 3;
const GUNZIP: u8 = 4;
const DEFLATERAW: u8 = 5;
const INFLATERAW: u8 = 6;
const UNZIP: u8 = 7;
const BROTLI_DECODE: u8 = 8;
const BROTLI_ENCODE: u8 = 9;

/// The highest brotli quality handed to `compcol`. Its qualities 9-11 run
/// an optimal parser that is pathologically slow on long runs (seconds for
/// 100 KB of zeros) for no better ratio than 8 on typical data, and Node's
/// default quality is 11, so 9-11 compress as 8.
const MAX_BROTLI_QUALITY: u8 = 8;

// zlib's flush modes.
const Z_PARTIAL_FLUSH: u8 = 1;
const Z_SYNC_FLUSH: u8 = 2;
const Z_FULL_FLUSH: u8 = 3;
const Z_FINISH: u8 = 4;
const Z_BLOCK: u8 = 5;

/// A failure as zlib reports it: message, Node `code`, `errno` (0 for
/// none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZErr(&'static str, &'static str, i32);

const DATA: &str = "Z_DATA_ERROR";
const fn data(msg: &'static str) -> ZErr {
    ZErr(msg, DATA, -3)
}
const UNEXPECTED_END: ZErr = ZErr("unexpected end of file", "Z_BUF_ERROR", -5);
const TOO_LARGE: ZErr = ZErr("", "ERR_BUFFER_TOO_LARGE", 0);

// (Boxed: the encoders are kilobytes each, and differ in size.)
enum Enc {
    Raw(Box<deflate::Encoder>),
    Zlib(Box<zlib::Encoder>),
    Gzip(Box<gzip::Encoder>),
    Brotli(BrotliEnc),
}

/// A brotli encoder, held on the thread that made it (the loop thread): its
/// `compcol` type keeps `Rc` caches, so it is not `Send`, while every other
/// codec is, and an [`Engine`] goes to the I/O pool for an asynchronous
/// write. The engine holds only the encoder's key in this thread's table;
/// `write_async` runs a brotli-encoding engine's work on the loop thread.
struct BrotliEnc(u64);

std::thread_local! {
    static BROTLI_ENCODERS: RefCell<(u64, HashMap<u64, Box<brotli::Encoder>>)> =
        RefCell::new((0, HashMap::new()));
}

impl BrotliEnc {
    fn new(enc: brotli::Encoder) -> Self {
        BROTLI_ENCODERS.with(|t| {
            let mut t = t.borrow_mut();
            t.0 += 1;
            let id = t.0;
            t.1.insert(id, Box::new(enc));
            Self(id)
        })
    }

    /// Runs `f` on the encoder. (Only ever called on the thread that made
    /// it: `write_async` keeps brotli-encoding engines on the loop thread.)
    fn with<R>(&self, f: impl FnOnce(&mut brotli::Encoder) -> R) -> R {
        BROTLI_ENCODERS.with(|t| {
            let mut t = t.borrow_mut();
            let e = t
                .1
                .get_mut(&self.0)
                .expect("a brotli encoder used off the thread that made it");
            f(e)
        })
    }
}

impl Drop for BrotliEnc {
    fn drop(&mut self) {
        // (At thread exit the table may already be gone.)
        let _ = BROTLI_ENCODERS.try_with(|t| {
            if let Ok(mut t) = t.try_borrow_mut() {
                t.1.remove(&self.0);
            }
        });
    }
}

enum Dec {
    /// `Unzip` before the first two bytes told gzip from zlib.
    Sniff,
    Raw(deflate::Decoder),
    Zlib(zlib::Decoder),
    Gzip(gzip::Decoder),
    Brotli(brotli::Decoder),
}

enum Codec {
    Enc(Enc),
    Dec(Dec),
}

/// How the engine was configured (kept for `reset` and for `Unzip`'s
/// late choice of decoder).
#[derive(Clone)]
struct Config {
    mode: u8,
    level: u8,
    window_bits: u8,
    mem_level: u8,
    strategy: deflate::Strategy,
    dictionary: Vec<u8>,
    quality: u8,
}

/// One `node:zlib` stream's state.
struct Engine {
    cfg: Config,
    codec: Codec,
    /// The current stream (or gzip member) has ended.
    ended: bool,
    /// gunzip: a zero byte followed a member, so the rest is ignored.
    ignore_rest: bool,
    /// The first bytes of the current stream or member (header checks).
    head: [u8; 3],
    head_len: usize,
    /// Bytes of the current stream or member the codec has consumed.
    member_pos: usize,
    /// `Unzip`: the bytes held back until the format is known.
    pending: Vec<u8>,
}

fn strategy(n: u8) -> deflate::Strategy {
    match n {
        1 => deflate::Strategy::Filtered,
        2 => deflate::Strategy::HuffmanOnly,
        3 => deflate::Strategy::Rle,
        4 => deflate::Strategy::Fixed,
        _ => deflate::Strategy::Default,
    }
}

impl Config {
    fn deflate(&self) -> deflate::EncoderConfig {
        deflate::EncoderConfig::new()
            .with_level(self.level)
            .with_window_bits(self.window_bits)
            .with_mem_level(self.mem_level)
            .with_strategy(self.strategy)
    }

    fn codec(&self) -> Codec {
        let dict = &self.dictionary;
        match self.mode {
            DEFLATE => {
                let e = zlib::Encoder::with_deflate_config(self.deflate());
                Codec::Enc(Enc::Zlib(Box::new(if dict.is_empty() {
                    e
                } else {
                    e.with_dictionary(dict)
                })))
            }
            DEFLATERAW => {
                let e = deflate::Encoder::with_config(self.deflate());
                Codec::Enc(Enc::Raw(Box::new(if dict.is_empty() {
                    e
                } else {
                    e.with_dictionary(dict)
                })))
            }
            GZIP => Codec::Enc(Enc::Gzip(Box::new(gzip::Encoder::with_deflate_config(
                self.deflate(),
            )))),
            BROTLI_ENCODE => Codec::Enc(Enc::Brotli(BrotliEnc::new(
                brotli::Encoder::with_config(brotli::EncoderConfig {
                    quality: self.quality.min(MAX_BROTLI_QUALITY),
                }),
            ))),
            INFLATE => Codec::Dec(Dec::Zlib(zlib::Decoder::new())),
            GUNZIP => Codec::Dec(Dec::Gzip(gzip_decoder())),
            INFLATERAW => {
                let c = deflate::DecoderConfig::new()
                    .with_window_size(1usize << self.window_bits.clamp(8, 15))
                    .with_dictionary(dict.clone());
                Codec::Dec(Dec::Raw(deflate::Decoder::with_config(c)))
            }
            BROTLI_DECODE => Codec::Dec(Dec::Brotli(brotli::Decoder::new())),
            _ => Codec::Dec(Dec::Sniff),
        }
    }
}

fn gzip_decoder() -> gzip::Decoder {
    gzip::Decoder::new().with_multi_member(false)
}

/// The writable tail of `out` past `filled`, grown (geometrically) when
/// less than 4 KiB is left.
fn spare(out: &mut Vec<u8>, filled: usize) -> &mut [u8] {
    if out.len() - filled < 4096 {
        let grow = filled.clamp(8 * 1024, 64 * 1024 * 1024);
        out.resize(filled + grow, 0);
    }
    &mut out[filled..]
}

/// The output being collected by one `write`, with its byte budget.
struct Out {
    buf: Vec<u8>,
    filled: usize,
    limit: usize,
}

impl Out {
    fn new(hint: usize, limit: usize) -> Self {
        Self {
            buf: vec![0; hint.clamp(4096, 1 << 24)],
            filled: 0,
            limit,
        }
    }

    /// Runs one codec step into the writable tail.
    fn step(
        &mut self,
        f: impl FnOnce(&mut [u8]) -> Result<(Progress, Status), Error>,
    ) -> Result<Result<(Progress, Status), Error>, ZErr> {
        let r = f(spare(&mut self.buf, self.filled));
        if let Ok((p, _)) = r {
            self.filled += p.written;
            if self.filled > self.limit {
                return Err(TOO_LARGE);
            }
        }
        Ok(r)
    }

    fn finish(mut self) -> Vec<u8> {
        self.buf.truncate(self.filled);
        self.buf
    }
}

/// zlib's message for a codec failure (`brotli`: Node's brotli shape).
fn map_err(e: Error, brotli: bool) -> ZErr {
    if brotli {
        return match e {
            Error::UnexpectedEnd => UNEXPECTED_END,
            Error::InvalidHuffmanTree => ZErr(
                "Decompression failed",
                "ERR__ERROR_FORMAT_HUFFMAN_SPACE",
                -7,
            ),
            Error::InvalidDistance => {
                ZErr("Decompression failed", "ERR__ERROR_FORMAT_DISTANCE", -16)
            }
            _ => ZErr("Decompression failed", "ERR__ERROR_FORMAT_PADDING_1", -14),
        };
    }
    match e {
        Error::UnexpectedEnd => UNEXPECTED_END,
        Error::BadHeader => data("incorrect header check"),
        Error::Unsupported => data("unknown header flags set"),
        Error::InvalidBlockType => data("invalid block type"),
        Error::InvalidHuffmanTree => data("invalid code lengths set"),
        Error::InvalidDistance => data("invalid distance too far back"),
        Error::ChecksumMismatch => data("incorrect data check"),
        Error::TrailerMismatch => data("incorrect length check"),
        Error::NeedDictionary => ZErr("Missing dictionary", "Z_NEED_DICT", 2),
        _ => data("invalid stored block lengths"),
    }
}

/// Runs `$body` with `$e` bound to the encoder inside `$enc`, whatever its
/// format.
macro_rules! with_enc {
    ($enc:expr, $e:ident => $body:expr) => {
        match $enc {
            Enc::Raw($e) => $body,
            Enc::Zlib($e) => $body,
            Enc::Gzip($e) => $body,
            Enc::Brotli(b) => b.with(|$e| $body),
        }
    };
}

impl Engine {
    fn new(cfg: Config) -> Self {
        let codec = cfg.codec();
        Self {
            cfg,
            codec,
            ended: false,
            ignore_rest: false,
            head: [0; 3],
            head_len: 0,
            member_pos: 0,
            pending: Vec::new(),
        }
    }

    fn reset(&mut self) {
        match &mut self.codec {
            Codec::Enc(e) => with_enc!(e, e => e.reset()),
            Codec::Dec(Dec::Raw(d)) => d.reset(),
            Codec::Dec(Dec::Zlib(d)) => d.reset(),
            Codec::Dec(Dec::Gzip(d)) => d.reset(),
            Codec::Dec(Dec::Brotli(d)) => d.reset(),
            Codec::Dec(Dec::Sniff) => {}
        }
        if self.cfg.mode == UNZIP {
            self.codec = Codec::Dec(Dec::Sniff);
        }
        self.ended = false;
        self.ignore_rest = false;
        self.head_len = 0;
        self.member_pos = 0;
        self.pending.clear();
    }

    fn params(&mut self, level: u8, strat: u8) {
        let s = strategy(strat);
        self.cfg.level = level;
        self.cfg.strategy = s;
        match &mut self.codec {
            Codec::Enc(Enc::Raw(e)) => e.set_params(level, s),
            Codec::Enc(Enc::Zlib(e)) => e.set_params(level, s),
            Codec::Enc(Enc::Gzip(e)) => e.set_params(level, s),
            _ => {}
        }
    }

    /// Feeds `input`, then applies `flush`; the bytes produced.
    fn write(&mut self, input: &[u8], flush: u8, limit: usize) -> Result<Vec<u8>, ZErr> {
        match &mut self.codec {
            Codec::Enc(enc) => {
                let mut out = Out::new(input.len() / 2 + 64, limit);
                if !self.ended {
                    encode(enc, input, flush, &mut out)?;
                    if flush == Z_FINISH {
                        self.ended = true;
                    }
                }
                Ok(out.finish())
            }
            Codec::Dec(_) => {
                let mut out = Out::new(input.len().saturating_mul(3) + 64, limit);
                self.decode(input, flush, &mut out)?;
                Ok(out.finish())
            }
        }
    }

    fn decode(&mut self, input: &[u8], flush: u8, out: &mut Out) -> Result<(), ZErr> {
        if matches!(self.codec, Codec::Dec(Dec::Sniff)) {
            self.pending.extend_from_slice(input);
            let p = &self.pending;
            let gz = match p.as_slice() {
                [0x1f, 0x8b, ..] => Some(true),
                [0x1f] => None,
                [] => None,
                _ => Some(false),
            };
            let Some(gz) = gz else {
                return if flush == Z_FINISH {
                    Err(UNEXPECTED_END)
                } else {
                    Ok(())
                };
            };
            self.codec = Codec::Dec(if gz {
                Dec::Gzip(gzip_decoder())
            } else {
                Dec::Zlib(zlib::Decoder::new())
            });
            let held = core::mem::take(&mut self.pending);
            return self.decode_bytes(&held, flush, out);
        }
        self.decode_bytes(input, flush, out)
    }

    /// Whether this decoder handles gzip (concatenated members).
    fn is_gzip(&self) -> bool {
        matches!(self.codec, Codec::Dec(Dec::Gzip(_)))
    }

    /// Records the next header bytes of `input` (which starts at the
    /// current member offset) and checks them as zlib does.
    fn check_head(&mut self, input: &[u8]) -> Result<(), ZErr> {
        let (need, gz) = match self.codec {
            Codec::Dec(Dec::Gzip(_)) => (3, true),
            Codec::Dec(Dec::Zlib(_)) => (2, false),
            _ => return Ok(()),
        };
        if self.head_len >= need {
            return Ok(());
        }
        while self.head_len < need {
            let Some(&b) = self
                .head_len
                .checked_sub(self.member_pos)
                .and_then(|i| input.get(i))
            else {
                break;
            };
            self.head[self.head_len] = b;
            self.head_len += 1;
        }
        let h = &self.head[..self.head_len];
        if gz {
            if h.first().is_some_and(|&b| b != 0x1f) || h.get(1).is_some_and(|&b| b != 0x8b) {
                return Err(data("incorrect header check"));
            }
            if h.get(2).is_some_and(|&b| b != 8) {
                return Err(data("unknown compression method"));
            }
        } else if let [cmf, flg] = *h {
            if (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 {
                return Err(data("incorrect header check"));
            }
            if cmf & 0x0f != 8 {
                return Err(data("unknown compression method"));
            }
            let wb = self.cfg.window_bits;
            let bits = (cmf >> 4) + 8;
            if bits > 15 || (wb != 0 && bits > wb) {
                return Err(data("invalid window size"));
            }
        }
        Ok(())
    }

    fn decode_bytes(&mut self, mut input: &[u8], flush: u8, out: &mut Out) -> Result<(), ZErr> {
        let brotli = matches!(self.codec, Codec::Dec(Dec::Brotli(_)));
        loop {
            if self.ignore_rest {
                return Ok(());
            }
            if self.ended {
                if !self.is_gzip() || input.is_empty() {
                    // Trailing bytes after a zlib / raw / brotli stream are
                    // ignored, as Node does.
                    return Ok(());
                }
                if input[0] == 0 {
                    self.ignore_rest = true;
                    return Ok(());
                }
                // Another gzip member.
                if let Codec::Dec(Dec::Gzip(d)) = &mut self.codec {
                    d.reset();
                }
                self.ended = false;
                self.head_len = 0;
                self.member_pos = 0;
            }
            self.check_head(input)?;
            let Codec::Dec(dec) = &mut self.codec else {
                return Ok(());
            };
            let r = out.step(|buf| match dec {
                Dec::Raw(d) => d.decode(input, buf),
                Dec::Zlib(d) => d.decode(input, buf),
                Dec::Gzip(d) => d.decode(input, buf),
                Dec::Brotli(d) => d.decode(input, buf),
                Dec::Sniff => Ok((Progress::default(), Status::InputEmpty)),
            })?;
            let (p, st) = match r {
                Ok(v) => v,
                Err(Error::NeedDictionary) => {
                    let Dec::Zlib(d) = dec else {
                        return Err(map_err(Error::NeedDictionary, brotli));
                    };
                    if self.cfg.dictionary.is_empty() {
                        return Err(ZErr("Missing dictionary", "Z_NEED_DICT", 2));
                    }
                    if d.set_dictionary(&self.cfg.dictionary).is_err() {
                        return Err(ZErr("Bad dictionary", "Z_NEED_DICT", 2));
                    }
                    continue;
                }
                Err(e) => return Err(map_err(e, brotli)),
            };
            input = &input[p.consumed..];
            self.member_pos += p.consumed;
            match st {
                Status::StreamEnd => self.ended = true,
                Status::OutputFull => {}
                Status::InputEmpty => {
                    if input.is_empty() {
                        break;
                    }
                }
            }
            if p.consumed == 0 && p.written == 0 && st != Status::StreamEnd {
                if input.is_empty() {
                    break;
                }
                return Err(map_err(Error::Corrupt, brotli));
            }
        }
        if flush == Z_FINISH && !self.ended && !self.ignore_rest {
            self.finish_decode(out, brotli)?;
        }
        Ok(())
    }

    /// End of input: the stream must end here.
    fn finish_decode(&mut self, out: &mut Out, brotli: bool) -> Result<(), ZErr> {
        let Codec::Dec(dec) = &mut self.codec else {
            return Ok(());
        };
        if self.member_pos == 0 {
            return Err(UNEXPECTED_END);
        }
        loop {
            let r = out.step(|buf| match dec {
                Dec::Raw(d) => d.finish(buf),
                Dec::Zlib(d) => d.finish(buf),
                Dec::Gzip(d) => d.finish(buf),
                Dec::Brotli(d) => d.finish(buf),
                Dec::Sniff => Err(Error::UnexpectedEnd),
            })?;
            match r {
                Ok((_, Status::StreamEnd)) => {
                    self.ended = true;
                    return Ok(());
                }
                Ok((p, _)) if p.written > 0 => {}
                Ok(_) | Err(Error::UnexpectedEnd) => return Err(UNEXPECTED_END),
                Err(Error::NeedDictionary) => {
                    return Err(ZErr("Missing dictionary", "Z_NEED_DICT", 2));
                }
                Err(e) => return Err(map_err(e, brotli)),
            }
        }
    }
}

fn enc_err(e: Error) -> ZErr {
    let _ = e;
    ZErr("Compression failed", "Z_STREAM_ERROR", -2)
}

/// Feeds all of `input` to `enc`, then applies `flush`.
fn encode(enc: &mut Enc, mut input: &[u8], flush: u8, out: &mut Out) -> Result<(), ZErr> {
    while !input.is_empty() {
        let (p, _) = with_enc!(enc, e => out.step(|buf| e.encode(input, buf)))?.map_err(enc_err)?;
        input = &input[p.consumed..];
        if p.consumed == 0 && p.written == 0 {
            return Err(enc_err(Error::Corrupt));
        }
    }
    match flush {
        Z_PARTIAL_FLUSH | Z_SYNC_FLUSH | Z_FULL_FLUSH | Z_BLOCK => loop {
            let (p, st) = match enc {
                Enc::Raw(e) => out.step(|buf| match flush {
                    Z_PARTIAL_FLUSH => e.flush_partial(buf),
                    Z_BLOCK => e.flush_block(buf),
                    Z_FULL_FLUSH => e.flush(buf, Flush::Full),
                    _ => e.flush(buf, Flush::Sync),
                }),
                Enc::Zlib(e) => out.step(|buf| match flush {
                    Z_PARTIAL_FLUSH => e.flush_partial(buf),
                    Z_BLOCK => e.flush_block(buf),
                    Z_FULL_FLUSH => e.flush(buf, Flush::Full),
                    _ => e.flush(buf, Flush::Sync),
                }),
                Enc::Gzip(e) => out.step(|buf| match flush {
                    Z_PARTIAL_FLUSH => e.flush_partial(buf),
                    Z_BLOCK => e.flush_block(buf),
                    Z_FULL_FLUSH => e.flush(buf, Flush::Full),
                    _ => e.flush(buf, Flush::Sync),
                }),
                Enc::Brotli(b) => b.with(|e| out.step(|buf| e.flush(buf, Flush::Sync))),
            }?
            .map_err(enc_err)?;
            if st != Status::OutputFull || (p.written == 0 && p.consumed == 0) {
                break;
            }
        },
        Z_FINISH => loop {
            let (p, st) = with_enc!(enc, e => out.step(|buf| e.finish(buf)))?.map_err(enc_err)?;
            if st == Status::StreamEnd {
                break;
            }
            if p.written == 0 {
                return Err(enc_err(Error::Corrupt));
            }
        },
        _ => {}
    }
    Ok(())
}

// ------------------------------------------------------------------- crc32

/// The CRC-32 (IEEE, reflected) tables for slicing by eight.
const CRC_TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut s = 1;
        while s < 8 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            s += 1;
        }
        i += 1;
    }
    t
};

/// Continues the CRC-32 `crc` over `data` (`crc` 0 starts one).
fn crc32(crc: u32, data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut c = !crc;
    let (chunks, rest) = data.as_chunks::<8>();
    for b in chunks {
        let lo = c ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        c = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][b[4] as usize]
            ^ t[2][b[5] as usize]
            ^ t[1][b[6] as usize]
            ^ t[0][b[7] as usize];
    }
    for &b in rest {
        c = (c >> 8) ^ t[0][((c ^ u32::from(b)) & 0xff) as usize];
    }
    !c
}

// --------------------------------------------------------------- bindings

type R = Result<NanBox, NanBox>;

fn arg(a: &[NanBox], i: usize) -> NanBox {
    a.get(i).copied().unwrap_or_else(NanBox::undefined)
}

/// A small integer argument (validated by the JS side).
fn small(cx: &mut Ctx<'_>, v: NanBox) -> Result<u8, NanBox> {
    let n = cx.to_number(v)?;
    Ok(if n.is_finite() && n >= 0.0 {
        n.min(255.0) as u8
    } else {
        0
    })
}

/// An engine object's native state. While an asynchronous write runs, the
/// engine is out on the I/O pool (`engine` is `None`, `busy` is set); a
/// `close` meanwhile marks the slot `closed`, and the engine is dropped when
/// it comes back instead of going back in.
#[derive(Default)]
struct Slot {
    engine: RefCell<Option<Engine>>,
    busy: Cell<bool>,
    closed: Cell<bool>,
    /// What `params` asked for while the engine was out, applied when it
    /// comes back.
    deferred: RefCell<Vec<Box<dyn FnOnce(&mut Engine)>>>,
    /// A `reset` while the engine was out: the stream restarts when it comes
    /// back, and that write's output is dropped with the old stream.
    reset: Cell<bool>,
}

fn closed(cx: &mut Ctx<'_>) -> NanBox {
    cx.error("zlib binding closed")
}

/// `create(mode, level, windowBits, memLevel, strategy, dictionary,
/// quality)`: a new engine.
fn create(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let mode = small(cx, arg(a, 0))?;
    let level_n = cx.to_number(arg(a, 1))?;
    let level = if level_n < 0.0 {
        6
    } else {
        small(cx, arg(a, 1))?
    };
    let cfg = Config {
        mode,
        level,
        window_bits: small(cx, arg(a, 2))?,
        mem_level: small(cx, arg(a, 3))?,
        strategy: strategy(small(cx, arg(a, 4))?),
        dictionary: cx.copy_bytes(arg(a, 5)).unwrap_or_default(),
        quality: small(cx, arg(a, 6))?,
    };
    if !(DEFLATE..=BROTLI_ENCODE).contains(&mode) {
        return Err(cx.type_error("bad zlib mode"));
    }
    let o = cx.new_object();
    cx.set_native_state::<Slot>(
        o,
        Slot {
            engine: RefCell::new(Some(Engine::new(cfg))),
            ..Slot::default()
        },
    );
    Ok(o)
}

/// `write(engine, bytes, flush, limit)`: the output, or `[message, code,
/// errno]`.
fn write(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let flush = small(cx, arg(a, 2))?;
    let limit = cx.to_number(arg(a, 3))?;
    let limit = if limit.is_finite() && limit >= 0.0 {
        limit as usize
    } else {
        usize::MAX
    };
    let (h, chunk) = (arg(a, 0), arg(a, 1));
    let Some(slot) = cx.native_state::<Slot>(h) else {
        return Err(closed(cx));
    };
    let mut guard = slot.engine.borrow_mut();
    let Some(engine) = guard.as_mut() else {
        drop(guard);
        return Err(closed(cx));
    };
    let r = cx.with_bytes(chunk, |b| engine.write(b, flush, limit));
    drop(guard);
    match r {
        None => Err(cx.type_error("zlib: the chunk must be a Buffer")),
        Some(r) => Ok(write_result(cx, r)),
    }
}

/// What `write` returns for `r`: the output, or `[message, code, errno]`.
fn write_result(cx: &mut Ctx<'_>, r: Result<Vec<u8>, ZErr>) -> NanBox {
    match r {
        Ok(out) => cx.new_uint8_array(out),
        Err(ZErr(msg, code, errno)) => {
            let parts = alloc::vec![cx.string(msg), cx.string(code), cx.number(f64::from(errno))];
            cx.new_array(parts)
        }
    }
}

/// `writeAsync(engine, bytes, flush, limit, cb)`: `write` on the host's I/O
/// pool, as Node runs its zlib work on the libuv thread pool, so a large
/// chunk does not hold up the event loop; `cb` gets what `write` returns,
/// on the loop thread, in the async context current now. The engine is
/// out of its object meanwhile: another write or a reset fails, a close
/// drops the engine once it comes back.
#[cfg(feature = "std")]
fn write_async(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let flush = small(cx, arg(a, 2))?;
    let limit = cx.to_number(arg(a, 3))?;
    let limit = if limit.is_finite() && limit >= 0.0 {
        limit as usize
    } else {
        usize::MAX
    };
    let (h, chunk, cb) = (arg(a, 0), arg(a, 1), arg(a, 4));
    if !cx.is_callable(cb) {
        return Err(cx.type_error("zlib: the callback must be a function"));
    }
    let Some(bytes) = cx.copy_bytes(chunk) else {
        return Err(cx.type_error("zlib: the chunk must be a Buffer"));
    };
    let taken = cx.native_state::<Slot>(h).and_then(|slot| {
        let e = slot.engine.borrow_mut().take();
        if e.is_some() {
            slot.busy.set(true);
        }
        e
    });
    let Some(mut engine) = taken else {
        return Err(closed(cx));
    };
    let h_slot = cx.persist(h);
    let cb_slot = cx.persist(cb);
    // (A brotli encoder cannot work off this thread: its work runs here,
    // and the engine and its result go through the pool all the same, so
    // its callback comes in the same order.)
    let here = matches!(engine.codec, Codec::Enc(Enc::Brotli(_)));
    let done_here = here.then(|| engine.write(&bytes, flush, limit));
    let work = move || {
        let r = match done_here {
            Some(r) => r,
            None => engine.write(&bytes, flush, limit),
        };
        (engine, r)
    };
    super::timers::spawn_blocking_in(
        cx,
        work,
        move |cx, (engine, r)| {
            let h = cx.persistent(h_slot);
            cx.release_persistent(h_slot);
            let f = cx.persistent(cb_slot);
            cx.release_persistent(cb_slot);
            let mut r = r;
            if let Some(slot) = cx.native_state::<Slot>(h) {
                slot.busy.set(false);
                let deferred = core::mem::take(&mut *slot.deferred.borrow_mut());
                if !slot.closed.get() {
                    let mut engine = engine;
                    if slot.reset.replace(false) {
                        engine.reset();
                        r = Ok(Vec::new());
                    }
                    for f in deferred {
                        f(&mut engine);
                    }
                    *slot.engine.borrow_mut() = Some(engine);
                }
            }
            let v = write_result(cx, r);
            cx.call(f, NanBox::undefined(), &[v]).map(|_| ())
        },
    );
    Ok(NanBox::undefined())
}

/// Runs `f` on the engine `h` (once it is back, while an asynchronous write
/// has it).
fn with_engine(cx: &mut Ctx<'_>, h: NanBox, f: impl FnOnce(&mut Engine) + 'static) -> R {
    let ok = match cx.native_state::<Slot>(h) {
        Some(slot) if slot.busy.get() && !slot.closed.get() => {
            slot.deferred.borrow_mut().push(Box::new(f));
            true
        }
        Some(slot) => match slot.engine.borrow_mut().as_mut() {
            Some(e) => {
                f(e);
                true
            }
            None => false,
        },
        None => false,
    };
    if ok {
        Ok(NanBox::undefined())
    } else {
        Err(closed(cx))
    }
}

fn params(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let level_n = cx.to_number(arg(a, 1))?;
    let level = if level_n < 0.0 {
        6
    } else {
        small(cx, arg(a, 1))?
    };
    let strat = small(cx, arg(a, 2))?;
    with_engine(cx, arg(a, 0), move |e| e.params(level, strat))
}

fn reset(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    if let Some(slot) = cx.native_state::<Slot>(arg(a, 0))
        && slot.busy.get()
        && !slot.closed.get()
    {
        slot.reset.set(true);
        return Ok(NanBox::undefined());
    }
    with_engine(cx, arg(a, 0), Engine::reset)
}

fn close(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    if let Some(slot) = cx.native_state::<Slot>(arg(a, 0)) {
        slot.closed.set(true);
        slot.engine.borrow_mut().take();
    }
    Ok(NanBox::undefined())
}

/// `crc32(data, value)`: `data` a string (UTF-8) or a view.
fn crc32_prim(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let seed = cx.to_number(arg(a, 1))?;
    let seed = if seed.is_finite() && seed >= 0.0 {
        seed as u32
    } else {
        0
    };
    let v = arg(a, 0);
    let c = if cx.type_of(v) == "string" {
        let s = cx.to_string(v)?;
        crc32(seed, s.as_bytes())
    } else {
        cx.with_bytes(v, |b| crc32(seed, b)).unwrap_or(seed)
    };
    Ok(cx.number(f64::from(c)))
}

/// Installs the primitives as the `zlib` object of the module registry's
/// host object `h`.
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> R;
    let prims: [(&str, Prim); 6] = [
        ("create", create),
        ("write", write),
        ("params", params),
        ("reset", reset),
        ("close", close),
        ("crc32", crc32_prim),
    ];
    let obj = cx.new_object();
    for (name, f) in prims {
        let v = cx.register_fn(name, 0, move |cx, _t, args| f(cx, args));
        cx.set(obj, name, v);
    }
    #[cfg(feature = "std")]
    {
        let v = cx.register_fn("writeAsync", 5, |cx, _t, args| write_async(cx, args));
        cx.set(obj, "writeAsync", v);
    }
    cx.set(NanBox::handle(h.to_raw()), "zlib", obj);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_answers() {
        assert_eq!(crc32(0, b""), 0);
        assert_eq!(crc32(0, b"hello"), 907_060_870);
        assert_eq!(crc32(crc32(0, b"hello "), b"world"), 222_957_957);
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
    }

    fn engine(mode: u8) -> Engine {
        Engine::new(Config {
            mode,
            level: 6,
            window_bits: if mode == INFLATE || mode == GUNZIP || mode == UNZIP {
                0
            } else {
                15
            },
            mem_level: 8,
            strategy: deflate::Strategy::Default,
            dictionary: Vec::new(),
            quality: 11,
        })
    }

    #[test]
    fn round_trips_every_format() {
        let text: Vec<u8> = (0..100_000u32)
            .map(|i| (i % 251) as u8 ^ (i / 997) as u8)
            .collect();
        for (c, d) in [
            (DEFLATE, INFLATE),
            (GZIP, GUNZIP),
            (DEFLATERAW, INFLATERAW),
            (BROTLI_ENCODE, BROTLI_DECODE),
            (GZIP, UNZIP),
            (DEFLATE, UNZIP),
        ] {
            let z = engine(c)
                .write(&text, Z_FINISH, usize::MAX)
                .expect("compress");
            let back = engine(d)
                .write(&z, Z_FINISH, usize::MAX)
                .expect("decompress");
            assert_eq!(back, text, "mode {c} -> {d}");
            // Byte by byte.
            let mut e = engine(d);
            let mut got = Vec::new();
            for b in &z {
                got.extend(
                    e.write(core::slice::from_ref(b), 0, usize::MAX)
                        .expect("chunk"),
                );
            }
            got.extend(e.write(&[], Z_FINISH, usize::MAX).expect("end"));
            assert_eq!(got, text, "mode {c} -> {d} bytewise");
        }
    }

    #[test]
    fn truncation_and_limits() {
        let z = engine(GZIP)
            .write(b"hello world", Z_FINISH, usize::MAX)
            .unwrap();
        let cut = &z[..z.len() - 3];
        assert_eq!(
            engine(GUNZIP).write(cut, Z_FINISH, usize::MAX),
            Err(UNEXPECTED_END)
        );
        assert_eq!(
            engine(GUNZIP).write(cut, Z_SYNC_FLUSH, usize::MAX).unwrap(),
            b"hello world"
        );
        assert_eq!(
            engine(GUNZIP).write(&[], Z_FINISH, usize::MAX),
            Err(UNEXPECTED_END)
        );
        assert_eq!(engine(GUNZIP).write(&z, Z_FINISH, 3), Err(TOO_LARGE));
        assert_eq!(
            engine(INFLATE).write(b"garbage", Z_FINISH, usize::MAX),
            Err(data("incorrect header check"))
        );
    }
}
