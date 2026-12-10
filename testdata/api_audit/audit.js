'use strict';
// API-surface audit: walks every built-in module and the Node globals and
// prints one line per reachable property, describing its shape (data or
// accessor, enumerable / writable, typeof, and for functions
// their `length` and `name`). Run it under `node` and under `kataan run`
// and diff the two outputs:
//
//   node testdata/api_audit/audit.js > node.txt
//   kataan run testdata/api_audit/audit.js > kataan.txt
//   diff node.txt kataan.txt
//
// `tests/api_audit.rs` runs it under Kataan and compares the output with the
// Node 22 snapshot checked in beside this file (`node-22.txt`); the lines
// that still differ are listed in `known-diff.txt`, which may only shrink.
//
// Output is sorted per object and never contains values, only shapes, so it
// does not depend on the machine. Whatever legitimately differs between
// engines or platforms is excluded below; keep that list here.

// ---------------------------------------------------------------------------
// Exclusions
// ---------------------------------------------------------------------------

// Paths whose *contents* are not walked (the path itself is still printed):
// values that vary by machine, platform or build, and handles whose class
// depends on what stdio is attached to (TTY, pipe, file).
const NO_DESCEND = new Set([
  'process.env', // the environment
  'process.versions', // component versions
  'process.release',
  'process.config', // build configuration
  'process.features',
  'process.argv',
  'process.execArgv',
  'process.allowedNodeEnvironmentFlags',
  'process.stdin', // tty.ReadStream, net.Socket or fs.ReadStream
  'process.stdout',
  'process.stderr',
  'process.report', // diagnostic report config
  'process.memoryUsage',
  'process.moduleLoadList', // Node's own bootstrap module list
  'os.constants', // errno / signal / priority / dlopen numbers per platform
  'fs.constants',
  'fs.promises.constants',
  'fs/promises.constants',
  'constants',
  'module.builtinModules', // printed separately as `[builtin]` lines
  'repl.builtinModules',
  'zlib.constants', // walked, but it is large and plain; values not printed
  'crypto.constants',
  'http.METHODS',
  'http.STATUS_CODES',
  'v8.constants',
]);

// Paths not printed at all: present on some platforms only (Node lacks the
// POSIX credential calls on Windows, `lchmod` exists only on macOS), or
// present only when the process was started a certain way.
const SKIP = new Set([
  'process.getuid', 'process.geteuid', 'process.getgid', 'process.getegid',
  'process.setuid', 'process.seteuid', 'process.setgid', 'process.setegid',
  'process.getgroups', 'process.setgroups', 'process.initgroups',
  'fs.lchmod', 'fs.lchmodSync', 'fs.promises.lchmod', 'fs/promises.lchmod',
  'process.channel', 'process.send', 'process.connected', 'process.disconnect',
  // `path` is `path.posix` or `path.win32` depending on the platform: both
  // flavours are walked as their own roots instead.
  'path', 'path/posix', 'path/win32', 'sys',
  // Node builds without the inspector (`--without-inspector`, as some
  // distributions ship it) throw on loading these.
  'inspector', 'inspector/promises',
]);

// Underscore names are Node internals and are not compared, except these
// documented, overridable hooks.
const PUBLIC_UNDERSCORE = new Set([
  '_read', '_write', '_writev', '_final', '_destroy', '_transform', '_flush',
  '_construct', '_undestroy',
]);

// Globals that are ECMAScript (or WebAssembly) rather than Node API: printed,
// but not walked — Test262 and the wasm suites own their shape.
const ECMASCRIPT = new Set([
  'Object', 'Function', 'Array', 'Number', 'parseFloat', 'parseInt', 'Infinity',
  'NaN', 'undefined', 'Boolean', 'String', 'Symbol', 'Date', 'Promise', 'RegExp',
  'Error', 'AggregateError', 'EvalError', 'RangeError', 'ReferenceError',
  'SyntaxError', 'TypeError', 'URIError', 'globalThis', 'JSON', 'Math', 'Intl',
  'ArrayBuffer', 'Atomics', 'Uint8Array', 'Int8Array', 'Uint16Array',
  'Int16Array', 'Uint32Array', 'Int32Array', 'Float32Array', 'Float64Array',
  'Uint8ClampedArray', 'BigUint64Array', 'BigInt64Array', 'DataView', 'Map',
  'BigInt', 'Set', 'WeakMap', 'WeakSet', 'Proxy', 'Reflect', 'FinalizationRegistry',
  'WeakRef', 'decodeURI', 'decodeURIComponent', 'encodeURI', 'encodeURIComponent',
  'escape', 'unescape', 'eval', 'isFinite', 'isNaN', 'SharedArrayBuffer',
  'WebAssembly', 'Iterator', 'Float16Array', 'Temporal', 'ShadowRealm',
  'DisposableStack', 'AsyncDisposableStack', 'SuppressedError',
]);

// Global names one engine has and the other legitimately lacks: Kataan's
// newer ECMAScript (Node 22's V8 predates them) is not a Node API gap.
const SKIP_GLOBALS = new Set([
  'Float16Array', 'Temporal', 'ShadowRealm', 'DisposableStack',
  'AsyncDisposableStack', 'SuppressedError', 'Iterator',
]);

// Symbol-keyed properties compared: the well-known and registry symbols.
// Node's private `Symbol(kFoo)` keys are internals.
// (Well-known names first: Node 22 defines `Symbol.dispose` as
// `Symbol.for('nodejs.dispose')`, engines with the proposal natively.)
function symbolLabel(sym) {
  for (const k of Object.getOwnPropertyNames(Symbol)) {
    if (Symbol[k] === sym) return '[Symbol.' + k + ']';
  }
  if (Symbol.keyFor(sym) !== undefined) return '[Symbol.for(' + sym.description + ')]';
  return null;
}

// Function names that are Node implementation details rather than API: a
// function so named compares equal to one named after its property.
const INTERNAL_NAMES = new Set([
  'wrappedFn', 'checkError', 'wrappedCwd', 'wrappedUmask', 'hrtimeBigInt',
  'getFreeMem', 'getTotalMem', 'getOSType', 'getOSRelease', 'getOSVersion',
  'getMachine', 'getAvailableParallelism', 'getHomeDirectory', 'getHostname',
  'getUptime', 'qsEscape', 'qsUnescape', 'urlParse', 'urlFormat', 'urlResolve',
  'urlResolveObject', 'executeUserEntryPoint', 'readDoubleBackwards',
  'readDoubleForwards', 'readFloatBackwards', 'readFloatForwards',
  'writeDoubleBackwards', 'writeDoubleForwards', 'writeFloatBackwards',
  'writeFloatForwards', 'bound _format',
]);

const MAX_DEPTH = 6;

// ---------------------------------------------------------------------------
// Walker
// ---------------------------------------------------------------------------
//
// Breadth-first from all roots at once, so every object is named by its
// shortest path (ties go to the earlier root): `stream.Readable.prototype`,
// not whichever subclass happened to reach it first. An object met again is
// printed as `= <its name>` and not walked twice.

const out = [];
const seen = new Map(); // object -> canonical path
const queue = []; // [object, path, depth, isProto]
const objectProto = Object.prototype;
const functionProto = Function.prototype;

function typeOf(v) {
  if (v === null) return 'null';
  return typeof v;
}

function tagOf(v) {
  try {
    return Object.prototype.toString.call(v).slice(8, -1);
  } catch (_) {
    return '?';
  }
}

// A function whose `prototype` carries more than `constructor`: a class or
// constructor worth walking. Plain functions' bare prototypes are noise
// (a JS-defined function has one, a native one has none).
function isClassLike(fn) {
  let p;
  try {
    p = fn.prototype;
  } catch (_) {
    return false;
  }
  if (p === null || typeof p !== 'object') return false;
  const own = Reflect.ownKeys(p).filter((k) => k !== 'constructor');
  if (own.length > 0) return true;
  return Object.getPrototypeOf(p) !== objectProto;
}

// `key`: the property the value is reached by. A function named after it
// (or by one of Node's internal names) prints no name.
function describeValue(v, key) {
  const t = typeOf(v);
  if (t === 'function') {
    let len = '?';
    let name = '?';
    try { len = String(v.length); } catch (_) { /* hostile */ }
    try { name = String(v.name); } catch (_) { /* hostile */ }
    const own = typeof key === 'symbol' ? '[' + key.description + ']' : key;
    if (key !== undefined && (name === own || INTERNAL_NAMES.has(name))) return 'function len=' + len;
    return 'function len=' + len + ' name=' + JSON.stringify(name);
  }
  if (t === 'object') return 'object ' + tagOf(v);
  return t;
}

// How an object's [[Prototype]] is named: a constructor's prototype by the
// constructor's name, a parent class by its name.
function protoName(p) {
  if (p === null) return 'null';
  if (p === objectProto) return 'Object.prototype';
  if (p === functionProto) return 'Function.prototype';
  try {
    const d = Object.getOwnPropertyDescriptor(p, 'constructor');
    if (d && typeof d.value === 'function' && d.value.name) return d.value.name + '.prototype';
  } catch (_) { /* proxies */ }
  if (typeof p === 'function') return 'class ' + (p.name || '?');
  return '?';
}

function keysOf(o) {
  const indexed = Array.isArray(o) || ArrayBuffer.isView(o);
  let keys;
  try {
    keys = Reflect.ownKeys(o);
  } catch (_) {
    return [];
  }
  const named = [];
  for (const k of keys) {
    if (typeof k === 'symbol') {
      const label = symbolLabel(k);
      if (label !== null) named.push([label, k]);
    } else {
      if (k.startsWith('_') && !PUBLIC_UNDERSCORE.has(k)) continue;
      // Elements of arrays and typed arrays are values, not API.
      if (indexed && /^(0|[1-9][0-9]*)$/.test(k)) continue;
      named.push(['.' + k, k]);
    }
  }
  named.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
  return named;
}

function isObj(v) {
  return v !== null && (typeof v === 'object' || typeof v === 'function');
}

// Names `v` at `path` (or reports its earlier name) and queues its walk.
// Returns the ` = <name>` suffix for an object already named.
function visit(v, path, depth, isProto, walkIt) {
  if (seen.has(v)) return ' = ' + seen.get(v);
  seen.set(v, path);
  if (walkIt) queue.push([v, path, depth, isProto]);
  return '';
}

// Prints `o`'s own properties (reached at `path`). `isProto` objects are
// prototypes: their accessors are recorded but never invoked (they expect an
// instance of the class).
function walk(o, path, depth, isProto) {
  if (NO_DESCEND.has(path) || depth >= MAX_DEPTH) return;
  const fn = typeof o === 'function';
  const isGlobal = o === globalThis;
  let p = null;
  try { p = Object.getPrototypeOf(o); } catch (_) { /* proxy */ }
  if (fn) {
    if (p !== functionProto) out.push(path + ' [[Prototype]] ' + protoName(p));
  } else if (p !== objectProto && !isGlobal) {
    let line = path + ' [[Prototype]] ' + protoName(p);
    if (isObj(p)) line += visit(p, path + '.[[Prototype]]', depth + 1, true, true);
    out.push(line);
  }
  for (const [label, k] of keysOf(o)) {
    if (fn && (k === 'length' || k === 'name' || k === 'arguments' || k === 'caller')) continue;
    if (k === 'constructor' && isProto) continue;
    if (isGlobal && typeof k === 'string' && SKIP_GLOBALS.has(k)) continue;
    const sub = isGlobal && typeof k === 'string' ? k : path + label;
    if (SKIP.has(sub)) continue;
    if (fn && k === 'prototype' && !isClassLike(o)) continue;
    let d;
    try {
      d = Object.getOwnPropertyDescriptor(o, k);
    } catch (_) {
      continue;
    }
    if (!d) continue;
    // (Configurability is not compared: it is noise more than API.)
    let flags = d.enumerable ? 'e' : '-';
    let value;
    let have = false;
    let line;
    if ('value' in d) {
      flags = (d.writable ? 'w' : '-') + flags;
      value = d.value;
      have = true;
      line = sub + ' data ' + flags + ' ' + describeValue(value, k);
    } else if (isGlobal && d.get && d.set) {
      // Node defines many globals as lazy get/set pairs; a writable data
      // property is the same thing to a program, so they compare as one.
      try {
        value = Reflect.apply(d.get, o, []);
        have = true;
        line = sub + ' data w' + flags + ' ' + describeValue(value, k);
      } catch (_) {
        line = sub + ' accessor get set ' + flags + ' -> throws';
      }
    } else {
      line = sub + ' accessor' + (d.get ? ' get' : '') + (d.set ? ' set' : '') + ' ' + flags;
      if (d.get && !isProto) {
        try {
          value = Reflect.apply(d.get, o, []);
          have = true;
          line += ' -> ' + describeValue(value, k);
        } catch (_) {
          line += ' -> throws';
        }
      }
    }
    if (have && isObj(value)) {
      const walkIt = !(isGlobal && ECMASCRIPT.has(k));
      line += visit(value, sub, depth + 1, isProto || k === 'prototype', walkIt);
    }
    out.push(line);
  }
}

// Shared intrinsics print as references, never walked: the ECMAScript
// constructors and their prototypes by their own names.
seen.set(objectProto, 'Object.prototype');
seen.set(functionProto, 'Function.prototype');
for (const name of ECMASCRIPT) {
  const v = globalThis[name];
  if (!isObj(v) || seen.has(v)) continue;
  seen.set(v, name);
  if (typeof v === 'function' && isObj(v.prototype) && !seen.has(v.prototype)) {
    seen.set(v.prototype, name + '.prototype');
  }
}
{
  const typedArray = Object.getPrototypeOf(Uint8Array);
  seen.set(typedArray, 'TypedArray');
  seen.set(typedArray.prototype, 'TypedArray.prototype');
  const iterProto = Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]()));
  if (!seen.has(iterProto)) seen.set(iterProto, 'Iterator.prototype');
  const asyncIterProto = Object.getPrototypeOf(Object.getPrototypeOf(
    Object.getPrototypeOf((async function* () {})())));
  if (!seen.has(asyncIterProto)) seen.set(asyncIterProto, 'AsyncIterator.prototype');
  const generatorFn = Object.getPrototypeOf(function* () {});
  const asyncGeneratorFn = Object.getPrototypeOf(async function* () {});
  const intrinsics = [
    [generatorFn, 'GeneratorFunction.prototype'],
    [generatorFn.prototype, 'Generator.prototype'],
    [asyncGeneratorFn, 'AsyncGeneratorFunction.prototype'],
    [asyncGeneratorFn.prototype, 'AsyncGenerator.prototype'],
    [Object.getPrototypeOf(async function () {}), 'AsyncFunction.prototype'],
  ];
  for (const [v, name] of intrinsics) if (!seen.has(v)) seen.set(v, name);
}

// Roots: the global object's properties (named bare: `process`, `Buffer`),
// the two `path` flavours, then every built-in module — public names before
// the `_`-prefixed legacy aliases, plus the `node:`-only ones.
// Kataan installs some globals on first use (`src/host/lazy.rs`): their
// triggers sit on the global object's prototype, and `process`'s Node half
// behind its prototype. Touch them all so reflection sees the real thing.
for (const k of Object.getOwnPropertyNames(Object.getPrototypeOf(globalThis))) {
  try { void globalThis[k]; } catch (_) { /* a throwing getter */ }
}
void process.on;

seen.set(globalThis, 'globalThis');
walk(globalThis, 'globalThis', 0, false);

const modules = require('module').builtinModules.slice();
for (const m of modules) out.push('[builtin] ' + m);
const publicModules = modules.filter((m) => !m.startsWith('_')).sort()
  .concat(['node:test', 'node:test/reporters', 'node:sea']);
// The `_stream_*` / `_http_*` aliases are walked last, so what they share
// with the public modules keeps its public name.
const legacyModules = modules.filter((m) => m.startsWith('_')).sort();

function rootModule(m, depth) {
  if (SKIP.has(m)) return;
  let exp;
  try {
    exp = require(m);
  } catch (e) {
    out.push(m + ' [require throws]');
    return;
  }
  let line = m + ' [module] ' + describeValue(exp);
  if (isObj(exp)) line += visit(exp, m, depth, false, true);
  out.push(line);
}

function drain() {
  while (queue.length > 0) {
    const [o, path, depth, isProto] = queue.shift();
    walk(o, path, depth, isProto);
  }
}

for (const flavour of ['posix', 'win32']) {
  const p = require('path')[flavour];
  out.push('path.' + flavour + ' [module] ' + describeValue(p) + visit(p, 'path.' + flavour, 1, false, true));
}
for (const m of publicModules) rootModule(m, 1);
drain();
// Internals: only their own names are compared, not walked further.
for (const m of legacyModules) rootModule(m, MAX_DEPTH - 1);
drain();

out.sort();
process.stdout.write(out.join('\n') + '\n');
