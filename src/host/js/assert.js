// node:assert and node:assert/strict (ROADMAP §4.5). Original
// implementation: AssertionError, the equality family (with Node-style
// generated messages, including a line diff for objects), deep equality
// (loose and strict), throws / rejects and friends.
(function (lib, h) {
"use strict";
var g = globalThis;
var util = h.nativeUtil;
var objToString = Object.prototype.toString;
var hasOwn = Object.prototype.hasOwnProperty;
var propIsEnum = Object.prototype.propertyIsEnumerable;

function inspect(v) {
  try { return util.inspect(v); } catch (e) { return String(v); }
}

// ------------------------------------------------------- block formatting
// Every entry on its own line, keys sorted — the form Node's messages diff.
function isPlainKey(k) { return /^[A-Za-z_$][\w$]*$/.test(k); }
function keyText(k) {
  if (typeof k === "symbol") return "[" + k.toString() + "]";
  return isPlainKey(k) ? k : inspect(k);
}
function ctorName(o) {
  var p = Object.getPrototypeOf(o);
  if (p === null) return null;
  var c = p.constructor;
  return typeof c === "function" && c.name ? c.name : "Object";
}
function block(v, indent, seen) {
  if (v === null || (typeof v !== "object" && typeof v !== "function")) return inspect(v);
  if (typeof v === "function") return inspect(v);
  if (v instanceof Date || v instanceof RegExp || v instanceof Error || ArrayBuffer.isView(v) && !Array.isArray(v) && v instanceof Uint8Array && g.Buffer && v instanceof g.Buffer) {
    if (v instanceof Error) return "[" + (v.name || "Error") + ": " + v.message + "]";
    return inspect(v);
  }
  if (seen.indexOf(v) >= 0) return "[Circular *1]";
  seen = seen.concat([v]);
  var pad = indent + "  ";
  var name = ctorName(v);
  var entries = [];
  var open, close = "}";
  if (Array.isArray(v) || ArrayBuffer.isView(v)) {
    var arr = Array.isArray(v);
    open = arr ? (name === "Array" ? "[" : name + "(" + v.length + ") [") : name + "(" + v.length + ") [";
    close = "]";
    var holes = 0;
    var flushHoles = function () {
      if (holes) { entries.push("<" + holes + " empty item" + (holes > 1 ? "s" : "") + ">"); holes = 0; }
    };
    for (var i = 0; i < v.length; i++) {
      if (arr && !hasOwn.call(v, i)) { holes++; continue; }
      flushHoles();
      entries.push(block(v[i], pad, seen));
    }
    flushHoles();
    Object.keys(v).filter(function (k) { return !/^\d+$/.test(k); }).sort().forEach(function (k) {
      entries.push(keyText(k) + ": " + block(v[k], pad, seen));
    });
  } else if (v instanceof Map) {
    open = name + "(" + v.size + ") {";
    v.forEach(function (val, key) { entries.push(block(key, pad, seen) + " => " + block(val, pad, seen)); });
  } else if (v instanceof Set) {
    open = name + "(" + v.size + ") {";
    v.forEach(function (val) { entries.push(block(val, pad, seen)); });
  } else {
    open = name === null ? "[Object: null prototype] {" : name === "Object" ? "{" : name + " {";
    var ks = Object.keys(v).sort();
    Object.getOwnPropertySymbols(v).forEach(function (s) { if (propIsEnum.call(v, s)) ks.push(s); });
    ks.forEach(function (k) { entries.push(keyText(k) + ": " + block(v[k], pad, seen)); });
  }
  if (entries.length === 0) return open + close;
  return open + "\n" + entries.map(function (e, j) {
    return pad + e + (j < entries.length - 1 ? "," : "");
  }).join("\n") + "\n" + indent + close;
}
function show(v) { return block(v, "", []); }

// Line diff (LCS) of two blocks: "  " common, "+ " actual, "- " expected.
function diffLines(a, b) {
  var x = a.split("\n"), y = b.split("\n");
  var n = x.length, m = y.length;
  if (n * m > 4000000) {
    return x.map(function (l) { return "+ " + l; }).concat(y.map(function (l) { return "- " + l; })).join("\n");
  }
  var dp = [];
  for (var i = 0; i <= n; i++) { dp.push(new Array(m + 1).fill(0)); }
  for (i = n - 1; i >= 0; i--) {
    for (var j = m - 1; j >= 0; j--) {
      dp[i][j] = x[i] === y[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
    }
  }
  var out = [], plus = [], minus = [];
  var flush = function () { out.push.apply(out, plus); out.push.apply(out, minus); plus = []; minus = []; };
  i = 0; j = 0;
  while (i < n || j < m) {
    if (i < n && j < m && x[i] === y[j]) { flush(); out.push("  " + x[i]); i++; j++; }
    else if (j >= m || (i < n && dp[i + 1][j] >= dp[i][j + 1])) { plus.push("+ " + x[i]); i++; }
    else { minus.push("- " + y[j]); j++; }
  }
  flush();
  return out.join("\n");
}

var HEADERS = {
  deepStrictEqual: "Expected values to be strictly deep-equal:",
  strictEqual: "Expected values to be strictly equal:",
  partialDeepStrictEqual: "Expected values to be partially and strictly deep-equal:"
};
function isObj(v) { return v !== null && (typeof v === "object" || typeof v === "function"); }

function generateMessage(actual, expected, operator) {
  var A, E;
  switch (operator) {
    case "deepStrictEqual":
    case "strictEqual": {
      A = show(actual); E = show(expected);
      if (operator === "strictEqual" && isObj(actual) && isObj(expected) && A === E) {
        return "Values have same structure but are not reference-equal:\n\n" + A + "\n";
      }
      if (A.indexOf("\n") < 0 && E.indexOf("\n") < 0 && (!isObj(actual) || !isObj(expected)) &&
          (typeof actual !== "string" || typeof expected !== "string" || A.length + E.length < 120)) {
        return HEADERS[operator] + "\n\n" + A + " !== " + E + "\n";
      }
      return HEADERS[operator] + "\n+ actual - expected\n\n" + diffLines(A, E) + "\n";
    }
    case "deepEqual":
      return "Expected values to be loosely deep-equal:\n\n" + show(actual) + "\n\nshould loosely deep-equal\n\n" + show(expected);
    case "notDeepStrictEqual":
      return 'Expected "actual" not to be strictly deep-equal to:\n\n' + show(actual) + "\n";
    case "notDeepEqual":
      return 'Expected "actual" not to be loosely deep-equal to:\n\n' + show(actual) + "\n";
    case "notStrictEqual": {
      A = show(actual);
      return A.indexOf("\n") < 0 ? 'Expected "actual" to be strictly unequal to: ' + A
        : 'Expected "actual" to be strictly unequal to:\n\n' + A + "\n";
    }
    case "notIdentical":
      return 'Expected "actual" not to be reference-equal to "expected":\n\n' + show(actual) + "\n";
    default:
      return inspect(actual) + " " + operator + " " + inspect(expected);
  }
}

// --------------------------------------------------------- AssertionError
class AssertionError extends Error {
  constructor(options) {
  if (options === null || typeof options !== "object") {
    var te = new TypeError('The "options" argument must be of type object. Received ' + inspect(options));
    te.code = "ERR_INVALID_ARG_TYPE";
    throw te;
  }
  var message = options.message;
  var generated = message === undefined || message === null;
  if (generated) message = generateMessage(options.actual, options.expected, options.operator);
  else if (message instanceof Error) throw message;
  super(String(message));
  var self = this;
  self.generatedMessage = generated;
  // (The stack is captured under a name carrying the code, as Node's.)
  Object.defineProperty(self, "name", { value: "AssertionError [ERR_ASSERTION]", writable: true, configurable: true, enumerable: false });
  self.code = "ERR_ASSERTION";
  self.actual = options.actual;
  self.expected = options.expected;
  self.operator = options.operator;
  if (typeof Error.captureStackTrace === "function") Error.captureStackTrace(self, options.stackStartFn || options.stackStartFunction);
  void self.stack;
  self.name = "AssertionError";
  }
  toString() {
    return this.name + " [" + this.code + "]: " + this.message;
  }
  // As Node's: shown with `actual` / `expected` at depth 0, long strings cut.
  [Symbol.for("nodejs.util.inspect.custom")](recurseTimes, ctx) {
    var show = typeof arguments[2] === "function" ? arguments[2] : util.inspect;
    var actual = this.actual, expected = this.expected;
    if (typeof actual === "string") this.actual = ellipsis(actual);
    if (typeof expected === "string") this.expected = ellipsis(expected);
    try {
      return show(this, Object.assign({}, ctx, { customInspect: false, depth: 0 }));
    } finally {
      this.actual = actual;
      this.expected = expected;
    }
  }
}
// (Node keeps the first ten lines, or past 512 characters what follows.)
function ellipsis(s) {
  var lines = s.split("\n", 11);
  if (lines.length > 10) return lines.slice(0, 10).join("\n") + "\n...";
  if (s.length > 512) return s.slice(512) + "...";
  return s;
}


function fail(obj) {
  if (obj.message instanceof Error) throw obj.message;
  throw new AssertionError(obj);
}

// ------------------------------------------------------------ deep equal
function tagOf(v) { return objToString.call(v); }
function isBoxed(v) {
  return v instanceof Number || v instanceof String || v instanceof Boolean ||
    (typeof BigInt === "function" && v instanceof BigInt) || v instanceof Symbol;
}
function looseEq(a, b) { return a == b || (a !== a && b !== b); }

function ownKeys(o, strict) {
  var ks = Object.keys(o);
  if (strict) {
    Object.getOwnPropertySymbols(o).forEach(function (s) { if (propIsEnum.call(o, s)) ks.push(s); });
  }
  return ks;
}

function deepEq(a, b, strict, memo) {
  if (strict ? Object.is(a, b) : (a === b || looseEq(a, b) && (!isObj(a) || !isObj(b)))) return true;
  if (!isObj(a) || !isObj(b)) {
    if (strict) return false;
    return !isObj(a) && !isObj(b) && looseEq(a, b);
  }
  if (typeof a === "function" || typeof b === "function") return false;
  if (strict && Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return false;
  var tag = tagOf(a);
  if (tag !== tagOf(b)) return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  if (a instanceof Date) {
    if (!(b instanceof Date) || a.getTime() !== b.getTime()) return false;
  } else if (a instanceof RegExp) {
    if (!(b instanceof RegExp) || a.source !== b.source || a.flags !== b.flags || a.lastIndex !== b.lastIndex) return false;
  } else if (a instanceof Error) {
    if (!(b instanceof Error) || a.message !== b.message || a.name !== b.name) return false;
  } else if (isBoxed(a)) {
    if (!isBoxed(b) || !Object.is(a.valueOf(), b.valueOf())) return false;
  } else if (ArrayBuffer.isView(a)) {
    if (!ArrayBuffer.isView(b) || a.length !== b.length || a.byteLength !== b.byteLength) return false;
    if (!(a instanceof DataView)) {
      for (var t = 0; t < a.length; t++) if (!(strict ? Object.is(a[t], b[t]) : looseEq(a[t], b[t]))) return false;
    } else {
      for (var d = 0; d < a.byteLength; d++) if (a.getUint8(d) !== b.getUint8(d)) return false;
    }
    // Indexed entries are compared; only the extra keys remain.
    var ka = ownKeys(a, strict).filter(function (k) { return typeof k !== "string" || !/^\d+$/.test(k); });
    var kb = ownKeys(b, strict).filter(function (k) { return typeof k !== "string" || !/^\d+$/.test(k); });
    return keysEq(a, b, ka, kb, strict, memo);
  } else if (a instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && a instanceof SharedArrayBuffer)) {
    if (a.byteLength !== b.byteLength) return false;
    var ua = new Uint8Array(a), ub = new Uint8Array(b);
    for (var y = 0; y < ua.length; y++) if (ua[y] !== ub[y]) return false;
  }

  // Cycles: a pair already being compared is assumed equal.
  memo = memo || { a: [], b: [] };
  for (var c = 0; c < memo.a.length; c++) {
    if (memo.a[c] === a && memo.b[c] === b) return true;
  }
  memo.a.push(a); memo.b.push(b);
  var ok = compareBodies(a, b, strict, memo);
  memo.a.pop(); memo.b.pop();
  return ok;
}

function keysEq(a, b, ka, kb, strict, memo) {
  if (ka.length !== kb.length) return false;
  for (var i = 0; i < ka.length; i++) {
    if (!propIsEnum.call(b, ka[i])) return false;
  }
  for (i = 0; i < ka.length; i++) {
    if (!deepEq(a[ka[i]], b[ka[i]], strict, memo)) return false;
  }
  return true;
}

function setHasEqual(set, val, strict, memo, used) {
  var found = false;
  set.forEach(function (v) {
    if (found || used.has(v)) return;
    if (deepEq(val, v, strict, memo)) { found = true; used.add(v); }
  });
  return found;
}

function compareBodies(a, b, strict, memo) {
  if (Array.isArray(a)) {
    if (a.length !== b.length) return false;
  }
  if (a instanceof Map) {
    if (!(b instanceof Map) || a.size !== b.size) return false;
    var okMap = true;
    var usedKeys = new Set();
    a.forEach(function (v, k) {
      if (!okMap) return;
      if (b.has(k) && (!isObj(k) || true)) {
        if (!deepEq(v, b.get(k), strict, memo)) okMap = false;
        else usedKeys.add(k);
        return;
      }
      if (!isObj(k) && strict) { okMap = false; return; }
      var match = false;
      b.forEach(function (bv, bk) {
        if (match || usedKeys.has(bk)) return;
        if (deepEq(k, bk, strict, memo) && deepEq(v, bv, strict, memo)) { match = true; usedKeys.add(bk); }
      });
      if (!match) okMap = false;
    });
    if (!okMap) return false;
  } else if (a instanceof Set) {
    if (!(b instanceof Set) || a.size !== b.size) return false;
    var used = new Set();
    var okSet = true;
    a.forEach(function (v) {
      if (!okSet) return;
      if (b.has(v)) { used.add(v); return; }
      if (!isObj(v) && strict) { okSet = false; return; }
      if (!setHasEqual(b, v, strict, memo, used)) okSet = false;
    });
    if (!okSet) return false;
  }
  return keysEq(a, b, ownKeys(a, strict), ownKeys(b, strict), strict, memo);
}

function isDeepEqual(a, b) { return deepEq(a, b, false, null); }
function isDeepStrictEqual(a, b) { return deepEq(a, b, true, null); }

// --------------------------------------------------------------- the API
function innerOk(fn, argLen, value, message) {
  if (!value) {
    var generated = false;
    if (argLen === 0) {
      message = "No value argument passed to `assert.ok()`";
      generated = true;
    } else if (message === undefined || message === null) {
      message = "The expression evaluated to a falsy value:\n\n  " + (fn === assert ? "assert" : "assert.ok") + "(" + inspect(value) + ")\n";
      generated = true;
    } else if (message instanceof Error) {
      throw message;
    }
    var err = new AssertionError({ actual: value, expected: true, message: message, operator: "==", stackStartFn: fn });
    err.generatedMessage = generated;
    throw err;
  }
}
// (Node's `assert` is `assert.ok` itself; Kataan keeps two functions, so
// the failure message can name the one called, but both are `ok(...args)`.)
function assert(...args) { innerOk(assert, args.length, args[0], args[1]); }
function ok(...args) { innerOk(ok, args.length, args[0], args[1]); }
Object.defineProperty(assert, "name", { value: "ok" });

function checkArgs(n, name) {
  if (n < 2) {
    var e = new TypeError('The "actual" and "expected" arguments must be specified');
    e.code = "ERR_MISSING_ARGS";
    throw e;
  }
}
function withMessage(message, actual, expected, operator, fn) {
  var custom = message !== undefined && message !== null;
  var text = custom ? message : undefined;
  if (custom && !(message instanceof Error) && (operator === "strictEqual" || operator === "deepStrictEqual")) {
    var gen = generateMessage(actual, expected, operator);
    var nl = gen.indexOf("\n");
    // A custom message keeps the generated detail after it.
    if (nl >= 0 && gen.indexOf(" !== ") >= 0) text = message + gen.slice(nl);
  }
  var err = (message instanceof Error) ? message
    : new AssertionError({ actual: actual, expected: expected, message: text, operator: operator, stackStartFn: fn });
  if (!(message instanceof Error) && custom) err.generatedMessage = false;
  throw err;
}

assert.ok = ok;
assert.AssertionError = AssertionError;
assert.fail = function fail(message, expected, msg, operator, stackStartFn) {
  if (arguments.length >= 2) {
    // Legacy fail(actual, expected, message, operator).
    var a = arguments;
    var gen = a[2] === undefined;
    var e = new AssertionError({ actual: a[0], expected: a[1], operator: a[3] === undefined ? "fail" : a[3],
      message: gen ? inspect(a[0]) + " " + (a[3] || "!=") + " " + inspect(a[1]) : a[2] });
    e.generatedMessage = gen;
    throw e;
  }
  if (message instanceof Error) throw message;
  var err = new AssertionError({ message: message === undefined ? "Failed" : message, operator: "fail", stackStartFn: fail });
  err.generatedMessage = message === undefined;
  throw err;
};
assert.equal = function equal(actual, expected, message) {
  checkArgs(arguments.length);
  if (!(actual == expected || (actual !== actual && expected !== expected))) withMessage(message, actual, expected, "==", equal);
};
assert.notEqual = function notEqual(actual, expected, message) {
  checkArgs(arguments.length);
  if (actual == expected || (actual !== actual && expected !== expected)) withMessage(message, actual, expected, "!=", notEqual);
};
assert.strictEqual = function strictEqual(actual, expected, message) {
  checkArgs(arguments.length);
  if (!Object.is(actual, expected)) withMessage(message, actual, expected, "strictEqual", strictEqual);
};
assert.notStrictEqual = function notStrictEqual(actual, expected, message) {
  checkArgs(arguments.length);
  if (Object.is(actual, expected)) withMessage(message, actual, expected, "notStrictEqual", notStrictEqual);
};
assert.deepEqual = function deepEqual(actual, expected, message) {
  checkArgs(arguments.length);
  if (!isDeepEqual(actual, expected)) withMessage(message, actual, expected, "deepEqual", deepEqual);
};
assert.notDeepEqual = function notDeepEqual(actual, expected, message) {
  checkArgs(arguments.length);
  if (isDeepEqual(actual, expected)) withMessage(message, actual, expected, "notDeepEqual", notDeepEqual);
};
assert.deepStrictEqual = function deepStrictEqual(actual, expected, message) {
  checkArgs(arguments.length);
  if (!isDeepStrictEqual(actual, expected)) withMessage(message, actual, expected, "deepStrictEqual", deepStrictEqual);
};
assert.notDeepStrictEqual = function notDeepStrictEqual(actual, expected, message) {
  checkArgs(arguments.length);
  if (isDeepStrictEqual(actual, expected)) withMessage(message, actual, expected, "notDeepStrictEqual", notDeepStrictEqual);
};

function matchFn(fnName, negate) {
  var f = function (string, regexp, message) {
    if (!(regexp instanceof RegExp)) {
      var te = new TypeError('The "regexp" argument must be an instance of RegExp. Received ' + inspect(regexp));
      te.code = "ERR_INVALID_ARG_TYPE";
      throw te;
    }
    var bad = typeof string !== "string" || regexp.test(string) === negate;
    if (!bad) return;
    if (message instanceof Error) throw message;
    var gen = message === undefined || message === null;
    var text = gen ? (typeof string !== "string"
      ? 'The "string" argument must be of type string. Received type ' + typeof string + " (" + inspect(string) + ")"
      : (negate ? "The input was expected to not match the regular expression " : "The input did not match the regular expression ") +
        inspect(regexp) + ". Input:\n\n" + inspect(string) + "\n") : message;
    var err = new AssertionError({ actual: string, expected: regexp, message: text, operator: fnName, stackStartFn: f });
    err.generatedMessage = gen;
    throw err;
  };
  Object.defineProperty(f, "name", { value: fnName });
  return f;
}
assert.match = matchFn("match", false);
assert.doesNotMatch = matchFn("doesNotMatch", true);

assert.ifError = function ifError(err) {
  if (err === null || err === undefined) return;
  var msg = "ifError got unwanted exception: ";
  msg += typeof err === "object" && typeof err.message === "string"
    ? (err.message.length === 0 && err.constructor ? err.constructor.name : err.message)
    : inspect(err);
  var e = new AssertionError({ actual: err, expected: null, operator: "ifError", message: msg, stackStartFn: ifError });
  e.generatedMessage = false;
  throw e;
};

// throws / rejects validation.
function Comparison(obj, keys, actual) {
  var self = this;
  keys.forEach(function (k) {
    if (actual !== undefined && typeof actual[k] === "string" && obj[k] instanceof RegExp && obj[k].test(actual[k])) {
      self[k] = actual[k];
    } else {
      self[k] = obj[k];
    }
  });
}
function isClass(fn) {
  return typeof fn === "function" && fn.prototype !== undefined &&
    (fn === Error || Error.isPrototypeOf(fn) || /^class\b/.test(Function.prototype.toString.call(fn)) || fn.prototype instanceof Error);
}
function expectedException(actual, expected, message, fn) {
  var gen = message === undefined;
  if (expected instanceof RegExp) {
    var str = String(actual);
    if (expected.test(str)) return;
    var m = gen ? "The input did not match the regular expression " + inspect(expected) + ". Input:\n\n" + inspect(str) + "\n" : message;
    var e1 = new AssertionError({ actual: actual, expected: expected, message: m, operator: fn.name, stackStartFn: fn });
    e1.generatedMessage = gen;
    throw e1;
  }
  if (typeof expected === "function") {
    if (isClass(expected) || (expected.prototype !== undefined && actual instanceof expected)) {
      if (actual instanceof expected) return;
      if (Error.isPrototypeOf(expected) || expected === Error) {
        var got = actual && actual.constructor && actual.constructor.name;
        var m2 = gen ? 'The error is expected to be an instance of "' + expected.name + '". Received "' + (got || typeof actual) + '"' +
          (actual && actual.message !== undefined ? "\n\nError message:\n\n" + actual.message : "") : message;
        var e2 = new AssertionError({ actual: actual, expected: expected, message: m2, operator: fn.name, stackStartFn: fn });
        e2.generatedMessage = gen;
        throw e2;
      }
    }
    var r = expected.call({}, actual);
    if (r !== true) {
      if (message instanceof Error) throw message;
      var m3 = gen ? 'The "' + (expected.name ? expected.name : "validate") + '" validation function is expected to return "true". Received ' + inspect(r) +
        (actual instanceof Error ? "\n\nCaught error:\n\n" + inspect(actual) : "") : message;
      var e3 = new AssertionError({ actual: actual, expected: expected, message: m3, operator: fn.name, stackStartFn: fn });
      e3.generatedMessage = gen;
      throw e3;
    }
    return;
  }
  if (expected !== null && typeof expected === "object") {
    var keys = Object.keys(expected);
    if (expected instanceof Error) keys.push("name", "message");
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i];
      var want = expected[k], have = actual == null ? undefined : actual[k];
      var pass = want instanceof RegExp && typeof have === "string" ? want.test(have) : isDeepStrictEqual(have, want);
      if (!pass) {
        var a = new Comparison(actual, keys, undefined), b = new Comparison(expected, keys, actual);
        var m4 = gen ? generateMessage(a, b, "deepStrictEqual") : message;
        var e4 = new AssertionError({ actual: actual, expected: expected, message: m4, operator: fn.name, stackStartFn: fn });
        e4.generatedMessage = gen;
        throw e4;
      }
    }
    return;
  }
  var te = new TypeError('The "expected" argument must be of type function or an instance of Error, RegExp, or Object. Received ' + inspect(expected));
  te.code = "ERR_INVALID_ARG_TYPE";
  throw te;
}

var NO_EXCEPTION = {};
function getActual(fn) {
  if (typeof fn !== "function") {
    var te = new TypeError('The "fn" argument must be of type function. Received ' + inspect(fn));
    te.code = "ERR_INVALID_ARG_TYPE";
    throw te;
  }
  try { fn(); } catch (e) { return e; }
  return NO_EXCEPTION;
}
function splitArgs(expected, message) {
  if (typeof expected === "string") return { expected: undefined, message: expected };
  return { expected: expected, message: message };
}
function missing(fn, kind, expected, message) {
  var detail = expected && expected.name ? " (" + expected.name + ")" : "";
  var text = "Missing expected " + kind + detail + (message ? ": " + message : ".");
  var e = new AssertionError({ actual: undefined, expected: expected, operator: fn.name, message: text, stackStartFn: fn });
  e.generatedMessage = false;
  throw e;
}
function unwanted(fn, kind, actual, message) {
  var text = "Got unwanted " + kind + (message ? ": " + message : ".") + "\nActual message: \"" + (actual && actual.message) + "\"";
  var e = new AssertionError({ actual: actual, expected: undefined, operator: fn.name, message: text, stackStartFn: fn });
  e.generatedMessage = false;
  throw e;
}

assert.throws = function throws(fn, ...rest) {
  var a = splitArgs(rest[0], rest[1]);
  var actual = getActual(fn);
  if (actual === NO_EXCEPTION) missing(throws, "exception", a.expected, a.message);
  if (a.expected !== undefined) expectedException(actual, a.expected, a.message, throws);
};
assert.doesNotThrow = function doesNotThrow(fn, ...rest) {
  var a = splitArgs(rest[0], rest[1]);
  var actual = getActual(fn);
  if (actual === NO_EXCEPTION) return;
  if (a.expected !== undefined && typeof a.expected === "function" && a.expected.prototype !== undefined && !(actual instanceof a.expected)) throw actual;
  unwanted(doesNotThrow, "exception", actual, a.message);
};

function waitFor(promiseFn) {
  if (typeof promiseFn === "function") {
    var r;
    try { r = promiseFn(); } catch (e) { return Promise.reject(e); }
    if (!r || typeof r.then !== "function") {
      var te = new TypeError('Expected instance of Promise to be returned from the "promiseFn" function but got ' + (r === undefined ? "undefined" : typeof r) + ".");
      te.code = "ERR_INVALID_RETURN_VALUE";
      return Promise.reject(te);
    }
    return Promise.resolve(r);
  }
  if (promiseFn && typeof promiseFn.then === "function") return Promise.resolve(promiseFn);
  var te2 = new TypeError('The "promiseFn" argument must be of type function or an instance of Promise. Received ' + inspect(promiseFn));
  te2.code = "ERR_INVALID_ARG_TYPE";
  return Promise.reject(te2);
}
assert.rejects = async function rejects(promiseFn, ...rest) {
  var a = splitArgs(rest[0], rest[1]);
  return waitFor(promiseFn).then(function () {
    missing(rejects, "rejection", a.expected, a.message);
  }, function (actual) {
    if (actual && actual.code === "ERR_INVALID_RETURN_VALUE" && typeof promiseFn === "function" && actual instanceof TypeError) throw actual;
    if (a.expected !== undefined) expectedException(actual, a.expected, a.message, rejects);
  });
};
assert.doesNotReject = async function doesNotReject(promiseFn, ...rest) {
  var a = splitArgs(rest[0], rest[1]);
  return waitFor(promiseFn).then(function () {}, function (actual) {
    unwanted(doesNotReject, "rejection", actual, a.message);
  });
};

// `partialDeepStrictEqual` (experimental in Node 22): `expected`'s
// properties, elements and entries are all found, deep-strict-equal, in
// `actual`.
var warnedPartial = false;
function partialMatch(actual, expected, seen) {
  if (Object.is(actual, expected)) return true;
  if (expected === null || typeof expected !== "object" || actual === null || typeof actual !== "object") return false;
  if (Object.getPrototypeOf(actual) !== Object.getPrototypeOf(expected)) return false;
  if (seen.has(expected)) return true;
  seen.add(expected);
  if (Array.isArray(expected)) {
    var used = new Array(actual.length).fill(false);
    return expected.every(function (e) {
      for (var i = 0; i < actual.length; i++) {
        if (!used[i] && partialMatch(actual[i], e, seen)) { used[i] = true; return true; }
      }
      return false;
    });
  }
  if (expected instanceof Set) {
    return Array.from(expected).every(function (e) {
      if (actual.has(e)) return true;
      return Array.from(actual).some(function (a) { return partialMatch(a, e, seen); });
    });
  }
  if (expected instanceof Map) {
    return Array.from(expected).every(function (kv) { return actual.has(kv[0]) && partialMatch(actual.get(kv[0]), kv[1], seen); });
  }
  if (expected instanceof Date || expected instanceof RegExp || ArrayBuffer.isView(expected) || expected instanceof Error) {
    return isDeepStrictEqual(actual, expected);
  }
  return Reflect.ownKeys(expected).every(function (k) {
    var d = Object.getOwnPropertyDescriptor(expected, k);
    if (!d.enumerable) return true;
    return Object.prototype.hasOwnProperty.call(actual, k) && partialMatch(actual[k], expected[k], seen);
  });
}
assert.partialDeepStrictEqual = function partialDeepStrictEqual(actual, expected, message) {
  if (!warnedPartial) {
    warnedPartial = true;
    if (g.process && typeof g.process.emitWarning === "function") {
      g.process.emitWarning("assert.partialDeepStrictEqual is an experimental feature and might change at any time", "ExperimentalWarning");
    }
  }
  if (arguments.length < 2) checkArgs(arguments.length);
  if (!partialMatch(actual, expected, new Set())) {
    withMessage(message, actual, expected, "partialDeepStrictEqual", partialDeepStrictEqual);
  }
};

// `CallTracker` (deprecated, DEP0173): counts the calls of wrapped functions.
class CallTracker {
  #calls = [];
  calls(fn, exact = 1) {
    if (typeof fn === "number") { exact = fn; fn = function () {}; }
    else if (fn === undefined) fn = function () {};
    var record = { fn: fn, exact: exact, actual: 0, calls: [], stack: new Error() };
    this.#calls.push(record);
    var tracked = function (...args) {
      record.actual++;
      record.calls.push({ thisArg: this, arguments: args });
      return Reflect.apply(fn, this, args);
    };
    Object.defineProperty(tracked, "length", { value: fn.length });
    record.tracked = tracked;
    return tracked;
  }
  getCalls(fn) {
    var r = this.#calls.find(function (c) { return c.tracked === fn; });
    if (!r) {
      var e = new TypeError("The argument 'fn' must be a tracked function");
      e.code = "ERR_INVALID_ARG_VALUE";
      throw e;
    }
    return r.calls.slice();
  }
  report() {
    return this.#calls.filter(function (c) { return c.actual !== c.exact; }).map(function (c) {
      return {
        message: "Expected the " + (c.fn.name || "calls") + " function to be executed " + c.exact +
          " time(s) but was executed " + c.actual + " time(s).",
        actual: c.actual, expected: c.exact, operator: c.fn.name || "calls", stack: c.stack
      };
    });
  }
  reset(fn) {
    this.#calls.forEach(function (c) {
      if (fn === undefined || c.tracked === fn) { c.actual = 0; c.calls = []; }
    });
  }
  verify() {
    var errors = this.report();
    if (errors.length === 0) return;
    var message = errors.length === 1 ? errors[0].message : "Functions were not called the expected number of times";
    throw new AssertionError({ message: message, details: errors, operator: "verify" });
  }
}
var warnedTracker = false;
assert.CallTracker = function deprecated(...args) {
  if (!warnedTracker) {
    warnedTracker = true;
    if (g.process && typeof g.process.emitWarning === "function") {
      g.process.emitWarning("assert.CallTracker is deprecated.", "DeprecationWarning", "DEP0173");
    }
  }
  return Reflect.construct(CallTracker, args, new.target || CallTracker);
};
Object.setPrototypeOf(assert.CallTracker, CallTracker);
assert.CallTracker.prototype = CallTracker.prototype;

// assert.strict: the same API with the strict comparisons.
function strict(...args) { innerOk(strict, args.length, args[0], args[1]); }
Object.keys(assert).forEach(function (k) { strict[k] = assert[k]; });
strict.equal = assert.strictEqual;
strict.notEqual = assert.notStrictEqual;
strict.deepEqual = assert.deepStrictEqual;
strict.notDeepEqual = assert.notDeepStrictEqual;
strict.strict = strict;
assert.strict = strict;

// (`util.isDeepStrictEqual` is a forwarder `nodelib` defines before this
// module loads, on its first use; it calls this one.)
h.isDeepStrictEqual = isDeepStrictEqual;
if (util && typeof util.isDeepStrictEqual !== "function") util.isDeepStrictEqual = isDeepStrictEqual;
lib.assert = assert;
lib["assert/strict"] = strict;
})
