//! The **hosted script artifact** (`KTSC`): a Script compiled for the hosted
//! VM tier, runnable inside an interpreter without its AST — what `kataan
//! compile` writes and `kataan run x.ktbc` / the CLI's code cache
//! (`--cache-dir`) load.
//!
//! A hosted script needs, besides its function table, the declaration lists
//! of its `GlobalDeclarationInstantiation` (the interpreter otherwise reads
//! them from the AST): [`ScriptDecls`]. This artifact carries both, so a
//! loaded script runs the full language on the hosted tier — exactly the code
//! `Interp::run` would have compiled — rather than the bare tier's subset.
//!
//! # Layout
//!
//! ```text
//! [KTSC envelope + metadata payload]   crate::artifact envelope, magic b"KTSC"
//! [KTBC artifact]                      crate::bytecode, its own envelope
//! ```
//!
//! The metadata payload (integers in the envelope's byte order):
//!
//! ```text
//! u32 base           function-table length the ids were compiled against
//! u32 main           the top-level body's id, relative to `base`
//! decls              u8 strict; lexical, vars, check_fns, fns (string lists);
//!                    u32 n + n × (string, u32 start, u32 end) block functions
//! u32 n              then n × (u8 bits [, u32 start, u32 end]) per function:
//!                    bit 0 `legacy`, bit 1 has a source span
//! string source      only with FLAG_SOURCE: the program text
//! ```
//!
//! Strings are a `u32` byte length and UTF-8 bytes. The metadata has its own
//! checksum, and the function table its own (the `KTBC` envelope), so the
//! table loads with [`crate::bytecode::deserialize_lazy`] — headers verified
//! now, each body decoded and verified on its first call — and no byte is
//! hashed twice.
//!
//! Function ids are absolute table indices, so a script runs only in an
//! interpreter whose table holds exactly `base` functions when it starts
//! (`Interp::run_compiled` checks; a fresh runtime's is the length the script
//! was compiled against in a fresh runtime of the same build).
//!
//! `Function.prototype.toString` needs the program text: an artifact either
//! embeds it ([`FLAG_SOURCE`]) or the loader passes it (a code cache keyed by
//! that very text).

use super::{ByteOrder, SharedBytes};
use crate::nbexec::ScriptDecls;
use crate::nbvm::{CompileError, FnProto, FnSource};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// The artifact's magic.
pub const MAGIC: &[u8; 4] = b"KTSC";
/// Format version.
const VERSION: u16 = 1;
/// Envelope flag: the metadata ends with the program text.
pub const FLAG_SOURCE: u32 = 1;

/// A Script compiled for the hosted tier (see the module docs).
#[derive(Clone, Debug)]
pub struct CompiledScript {
    /// The function-table length its ids were compiled against.
    pub base: u32,
    /// The top-level body's id, relative to `base`.
    pub main: u32,
    /// The script's functions (ids `base..`).
    pub protos: Vec<FnProto>,
    /// Its global declaration lists.
    pub decls: ScriptDecls,
}

/// Why a script artifact did not load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptError {
    /// The metadata envelope (magic, version, flags, length, checksum).
    Envelope(super::EnvelopeError),
    /// The metadata ended early or holds a bad value.
    Malformed,
    /// The function table failed to load.
    Bytecode(crate::bytecode::DecodeError),
}

/// Whether `bytes` starts like a hosted script artifact.
#[must_use]
pub fn is_script_artifact(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// Compiles the parsed Script `program` for the hosted tier, its ids from
/// `base` on (the length of the function table of the interpreter it will
/// run in).
///
/// # Errors
/// [`CompileError`] for a program the compiler refuses — a Module (it has
/// `import` / `export`), or a construct the VM does not handle.
pub fn compile(program: &crate::ast::Program, base: u32) -> Result<CompiledScript, CompileError> {
    if program.source_type == crate::ast::SourceType::Module {
        return Err(CompileError::Unsupported(
            "module code in a script artifact",
        ));
    }
    let mut tail = crate::nbvm::ProtoVec::after(base as usize);
    let main = crate::nbvm::compile_program_tail(program, true, &mut tail)?;
    let protos = tail.into_tail();
    // A heap handle never appears as a compile-time constant; refuse rather
    // than persist one if it ever did.
    let handle_const = protos.iter().any(|p| {
        p.ops.iter().any(|op| {
            matches!(op, crate::nbvm::Op::LoadConst { value, .. }
                if matches!(value.unpack(), crate::nanbox::Unpacked::Handle(_)))
        })
    });
    if handle_const {
        return Err(CompileError::Unsupported(
            "heap constant in a script artifact",
        ));
    }
    Ok(CompiledScript {
        base,
        main: main - base,
        protos,
        decls: ScriptDecls::of(program),
    })
}

struct W {
    buf: Vec<u8>,
    order: ByteOrder,
}

impl W {
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u32(&mut self, v: u32) {
        let b = self.order.u32_bytes(v);
        self.buf.extend_from_slice(&b);
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    fn strs(&mut self, v: &[String]) {
        self.u32(v.len() as u32);
        for s in v {
            self.str(s);
        }
    }
}

struct R<'a> {
    bytes: &'a [u8],
    pos: usize,
    order: ByteOrder,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ScriptError> {
        let end = self.pos.checked_add(n).ok_or(ScriptError::Malformed)?;
        let b = self
            .bytes
            .get(self.pos..end)
            .ok_or(ScriptError::Malformed)?;
        self.pos = end;
        Ok(b)
    }
    fn u8(&mut self) -> Result<u8, ScriptError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, ScriptError> {
        let b = self.take(4)?;
        Ok(self.order.read_u32([b[0], b[1], b[2], b[3]]))
    }
    fn str(&mut self) -> Result<String, ScriptError> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).map_err(|_| ScriptError::Malformed)
    }
    /// A count of items each at least `min` bytes long, bounded by the input.
    fn count(&mut self, min: usize) -> Result<usize, ScriptError> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min) > self.bytes.len() - self.pos {
            return Err(ScriptError::Malformed);
        }
        Ok(n)
    }
    fn strs(&mut self) -> Result<Vec<String>, ScriptError> {
        let n = self.count(4)?;
        (0..n).map(|_| self.str()).collect()
    }
}

/// Serializes `script` in this host's byte order, embedding the program text
/// `source` when given (see the module docs).
#[must_use]
pub fn serialize(script: &CompiledScript, source: Option<&str>) -> Vec<u8> {
    let order = ByteOrder::native();
    let mut w = W {
        buf: Vec::new(),
        order,
    };
    w.u32(script.base);
    w.u32(script.main);
    let d = &script.decls;
    w.u8(u8::from(d.strict));
    w.strs(&d.lexical);
    w.strs(&d.vars);
    w.strs(&d.check_fns);
    w.strs(&d.fns);
    w.u32(d.block_fns.len() as u32);
    for (name, start, end) in &d.block_fns {
        w.str(name);
        w.u32(*start);
        w.u32(*end);
    }
    w.u32(script.protos.len() as u32);
    for p in &script.protos {
        let span = p.source.as_ref().map(FnSource::span);
        w.u8(u8::from(p.legacy) | if span.is_some() { 2 } else { 0 });
        if let Some((start, end)) = span {
            w.u32(start);
            w.u32(end);
        }
    }
    let flags = if let Some(src) = source {
        w.str(src);
        FLAG_SOURCE
    } else {
        0
    };
    let mut out = super::seal(MAGIC, order, VERSION, flags, &w.buf);
    // Function ids are absolute table indices: `base` empty placeholders
    // ahead of the script's functions keep every id inside the `KTBC`
    // table, as its verifier requires.
    let mut table: Vec<FnProto> = (0..script.base)
        .map(|_| crate::nbvm::placeholder_proto())
        .collect();
    table.extend(script.protos.iter().cloned());
    out.extend_from_slice(&crate::bytecode::serialize_in(&table, order));
    out
}

/// Loads a script artifact: the metadata now, the function table lazily
/// (headers verified now, each body decoded and verified on first use).
/// Each function's source text comes from the embedded program text, else
/// from `source` (the text the artifact was compiled from), else is left out.
///
/// # Errors
/// [`ScriptError`] for a bad envelope, malformed metadata, or a function
/// table that fails to load.
pub fn deserialize(
    shared: &SharedBytes,
    source: Option<&str>,
) -> Result<CompiledScript, ScriptError> {
    deserialize_at(shared, 0, source)
}

/// [`deserialize`] of the script artifact filling `shared` from offset `at`
/// on (one stored behind a header of the caller's, as in a code-cache
/// entry): the lazy bodies read `shared` in place, with no copy.
///
/// # Errors
/// As [`deserialize`].
pub fn deserialize_at(
    shared: &SharedBytes,
    at: usize,
    source: Option<&str>,
) -> Result<CompiledScript, ScriptError> {
    let bytes: &[u8] = shared.get(at..).ok_or(ScriptError::Malformed)?;
    if bytes.len() < super::HEADER_LEN {
        return Err(ScriptError::Envelope(super::EnvelopeError::Truncated));
    }
    // The metadata envelope's payload length, read before `open` checks it,
    // splits the file into its two artifacts.
    let order = match bytes[4] {
        0 => ByteOrder::Little,
        1 => ByteOrder::Big,
        t => return Err(ScriptError::Envelope(super::EnvelopeError::BadOrder(t))),
    };
    let len = order.read_u32([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
    let split = super::HEADER_LEN
        .checked_add(len)
        .filter(|&s| s <= bytes.len())
        .ok_or(ScriptError::Malformed)?;
    let (h, meta) =
        super::open(&bytes[..split], MAGIC, VERSION, FLAG_SOURCE).map_err(ScriptError::Envelope)?;
    let mut r = R {
        bytes: meta,
        pos: 0,
        order: h.order,
    };
    let base = r.u32()?;
    let main = r.u32()?;
    let strict = match r.u8()? {
        0 => false,
        1 => true,
        _ => return Err(ScriptError::Malformed),
    };
    let lexical = r.strs()?;
    let vars = r.strs()?;
    let check_fns = r.strs()?;
    let fns = r.strs()?;
    let n = r.count(12)?;
    let mut block_fns = Vec::with_capacity(n);
    for _ in 0..n {
        block_fns.push((r.str()?, r.u32()?, r.u32()?));
    }
    let n = r.count(1)?;
    let mut meta_fns = Vec::with_capacity(n);
    for _ in 0..n {
        let bits = r.u8()?;
        if bits & !3 != 0 {
            return Err(ScriptError::Malformed);
        }
        let span = if bits & 2 != 0 {
            Some((r.u32()?, r.u32()?))
        } else {
            None
        };
        meta_fns.push((bits & 1 != 0, span));
    }
    let embedded = if h.flags & FLAG_SOURCE != 0 {
        Some(r.str()?)
    } else {
        None
    };
    if r.pos != meta.len() {
        return Err(ScriptError::Malformed);
    }
    let mut protos = crate::bytecode::deserialize_lazy_at(shared.clone(), at + split)
        .map_err(ScriptError::Bytecode)?;
    // The table starts with `base` placeholders standing for the runtime's
    // own functions (see `serialize`), dropped here: the script's functions
    // join the runtime's table right after its first `base`.
    if protos.len() != (base as usize).saturating_add(meta_fns.len())
        || main as usize >= meta_fns.len()
    {
        return Err(ScriptError::Malformed);
    }
    protos.drain(..base as usize);
    let text: Option<Rc<str>> = embedded.as_deref().or(source).map(Rc::from);
    for (p, (legacy, span)) in protos.iter_mut().zip(meta_fns) {
        p.legacy = legacy;
        if let (Some(text), Some((start, end))) = (&text, span) {
            p.source = FnSource::new(Rc::clone(text), start, end);
        }
    }
    Ok(CompiledScript {
        base,
        main,
        protos,
        decls: ScriptDecls {
            strict,
            lexical,
            vars,
            check_fns,
            fns,
            block_fns,
        },
    })
}

/// [`crate::nbvm::execute_scripts_typed`] with every script taking the
/// artifact path: parsed, compiled for the hosted tier, serialized, loaded
/// back lazily and run with `Interp::run_compiled` — so a conformance suite
/// run through it checks that a script runs from its artifact exactly as
/// from source. Each script is compiled just before it runs (its ids follow
/// whatever the scripts before it added to the table), not all up front.
///
/// # Errors
/// [`Thrown`](crate::nbexec::Thrown) for the first script that fails to
/// parse, compile, load or run.
pub fn execute_scripts_typed(
    sources: &[&str],
    limits: crate::limits::Limits,
) -> Result<(String, String), crate::nbexec::Thrown> {
    use crate::nbexec::{ErrorPhase, ExecError, Thrown};
    let mut programs = Vec::with_capacity(sources.len());
    for source in sources {
        let program = crate::parser::Parser::parse_program(source).map_err(|e| Thrown {
            phase: ErrorPhase::Parse,
            name: String::from("SyntaxError"),
            message: alloc::format!("{e}"),
        })?;
        if program.source_type == crate::ast::SourceType::Module {
            return Err(crate::nbvm::import_export_in_script());
        }
        programs.push(program);
    }
    let mut interp = crate::nbexec::Interp::new_with_limits(limits);
    let mut completion = String::new();
    for (program, source) in programs.iter().zip(sources) {
        let script = compile(program, interp.vm_table_len())
            .map_err(|e| crate::nbvm::compile_refused(&e))?;
        let bytes = SharedBytes::from(serialize(&script, None));
        let script = deserialize(&bytes, Some(source)).map_err(|e| {
            crate::nbvm::internal_error(&alloc::format!("script artifact failed to load: {e:?}"))
        })?;
        match interp.run_compiled(script) {
            Ok(v) => completion = interp.display(v),
            Err(ExecError::Interrupted) => return Err(crate::nbvm::vm_thrown_interrupted()),
            Err(e @ ExecError::Throw(_)) => {
                return Err(crate::nbexec::thrown_from_exec_error(
                    &interp,
                    e,
                    ErrorPhase::Runtime,
                ));
            }
            Err(e) => {
                return Err(crate::nbvm::internal_error(&alloc::format!(
                    "bytecode VM fault: {e:?}"
                )));
            }
        }
    }
    Ok((String::from(interp.output()), completion))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiled(src: &str) -> CompiledScript {
        let p = crate::parser::Parser::parse_program(src).expect("parse");
        compile(&p, 0).expect("compile")
    }

    #[test]
    fn hosted_tables_verify() {
        for f in ["semantics", "elements", "contexts"] {
            let path = alloc::format!("{}/testdata/decorators/{f}.js", env!("CARGO_MANIFEST_DIR"));
            let src = std::fs::read_to_string(path).unwrap();
            let s = compiled(&src);
            let bytes = crate::bytecode::serialize(&s.protos);
            let back = crate::bytecode::deserialize(&bytes).expect("decode");
            if let Err(e) = crate::bytecode::verify(&back) {
                panic!("{f}: {e:?}");
            }
            let art = SharedBytes::from(serialize(&s, None));
            let lazy = deserialize(&art, None).expect("lazy");
            for (i, (a, b)) in lazy.protos.iter().zip(&back).enumerate() {
                assert_eq!(
                    alloc::format!("{:?}", *a.ops),
                    alloc::format!("{:?}", *b.ops),
                    "{f}: function {i}"
                );
            }
        }
    }
}
