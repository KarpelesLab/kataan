//! §4.3 — WHATWG Streams: `ReadableStream` (default and byte controllers,
//! default and BYOB readers, `tee`, `pipeTo` / `pipeThrough`, async iteration,
//! `ReadableStream.from`), `WritableStream`, `TransformStream`,
//! `ByteLengthQueuingStrategy` / `CountQueuingStrategy`, `TextEncoderStream` /
//! `TextDecoderStream`, and — with the `compression` feature —
//! `CompressionStream` / `DecompressionStream` (`gzip`, `deflate`,
//! `deflate-raw`, `brotli`) over the pure-Rust `compcol` codecs.
//!
//! The streams themselves are a JS prelude (`js/streams.js`) that follows the
//! Streams Living Standard's abstract operations step by step; conformance is
//! checked against the vendored Web Platform Tests (`testdata/wpt/`, run by
//! `tests/host_streams.rs`). Only the compression codecs are native: each
//! `CompressionStream` owns one streaming encoder or decoder, fed chunk by
//! chunk, so memory stays bounded by the chunk size, not the stream length.
//!
//! [`install`] needs the web globals (`TextEncoder`, `DOMException`) and the
//! timers module (`AbortController`, `queueMicrotask`) installed first.

use super::support::run_prelude;
use crate::nanbox::NanBox;
use crate::nbexec::Interp;

/// Install the streams globals into `interp`, returning the internals object
/// other host preludes (`fetch`) build on: `isReadableStream`, `isDisturbed`,
/// `setDisturbed`, `isErrored` and `byteStream(pull, cancel, hwm)`.
pub fn install(interp: &mut Interp) -> NanBox {
    let codec = codec_prims(interp);
    let factory = run_prelude(interp, "streams", include_str!("js/streams.js"));
    let out = interp.with_ctx(|cx| {
        let u = cx.undefined();
        cx.call(factory, u, &[codec])
    });
    out.expect("kataan streams prelude must install")
}

#[cfg(not(feature = "compression"))]
fn codec_prims(_interp: &mut Interp) -> NanBox {
    NanBox::null()
}

#[cfg(feature = "compression")]
fn codec_prims(interp: &mut Interp) -> NanBox {
    codec::prims(interp)
}

#[cfg(feature = "compression")]
mod codec {
    //! `{ create(format, decompress), push(handle, bytes), takeError(handle),
    //! finish(handle) }`:
    //! a streaming compressor / decompressor as the native state of a
    //! handle object.

    use alloc::boxed::Box;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    use compcol::{Decoder as _, Encoder as _, Status};

    use super::super::support::Bridge;
    use crate::nanbox::NanBox;
    use crate::nbexec::{Ctx, Interp};

    enum Kind {
        Encode(Box<dyn compcol::Encoder>),
        Decode(Box<dyn compcol::Decoder>),
    }

    /// One stream's codec plus whether its compressed stream has ended.
    struct Codec {
        kind: Kind,
        ended: bool,
        failed: bool,
        /// An error to report after this push's output was delivered
        /// (input past the end of the compressed stream).
        deferred_error: Option<String>,
    }

    const BUF: usize = 64 * 1024;

    fn new_codec(format: &str, decompress: bool) -> Option<Codec> {
        use compcol::{brotli, deflate, gzip, zlib};
        let kind = match (format, decompress) {
            ("gzip", false) => Kind::Encode(Box::new(gzip::Encoder::new())),
            ("deflate", false) => Kind::Encode(Box::new(zlib::Encoder::new())),
            ("deflate-raw", false) => Kind::Encode(Box::new(deflate::Encoder::new())),
            ("brotli", false) => Kind::Encode(Box::new(brotli::Encoder::new())),
            ("gzip", true) => Kind::Decode(Box::new(gzip::Decoder::new())),
            ("deflate", true) => Kind::Decode(Box::new(zlib::Decoder::new())),
            ("deflate-raw", true) => Kind::Decode(Box::new(deflate::Decoder::new())),
            ("brotli", true) => Kind::Decode(Box::new(brotli::Decoder::new())),
            _ => return None,
        };
        Some(Codec {
            kind,
            ended: false,
            failed: false,
            deferred_error: None,
        })
    }

    const TRAILING: &str = "Unexpected input after the end of the compressed stream";

    impl Codec {
        fn fail_after(&mut self, msg: &str) {
            self.failed = true;
            self.deferred_error = Some(msg.into());
        }

        /// Feed `input`; the bytes produced so far.
        fn push(&mut self, mut input: &[u8]) -> Result<Vec<u8>, String> {
            if self.failed {
                return Err("The compressed data is corrupt".into());
            }
            let mut out = Vec::new();
            let mut buf = vec![0u8; BUF];
            match &mut self.kind {
                Kind::Encode(e) => loop {
                    let (p, st) = e.encode(input, &mut buf).map_err(|e| e.to_string())?;
                    out.extend_from_slice(&buf[..p.written]);
                    input = &input[p.consumed..];
                    if input.is_empty() && st != Status::OutputFull {
                        break;
                    }
                    if p.consumed == 0 && p.written == 0 {
                        return Err("The compressor made no progress".into());
                    }
                },
                Kind::Decode(d) => {
                    if self.ended {
                        if !input.is_empty() {
                            self.fail_after(TRAILING);
                        }
                        return Ok(out);
                    }
                    loop {
                        let r = d.decode(input, &mut buf);
                        let (p, st) = match r {
                            Ok(v) => v,
                            Err(e) => {
                                self.failed = true;
                                return Err(alloc::format!("The compressed data is corrupt: {e}"));
                            }
                        };
                        out.extend_from_slice(&buf[..p.written]);
                        input = &input[p.consumed..];
                        match st {
                            Status::StreamEnd => {
                                self.ended = true;
                                if !input.is_empty() {
                                    self.fail_after(TRAILING);
                                }
                                break;
                            }
                            Status::OutputFull => {}
                            Status::InputEmpty => {
                                if input.is_empty() && p.written < buf.len() {
                                    break;
                                }
                            }
                        }
                        if p.consumed == 0 && p.written == 0 && st != Status::OutputFull {
                            break;
                        }
                    }
                }
            }
            Ok(out)
        }

        /// End of input: the remaining bytes (an error if a decompressed
        /// stream is incomplete).
        fn finish(&mut self) -> Result<Vec<u8>, String> {
            if self.failed {
                return Err("The compressed data is corrupt".into());
            }
            let mut out = Vec::new();
            let mut buf = vec![0u8; BUF];
            match &mut self.kind {
                Kind::Encode(e) => loop {
                    let (p, st) = e.finish(&mut buf).map_err(|e| e.to_string())?;
                    out.extend_from_slice(&buf[..p.written]);
                    if st == Status::StreamEnd {
                        break;
                    }
                },
                Kind::Decode(d) => {
                    if !self.ended {
                        loop {
                            let (p, st) = match d.finish(&mut buf) {
                                Ok(v) => v,
                                Err(_) => {
                                    self.failed = true;
                                    return Err("The compressed data is truncated".into());
                                }
                            };
                            out.extend_from_slice(&buf[..p.written]);
                            if st == Status::StreamEnd {
                                break;
                            }
                            if p.written == 0 {
                                self.failed = true;
                                return Err("The compressed data is truncated".into());
                            }
                        }
                        self.ended = true;
                    }
                }
            }
            Ok(out)
        }
    }

    fn arg(args: &[NanBox], i: usize) -> NanBox {
        args.get(i).copied().unwrap_or_else(NanBox::undefined)
    }

    fn with_codec<T>(
        cx: &mut Ctx<'_>,
        handle: NanBox,
        f: impl FnOnce(&mut Codec) -> T,
    ) -> Result<T, NanBox> {
        match cx.native_state::<RefCell<Codec>>(handle) {
            Some(c) => Ok(f(&mut c.borrow_mut())),
            None => Err(cx.type_error("not a compression stream handle")),
        }
    }

    pub(super) fn prims(interp: &mut Interp) -> NanBox {
        let bridge = Bridge::install(interp);
        let create = interp.register_fn("create", 2, |cx, _this, args| {
            let format = cx.to_string(arg(args, 0))?;
            let decompress = cx.to_boolean(arg(args, 1));
            let Some(codec) = new_codec(&format, decompress) else {
                return Err(cx.type_error("Unsupported compression format"));
            };
            let o = cx.new_object();
            cx.set_native_state(o, RefCell::new(codec));
            Ok(o)
        });
        let push = interp.register_fn("push", 2, move |cx, _this, args| {
            let bytes = bridge.bytes(cx, arg(args, 1), "chunk")?;
            match with_codec(cx, arg(args, 0), |c| c.push(&bytes))? {
                Ok(out) => bridge.u8array(cx, &out),
                Err(msg) => Err(cx.type_error(&msg)),
            }
        });
        let finish = interp.register_fn("finish", 1, move |cx, _this, args| {
            match with_codec(cx, arg(args, 0), Codec::finish)? {
                Ok(out) => bridge.u8array(cx, &out),
                Err(msg) => Err(cx.type_error(&msg)),
            }
        });
        let take_error = interp.register_fn("takeError", 1, |cx, _this, args| {
            match with_codec(cx, arg(args, 0), |c| c.deferred_error.take())? {
                Some(msg) => Ok(cx.string(&msg)),
                None => Ok(cx.null()),
            }
        });
        interp.with_ctx(|cx| {
            let o = cx.new_object();
            cx.set(o, "takeError", take_error);
            cx.set(o, "create", create);
            cx.set(o, "push", push);
            cx.set(o, "finish", finish);
            o
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn roundtrip(format: &str, data: &[u8]) {
            let mut enc = new_codec(format, false).unwrap();
            let mut z = enc.push(&data[..data.len() / 2]).unwrap();
            z.extend(enc.push(&data[data.len() / 2..]).unwrap());
            z.extend(enc.finish().unwrap());
            let mut dec = new_codec(format, true).unwrap();
            let mut out = Vec::new();
            for b in z.chunks(7) {
                out.extend(dec.push(b).unwrap());
            }
            out.extend(dec.finish().unwrap());
            assert_eq!(out, data, "{format}");
        }

        #[test]
        fn roundtrips() {
            let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
            for f in ["gzip", "deflate", "deflate-raw", "brotli"] {
                roundtrip(f, &data);
                roundtrip(f, b"");
            }
        }

        #[test]
        fn truncated_and_trailing() {
            let mut enc = new_codec("gzip", false).unwrap();
            let mut z = enc.push(b"hello hello hello").unwrap();
            z.extend(enc.finish().unwrap());
            let mut dec = new_codec("gzip", true).unwrap();
            dec.push(&z[..z.len() - 3]).unwrap();
            assert!(dec.finish().is_err());
            let mut dec = new_codec("gzip", true).unwrap();
            let mut extra = z.clone();
            extra.push(0);
            assert_eq!(dec.push(&extra).unwrap(), b"hello hello hello");
            assert!(dec.deferred_error.take().is_some());
            assert!(dec.push(b"").is_err());
        }
    }
}
