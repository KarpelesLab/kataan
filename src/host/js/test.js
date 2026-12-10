// node:test (ROADMAP §4.6). Original implementation of a Node-compatible
// subset: test / it, describe / suite, the before / after / beforeEach /
// afterEach hooks, skip / todo (as options, `.skip` / `.todo` variants and
// `t.skip()` / `t.todo()`), subtests (`t.test`), async and callback-style
// tests, timeouts, `t.plan` + `t.assert`, `t.diagnostic`, a small `mock`
// (fn / method), a name filter, and `only` (`test.only`, `describe.only`,
// `{ only: true }`, `t.runOnly()`) with Node's `--test-only` filtering.
// Results are printed in the shape of Node's `spec` reporter, or of its
// `tap` reporter (TAP version 13) with KATAAN_TEST_REPORTER=tap; a failure
// sets `process.exitCode = 1`.
//
// Tests run one at a time, in registration order, starting on the microtask
// after the first registration (so every test a file declares synchronously
// is known before the first one runs). `kataan test` runs each file in its
// own process with KATAAN_TEST_CHILD=1: the file then prints a one-line
// machine-readable summary instead of the human one, which the parent sums.
(function (lib, h) {
"use strict";
var g = globalThis;
var proc = g.process;
var env = (proc && proc.env) || {};
var childMode = env.KATAAN_TEST_CHILD === "1";
var util = h.nativeUtil;
// `--test-only`: tests and suites without `only` are skipped (see `onlyGate`).
var testOnly = env.KATAAN_TEST_ONLY === "1";
var tap = env.KATAAN_TEST_REPORTER === "tap";
var ONLY_SKIP = "'only' option not set";
var assertLib = lib.assert;

function nowMs() { return typeof g.performance === "object" && g.performance.now ? g.performance.now() : Date.now(); }
function toRegExp(s) {
  var m = /^\/(.*)\/([a-z]*)$/.exec(s);
  return m ? new RegExp(m[1], m[2]) : new RegExp(s);
}
var patterns = [];
if (env.KATAAN_TEST_NAME_PATTERN) {
  String(env.KATAAN_TEST_NAME_PATTERN).split("\n").forEach(function (p) { if (p) patterns.push(toRegExp(p)); });
}
var skipPatterns = [];
if (env.KATAAN_TEST_SKIP_PATTERN) {
  String(env.KATAAN_TEST_SKIP_PATTERN).split("\n").forEach(function (p) { if (p) skipPatterns.push(toRegExp(p)); });
}

function out(line) { console.log(line); }
function indent(depth) { var s = ""; for (var i = 0; i < depth; i++) s += "  "; return s; }
function fmtMs(ms) { return "(" + (Math.round(ms * 1000) / 1000) + "ms)"; }

var counts = { tests: 0, suites: 0, pass: 0, fail: 0, cancelled: 0, skipped: 0, todo: 0 };
var failures = [];
var startedAt = nowMs();

// ------------------------------------------------------------------ nodes
function Node(kind, name, opts, fn, parent) {
  this.kind = kind;           // "suite" | "test" | "root"
  this.name = name;
  this.fn = fn;
  this.parent = parent;
  this.depth = parent ? parent.depth + 1 : -1;
  this.children = [];
  this.hooks = { before: [], after: [], beforeEach: [], afterEach: [] };
  this.skip = opts.skip;
  this.todo = opts.todo;
  this.only = !!opts.only;
  // Under --test-only: whether every child runs (decided when the node
  // starts; the root filters its children).
  this.runAll = !testOnly;
  this.onlySubtests = false; // `t.runOnly(true)`
  this.tapStarted = false;
  this.tapCount = 0;          // TAP: children reported so far
  this.timeout = typeof opts.timeout === "number" && isFinite(opts.timeout) ? opts.timeout : Infinity;
  this.headerShown = false;
  this.collected = null;      // a suite's (async) body promise
  this.failed = false;
}
Node.prototype.fullName = function () {
  var parts = [], n = this;
  while (n && n.kind !== "root") { parts.unshift(n.name); n = n.parent; }
  return parts.join(" ");
};
// Whether the name filter selects this node (or something under it).
Node.prototype.selected = function () {
  if (skipPatterns.length) {
    for (var n = this; n && n.kind !== "root"; n = n.parent) {
      for (var i = 0; i < skipPatterns.length; i++) if (skipPatterns[i].test(n.name)) return false;
    }
  }
  if (!patterns.length) return true;
  for (var a = this; a && a.kind !== "root"; a = a.parent) {
    for (var j = 0; j < patterns.length; j++) {
      if (patterns[j].test(a.name) || patterns[j].test(a.fullName())) return true;
    }
  }
  // A suite is kept when any test inside it matches.
  if (this.kind === "suite") {
    for (var k = 0; k < this.children.length; k++) if (this.children[k].selected()) return true;
  }
  return false;
};

var root = new Node("root", "<root>", {}, null, null);
var collecting = root;  // where describe/it register while a suite body runs

// Whether a child of `node` (or a suite under it) sets `only`.
function hasOnlyBelow(node) {
  for (var i = 0; i < node.children.length; i++) {
    var c = node.children[i];
    if (c.only || (c.kind === "suite" && hasOnlyBelow(c))) return true;
  }
  return false;
}
// Under --test-only, whether `node` runs (else it is skipped with
// ONLY_SKIP), by Node's rules: a parent that runs all its children (an
// `only` suite with no `only` below it, an `only` test, anything inside
// those) runs them all; otherwise a child runs when it sets `only` or is a
// suite holding an `only` descendant. A running node passes "run all" on
// when it inherited it or set `only` itself, unless an `only` sits below it.
// `t.runOnly(true)` makes a test's subtests run only when they set `only`.
function onlyGate(node) {
  var parent = node.parent;
  if (parent.kind === "test") {
    if (parent.onlySubtests && !node.only) return false;
    node.runAll = true;
    return true;
  }
  if (!testOnly) return true;
  if (!parent.runAll && !node.only && !(node.kind === "suite" && hasOnlyBelow(node))) return false;
  node.runAll = node.kind === "test"
    ? true
    : (parent.runAll || node.only) && !hasOnlyBelow(node);
  return true;
}

// TAP (Node's `tap` reporter shape): `# Subtest: name` when a node starts,
// its children four spaces in, then its plan, its `ok` line and a YAML block.
function tapIndent(node) { var s = ""; for (var i = 0; i < node.depth; i++) s += "    "; return s; }
function tapStart(node) {
  if (!tap || !node || node.kind === "root" || node.tapStarted) return;
  tapStart(node.parent);
  node.tapStarted = true;
  out(tapIndent(node) + "# Subtest: " + node.name);
}
// A YAML single-quoted scalar, or null for a multi-line string.
function yamlStr(s) {
  s = String(s);
  if (s.indexOf("\n") >= 0) return null;
  return "'" + s.replace(/'/g, "''") + "'";
}
function tapReport(node, status, ms, detail) {
  tapStart(node);
  var pad = tapIndent(node);
  if (node.tapCount) out(pad + "    1.." + node.tapCount);
  var num = ++node.parent.tapCount;
  var line = (status === "fail" || status === "cancelled" ? "not ok " : "ok ") + num + " - " + node.name;
  if (status === "skip") line += " # SKIP" + (detail ? " " + detail : "");
  else if (status === "todo") line += " # TODO" + (detail ? " " + detail : "");
  out(pad + line);
  var y = pad + "  ";
  out(y + "---");
  out(y + "duration_ms: " + Math.round(ms * 1000) / 1000);
  if (node.kind === "suite") out(y + "type: 'suite'");
  if (status === "cancelled") {
    out(y + "failureType: 'cancelledByParent'");
    out(y + "error: 'test did not finish before its parent and was cancelled'");
    out(y + "code: 'ERR_TEST_FAILURE'");
  } else if (status === "fail") {
    var err = detail;
    var type = "testCodeFailure";
    if (isSubtestFailure(err)) type = "subtestsFailed";
    else if (err && err.failureType) type = err.failureType;
    out(y + "failureType: '" + type + "'");
    var msg = err && typeof err === "object" && "message" in err ? String(err.message) : errorText(err);
    var q = yamlStr(msg);
    if (q !== null) out(y + "error: " + q);
    else {
      out(y + "error: |-");
      msg.split("\n").forEach(function (l) { out(y + "  " + l); });
    }
    if (err && typeof err === "object") {
      if (err.code !== undefined) out(y + "code: " + yamlStr(err.code));
      if (err.name !== undefined && type === "testCodeFailure") out(y + "name: " + yamlStr(err.name));
    }
  }
  out(y + "...");
}

function showHeader(node) {
  if (tap) return;
  if (!node || node.kind === "root" || node.headerShown) return;
  showHeader(node.parent);
  node.headerShown = true;
  out(indent(node.depth) + "▶ " + node.name);
}

function errorText(err) {
  if (err && typeof err === "object") {
    var head = (err.name || "Error") + (err.code ? " [" + err.code + "]" : "") + ": " + err.message;
    if (err.failureType === "hookFailed" && err.cause) head = errorText(err.cause);
    return head;
  }
  try { return util ? util.inspect(err) : String(err); } catch (e) { return String(err); }
}
function printError(depth, err) {
  var lines = errorText(err).split("\n");
  for (var i = 0; i < lines.length; i++) out(indent(depth) + lines[i]);
  out("");
}

function isSubtestFailure(e) {
  return !!e && e.code === "ERR_TEST_FAILURE" && /subtests? failed$/.test(String(e.message));
}

function report(node, status, ms, detail) {
  if (tap) tapReport(node, status, ms, detail);
  else specReport(node, status, ms, detail);
  if (node.kind === "suite") {
    counts.suites++;
    return;
  }
  counts.tests++;
  if (status === "pass") counts.pass++;
  else if (status === "fail") { counts.fail++; failures.push({ node: node, err: detail }); }
  else if (status === "skip") counts.skipped++;
  else if (status === "todo") counts.todo++;
  else if (status === "cancelled") counts.cancelled++;
}

function specReport(node, status, ms, detail) {
  showHeader(node.parent);
  var pad = indent(node.depth);
  var dur = " " + fmtMs(ms);
  if (node.kind === "suite") {
    if (!node.headerShown && status !== "skip" && status !== "todo") showHeader(node);
  }
  if (status === "pass") out(pad + "✔ " + node.name + dur);
  else if (status === "todo") out(pad + "✔ " + node.name + dur + " # TODO" + (detail ? " " + detail : ""));
  else if (status === "skip") out(pad + "﹣ " + node.name + dur + " # " + (detail || "SKIP"));
  else if (status === "cancelled") {
    out(pad + "✖ " + node.name + dur);
    out(pad + "  " + "'test did not finish before its parent and was cancelled'");
  } else {
    out(pad + "✖ " + node.name + dur);
    if (!isSubtestFailure(detail)) printError(node.depth + 1, detail);
  }
}

// ------------------------------------------------------------------ args
function parseArgs(args) {
  var name, opts, fn, i = 0;
  if (typeof args[i] === "string") name = args[i++];
  else if (args[i] !== undefined && typeof args[i] !== "function" && typeof args[i] !== "object") name = String(args[i++]);
  if (args[i] !== null && typeof args[i] === "object") opts = args[i++];
  if (typeof args[i] === "function") fn = args[i++];
  opts = opts || {};
  if (name === undefined) name = (fn && fn.name) || "<anonymous>";
  return { name: name, opts: opts, fn: fn };
}

// ------------------------------------------------------------------ hooks
function runHook(fn, ctx) {
  return invoke(fn, ctx, Infinity);
}
function ancestorsOf(node) {
  var list = [];
  for (var n = node.parent; n; n = n.parent) list.unshift(n);
  return list;
}

// Calls `fn` with `ctx` (supports a `done` callback and returned promises),
// bounded by `timeout` ms.
function invoke(fn, ctx, timeout) {
  return new Promise(function (resolve, reject) {
    var timer;
    var settled = false;
    function finish(err) {
      if (settled) return;
      settled = true;
      if (timer !== undefined) g.clearTimeout(timer);
      if (err !== undefined) reject(err); else resolve();
    }
    if (timeout !== Infinity && typeof g.setTimeout === "function") {
      timer = g.setTimeout(function () {
        var e = new Error("test timed out after " + timeout + "ms");
        e.code = "ERR_TEST_FAILURE";
        e.failureType = "testTimeoutFailure";
        finish(e);
      }, timeout);
    }
    try {
      if (fn.length >= 2) {
        var r = fn.call(ctx, ctx, function done(err) { finish(err == null ? undefined : err); });
        if (r && typeof r.then === "function") {
          r.then(undefined, function (e) { finish(e === undefined ? new Error("rejected with undefined") : e); });
        }
      } else {
        var v = fn.call(ctx, ctx);
        if (v && typeof v.then === "function") {
          v.then(function () { finish(); }, function (e) { finish(e === undefined ? new Error("Promise rejected with undefined") : e); });
        } else {
          finish();
        }
      }
    } catch (e) {
      finish(e === undefined ? new Error("threw undefined") : e);
    }
  });
}

// ------------------------------------------------------------------ context
function TestContext(node) {
  this._node = node;
  this._skipMsg = undefined;
  this._todoMsg = undefined;
  this._plan = undefined;
  this._asserts = 0;
  this._chain = Promise.resolve();
  var self = this;
  var a = {};
  if (assertLib) {
    Object.keys(assertLib).forEach(function (k) {
      if (typeof assertLib[k] !== "function") return;
      a[k] = function () { self._asserts++; return assertLib[k].apply(assertLib, arguments); };
    });
  }
  this.assert = a;
  if (typeof g.AbortController === "function") {
    this._ac = new g.AbortController();
    this.signal = this._ac.signal;
  }
}
Object.defineProperty(TestContext.prototype, "name", { get: function () { return this._node.name; } });
Object.defineProperty(TestContext.prototype, "fullName", { get: function () { return this._node.fullName(); } });
TestContext.prototype.skip = function (msg) { this._skipMsg = msg === undefined ? "" : String(msg); };
TestContext.prototype.todo = function (msg) { this._todoMsg = msg === undefined ? "" : String(msg); };
TestContext.prototype.diagnostic = function (msg) {
  showHeader(this._node.parent);
  (this._diag || (this._diag = [])).push(String(msg));
};
TestContext.prototype.plan = function (n) { this._plan = n; };
TestContext.prototype.runOnly = function (v) { this._node.onlySubtests = !!v; };
TestContext.prototype.before = function (fn) { this._node.hooks.before.push(fn); };
TestContext.prototype.after = function (fn) { this._node.hooks.after.push(fn); };
TestContext.prototype.beforeEach = function (fn) { this._node.hooks.beforeEach.push(fn); };
TestContext.prototype.afterEach = function (fn) { this._node.hooks.afterEach.push(fn); };
TestContext.prototype.test = function () {
  var a = parseArgs(arguments);
  var parent = this._node;
  var child = new Node("test", a.name, a.opts, a.fn, parent);
  parent.children.push(child);
  var p = this._chain.then(function () { return runTest(child); });
  this._chain = p;
  return p.then(function () {});
};
Object.defineProperty(TestContext.prototype, "mock", { get: function () { return mock; } });

// ------------------------------------------------------------------ running
function runHooks(list, ctx) {
  var p = Promise.resolve();
  list.forEach(function (fn) { p = p.then(function () { return runHook(fn, ctx); }); });
  return p;
}

function runTest(node) {
  if (!node.selected()) return Promise.resolve();
  if (!onlyGate(node)) {
    report(node, "skip", 0, ONLY_SKIP);
    return Promise.resolve();
  }
  var t0 = nowMs();
  if (node.skip || (!node.fn && !node.todo)) {
    report(node, "skip", 0, typeof node.skip === "string" ? node.skip : undefined);
    return Promise.resolve();
  }
  // A todo test without a body still runs its hooks, as in Node.
  if (!node.fn) node.fn = function () {};
  tapStart(node);
  var ctx = new TestContext(node);
  var chain = ancestorsOf(node);
  var each = [];
  chain.forEach(function (a) { each = each.concat(a.hooks.beforeEach); });
  var afterEach = [];
  chain.slice().reverse().forEach(function (a) { afterEach = afterEach.concat(a.hooks.afterEach); });
  var error;
  return runHooks(each, ctx)
    .then(function () { return invoke(node.fn, ctx, node.timeout); })
    .then(function () { return ctx._chain; })
    .then(undefined, function (e) { error = e; })
    .then(function () { return runHooks(node.hooks.after, ctx); })
    .then(undefined, function (e) { if (error === undefined) error = e; })
    .then(function () { return runHooks(afterEach, ctx); })
    .then(undefined, function (e) { if (error === undefined) error = e; })
    .then(function () {
      if (ctx._ac) { try { ctx._ac.abort(); } catch (e) { /* ignore */ } }
      if (error === undefined && ctx._plan !== undefined && ctx._plan !== ctx._asserts) {
        error = new Error("plan expected " + ctx._plan + " assertions but received " + ctx._asserts);
        error.code = "ERR_TEST_FAILURE";
      }
      if (error === undefined) {
        for (var i = 0; i < node.children.length; i++) {
          if (node.children[i].failed) { error = new Error(countFailed(node) + " subtest" + (countFailed(node) === 1 ? "" : "s") + " failed"); error.code = "ERR_TEST_FAILURE"; break; }
        }
      }
      var ms = nowMs() - t0;
      if (ctx._todoMsg !== undefined || node.todo) {
        report(node, "todo", ms, ctx._todoMsg || (typeof node.todo === "string" ? node.todo : undefined));
      } else if (ctx._skipMsg !== undefined) {
        report(node, "skip", ms, ctx._skipMsg || undefined);
      } else if (error !== undefined) {
        node.failed = true;
        report(node, "fail", ms, error);
      } else {
        report(node, "pass", ms);
      }
      if (ctx._diag) ctx._diag.forEach(function (d) { out(tap ? tapIndent(node) + "# " + d : indent(node.depth) + "ℹ " + d); });
    });
}

function countFailed(node) {
  var n = 0;
  node.children.forEach(function (c) { if (c.failed) n++; });
  return n;
}

function runSuite(node) {
  if (!node.selected()) return Promise.resolve();
  if (node.kind !== "root" && !onlyGate(node)) {
    // (Its body already ran, at registration, as in Node.)
    return Promise.resolve(node.collected).then(undefined, function () {}).then(function () {
      report(node, "skip", 0, ONLY_SKIP);
    });
  }
  var t0 = nowMs();
  if (node.skip || node.todo) {
    report(node, node.todo ? "todo" : "skip", 0, typeof node.skip === "string" ? node.skip : undefined);
    return Promise.resolve();
  }
  var error;
  var ctx = { name: node.name, fullName: node.fullName(), signal: undefined };
  tapStart(node);
  return Promise.resolve(node.collected)
    .then(function () { return runHooks(node.hooks.before, ctx); })
    .then(function () {
      var p = Promise.resolve();
      node.children.forEach(function (c) { p = p.then(function () { return runChild(c); }); });
      return p;
    }, function (e) {
      error = e;
      node.children.forEach(function (c) { if (c.selected()) report(c, "cancelled", 0); });
    })
    .then(function () { return runHooks(node.hooks.after, ctx); })
    .then(undefined, function (e) { if (error === undefined) error = e; })
    .then(function () {
      var failed = countFailed(node);
      if (error === undefined && failed) { error = new Error(failed + " subtest" + (failed === 1 ? "" : "s") + " failed"); error.code = "ERR_TEST_FAILURE"; }
      var ms = nowMs() - t0;
      if (error !== undefined) {
        node.failed = true;
        if (node.kind !== "root") report(node, "fail", ms, error);
        if (!isSubtestFailure(error)) suiteErrors++;
      } else if (node.kind !== "root") {
        report(node, "pass", ms);
      }
    });
}
var suiteErrors = 0;

function runChild(c) { return c.kind === "suite" ? runSuite(c) : runTest(c); }

// ------------------------------------------------------------------ API
var runPromise = null;
function schedule() {
  if (runPromise) return runPromise;
  runPromise = Promise.resolve().then(function () {
    // (`kataan test` prints the TAP header once, for every file.)
    if (tap && !childMode) out("TAP version 13");
    // Top-level tests keep running as more are registered (by a test that
    // registers others, or a module that awaits one before declaring more).
    var i = 0;
    function next() {
      if (i >= root.children.length) return Promise.resolve();
      var c = root.children[i++];
      return runChild(c).then(next);
    }
    return Promise.resolve(root.collected).then(function () { return runHooks(root.hooks.before, {}); })
      .then(next)
      .then(function () { return runHooks(root.hooks.after, {}); })
      .then(undefined, function (e) {
        suiteErrors++;
        if (tap) out("# root hook failed: " + errorText(e).split("\n").join(" "));
        else { out("✖ root hook failed"); printError(1, e); }
      })
      .then(finish);
  });
  return runPromise;
}

function finish() {
  var failed = counts.fail + counts.cancelled + suiteErrors;
  if (failed && proc) proc.exitCode = 1;
  var ms = nowMs() - startedAt;
  if (childMode) {
    out("\u0000kataan-test " + JSON.stringify({
      tests: counts.tests, suites: counts.suites, pass: counts.pass, fail: counts.fail,
      cancelled: counts.cancelled, skipped: counts.skipped, todo: counts.todo, errors: suiteErrors
    }));
    return;
  }
  if (tap) {
    out("1.." + root.tapCount);
    ["tests", "suites", "pass", "fail", "cancelled", "skipped", "todo"].forEach(function (k) { out("# " + k + " " + counts[k]); });
    out("# duration_ms " + Math.round(ms * 1000) / 1000);
    return;
  }
  out("ℹ tests " + counts.tests);
  out("ℹ suites " + counts.suites);
  out("ℹ pass " + counts.pass);
  out("ℹ fail " + counts.fail);
  out("ℹ cancelled " + counts.cancelled);
  out("ℹ skipped " + counts.skipped);
  out("ℹ todo " + counts.todo);
  out("ℹ duration_ms " + Math.round(ms * 1000) / 1000);
  if (failures.length) {
    out("");
    out("✖ failing tests:");
    failures.forEach(function (f) {
      out("");
      out("✖ " + f.node.fullName());
      printError(1, f.err);
    });
  }
}

function register(kind, args, extra) {
  var a = parseArgs(args);
  var opts = a.opts;
  if (extra) {
    opts = Object.assign({}, opts);
    if (extra.skip && opts.skip === undefined) opts.skip = true;
    if (extra.todo && opts.todo === undefined) opts.todo = true;
    if (extra.only && opts.only === undefined) opts.only = true;
  }
  var parent = collecting;
  var node = new Node(kind, a.name, opts, a.fn, parent);
  parent.children.push(node);
  if (kind === "suite" && a.fn) {
    var prev = collecting;
    collecting = node;
    try {
      var r = a.fn.call(undefined, { name: node.name, signal: undefined });
      if (r && typeof r.then === "function") {
        node.collected = r.then(function () { collecting = prev; }, function (e) { collecting = prev; throw e; });
      }
    } catch (e) {
      node.collected = Promise.reject(e);
    } finally {
      if (!node.collected) collecting = prev;
    }
    if (node.collected) node.collected.then(undefined, function () {});
  }
  var p = schedule();
  if (parent !== root) return undefined;
  return p.then(function () {});
}

// (Shaped as Node's: each `(name, options, fn)`, all named `test`.)
function variants(kind) {
  var f = function test(name, options, fn) { return register(kind, arguments); };
  f.skip = (0, function (name, options, fn) { return register(kind, arguments, { skip: true }); });
  f.todo = (0, function (name, options, fn) { return register(kind, arguments, { todo: true }); });
  f.only = (0, function (name, options, fn) { return register(kind, arguments, { only: true }); });
  return f;
}

var test = variants("test");
var describe = variants("suite");
function hook(name) {
  return (0, function (fn, options) { collecting.hooks[name].push(fn); });
}

// ------------------------------------------------------------------ mock
function makeMockFn(original, impl) {
  var state = { calls: [], impl: impl || original, once: [] };
  var fn = function () {
    var call = { arguments: Array.prototype.slice.call(arguments), this: this, result: undefined, error: undefined, target: new.target };
    state.calls.push(call);
    var f = state.once.length ? state.once.shift() : state.impl;
    try {
      call.result = f ? (new.target ? Reflect.construct(f, arguments, new.target) : f.apply(this, arguments)) : undefined;
      return call.result;
    } catch (e) {
      call.error = e;
      throw e;
    }
  };
  fn.mock = {
    calls: state.calls,
    callCount: function () { return state.calls.length; },
    mockImplementation: function (f) { state.impl = f; },
    mockImplementationOnce: function (f) { state.once.push(f); },
    resetCalls: function () { state.calls.length = 0; },
    restore: function () { state.impl = original; }
  };
  return fn;
}
var restorers = [];
// `mock.method` / `getter` / `setter`: the property (or its accessor half)
// replaced by a mock until restored.
function mockProperty(obj, name, impl, options, half) {
  var desc = Object.getOwnPropertyDescriptor(obj, name);
  var owner = obj;
  while (!desc && (owner = Object.getPrototypeOf(owner))) desc = Object.getOwnPropertyDescriptor(owner, name);
  var original = desc ? (half ? desc[half] : desc.value) : undefined;
  if (typeof original !== "function") {
    var e = new TypeError('The argument \'methodName\' must be a method. Received ' + String(name));
    e.code = "ERR_INVALID_ARG_VALUE";
    throw e;
  }
  var m = makeMockFn(original, impl);
  var next = { configurable: true, enumerable: desc.enumerable };
  if (half) {
    next.get = half === "get" ? m : desc.get;
    next.set = half === "set" ? m : desc.set;
  } else {
    next.value = m;
    next.writable = true;
  }
  var had = Object.prototype.hasOwnProperty.call(obj, name);
  var before = had ? Object.getOwnPropertyDescriptor(obj, name) : undefined;
  Object.defineProperty(obj, name, next);
  var restore = function () {
    if (before) Object.defineProperty(obj, name, before);
    else delete obj[name];
  };
  var inner = m.mock.restore;
  m.mock.restore = function () { inner(); restore(); };
  restorers.push(restore);
  return m;
}
class MockTracker {
  fn(original = function () {}, implementation = original, options = {}) {
    return makeMockFn(original, implementation);
  }
  method(objectOrFunction, methodName, implementation = undefined, options = {}) {
    if (implementation !== null && typeof implementation === "object") { options = implementation; implementation = undefined; }
    var half = options && options.getter ? "get" : options && options.setter ? "set" : undefined;
    return mockProperty(objectOrFunction, methodName, implementation, options, half);
  }
  getter(object, methodName, implementation = undefined, options = {}) {
    return mockProperty(object, methodName, implementation, options, "get");
  }
  setter(object, methodName, implementation = undefined, options = {}) {
    return mockProperty(object, methodName, implementation, options, "set");
  }
  reset() { restorers.splice(0).forEach(function (r) { r(); }); }
  restoreAll() { restorers.splice(0).forEach(function (r) { r(); }); }
  // (Fake timers are not implemented.)
  get timers() {
    var e = new Error("mock.timers is not implemented");
    e.code = "ERR_METHOD_NOT_IMPLEMENTED";
    throw e;
  }
}
var mock = new MockTracker();
// `snapshot`: the serializers and the path resolver snapshot tests use.
var snapshotConfig = { serializers: [], resolvePath: undefined };
var snapshot = Object.create(null);
snapshot.setDefaultSnapshotSerializers = function setDefaultSnapshotSerializers(serializers) {
  if (!Array.isArray(serializers)) {
    var e = new TypeError('The "serializers" argument must be an instance of Array.');
    e.code = "ERR_INVALID_ARG_TYPE";
    throw e;
  }
  snapshotConfig.serializers = serializers.slice();
};
snapshot.setResolveSnapshotPath = function setResolveSnapshotPath(fn) {
  if (typeof fn !== "function") {
    var e = new TypeError('The "fn" argument must be of type function.');
    e.code = "ERR_INVALID_ARG_TYPE";
    throw e;
  }
  snapshotConfig.resolvePath = fn;
};

test.test = test;
test.it = test;
test.describe = describe;
test.suite = describe;
test.before = hook("before");
test.after = hook("after");
test.beforeEach = hook("beforeEach");
test.afterEach = hook("afterEach");
Object.defineProperty(test, "mock", { configurable: true, enumerable: true, get: function () { return mock; } });
Object.defineProperty(test, "snapshot", { configurable: true, enumerable: true, get: function () { return snapshot; } });
test.run = function run(options = {}) {
  var e = new Error("run() is not supported; use `kataan test`");
  e.code = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
  throw e;
};
lib.test = test;
})
