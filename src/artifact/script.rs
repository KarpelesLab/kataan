//! The **compiled unit artifact** (`KTSC`): a Script, a Module body or a
//! `Function` body (a CommonJS module's wrapper) compiled for the hosted VM
//! tier, runnable inside an interpreter without its AST — what `kataan
//! compile` writes, `kataan run x.ktbc` loads, and the code cache
//! (`--cache-dir`, [`CodeCache`]) keeps for scripts, ES modules and CommonJS
//! modules.
//!
//! A hosted script needs, besides its function table, the declaration lists
//! of its `GlobalDeclarationInstantiation` (the interpreter otherwise reads
//! them from the AST): [`ScriptDecls`]. A module needs its static import /
//! export records and binding names, which the module loader serializes
//! itself into the unit's [`extra`](CompiledUnit::extra) bytes. This artifact
//! carries them next to the code, so a loaded unit runs exactly the code the
//! interpreter would have compiled.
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
//! u8  kind           0 Script, 1 Module, 2 Function (see UnitKind)
//! u32 main           the unit's entry function (relative id)
//! u32 aux            Module: the init function (relative id);
//!                    Function: bit 0 strict, bits 1.. the `length`
//! decls              Script only: u8 strict; lexical, vars, check_fns, fns
//!                    (string lists); u32 n + n × (string, u32 start,
//!                    u32 end) block functions
//! bytes extra        u32 length + bytes, the loader's own (Module records)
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
//! # Relocatable
//!
//! The table holds the unit's functions only, with **relative** ids (the
//! unit's first function is id 0), template sites in their in-unit form, a
//! module's index 0 and a `Function` body's `import()` referrer unset — and
//! no script origin (path), so an artifact does not depend on where, or
//! under which path, it was compiled. [`CompiledUnit::relocate`] moves the
//! code to where it joins a runtime's function table
//! ([`crate::nbvm::body::Reloc`]; a lazily loaded body is relocated as it is
//! decoded), whatever that table held before.
//!
//! `Function.prototype.toString` needs the program text: an artifact either
//! embeds it ([`FLAG_SOURCE`]) or the loader passes it (a code cache keyed by
//! that very text).

use super::{ByteOrder, SharedBytes};
use crate::nbexec::ScriptDecls;
use crate::nbvm::body::{ModuleMap, Reloc};
use crate::nbvm::{CompileError, FnProto, FnSource, Op};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

pub use super::cache::CodeCache;

/// The artifact's magic.
pub const MAGIC: &[u8; 4] = b"KTSC";
/// Format version (2: relocatable units of every kind).
const VERSION: u16 = 2;
/// Envelope flag: the metadata ends with the program text.
pub const FLAG_SOURCE: u32 = 1;

/// What a compiled unit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitKind {
    /// A Script (`Interp::run_compiled`).
    Script,
    /// An ES module body (the module loader).
    Module,
    /// A `Function` body built from source — a CommonJS module's wrapper.
    /// Its last function is the code that creates the closure: it runs once
    /// and joins no table.
    Function,
}

impl UnitKind {
    fn tag(self) -> u8 {
        match self {
            UnitKind::Script => 0,
            UnitKind::Module => 1,
            UnitKind::Function => 2,
        }
    }

    fn from_tag(t: u8) -> Option<Self> {
        Some(match t {
            0 => UnitKind::Script,
            1 => UnitKind::Module,
            2 => UnitKind::Function,
            _ => return None,
        })
    }
}

/// A unit compiled for the hosted tier (see the module docs).
#[derive(Clone, Debug)]
pub struct CompiledUnit {
    /// What it is.
    pub kind: UnitKind,
    /// The function id its first function has in its code as it stands: the
    /// table length it was compiled against, `0` once loaded from an artifact
    /// (see [`relocate`](Self::relocate)).
    pub base: u32,
    /// The entry function's id, relative to `base`.
    pub main: u32,
    /// Kind-specific: a Module's init function (relative); a Function's
    /// strictness (bit 0) and `length` (bits 1..).
    pub aux: u32,
    /// The unit's functions (ids `base..`).
    pub protos: Vec<FnProto>,
    /// A Script's global declaration lists (empty for other kinds).
    pub decls: ScriptDecls,
    /// The loader's own metadata (a Module's static records).
    pub extra: Vec<u8>,
}

/// The pre-v2 name of a compiled unit.
pub type CompiledScript = CompiledUnit;

/// Why a unit artifact did not load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptError {
    /// The metadata envelope (magic, version, flags, length, checksum).
    Envelope(super::EnvelopeError),
    /// The metadata ended early or holds a bad value.
    Malformed,
    /// The function table failed to load.
    Bytecode(crate::bytecode::DecodeError),
}

/// Whether `bytes` starts like a compiled unit artifact.
#[must_use]
pub fn is_script_artifact(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// Checks that `protos` (ids `base..`) can be stored relocatably: every
/// function id their code names is one of theirs, and no constant is a heap
/// handle (neither would mean anything in another runtime).
///
/// # Errors
/// [`CompileError::Unsupported`] naming what cannot be stored.
pub fn check_relocatable(protos: &[FnProto], base: u32) -> Result<(), CompileError> {
    let end = u64::from(base) + protos.len() as u64;
    let own = |f: u32| u64::from(f) >= u64::from(base) && u64::from(f) < end;
    for p in protos {
        for op in p.ops.iter() {
            match op {
                Op::Call { func, .. }
                | Op::LoadFunc { func, .. }
                | Op::MakeClosure { func, .. }
                | Op::TailCall { func, .. }
                | Op::CallCtor { ctor: func, .. }
                    if !own(*func) =>
                {
                    return Err(CompileError::Unsupported(
                        "a function outside the unit in a compiled artifact",
                    ));
                }
                Op::LoadConst { value, .. }
                    if matches!(value.unpack(), crate::nanbox::Unpacked::Handle(_)) =>
                {
                    return Err(CompileError::Unsupported(
                        "heap constant in a compiled artifact",
                    ));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Compiles the parsed Script `program` for the hosted tier, its ids from
/// `base` on (any table position: the unit relocates when it runs).
///
/// # Errors
/// [`CompileError`] for a program the compiler refuses — a Module (it has
/// `import` / `export`), or a construct the VM does not handle.
pub fn compile(program: &crate::ast::Program, base: u32) -> Result<CompiledUnit, CompileError> {
    if program.source_type == crate::ast::SourceType::Module {
        return Err(CompileError::Unsupported(
            "module code in a script artifact",
        ));
    }
    let mut tail = crate::nbvm::ProtoVec::after(base as usize);
    let main = crate::nbvm::compile_program_tail(program, true, &mut tail)?;
    let protos = tail.into_tail();
    check_relocatable(&protos, base)?;
    Ok(CompiledUnit {
        kind: UnitKind::Script,
        base,
        main: main - base,
        aux: 0,
        protos,
        decls: ScriptDecls::of(program),
        extra: Vec::new(),
    })
}

impl CompiledUnit {
    /// Moves the unit's code so its first function takes id `to`, remapping
    /// a module index or `import()` referrer per `module` (see
    /// [`Reloc`]); lazily loaded bodies are relocated as they are decoded.
    pub fn relocate(&mut self, to: u32, module: Option<ModuleMap>) {
        let r = Reloc {
            from: self.base,
            to,
            module,
        };
        if !r.is_identity() {
            for p in &mut self.protos {
                p.ops.relocate(r);
            }
        }
        self.base = to;
    }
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
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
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
    fn bytes(&mut self) -> Result<&'a [u8], ScriptError> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn str(&mut self) -> Result<String, ScriptError> {
        let b = self.bytes()?;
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

/// Serializes `unit` in this host's byte order, embedding the program text
/// `source` when given (see the module docs). The function table is written
/// relativized (the unit's first function id 0) and without script origins;
/// a unit whose code names functions outside it (see [`check_relocatable`])
/// must not be serialized — every producer here checks.
#[must_use]
pub fn serialize(unit: &CompiledUnit, source: Option<&str>) -> Vec<u8> {
    let order = ByteOrder::native();
    let mut w = W {
        buf: Vec::new(),
        order,
    };
    w.u8(unit.kind.tag());
    w.u32(unit.main);
    w.u32(unit.aux);
    if unit.kind == UnitKind::Script {
        let d = &unit.decls;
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
    }
    w.bytes(&unit.extra);
    w.u32(unit.protos.len() as u32);
    for p in &unit.protos {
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
    let to_zero = Reloc {
        from: unit.base,
        to: 0,
        module: None,
    };
    let table: Vec<FnProto> = unit
        .protos
        .iter()
        .map(|p| {
            let mut p = p.clone();
            p.ops.relocate(to_zero);
            // The running path is stamped when the unit is installed.
            p.origin = None;
            p
        })
        .collect();
    out.extend_from_slice(&crate::bytecode::serialize_in(&table, order));
    out
}

/// Loads a unit artifact: the metadata now, the function table lazily
/// (headers verified now, each body decoded and verified on first use).
/// Each function's source text comes from the embedded program text, else
/// from `source` (the text the artifact was compiled from), else is left out.
/// The unit comes back relative (`base` 0).
///
/// # Errors
/// [`ScriptError`] for a bad envelope, malformed metadata, or a function
/// table that fails to load.
pub fn deserialize(
    shared: &SharedBytes,
    source: Option<&str>,
) -> Result<CompiledUnit, ScriptError> {
    deserialize_at(shared, 0, source)
}

/// [`deserialize`] of the unit artifact filling `shared` from offset `at` on
/// (one stored behind a header of the caller's, as in a code-cache entry):
/// the lazy bodies read `shared` in place, with no copy.
///
/// # Errors
/// As [`deserialize`].
pub fn deserialize_at(
    shared: &SharedBytes,
    at: usize,
    source: Option<&str>,
) -> Result<CompiledUnit, ScriptError> {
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
    let kind = UnitKind::from_tag(r.u8()?).ok_or(ScriptError::Malformed)?;
    let main = r.u32()?;
    let aux = r.u32()?;
    let decls = if kind == UnitKind::Script {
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
        ScriptDecls {
            strict,
            lexical,
            vars,
            check_fns,
            fns,
            block_fns,
        }
    } else {
        ScriptDecls::default()
    };
    let extra = r.bytes()?.to_vec();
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
    let in_range = |i: u32| (i as usize) < meta_fns.len();
    if !in_range(main) || (kind == UnitKind::Module && !in_range(aux)) {
        return Err(ScriptError::Malformed);
    }
    let mut protos = crate::bytecode::deserialize_lazy_at(shared.clone(), at + split)
        .map_err(ScriptError::Bytecode)?;
    if protos.len() != meta_fns.len() {
        return Err(ScriptError::Malformed);
    }
    let text: Option<Rc<str>> = embedded.as_deref().or(source).map(Rc::from);
    for (p, (legacy, span)) in protos.iter_mut().zip(meta_fns) {
        p.legacy = legacy;
        if let (Some(text), Some((start, end))) = (&text, span) {
            p.source = FnSource::new(Rc::clone(text), start, end);
        }
    }
    Ok(CompiledUnit {
        kind,
        base: 0,
        main,
        aux,
        protos,
        decls,
        extra,
    })
}

/// [`crate::nbvm::execute_scripts_typed`] with every script taking the
/// artifact path: parsed, compiled for the hosted tier, serialized, loaded
/// back lazily and run with `Interp::run_compiled` — so a conformance suite
/// run through it checks that a script runs from its artifact exactly as
/// from source. Each script compiles relative (at id 0) and is relocated to
/// wherever the table stands when it runs, as a cached artifact would be.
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
        let script = compile(program, 0).map_err(|e| crate::nbvm::compile_refused(&e))?;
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

    fn compiled(src: &str, base: u32) -> CompiledUnit {
        let p = crate::parser::Parser::parse_program(src).expect("parse");
        compile(&p, base).expect("compile")
    }

    #[test]
    fn hosted_tables_verify() {
        for f in ["semantics", "elements", "contexts"] {
            let path = alloc::format!("{}/testdata/decorators/{f}.js", env!("CARGO_MANIFEST_DIR"));
            let src = std::fs::read_to_string(path).unwrap();
            let s = compiled(&src, 0);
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

    /// A unit compiled at one table position, stored, and loaded at another
    /// runs the same code as one compiled there: function ids and template
    /// sites relocate (lazily, as each body decodes), and the bytes do not
    /// depend on the position it was compiled at.
    #[test]
    fn units_relocate() {
        let src = "function f(x) { return g(x) + 1 } function g(y) { return t`a${y}b` }
                   function t(s) { return s } class C { m() { return f(2) } } new C().m()";
        let at7 = compiled(src, 7);
        let at40 = compiled(src, 40);
        let a = serialize(&at7, None);
        let b = serialize(&at40, None);
        assert_eq!(a, b, "the artifact is position independent");
        let mut lazy = deserialize(&SharedBytes::from(a), None).expect("load");
        lazy.relocate(40, None);
        assert!(lazy.protos.iter().all(|p| !p.ops.is_loaded()));
        for (i, (x, y)) in lazy.protos.iter().zip(&at40.protos).enumerate() {
            assert_eq!(
                alloc::format!("{:?}", *x.ops),
                alloc::format!("{:?}", *y.ops),
                "function {i}"
            );
        }
        // A loaded unit runs in a runtime whatever its table held before
        // (here: another script's functions), template identity included.
        let mut interp = crate::nbexec::Interp::new();
        let pre = crate::parser::Parser::parse_program(
            "function p1() { return 1 } function p2() { return p1() + 1 } var pre = p2();",
        )
        .expect("parse");
        interp.run(&pre).expect("pre");
        let art = SharedBytes::from(serialize(&at7, None));
        let unit = deserialize(&art, Some(src)).expect("load");
        let v = interp.run_compiled(unit).expect("run");
        assert_eq!(interp.display(v), "a,b1");
        let check =
            crate::parser::Parser::parse_program("g(1) === g(2) && pre === 2").expect("parse");
        let v = interp.run(&check).expect("check");
        assert_eq!(interp.display(v), "true");
        // Relocating a decoded unit rewrites it in place.
        let mut eager = at7.clone();
        eager.relocate(40, None);
        for (x, y) in eager.protos.iter().zip(&at40.protos) {
            assert_eq!(
                alloc::format!("{:?}", *x.ops),
                alloc::format!("{:?}", *y.ops)
            );
        }
    }
}
