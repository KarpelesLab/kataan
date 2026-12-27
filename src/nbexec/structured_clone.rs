//! The HTML structured clone: `StructuredSerializeWithTransfer` into a
//! [`Serialized`] value that holds no heap reference (so it may cross to
//! another thread's interpreter, or — without shared memory or transfers — be
//! written out as bytes), and `StructuredDeserializeWithTransfer` back into a
//! heap. `structuredClone(value, { transfer })` is the two run back to back;
//! the host's `postMessage` (workers, `MessagePort`, `BroadcastChannel`) and
//! `child_process.fork`'s `'advanced'` serialization use the same pair.
//!
//! What is cloned, and how, follows the HTML spec:
//! - primitives are copied (a Symbol is a `DataCloneError`);
//! - Boolean / Number / BigInt / String wrapper objects, Dates and RegExps
//!   (source and flags; `lastIndex` starts at 0) get a fresh object of the
//!   same kind;
//! - an ArrayBuffer is copied (keeping a resizable buffer's
//!   `maxByteLength`), a SharedArrayBuffer is shared (the clone is a new
//!   object over the *same* data block, in whichever heap deserializes it),
//!   and a view (typed array / DataView) is rebuilt over its cloned buffer at
//!   the same offset and length, so two views over one buffer still share a
//!   buffer; a shared `WebAssembly.Memory` likewise becomes a new Memory
//!   over the same block (an unshared one is a `DataCloneError`);
//! - Map / Set entries are cloned deeply; an Error keeps its standard name
//!   (`Error` for any other), its own data `message` (as a string), its
//!   `stack` string and its own data `cause`;
//! - an Array keeps its length and holes, and an Array or ordinary object
//!   gets each own enumerable string-keyed property, read with `[[Get]]` (so
//!   getters run) when it is reached, skipping one a getter deleted;
//! - a **platform object** the host tagged ([`Ctx::set_clone_tag`]) is
//!   serialized by the host's hooks ([`Ctx::set_clone_hooks`]): a `Blob`, a
//!   `MessagePort` in the transfer list;
//! - everything else — functions, proxies, and any object with internal
//!   slots the algorithm does not know (WeakMap, Promise, generators,
//!   iterators, `arguments`, Intl objects, …) — is a `DataCloneError` (the
//!   host's `DOMException` when it registered an error hook).
//!
//! Shared and cyclic references are preserved: every object gets an id when
//! it is first reached and a later reference to it is a back-reference.
//! Buffers in `transfer` are moved: their bytes go into the serialized value
//! and the originals are detached once the whole value has been serialized.

use super::*;
use crate::realm::is_internal_key;
use alloc::boxed::Box;
use alloc::string::ToString;

/// The hidden key holding a host platform object's clone tag.
const CLONE_TAG: &str = "\u{0}cloneTag";
/// The hidden key marking an object `markAsUntransferable`.
const UNTRANSFERABLE: &str = "\u{0}untransferable";

/// The standard error names a cloned error may keep.
const ERROR_NAMES: [&str; 7] = [
    "Error",
    "EvalError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
    "TypeError",
    "URIError",
];

/// A structured-serialized value: plain data with no heap references, so it
/// is `Send` and may be deserialized in another interpreter. A
/// `SharedArrayBuffer` in it holds its data block (shared, not copied).
#[derive(Clone)]
pub struct Serialized {
    root: Node,
    /// What the transfer list moved, in its order (ids `0..n` of the graph).
    transfers: Vec<Moved>,
}

/// A transferred object as it travels.
#[derive(Clone)]
enum Moved {
    /// An ArrayBuffer's bytes (taken from the detached original).
    Buffer { bytes: Vec<u8>, max: Option<f64> },
    /// A host transferable (a `MessagePort`): its tag and the host's payload.
    Host { tag: String, payload: Serialized },
}

#[derive(Clone)]
enum Node {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    BigInt(crate::bignum::BigInt),
    /// WTF-8 bytes (lone surrogates kept).
    Str(Vec<u8>),
    /// A reference to the object with this id.
    Ref(u32),
    /// An object, with its id.
    Obj(u32, Box<Obj>),
}

#[derive(Clone)]
enum Obj {
    /// A Boolean / Number / BigInt / String wrapper of this primitive.
    Wrapper(Node),
    Date(f64),
    RegExp(Vec<u8>, String),
    Buffer {
        bytes: Vec<u8>,
        max: Option<f64>,
    },
    Shared {
        block: alloc::sync::Arc<crate::cell::SharedBlock>,
        max: Option<f64>,
    },
    /// A typed array (`kind` into `TYPED_ARRAY_KINDS`) or, for `None`, a
    /// DataView; `length` is `None` for a length-tracking view.
    View {
        kind: Option<u8>,
        buffer: Node,
        offset: f64,
        length: Option<f64>,
    },
    /// A shared `WebAssembly.Memory`: its Shared Data Block and maximum
    /// page count (the clone is a new Memory over the same block).
    WasmMemory {
        block: alloc::sync::Arc<crate::cell::SharedBlock>,
        max: u32,
    },
    Map(Vec<(Node, Node)>),
    Set(Vec<Node>),
    Error {
        name: u8,
        message: Option<Vec<u8>>,
        stack: Option<Vec<u8>>,
        cause: Option<Node>,
    },
    /// An array of length `len`: `elems` are the values of indices
    /// `0..elems.len()` (all present), `props` its other own enumerable
    /// properties in order.
    Array {
        len: usize,
        elems: Vec<Node>,
        props: Vec<(String, Node)>,
    },
    /// An ordinary object: its keys (shared by every object serialized from
    /// one layout) and their values.
    Object(Keys, Vec<Node>),
    Host {
        tag: String,
        payload: Serialized,
    },
}

/// An object's property keys, in order (shared by the objects of a layout).
type Keys = alloc::sync::Arc<[String]>;

/// The host's clone hooks (persistent slots of this interpreter): the
/// `DataCloneError` factory, and a tagged platform object's serialize /
/// deserialize steps.
#[derive(Default)]
pub(crate) struct CloneHooks {
    error: Option<u32>,
    serialize: Option<u32>,
    deserialize: Option<u32>,
}

impl CloneHooks {
    /// No hook registered (a pristine interpreter's state).
    #[cfg_attr(not(feature = "std"), allow(dead_code))]
    pub(crate) fn is_empty(&self) -> bool {
        self.error.is_none() && self.serialize.is_none() && self.deserialize.is_none()
    }
}

/// What a transfer-list entry is.
enum TransferKind {
    Buffer,
    Host(String),
}

/// Per-call state of one serialization.
struct SerState {
    /// Source handle to its id (cycles and shared references).
    memory: crate::realm::handle_map::HandleKeyedMap<u32>,
    next_id: u32,
    /// The plans of the plain object layouts met so far (see
    /// [`PlainPlan`]), most recent last.
    plans: Vec<PlainPlan>,
}

/// How an ordinary object whose own properties are exactly its layout's
/// enumerable data keys (`Realm::plain_keyed_shape`) is read: its keys in
/// property order, each with its slot. Every object of the layout shares
/// the plan (and the serialized key list).
#[derive(Clone)]
struct PlainPlan {
    shape: alloc::rc::Rc<crate::shape::Shape>,
    keys: Keys,
    slots: alloc::rc::Rc<[u32]>,
}

/// The layouts a serialization remembers plans for.
const PLAN_CAP: usize = 16;

impl SerState {
    fn new(first_id: u32) -> Self {
        SerState {
            memory: crate::realm::handle_map::HandleKeyedMap::new(),
            next_id: first_id,
            plans: Vec::new(),
        }
    }

    fn id_for(&mut self, raw: u64) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.memory.insert(raw, id);
        id
    }
}

impl Serialized {
    /// Whether the value shares memory (holds a SharedArrayBuffer's block) —
    /// a host passing it to another thread makes both sides agents of one
    /// scheduler first.
    #[must_use]
    pub fn has_shared(&self) -> bool {
        self.root.has_shared()
            || self.transfers.iter().any(|m| match m {
                Moved::Buffer { .. } => false,
                Moved::Host { payload, .. } => payload.has_shared(),
            })
    }

    /// The transferred host objects' `(tag, payload)` pairs — what a host
    /// that drops a message unread uses to release them (a `MessagePort`
    /// transferred in a message nobody received).
    #[must_use]
    pub fn host_transfers(&self) -> Vec<(&str, &Serialized)> {
        self.transfers
            .iter()
            .filter_map(|m| match m {
                Moved::Host { tag, payload } => Some((tag.as_str(), payload)),
                Moved::Buffer { .. } => None,
            })
            .collect()
    }

    /// The value as a number, when it is one (a host payload such as a port
    /// id).
    #[must_use]
    pub fn as_number(&self) -> Option<f64> {
        match self.root {
            Node::Num(n) => Some(n),
            _ => None,
        }
    }

    /// A self-contained byte form (`child_process.fork`'s `'advanced'`
    /// serialization). `None` when the value cannot leave the process: it
    /// shares memory or transferred a host object.
    #[must_use]
    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(b"KSC1");
        self.write(&mut out)?;
        Some(out)
    }

    /// Reads [`Serialized::to_bytes`] output back (`None` when malformed).
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(b"KSC1")?;
        let mut r = Reader {
            b: rest,
            depth: 0,
            objs: 0,
            max_id: None,
        };
        let s = r.serialized()?;
        // Object ids index the deserializer's memory table, which is sized by
        // the largest id: one beyond the ids the serializer can have issued
        // (one per transfer and per object node) is malformed — and, from
        // untrusted bytes (an IPC channel), would allocate gigabytes.
        let issued = s.transfers.len() as u64 + r.objs;
        if r.max_id.is_some_and(|m| u64::from(m) >= issued) {
            return None;
        }
        r.b.is_empty().then_some(s)
    }

    fn write(&self, out: &mut Vec<u8>) -> Option<()> {
        put_len(out, self.transfers.len());
        for m in &self.transfers {
            match m {
                Moved::Buffer { bytes, max } => {
                    put_bytes(out, bytes);
                    put_opt_num(out, *max);
                }
                Moved::Host { .. } => return None,
            }
        }
        self.root.write(out)
    }
}

impl Node {
    fn has_shared(&self) -> bool {
        let Node::Obj(_, o) = self else {
            return false;
        };
        match &**o {
            Obj::Shared { .. } | Obj::WasmMemory { .. } => true,
            Obj::View { buffer, .. } => buffer.has_shared(),
            Obj::Map(es) => es.iter().any(|(k, v)| k.has_shared() || v.has_shared()),
            Obj::Set(vs) => vs.iter().any(Node::has_shared),
            Obj::Error { cause, .. } => cause.as_ref().is_some_and(Node::has_shared),
            Obj::Array { elems, props, .. } => {
                elems.iter().any(Node::has_shared) || props.iter().any(|(_, v)| v.has_shared())
            }
            Obj::Object(_, vals) => vals.iter().any(Node::has_shared),
            Obj::Host { payload, .. } => payload.has_shared(),
            _ => false,
        }
    }

    fn write(&self, out: &mut Vec<u8>) -> Option<()> {
        match self {
            Node::Undefined => out.push(0),
            Node::Null => out.push(1),
            Node::Bool(b) => out.push(if *b { 3 } else { 2 }),
            Node::Num(n) => {
                out.push(4);
                out.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            Node::BigInt(n) => {
                out.push(5);
                put_bytes(out, n.to_str_radix(16).as_bytes());
            }
            Node::Str(s) => {
                out.push(6);
                put_bytes(out, s);
            }
            Node::Ref(id) => {
                out.push(7);
                put_len(out, *id as usize);
            }
            Node::Obj(id, o) => {
                out.push(8);
                put_len(out, *id as usize);
                o.write(out)?;
            }
        }
        Some(())
    }
}

impl Obj {
    fn write(&self, out: &mut Vec<u8>) -> Option<()> {
        match self {
            Obj::Wrapper(p) => {
                out.push(0);
                p.write(out)?;
            }
            Obj::Date(t) => {
                out.push(1);
                out.extend_from_slice(&t.to_bits().to_le_bytes());
            }
            Obj::RegExp(src, flags) => {
                out.push(2);
                put_bytes(out, src);
                put_bytes(out, flags.as_bytes());
            }
            Obj::Buffer { bytes, max } => {
                out.push(3);
                put_bytes(out, bytes);
                put_opt_num(out, *max);
            }
            Obj::Shared { .. } | Obj::WasmMemory { .. } => return None,
            Obj::View {
                kind,
                buffer,
                offset,
                length,
            } => {
                out.push(4);
                out.push(kind.unwrap_or(255));
                buffer.write(out)?;
                out.extend_from_slice(&offset.to_bits().to_le_bytes());
                put_opt_num(out, *length);
            }
            Obj::Map(es) => {
                out.push(5);
                put_len(out, es.len());
                for (k, v) in es {
                    k.write(out)?;
                    v.write(out)?;
                }
            }
            Obj::Set(vs) => {
                out.push(6);
                put_len(out, vs.len());
                for v in vs {
                    v.write(out)?;
                }
            }
            Obj::Error {
                name,
                message,
                stack,
                cause,
            } => {
                out.push(7);
                out.push(*name);
                for s in [message, stack] {
                    match s {
                        Some(s) => {
                            out.push(1);
                            put_bytes(out, s);
                        }
                        None => out.push(0),
                    }
                }
                match cause {
                    Some(c) => {
                        out.push(1);
                        c.write(out)?;
                    }
                    None => out.push(0),
                }
            }
            Obj::Array { len, elems, props } => {
                out.push(8);
                put_len(out, *len);
                // (The elements as index-keyed properties.)
                put_len(out, elems.len() + props.len());
                for (i, v) in elems.iter().enumerate() {
                    put_bytes(out, i.to_string().as_bytes());
                    v.write(out)?;
                }
                for (k, v) in props {
                    put_bytes(out, k.as_bytes());
                    v.write(out)?;
                }
            }
            Obj::Object(keys, vals) => {
                out.push(9);
                put_len(out, keys.len());
                for (k, v) in keys.iter().zip(vals) {
                    put_bytes(out, k.as_bytes());
                    v.write(out)?;
                }
            }
            Obj::Host { tag, payload } => {
                out.push(10);
                put_bytes(out, tag.as_bytes());
                payload.write(out)?;
            }
        }
        Some(())
    }
}

fn put_len(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_len(out, b.len());
    out.extend_from_slice(b);
}

fn put_opt_num(out: &mut Vec<u8>, n: Option<f64>) {
    match n {
        Some(n) => {
            out.push(1);
            out.extend_from_slice(&n.to_bits().to_le_bytes());
        }
        None => out.push(0),
    }
}

/// A bounds-checked reader of [`Serialized::to_bytes`] output.
struct Reader<'a> {
    b: &'a [u8],
    depth: u32,
    /// Object nodes read so far.
    objs: u64,
    /// The largest object id read so far.
    max_id: Option<u32>,
}

impl Reader<'_> {
    /// Nesting allowed in a byte-form value (each level is a native frame
    /// here and in the deserializer).
    const MAX_DEPTH: u32 = 2048;

    fn byte(&mut self) -> Option<u8> {
        let (&x, rest) = self.b.split_first()?;
        self.b = rest;
        Some(x)
    }

    fn len(&mut self) -> Option<usize> {
        let mut n = 0usize;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            n |= usize::try_from(u64::from(b & 0x7f) << shift).ok()?;
            if b & 0x80 == 0 {
                return Some(n);
            }
        }
        None
    }

    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.len()?;
        if n > self.b.len() {
            return None;
        }
        let (x, rest) = self.b.split_at(n);
        self.b = rest;
        Some(x.to_vec())
    }

    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?).ok()
    }

    fn num(&mut self) -> Option<f64> {
        if self.b.len() < 8 {
            return None;
        }
        let (x, rest) = self.b.split_at(8);
        self.b = rest;
        Some(f64::from_bits(u64::from_le_bytes(x.try_into().ok()?)))
    }

    fn opt_num(&mut self) -> Option<Option<f64>> {
        match self.byte()? {
            0 => Some(None),
            1 => Some(Some(self.num()?)),
            _ => None,
        }
    }

    fn id(&mut self) -> Option<u32> {
        u32::try_from(self.len()?).ok()
    }

    fn serialized(&mut self) -> Option<Serialized> {
        let n = self.len()?;
        let mut transfers = Vec::new();
        for _ in 0..n {
            let bytes = self.bytes()?;
            let max = self.opt_num()?;
            transfers.push(Moved::Buffer { bytes, max });
        }
        let root = self.node()?;
        Some(Serialized { root, transfers })
    }

    fn node(&mut self) -> Option<Node> {
        self.depth += 1;
        if self.depth > Self::MAX_DEPTH {
            return None;
        }
        let n = match self.byte()? {
            0 => Node::Undefined,
            1 => Node::Null,
            2 => Node::Bool(false),
            3 => Node::Bool(true),
            4 => Node::Num(self.num()?),
            5 => {
                let s = self.string()?;
                let (neg, digits) = match s.strip_prefix('-') {
                    Some(d) => (true, d),
                    None => (false, s.as_str()),
                };
                let v = crate::bignum::BigInt::from_str_radix(digits, 16)?;
                Node::BigInt(if neg { v.neg() } else { v })
            }
            6 => Node::Str(self.bytes()?),
            7 => Node::Ref(self.id()?),
            8 => {
                let id = self.id()?;
                self.objs += 1;
                self.max_id = Some(self.max_id.map_or(id, |m| m.max(id)));
                Node::Obj(id, Box::new(self.obj()?))
            }
            _ => return None,
        };
        self.depth -= 1;
        Some(n)
    }

    fn props(&mut self) -> Option<Vec<(String, Node)>> {
        let n = self.len()?;
        let mut v = Vec::new();
        for _ in 0..n {
            let k = self.string()?;
            v.push((k, self.node()?));
        }
        Some(v)
    }

    fn obj(&mut self) -> Option<Obj> {
        Some(match self.byte()? {
            0 => Obj::Wrapper(self.node()?),
            1 => Obj::Date(self.num()?),
            2 => Obj::RegExp(self.bytes()?, self.string()?),
            3 => Obj::Buffer {
                bytes: self.bytes()?,
                max: self.opt_num()?,
            },
            4 => {
                let k = self.byte()?;
                Obj::View {
                    kind: (k != 255).then_some(k),
                    buffer: self.node()?,
                    offset: self.num()?,
                    length: self.opt_num()?,
                }
            }
            5 => {
                let n = self.len()?;
                let mut es = Vec::new();
                for _ in 0..n {
                    let k = self.node()?;
                    es.push((k, self.node()?));
                }
                Obj::Map(es)
            }
            6 => {
                let n = self.len()?;
                let mut vs = Vec::new();
                for _ in 0..n {
                    vs.push(self.node()?);
                }
                Obj::Set(vs)
            }
            7 => {
                let name = self.byte()?;
                let mut opt = || -> Option<Option<Vec<u8>>> {
                    match self.byte()? {
                        0 => Some(None),
                        1 => Some(Some(self.bytes()?)),
                        _ => None,
                    }
                };
                let message = opt()?;
                let stack = opt()?;
                let cause = match self.byte()? {
                    0 => None,
                    1 => Some(self.node()?),
                    _ => return None,
                };
                Obj::Error {
                    name,
                    message,
                    stack,
                    cause,
                }
            }
            8 => Obj::Array {
                len: self.len()?,
                elems: Vec::new(),
                props: self.props()?,
            },
            9 => {
                let (keys, vals): (Vec<String>, Vec<Node>) = self.props()?.into_iter().unzip();
                Obj::Object(keys.into(), vals)
            }
            10 => {
                let tag = self.string()?;
                self.depth += 1;
                if self.depth > Self::MAX_DEPTH {
                    return None;
                }
                let payload = self.serialized()?;
                self.depth -= 1;
                Obj::Host { tag, payload }
            }
            _ => return None,
        })
    }
}

impl Interp {
    /// `structuredClone(value, options)`; `argc` is the call's argument count
    /// (the value is a required argument).
    pub(crate) fn structured_clone_call(
        &mut self,
        argc: usize,
        value: NanBox,
        options: NanBox,
    ) -> Result<NanBox, ExecError> {
        if argc == 0 {
            return Err(self.type_error("structuredClone requires a value to clone"));
        }
        // `StructuredSerializeOptions { sequence<object> transfer = [] }`.
        let mut list = NanBox::undefined();
        if !matches!(options.unpack(), Unpacked::Undefined | Unpacked::Null) {
            if !self.is_object_value(options) {
                return Err(self.type_error("structuredClone options must be an object"));
            }
            list = self.get_v(options, "transfer")?;
        }
        let s = self.structured_serialize(value, list, &[options])?;
        self.structured_deserialize(s)
    }

    /// `StructuredSerializeWithTransfer(value, transferList)`: `list` is an
    /// iterable of transferables, or `undefined`. `keep` are the caller's other
    /// values held across stepping a custom list.
    pub(crate) fn structured_serialize(
        &mut self,
        value: NanBox,
        list: NanBox,
        keep: &[NanBox],
    ) -> Result<Serialized, ExecError> {
        let mut transfer: Vec<(Handle, TransferKind)> = Vec::new();
        if !list.is_undefined() {
            let mut held = alloc::vec![value, list];
            held.extend_from_slice(keep);
            // (Only the arguments and the list are held while a custom list
            // is stepped: a generator body it resumes may collect.)
            for t in self.iterate_values_keep(list, &held)? {
                if !self.is_object_value(t) {
                    return Err(self.type_error("a transferable must be an object"));
                }
                let h = Handle::from_raw(t.as_handle().unwrap_or_default());
                if transfer.iter().any(|(x, _)| *x == h) {
                    let msg = if self.is_plain_array_buffer(h) {
                        "Transfer list contains duplicate ArrayBuffer"
                    } else {
                        "Transfer list contains duplicate object"
                    };
                    return Err(self.data_clone_error(msg));
                }
                // (A `WebAssembly.Memory`'s buffer has a detach key.)
                if self.realm.get_property(h, UNTRANSFERABLE).is_some()
                    || self
                        .realm
                        .get_property(h, super::wasm::WASM_BUFFER_MEMORY)
                        .is_some()
                {
                    return Err(
                        self.data_clone_error("Cannot transfer object of unsupported type.")
                    );
                }
                if self.is_plain_array_buffer(h) {
                    if self.array_buffer_is_detached(h) {
                        return Err(
                            self.data_clone_error("Cannot transfer object of unsupported type.")
                        );
                    }
                    transfer.push((h, TransferKind::Buffer));
                } else if let Some(tag) = self.clone_tag(h) {
                    transfer.push((h, TransferKind::Host(tag)));
                } else {
                    return Err(self.data_clone_error("Found invalid value in transferList."));
                }
            }
        }
        let mut st = SerState::new(0);
        for (h, _) in &transfer {
            st.id_for(h.to_raw());
        }
        let root = self.ser_value(value, &mut st)?;
        // The transfer steps, once the whole value serialized.
        let mut transfers = Vec::with_capacity(transfer.len());
        for (h, kind) in transfer {
            transfers.push(match kind {
                TransferKind::Buffer => {
                    let bytes = self
                        .array_buffer_bytes(h)
                        .and_then(|b| self.realm.bytes_at(b))
                        .map(|b| b.to_vec_all())
                        .unwrap_or_default();
                    let max = self.buffer_max(h);
                    self.detach_array_buffer(h);
                    Moved::Buffer { bytes, max }
                }
                TransferKind::Host(tag) => {
                    let payload = self.host_serialize(h, &tag, true)?;
                    Moved::Host { tag, payload }
                }
            });
        }
        Ok(Serialized { root, transfers })
    }

    /// `StructuredDeserializeWithTransfer`: rebuilds `s` in this heap.
    pub(crate) fn structured_deserialize(&mut self, s: Serialized) -> Result<NanBox, ExecError> {
        let mut memory = DeState {
            memory: Vec::with_capacity(s.transfers.len()),
            caches: Vec::new(),
        };
        for m in s.transfers {
            let v = match m {
                Moved::Buffer { bytes, max } => {
                    let nb = self.make_array_buffer_from_bytes(&bytes);
                    if let Some(max) = max {
                        self.realm.set_hidden_property(
                            nb,
                            ARRAY_BUFFER_MAXLEN,
                            NanBox::number(max),
                        );
                    }
                    NanBox::handle(nb.to_raw())
                }
                Moved::Host { tag, payload } => self.host_deserialize(&tag, payload)?,
            };
            memory.memory.push(v);
        }
        self.de_node(s.root, &mut memory)
    }

    /// A `DataCloneError`: the host's (a `DOMException`) when it registered
    /// an error hook, else an Error whose non-enumerable own `name` is
    /// `"DataCloneError"`.
    fn data_clone_error(&mut self, message: &str) -> ExecError {
        let m = self.new_str(message);
        if let Some(f) = self
            .clone_hooks
            .error
            .and_then(|i| self.realm.persistent(i))
        {
            return match self.call_with_this(f, NanBox::undefined(), &[m]) {
                Ok(e) | Err(ExecError::Throw(e)) => ExecError::Throw(e),
                Err(other) => other,
            };
        }
        let e = self.make_error(N_ERROR_BASE, Some(m));
        if let Some(h) = e.as_handle().map(Handle::from_raw) {
            let n = self.new_str("DataCloneError");
            self.realm.set_property(h, "name", n);
            self.realm.mark_hidden(h, "name");
        }
        ExecError::Throw(e)
    }

    /// `"<what> could not be cloned."` for the value at `h`, named as V8
    /// names it (`#<WeakMap>`, a function's source text).
    fn not_cloneable(&mut self, v: NanBox) -> ExecError {
        let h = Handle::from_raw(v.as_handle().unwrap_or_default());
        let what = if let Some((desc, _)) = self.realm.symbol_at(h) {
            alloc::format!("Symbol({desc})")
        } else if self.realm.proxy_at(h).is_some() {
            String::from("#<Object>")
        } else if self.is_callable(h) {
            self.coerce_to_string(v)
                .unwrap_or_else(|_| String::from("value"))
        } else {
            let name = self
                .realm
                .object_proto(h)
                .and_then(|p| self.realm.get_property(p, "constructor"))
                .and_then(|c| c.as_handle())
                .map(Handle::from_raw)
                .and_then(|c| self.realm.get_property(c, "name"))
                .and_then(|n| n.as_handle())
                .map(Handle::from_raw)
                .and_then(|n| self.realm.string_value(n))
                .filter(|n| !n.is_empty());
            match name {
                Some(name) => alloc::format!("#<{name}>"),
                None => {
                    // No constructor name: the `@@toStringTag` on its chain.
                    let sym = self.well_known_symbol("toStringTag");
                    let key = self.member_key(sym);
                    let mut tag = None;
                    let mut cur = self.realm.object_proto(h);
                    while let Some(p) = cur {
                        if let Some(t) = self.realm.get_property(p, &key) {
                            tag = t
                                .as_handle()
                                .map(Handle::from_raw)
                                .and_then(|t| self.realm.string_value(t));
                            break;
                        }
                        cur = self.realm.object_proto(p);
                    }
                    alloc::format!("[object {}]", tag.as_deref().unwrap_or("Object"))
                }
            }
        };
        self.data_clone_error(&alloc::format!("{what} could not be cloned."))
    }

    /// An `ArrayBuffer` object (not a SharedArrayBuffer).
    fn is_plain_array_buffer(&self, h: Handle) -> bool {
        self.realm.proxy_at(h).is_none()
            && self.array_buffer_bytes(h).is_some()
            && self.realm.typed_kind(h).is_none()
            && self
                .realm
                .get_property(h, SHARED_ARRAY_BUFFER_BRAND)
                .is_none()
    }

    fn array_buffer_is_detached(&self, h: Handle) -> bool {
        self.realm.get_property(h, ARRAY_BUFFER_DETACHED).is_some()
    }

    fn buffer_max(&self, h: Handle) -> Option<f64> {
        self.realm
            .get_property(h, ARRAY_BUFFER_MAXLEN)
            .and_then(NanBox::as_number)
    }

    /// The host clone tag of the platform object `h`, if it has one.
    fn clone_tag(&self, h: Handle) -> Option<String> {
        let t = self.realm.get_property(h, CLONE_TAG)?.as_handle()?;
        self.realm.string_value(Handle::from_raw(t))
    }

    /// The host's serialize steps for the tagged object `h` (`transfer`: its
    /// transfer steps), whose result is serialized on its own.
    fn host_serialize(
        &mut self,
        h: Handle,
        tag: &str,
        transfer: bool,
    ) -> Result<Serialized, ExecError> {
        let Some(f) = self
            .clone_hooks
            .serialize
            .and_then(|i| self.realm.persistent(i))
        else {
            return Err(self.not_cloneable(NanBox::handle(h.to_raw())));
        };
        let t = self.new_str(tag);
        let payload = self.call_with_this(
            f,
            NanBox::undefined(),
            &[NanBox::handle(h.to_raw()), t, NanBox::boolean(transfer)],
        )?;
        let mut st = SerState::new(0);
        let root = self.ser_value(payload, &mut st)?;
        Ok(Serialized {
            root,
            transfers: Vec::new(),
        })
    }

    fn host_deserialize(&mut self, tag: &str, payload: Serialized) -> Result<NanBox, ExecError> {
        let p = self.structured_deserialize(payload)?;
        let Some(f) = self
            .clone_hooks
            .deserialize
            .and_then(|i| self.realm.persistent(i))
        else {
            return Err(self.data_clone_error("Unknown platform object could not be deserialized"));
        };
        let t = self.new_str(tag);
        self.call_with_this(f, NanBox::undefined(), &[t, p])
    }

    fn ser_value(&mut self, v: NanBox, st: &mut SerState) -> Result<Node, ExecError> {
        let Some(raw) = v.as_handle() else {
            return Ok(match v.unpack() {
                Unpacked::Undefined => Node::Undefined,
                Unpacked::Null => Node::Null,
                Unpacked::Bool(b) => Node::Bool(b),
                _ => Node::Num(v.as_number().unwrap_or(f64::NAN)),
            });
        };
        let h = Handle::from_raw(raw);
        if self.realm.is_string_handle(h) {
            return Ok(Node::Str(self.realm.string_bytes(h).unwrap_or_default()));
        }
        if let Some(n) = self.realm.bigint_at(h) {
            return Ok(Node::BigInt(n));
        }
        if self.realm.symbol_at(h).is_some() {
            return Err(self.not_cloneable(v));
        }
        if let Some(id) = st.memory.get(&raw) {
            return Ok(Node::Ref(*id));
        }
        if crate::stack::exhausted() {
            let m = self.new_str("Maximum call stack size exceeded");
            return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
        }
        // The common records first: an ordinary object holding only plain
        // enumerable data properties, and a dense array with no other
        // property. Both are read straight from their stores.
        if let Some(plan) = self.sc_plain_plan(h, st) {
            let id = st.id_for(raw);
            return self.ser_plain_object(h, id, &plan, st);
        }
        if self.sc_dense_array(h).is_some() {
            let id = st.id_for(raw);
            return self.ser_dense_array(h, id, st);
        }
        if self.realm.proxy_at(h).is_some() || self.is_callable(h) {
            return Err(self.not_cloneable(v));
        }
        // Primitive wrappers: a fresh wrapper of the same primitive.
        if let Some(prim) = self.realm.get_property(h, PRIM_WRAP) {
            let symbol = prim
                .as_handle()
                .is_some_and(|p| self.realm.symbol_at(Handle::from_raw(p)).is_some());
            if symbol {
                return Err(self.data_clone_error("[object Symbol] could not be cloned."));
            }
            let id = st.id_for(raw);
            let p = self.ser_value(prim, st)?;
            return Ok(Node::Obj(id, Box::new(Obj::Wrapper(p))));
        }
        if let Some(ms) = self.realm.date_at(h) {
            let id = st.id_for(raw);
            return Ok(Node::Obj(id, Box::new(Obj::Date(ms))));
        }
        if let Some(flags) = self.realm.regexp_flags(h).map(String::from) {
            let source = self.realm.regexp_source_bytes(h).unwrap_or_default();
            let id = st.id_for(raw);
            return Ok(Node::Obj(id, Box::new(Obj::RegExp(source, flags))));
        }
        if self.realm.typed_kind(h).is_some() {
            return self.ser_typed_array(h, st);
        }
        if let Some(buf) = self.realm.get_property(h, DATA_VIEW_BUF) {
            return self.ser_data_view(h, buf, st);
        }
        if self.array_buffer_bytes(h).is_some() {
            return self.ser_array_buffer(h, st);
        }
        if let Some(is_set) = self.realm.collection_is_set(h) {
            if self.realm.collection_is_weak(h) {
                return Err(self.not_cloneable(v));
            }
            let entries = self.realm.collection_entries(h).unwrap_or_default();
            let id = st.id_for(raw);
            let o = if is_set {
                let mut vs = Vec::with_capacity(entries.len());
                for (k, _) in entries {
                    vs.push(self.ser_value(k, st)?);
                }
                Obj::Set(vs)
            } else {
                let mut es = Vec::with_capacity(entries.len());
                for (k, val) in entries {
                    let ck = self.ser_value(k, st)?;
                    let cv = self.ser_value(val, st)?;
                    es.push((ck, cv));
                }
                Obj::Map(es)
            };
            return Ok(Node::Obj(id, Box::new(o)));
        }
        if self.is_error_object(h) {
            return self.ser_error(h, st);
        }
        if self.realm.is_array(h) {
            let len = self.realm.array_length(h).unwrap_or(0);
            let id = st.id_for(raw);
            let props = self.ser_properties(h, st)?;
            return Ok(Node::Obj(
                id,
                Box::new(Obj::Array {
                    len,
                    elems: Vec::new(),
                    props,
                }),
            ));
        }
        if let Some(tag) = self.clone_tag(h) {
            let id = st.id_for(raw);
            let payload = self.host_serialize(h, &tag, false)?;
            return Ok(Node::Obj(id, Box::new(Obj::Host { tag, payload })));
        }
        // A shared `WebAssembly.Memory` is serializable (the JS API): the
        // clone is a new Memory over the same Shared Data Block. An unshared
        // one falls through to the `DataCloneError` below.
        if let Some((block, max)) = self.wasm_shared_memory_parts(h) {
            let id = st.id_for(raw);
            return Ok(Node::Obj(id, Box::new(Obj::WasmMemory { block, max })));
        }
        // An object with an internal slot the algorithm does not know (a
        // promise, generator, iterator, `arguments`, WeakRef, Intl object, …)
        // is not cloneable; only private fields, symbol keys and the
        // untransferable mark may be stored as internal keys on an ordinary
        // object.
        let ordinary = self.realm.is_object_cell(h)
            && !self.realm.object_all_keys(h).iter().any(|k| {
                is_internal_key(k)
                    && !k.starts_with("\u{0}#")
                    && !k.starts_with("\u{0}sym:")
                    && k != UNTRANSFERABLE
            });
        if !ordinary {
            return Err(self.not_cloneable(v));
        }
        let id = st.id_for(raw);
        let (keys, vals): (Vec<String>, Vec<Node>) =
            self.ser_properties(h, st)?.into_iter().unzip();
        Ok(Node::Obj(id, Box::new(Obj::Object(keys.into(), vals))))
    }

    /// The plan of `h` when it is an ordinary object (no internal slot, no
    /// host hook, not `%Function.prototype%` nor a mapped `arguments`)
    /// whose own properties are exactly its layout's enumerable data keys —
    /// a value the general steps would serialize as an ordinary object,
    /// reading each property with no user code. `None` for anything else.
    fn sc_plain_plan(&mut self, h: Handle, st: &mut SerState) -> Option<PlainPlan> {
        let shape = self.realm.plain_keyed_shape(h)?;
        if let Some(p) = st
            .plans
            .iter()
            .rev()
            .find(|p| alloc::rc::Rc::ptr_eq(&p.shape, shape))
        {
            let p = p.clone();
            if self.realm.is_function_proto_intrinsic(h) || self.is_mapped_arguments(h) {
                return None;
            }
            return Some(p);
        }
        let shape = alloc::rc::Rc::clone(shape);
        // An internal key (a wrapper's primitive, a brand, a buffer's
        // bytes, an error's data, a private name, a symbol key, ...) leaves
        // the object to the general steps.
        if shape.keys().iter().any(|k| is_internal_key(k))
            || self.realm.is_function_proto_intrinsic(h)
            || self.is_mapped_arguments(h)
        {
            return None;
        }
        let names = self.realm.object_keys(h)?;
        if names.iter().any(|k| k.starts_with('\0')) {
            return None;
        }
        let slots: alloc::rc::Rc<[u32]> = names
            .iter()
            .map(|k| shape.lookup(k))
            .collect::<Option<_>>()?;
        let plan = PlainPlan {
            shape,
            keys: names.into(),
            slots,
        };
        if st.plans.len() >= PLAN_CAP {
            st.plans.remove(0);
        }
        st.plans.push(plan.clone());
        Some(plan)
    }

    /// An ordinary object of `plan`'s layout (see
    /// [`sc_plain_plan`](Self::sc_plain_plan)): each value read from its
    /// slot while the object keeps the layout; once user code (a getter met
    /// deeper) has reshaped it, each remaining key takes the general steps
    /// (skipped once gone).
    fn ser_plain_object(
        &mut self,
        h: Handle,
        id: u32,
        plan: &PlainPlan,
        st: &mut SerState,
    ) -> Result<Node, ExecError> {
        let n = plan.keys.len();
        let mut vals = Vec::with_capacity(n);
        // The keys kept, once one was skipped.
        let mut kept: Option<Vec<String>> = None;
        for i in 0..n {
            let mut buf = [NanBox::undefined()];
            let v = if self
                .realm
                .json_slots_under(h, &plan.shape, &plan.slots[i..=i], &mut buf)
            {
                Some(buf[0])
            } else {
                self.sc_own_get(h, &plan.keys[i])?
            };
            match v {
                Some(v) => {
                    vals.push(self.ser_value(v, st)?);
                    if let Some(k) = &mut kept {
                        k.push(plan.keys[i].clone());
                    }
                }
                None => {
                    if kept.is_none() {
                        kept = Some(plan.keys[..i].to_vec());
                    }
                }
            }
        }
        let keys = match kept {
            Some(k) => k.into(),
            None => alloc::sync::Arc::clone(&plan.keys),
        };
        Ok(Node::Obj(id, Box::new(Obj::Object(keys, vals))))
    }

    /// `Some(())` when `h` is an array with no named or exotic own property
    /// and no hole below its length (so its own enumerable string keys are
    /// exactly `0..length`).
    fn sc_dense_array(&self, h: Handle) -> Option<()> {
        self.realm.json_plain_array(h)?;
        let elems = self.realm.array_elements(h)?;
        (self.realm.array_length(h)? == elems.len() && !elems.iter().any(|v| v.is_hole()))
            .then_some(())
    }

    /// A dense array (see [`sc_dense_array`](Self::sc_dense_array)): its
    /// indices `0..length` (the keys, listed before any value is read), each
    /// read from the element store while the array stays plain (one gone
    /// by then is skipped), else by the general steps.
    fn ser_dense_array(
        &mut self,
        h: Handle,
        id: u32,
        st: &mut SerState,
    ) -> Result<Node, ExecError> {
        let len = self.realm.array_length(h).unwrap_or(0);
        let mut elems = Vec::with_capacity(len);
        let mut props = Vec::new();
        for i in 0..len {
            let v = if self.realm.json_plain_array(h).is_some() {
                self.realm
                    .array_elements(h)
                    .and_then(|e| e.get(i).copied())
                    .filter(|v| !v.is_hole())
            } else {
                self.sc_own_get(h, &i.to_string())?
            };
            let Some(v) = v else {
                continue;
            };
            let node = self.ser_value(v, st)?;
            if props.is_empty() && elems.len() == i {
                elems.push(node);
            } else {
                props.push((i.to_string(), node));
            }
        }
        Ok(Node::Obj(id, Box::new(Obj::Array { len, elems, props })))
    }

    /// `[[Get]]` of `src`'s own property `key` when `src` still has it
    /// (`HasOwnProperty`: a key listed as enumerable is read even when user
    /// code made it non-enumerable since, as the spec and V8 do); `None`
    /// otherwise.
    fn sc_own_get(&mut self, src: Handle, key: &str) -> Result<Option<NanBox>, ExecError> {
        if self.descriptor_of(src, key)?.is_undefined() {
            return Ok(None);
        }
        self.read_member(src, key).map(Some)
    }

    /// `src`'s own enumerable string-keyed properties, each value serialized.
    /// The keys are collected first; a key whose property is gone when it is
    /// reached is skipped.
    fn ser_properties(
        &mut self,
        src: Handle,
        st: &mut SerState,
    ) -> Result<Vec<(String, Node)>, ExecError> {
        let names: Vec<String> = self
            .own_property_keys_values(src)?
            .into_iter()
            .filter(|k| {
                k.as_handle()
                    .is_some_and(|r| self.realm.is_string_handle(Handle::from_raw(r)))
            })
            .map(|k| self.member_key(k))
            .collect();
        // `EnumerableOwnProperties(value, key)`: enumerability is decided
        // here, before any value is read.
        let mut keys = Vec::with_capacity(names.len());
        for key in names {
            let desc = self.descriptor_of(src, &key)?;
            let enumerable = desc
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|d| self.realm.get_property(d, "enumerable"))
                .is_some_and(|e| self.realm.truthy(e));
            if enumerable {
                keys.push(key);
            }
        }
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(v) = self.sc_own_get(src, &key)? else {
                continue;
            };
            let cv = self.ser_value(v, st)?;
            out.push((key, cv));
        }
        Ok(out)
    }

    fn ser_error(&mut self, h: Handle, st: &mut SerState) -> Result<Node, ExecError> {
        let name_v = self.read_member(h, "name")?;
        let name = name_v
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|n| self.realm.string_value(n))
            .and_then(|n| ERROR_NAMES.iter().position(|x| *x == n))
            .unwrap_or(0) as u8;
        // Own *data* `message` / `cause` only (a getter is not run).
        let own_data = |this: &mut Self, key: &str| -> Result<Option<NanBox>, ExecError> {
            let desc = this.descriptor_of(h, key)?;
            Ok(desc
                .as_handle()
                .map(Handle::from_raw)
                .filter(|d| this.realm.has_own(*d, "value"))
                .and_then(|d| this.realm.get_property(d, "value")))
        };
        let message = match own_data(self, "message")? {
            Some(m) => {
                let s = self.coerce_to_string(m)?;
                Some(s.into_bytes())
            }
            None => None,
        };
        let stack = self.read_member(h, "stack")?;
        let stack = stack
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|s| self.realm.string_bytes(s));
        let cause = own_data(self, "cause")?;
        let id = st.id_for(h.to_raw());
        // The error has its id before its cause is serialized, so a cause
        // chain that cycles back to it is a back-reference.
        let cause = match cause {
            Some(c) => Some(self.ser_value(c, st)?),
            None => None,
        };
        Ok(Node::Obj(
            id,
            Box::new(Obj::Error {
                name,
                message,
                stack,
                cause,
            }),
        ))
    }

    fn ser_array_buffer(&mut self, h: Handle, st: &mut SerState) -> Result<Node, ExecError> {
        let raw = h.to_raw();
        let max = self.buffer_max(h);
        if self
            .realm
            .get_property(h, SHARED_ARRAY_BUFFER_BRAND)
            .is_some()
        {
            let Some(block) = self
                .array_buffer_bytes(h)
                .and_then(|b| self.realm.shared_block_at(b))
            else {
                return Err(self.not_cloneable(NanBox::handle(raw)));
            };
            let id = st.id_for(raw);
            return Ok(Node::Obj(id, Box::new(Obj::Shared { block, max })));
        }
        if self.array_buffer_is_detached(h) {
            return Err(
                self.data_clone_error("An ArrayBuffer is detached and could not be cloned.")
            );
        }
        let bytes = self
            .array_buffer_bytes(h)
            .and_then(|b| self.realm.bytes_at(b))
            .map(|b| b.to_vec_all())
            .unwrap_or_default();
        let id = st.id_for(raw);
        Ok(Node::Obj(id, Box::new(Obj::Buffer { bytes, max })))
    }

    /// The serialized buffer of a view (detached → `DataCloneError`).
    fn ser_view_buffer(
        &mut self,
        buf: Option<Handle>,
        st: &mut SerState,
    ) -> Result<Node, ExecError> {
        let Some(buf) = buf else {
            return Err(self.data_clone_error("The view could not be cloned."));
        };
        if self.array_buffer_is_detached(buf) {
            return Err(
                self.data_clone_error("An ArrayBuffer is detached and could not be cloned.")
            );
        }
        self.ser_value(NanBox::handle(buf.to_raw()), st)
    }

    fn ser_typed_array(&mut self, h: Handle, st: &mut SerState) -> Result<Node, ExecError> {
        let kind = self.realm.typed_kind(h).unwrap_or(0);
        let buffer = self.ser_view_buffer(self.realm.typed_array_object(h), st)?;
        let offset = self.realm.typed_byte_offset(h).unwrap_or(0) as f64;
        let length = (!self.realm.is_length_tracking(h))
            .then(|| self.realm.typed_len(h).unwrap_or(0) as f64);
        let id = st.id_for(h.to_raw());
        Ok(Node::Obj(
            id,
            Box::new(Obj::View {
                kind: Some(kind),
                buffer,
                offset,
                length,
            }),
        ))
    }

    fn ser_data_view(
        &mut self,
        h: Handle,
        buf: NanBox,
        st: &mut SerState,
    ) -> Result<Node, ExecError> {
        let buffer = self.ser_view_buffer(buf.as_handle().map(Handle::from_raw), st)?;
        let offset = self
            .realm
            .get_property(h, DATA_VIEW_OFF)
            .and_then(NanBox::as_number)
            .unwrap_or(0.0);
        let length = self
            .realm
            .get_property(h, DATA_VIEW_LEN)
            .and_then(NanBox::as_number);
        let id = st.id_for(h.to_raw());
        Ok(Node::Obj(
            id,
            Box::new(Obj::View {
                kind: None,
                buffer,
                offset,
                length,
            }),
        ))
    }

    /// `new <intrinsic name>(...args)` — the realm's own constructor, never a
    /// rebound global.
    fn sc_construct(&mut self, name: &str, args: &[NanBox]) -> Result<NanBox, ExecError> {
        let Some(ctor) = self.intrinsic_global(name) else {
            return Err(self.data_clone_error("value could not be deserialized"));
        };
        self.construct(ctor, args)
    }

    fn de_node(&mut self, n: Node, memory: &mut DeState) -> Result<NanBox, ExecError> {
        Ok(match n {
            Node::Undefined => NanBox::undefined(),
            Node::Null => NanBox::null(),
            Node::Bool(b) => NanBox::boolean(b),
            Node::Num(x) => NanBox::number(x),
            Node::BigInt(b) => NanBox::handle(self.realm.new_bigint(b).to_raw()),
            Node::Str(s) => self.new_str_bytes(s),
            Node::Ref(id) => memory
                .memory
                .get(id as usize)
                .copied()
                .unwrap_or(NanBox::undefined()),
            Node::Obj(id, o) => {
                if crate::stack::exhausted() {
                    let m = self.new_str("Maximum call stack size exceeded");
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
                self.de_obj(id, *o, memory)?
            }
        })
    }

    fn remember(memory: &mut DeState, id: u32, v: NanBox) {
        let i = id as usize;
        let memory = &mut memory.memory;
        if memory.len() <= i {
            memory.resize(i + 1, NanBox::undefined());
        }
        memory[i] = v;
    }

    fn de_obj(&mut self, id: u32, o: Obj, memory: &mut DeState) -> Result<NanBox, ExecError> {
        let v = match o {
            Obj::Wrapper(p) => {
                let p = self.de_node(p, memory)?;
                self.coerce_to_object(p)
            }
            Obj::Date(ms) => self.sc_construct("Date", &[NanBox::number(ms)])?,
            Obj::RegExp(source, flags) => {
                let s = self.new_str_bytes(source);
                let f = self.new_str(&flags);
                self.sc_construct("RegExp", &[s, f])?
            }
            Obj::Buffer { bytes, max } => {
                let nb = self.make_array_buffer_from_bytes(&bytes);
                if let Some(max) = max {
                    self.realm
                        .set_hidden_property(nb, ARRAY_BUFFER_MAXLEN, NanBox::number(max));
                }
                NanBox::handle(nb.to_raw())
            }
            Obj::Shared { block, max } => {
                let obj = self.make_array_buffer_over_shared(block);
                if let Some(max) = max {
                    self.realm
                        .set_hidden_property(obj, ARRAY_BUFFER_MAXLEN, NanBox::number(max));
                }
                if let Some(proto) = self.intrinsic_proto("SharedArrayBuffer") {
                    self.realm.set_object_proto(obj, Some(proto));
                }
                NanBox::handle(obj.to_raw())
            }
            Obj::WasmMemory { block, max } => {
                NanBox::handle(self.wasm_memory_over_shared(block, max).to_raw())
            }
            Obj::View {
                kind,
                buffer,
                offset,
                length,
            } => {
                let buf = self.de_node(buffer, memory)?;
                let mut args = alloc::vec![buf, NanBox::number(offset)];
                if let Some(len) = length {
                    args.push(NanBox::number(len));
                }
                let name = match kind {
                    Some(k) => TYPED_ARRAY_KINDS
                        .get(k as usize)
                        .map_or("Uint8Array", |k| k.0),
                    None => "DataView",
                };
                self.sc_construct(name, &args)?
            }
            Obj::Map(es) => {
                let coll = self.new_collection_object(false);
                let c = NanBox::handle(coll.to_raw());
                Self::remember(memory, id, c);
                for (k, v) in es {
                    let k = self.de_node(k, memory)?;
                    let v = self.de_node(v, memory)?;
                    self.realm.collection_set(coll, k, v);
                }
                return Ok(c);
            }
            Obj::Set(vs) => {
                let coll = self.new_collection_object(true);
                let c = NanBox::handle(coll.to_raw());
                Self::remember(memory, id, c);
                for v in vs {
                    let v = self.de_node(v, memory)?;
                    self.realm.collection_set(coll, v, v);
                }
                return Ok(c);
            }
            Obj::Error {
                name,
                message,
                stack,
                cause,
            } => {
                let name = ERROR_NAMES.get(name as usize).copied().unwrap_or("Error");
                let message = match message {
                    Some(m) => self.new_str_bytes(m),
                    None => NanBox::undefined(),
                };
                let e = self.sc_construct(name, &[message])?;
                Self::remember(memory, id, e);
                if let Some(eh) = e.as_handle().map(Handle::from_raw) {
                    if self.own_stack {
                        // (V8's shape: the clone's own `stack` accessor reads
                        // the original's text, `undefined` when it was none.)
                        let s = stack.map_or(NanBox::undefined(), |s| self.new_str_bytes(s));
                        self.realm
                            .set_hidden_property(eh, super::error_stack::STACK_CACHE, s);
                        self.realm.set_hidden_property(
                            eh,
                            super::ERROR_DATA,
                            NanBox::boolean(true),
                        );
                    } else if let Some(s) = stack {
                        let s = self.new_str_bytes(s);
                        self.realm.set_property(eh, "stack", s);
                        self.realm.mark_hidden(eh, "stack");
                    }
                    if let Some(c) = cause {
                        let c = self.de_node(c, memory)?;
                        self.realm.set_property(eh, "cause", c);
                        self.realm.mark_hidden(eh, "cause");
                    }
                }
                return Ok(e);
            }
            Obj::Array { len, elems, props } => {
                let arr = self.realm.new_array(Vec::with_capacity(elems.len()));
                let c = NanBox::handle(arr.to_raw());
                Self::remember(memory, id, c);
                if !elems.is_empty() {
                    let mut vals = Vec::with_capacity(elems.len());
                    for n in elems {
                        vals.push(self.de_node(n, memory)?);
                    }
                    if self.realm.array_push_plain(arr, &vals).is_none() {
                        for (i, v) in vals.into_iter().enumerate() {
                            self.create_data_property_or_throw(arr, i, v)?;
                        }
                    }
                }
                if len > self.realm.array_length(arr).unwrap_or(0) {
                    self.realm.set_array_length(arr, len);
                }
                self.de_properties(arr, true, props, memory)?;
                return Ok(c);
            }
            Obj::Object(keys, vals) => {
                let obj = self.realm.new_object();
                let c = NanBox::handle(obj.to_raw());
                Self::remember(memory, id, c);
                // A key list shared by several objects (one source layout)
                // adds its keys through one transition cache per key, as an
                // object literal does.
                let shared = alloc::sync::Arc::strong_count(&keys) > 1;
                for (i, n) in vals.into_iter().enumerate() {
                    let v = self.de_node(n, memory)?;
                    let key = &keys[i];
                    let done = shared && {
                        let cache = memory.cache(&keys, i);
                        self.realm.init_data_property_cached(obj, key, v, cache)
                    };
                    if !done {
                        self.realm.set_property(obj, key, v);
                    }
                }
                return Ok(c);
            }
            Obj::Host { tag, payload } => self.host_deserialize(&tag, payload)?,
        };
        Self::remember(memory, id, v);
        Ok(v)
    }

    fn de_properties(
        &mut self,
        dst: Handle,
        dst_is_array: bool,
        props: Vec<(String, Node)>,
        memory: &mut DeState,
    ) -> Result<(), ExecError> {
        for (key, n) in props {
            let cv = self.de_node(n, memory)?;
            if dst_is_array
                && let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(&key)
                && i < u32::MAX as usize
            {
                self.create_data_property_or_throw(dst, i, cv)?;
            } else {
                self.realm.set_property(dst, &key, cv);
            }
        }
        Ok(())
    }
}

/// Per-call state of one deserialization.
struct DeState {
    /// Id to the object made for it.
    memory: Vec<NanBox>,
    /// Per shared key list (see [`Obj::Object`]), one property-add cache
    /// per key.
    caches: Vec<(Keys, Vec<crate::ic::PropertyCache>)>,
}

impl DeState {
    /// The add cache of key `i` of `keys`.
    fn cache(&mut self, keys: &Keys, i: usize) -> &mut crate::ic::PropertyCache {
        let at = match self
            .caches
            .iter()
            .position(|(k, _)| alloc::sync::Arc::ptr_eq(k, keys))
        {
            Some(at) => at,
            None => {
                if self.caches.len() >= PLAN_CAP {
                    self.caches.remove(0);
                }
                let mut cs = Vec::with_capacity(keys.len());
                cs.resize_with(keys.len(), Default::default);
                self.caches.push((alloc::sync::Arc::clone(keys), cs));
                self.caches.len() - 1
            }
        };
        &mut self.caches[at].1[i]
    }
}

impl Ctx<'_> {
    /// `StructuredSerializeWithTransfer(value, transfer)`: `transfer` is an
    /// iterable of transferables (ArrayBuffers, tagged host transferables) or
    /// `undefined`. The transferred buffers are detached.
    ///
    /// # Errors
    /// The `DataCloneError` (or a getter's throw) as a thrown value.
    pub fn serialize(&mut self, value: NanBox, transfer: NanBox) -> Result<Serialized, NanBox> {
        self.interp
            .structured_serialize(value, transfer, &[])
            .map_err(|e| self.interp.exec_error_value(e))
    }

    /// `StructuredDeserializeWithTransfer`: `s` rebuilt in this heap.
    ///
    /// # Errors
    /// A host deserialize hook's throw.
    pub fn deserialize(&mut self, s: Serialized) -> Result<NanBox, NanBox> {
        self.interp
            .structured_deserialize(s)
            .map_err(|e| self.interp.exec_error_value(e))
    }

    /// Registers the host's clone hooks (an `undefined` one is left as it
    /// was): `error(message)` returns the `DataCloneError` to throw;
    /// `serialize(obj, tag, forTransfer)` returns a tagged platform object's
    /// payload (plain cloneable data; for a transfer it also detaches the
    /// object) or throws; `deserialize(tag, payload)` builds the object back.
    pub fn set_clone_hooks(&mut self, error: NanBox, serialize: NanBox, deserialize: NanBox) {
        let hooks = [(error, 0usize), (serialize, 1usize), (deserialize, 2usize)];
        for (f, which) in hooks {
            if f.is_undefined() {
                continue;
            }
            let idx = self.interp.realm.persist(f);
            let slot = match which {
                0 => &mut self.interp.clone_hooks.error,
                1 => &mut self.interp.clone_hooks.serialize,
                _ => &mut self.interp.clone_hooks.deserialize,
            };
            if let Some(old) = slot.replace(idx) {
                self.interp.realm.release_persistent(old);
            }
        }
    }

    /// Tags `obj` as a host platform object the structured clone hands to the
    /// host's hooks (see [`Ctx::set_clone_hooks`]).
    pub fn set_clone_tag(&mut self, obj: NanBox, tag: &str) {
        if let Some(h) = obj.as_handle().map(Handle::from_raw) {
            let t = self.interp.new_str(tag);
            self.interp.realm.set_hidden_property(h, CLONE_TAG, t);
        }
    }

    /// `markAsUntransferable(obj)`: listing `obj` in a transfer list throws.
    pub fn mark_untransferable(&mut self, obj: NanBox) {
        if let Some(h) = obj.as_handle().map(Handle::from_raw) {
            self.interp
                .realm
                .set_hidden_property(h, UNTRANSFERABLE, NanBox::boolean(true));
        }
    }

    /// Whether `obj` was marked with [`Ctx::mark_untransferable`].
    #[must_use]
    pub fn is_marked_untransferable(&self, obj: NanBox) -> bool {
        obj.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.interp.realm.get_property(h, UNTRANSFERABLE).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date_with_id(id: u32) -> Vec<u8> {
        Serialized {
            root: Node::Obj(id, Box::new(Obj::Date(0.0))),
            transfers: Vec::new(),
        }
        .to_bytes()
        .unwrap()
    }

    #[test]
    fn from_bytes_rejects_object_ids_never_issued() {
        // The id a serializer issues to a lone object is 0.
        assert!(Serialized::from_bytes(&date_with_id(0)).is_some());
        // An id past every issued one would size the deserializer's memory
        // table by it (u32::MAX: a 32 GiB allocation from a few bytes).
        assert!(Serialized::from_bytes(&date_with_id(1)).is_none());
        assert!(Serialized::from_bytes(&date_with_id(u32::MAX)).is_none());
    }
}
