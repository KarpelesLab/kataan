// A small re-implementation of the web-platform-tests `testharness.js` API —
// the subset the vendored streams / compression / encoding-streams tests use —
// for running them on kataan without a browser (see tests/host_streams.rs).
//
// Semantics follow upstream where tests depend on them: `test()` runs at
// once; `promise_test()`s run one after another, each after the previous one
// (and its cleanups) settled; `async_test()`s run at once and finish with
// `t.done()`. Each result is printed as one `\u0001WPT\t<status>\t<name>\t<msg>`
// line once every test has finished.
(function () {
  'use strict';
  var g = globalThis;
  g.self = g;
  var realSetTimeout = g.setTimeout, realClearTimeout = g.clearTimeout;
  var realSetInterval = g.setInterval, realClearInterval = g.clearInterval;
  var timers = new Set(), intervals = new Set();
  // Track every timer so the harness can stop them when the file finishes.
  g.setTimeout = function (fn, ms) {
    var args = Array.prototype.slice.call(arguments, 2);
    var id = realSetTimeout(function () { timers.delete(id); return fn.apply(undefined, args); }, ms);
    timers.add(id);
    return id;
  };
  g.clearTimeout = function (id) { timers.delete(id); realClearTimeout(id); };
  g.setInterval = function (fn, ms) {
    var id = realSetInterval.apply(undefined, arguments);
    intervals.add(id);
    return id;
  };
  g.clearInterval = function (id) { intervals.delete(id); realClearInterval(id); };

  var TIMEOUT_MS = 4000;
  var results = [];
  var queue = [];          // promise tests waiting to run
  var running = false;
  var pendingAsync = 0;
  var loaded = false;
  var finished = false;

  function AssertionError(message) { this.message = message; }
  AssertionError.prototype = Object.create(Error.prototype);
  AssertionError.prototype.name = 'AssertionError';

  function format_value(v) {
    if (typeof v === 'string') return JSON.stringify(v);
    if (typeof v === 'number' && Object.is(v, -0)) return '-0';
    if (typeof v === 'symbol') return String(v);
    if (typeof v === 'bigint') return v + 'n';
    if (Array.isArray(v)) return '[' + v.map(format_value).join(', ') + ']';
    if (v instanceof Error) return v.name + ': ' + v.message;
    if (typeof v === 'object' && v !== null) {
      try { return Object.prototype.toString.call(v); } catch (e) { return '[object]'; }
    }
    return String(v);
  }
  g.format_value = format_value;
  function fail(desc, msg) {
    throw new AssertionError((desc ? desc + ': ' : '') + msg);
  }
  function same(a, b) { return Object.is(a, b); }

  g.assert_true = function (v, d) { if (v !== true) fail(d, 'expected true got ' + format_value(v)); };
  g.assert_false = function (v, d) { if (v !== false) fail(d, 'expected false got ' + format_value(v)); };
  g.assert_equals = function (a, e, d) {
    if (typeof a !== typeof e) fail(d, 'expected (' + typeof e + ') ' + format_value(e) + ' but got (' + typeof a + ') ' + format_value(a));
    if (!same(a, e)) fail(d, 'expected ' + format_value(e) + ' but got ' + format_value(a));
  };
  g.assert_not_equals = function (a, e, d) {
    if (same(a, e)) fail(d, 'got disallowed value ' + format_value(a));
  };
  g.assert_in_array = function (a, arr, d) {
    if (arr.indexOf(a) < 0) fail(d, 'value ' + format_value(a) + ' not in array ' + format_value(arr));
  };
  g.assert_array_equals = function (a, e, d) {
    if (typeof a !== 'object' || a === null || !('length' in a)) fail(d, 'value is ' + format_value(a) + ', expected array');
    if (a.length !== e.length) fail(d, 'lengths differ, expected array ' + format_value(e) + ' length ' + e.length + ', got ' + format_value(a) + ' length ' + a.length);
    for (var i = 0; i < a.length; i++) {
      if ((i in a) !== (i in e)) fail(d, 'property ' + i + ' presence differs');
      if (!same(a[i], e[i])) fail(d, 'expected property ' + i + ' to be ' + format_value(e[i]) + ' but got ' + format_value(a[i]) + ' (expected array ' + format_value(e) + ' got ' + format_value(a) + ')');
    }
  };
  // As upstream: walks `actual`'s enumerable properties (recursing into
  // object values), then checks `expected` has no extra ones.
  g.assert_object_equals = function (a, e, d) {
    if (typeof a !== 'object' || a === null) fail(d, 'value is ' + format_value(a) + ', expected object');
    var stack = [];
    function check(av, ev, path) {
      stack.push(av);
      for (var p in av) {
        if (ev === undefined || ev === null || !Object.prototype.hasOwnProperty.call(ev, p)) {
          fail(d, path + ': unexpected property ' + p);
        }
        if (typeof av[p] === 'object' && av[p] !== null) {
          if (stack.indexOf(av[p]) < 0) check(av[p], ev[p], path + '.' + p);
        } else if (!same(av[p], ev[p])) {
          fail(d, path + '.' + p + ': expected ' + format_value(ev[p]) + ' got ' + format_value(av[p]));
        }
      }
      for (var q in ev) {
        if (!Object.prototype.hasOwnProperty.call(av, q)) fail(d, path + ': expected property ' + q + ' missing');
      }
      stack.pop();
    }
    check(a, e, 'value');
  };
  g.assert_less_than = function (a, e, d) { if (!(a < e)) fail(d, 'expected a number less than ' + e + ' but got ' + a); };
  g.assert_greater_than = function (a, e, d) { if (!(a > e)) fail(d, 'expected a number greater than ' + e + ' but got ' + a); };
  g.assert_less_than_equal = function (a, e, d) { if (!(a <= e)) fail(d, 'expected a number <= ' + e + ' but got ' + a); };
  g.assert_greater_than_equal = function (a, e, d) { if (!(a >= e)) fail(d, 'expected a number >= ' + e + ' but got ' + a); };
  g.assert_approx_equals = function (a, e, eps, d) {
    if (typeof a !== 'number' || Math.abs(a - e) > eps) fail(d, 'expected ' + e + ' +/- ' + eps + ' but got ' + format_value(a));
  };
  g.assert_class_string = function (o, cls, d) {
    var s = Object.prototype.toString.call(o);
    if (s !== '[object ' + cls + ']') fail(d, 'expected [object ' + cls + '] got ' + s);
  };
  g.assert_own_property = function (o, p, d) {
    if (!Object.prototype.hasOwnProperty.call(o, p)) fail(d, 'expected own property ' + String(p));
  };
  g.assert_not_own_property = function (o, p, d) {
    if (Object.prototype.hasOwnProperty.call(o, p)) fail(d, 'unexpected own property ' + String(p));
  };
  g.assert_inherits = function (o, p, d) {
    if (Object.prototype.hasOwnProperty.call(o, p) || !(p in o)) fail(d, 'expected inherited property ' + String(p));
  };
  g.assert_regexp_match = function (a, re, d) { if (!re.test(a)) fail(d, 'expected ' + format_value(a) + ' to match ' + re); };
  g.assert_implements = function (v, d) { if (!v) fail(d, 'not implemented'); };
  g.assert_implements_optional = function (v, d) { if (!v) fail(d, 'optional feature not implemented'); };
  g.assert_unreached = function (d) { fail(d, 'reached unreachable code'); };
  function checkJsError(e, Ctor, d) {
    if (typeof e !== 'object' || e === null) fail(d, 'threw ' + format_value(e) + ', expected an object');
    if (Object.getPrototypeOf(e) !== Ctor.prototype && !(e instanceof Ctor)) {
      fail(d, 'threw ' + format_value(e) + ', expected ' + Ctor.name);
    }
    if (e.constructor !== Ctor || e.name !== Ctor.name) {
      fail(d, 'threw ' + format_value(e) + ' (name ' + e.name + '), expected ' + Ctor.name);
    }
  }
  function checkDomError(e, name, d) {
    if (typeof e !== 'object' || e === null) fail(d, 'threw ' + format_value(e) + ', expected a DOMException');
    var map = { INDEX_SIZE_ERR: 'IndexSizeError', DATA_CLONE_ERR: 'DataCloneError', ABORT_ERR: 'AbortError' };
    if (typeof name === 'number') {
      if (e.code !== name) fail(d, 'threw ' + format_value(e) + ', expected code ' + name);
      return;
    }
    if (map[name]) name = map[name];
    if (e.name !== name) fail(d, 'threw ' + format_value(e) + ' (name ' + e.name + '), expected ' + name);
  }
  g.assert_throws_js = function (Ctor, fn, d) {
    try { fn(); } catch (e) {
      if (e instanceof AssertionError) throw e;
      checkJsError(e, Ctor, d);
      return;
    }
    fail(d, 'function did not throw');
  };
  g.assert_throws_exactly = function (v, fn, d) {
    try { fn(); } catch (e) {
      if (e instanceof AssertionError && !(v instanceof AssertionError)) throw e;
      if (!same(e, v)) fail(d, 'threw ' + format_value(e) + ', expected ' + format_value(v));
      return;
    }
    fail(d, 'function did not throw');
  };
  g.assert_throws_dom = function (name, a, b, c) {
    var fn = typeof a === 'function' ? a : b;
    var d = typeof a === 'function' ? b : c;
    try { fn(); } catch (e) {
      if (e instanceof AssertionError) throw e;
      checkDomError(e, name, d);
      return;
    }
    fail(d, 'function did not throw');
  };
  function rejects(t, p, check, d) {
    return Promise.resolve(p).then(function () {
      fail(d, 'promise fulfilled, expected a rejection');
    }, function (e) { check(e); });
  }
  g.promise_rejects_js = function (t, Ctor, p, d) {
    return rejects(t, p, function (e) { checkJsError(e, Ctor, d); }, d);
  };
  g.promise_rejects_exactly = function (t, v, p, d) {
    return rejects(t, p, function (e) {
      if (!same(e, v)) fail(d, 'rejected with ' + format_value(e) + ', expected ' + format_value(v));
    }, d);
  };
  g.promise_rejects_dom = function (t, name, a, b, c) {
    var p = a, d = b;
    if (typeof a === 'function') { p = b; d = c; }
    return rejects(t, p, function (e) { checkDomError(e, name, d); }, d);
  };

  // ---------------------------------------------------------------------
  // Tests
  // ---------------------------------------------------------------------
  var names = Object.create(null);
  function Test(name) {
    if (names[name]) name = name + ' (#' + (++names[name]) + ')';
    else names[name] = 1;
    this.name = name;
    this.status = null;
    this.message = '';
    this.cleanups = [];
    this.timer = null;
    this.onDone = null;
  }
  Test.prototype.step = function (fn, thisObj) {
    if (this.status !== null) return undefined;
    try {
      return fn.apply(thisObj, Array.prototype.slice.call(arguments, 2));
    } catch (e) {
      this.finish('FAIL', describe(e));
      return undefined;
    }
  };
  Test.prototype.step_func = function (fn, thisObj) {
    var t = this;
    return function () {
      return t.step.apply(t, [fn, thisObj === undefined ? this : thisObj].concat(Array.prototype.slice.call(arguments)));
    };
  };
  Test.prototype.step_func_done = function (fn, thisObj) {
    var t = this;
    return function () {
      if (fn) t.step.apply(t, [fn, thisObj === undefined ? this : thisObj].concat(Array.prototype.slice.call(arguments)));
      t.done();
    };
  };
  Test.prototype.unreached_func = function (d) {
    var t = this;
    return function () { t.step(function () { g.assert_unreached(d); }); };
  };
  Test.prototype.step_timeout = function (fn, ms) {
    var t = this, args = Array.prototype.slice.call(arguments, 2);
    return g.setTimeout(function () { t.step.apply(t, [fn, undefined].concat(args)); }, ms);
  };
  Test.prototype.add_cleanup = function (fn) { this.cleanups.push(fn); };
  Test.prototype.done = function () { this.finish('PASS', ''); };
  Test.prototype.finish = function (status, message) {
    if (this.status !== null) return;
    this.status = status;
    this.message = message;
    if (this.timer !== null) { realClearTimeout(this.timer); this.timer = null; }
    var t = this;
    var pending = [];
    for (var i = 0; i < this.cleanups.length; i++) {
      try {
        var r = this.cleanups[i]();
        if (r && typeof r.then === 'function') pending.push(r);
      } catch (e) {
        if (t.status === 'PASS') { t.status = 'FAIL'; t.message = 'cleanup threw ' + describe(e); }
      }
    }
    results.push(this);
    Promise.all(pending).then(function () { if (t.onDone) t.onDone(); },
      function () { if (t.onDone) t.onDone(); });
  };
  function describe(e) {
    if (e instanceof AssertionError) return e.message;
    try { return 'threw ' + format_value(e); } catch (x) { return 'threw something'; }
  }
  function armTimeout(t) {
    t.timer = realSetTimeout(function () { t.timer = null; t.finish('TIMEOUT', 'test timed out'); }, TIMEOUT_MS);
  }

  g.test = function (fn, name) {
    var t = new Test(name);
    t.step(fn, t, t);
    if (t.status === null) t.done();
  };
  g.async_test = function (fn, name) {
    if (typeof fn === 'string') { name = fn; fn = null; }
    var t = new Test(name);
    pendingAsync++;
    t.onDone = function () { pendingAsync--; maybeFinish(); };
    armTimeout(t);
    if (fn) t.step(fn, t, t);
    return t;
  };
  g.promise_test = function (fn, name) {
    queue.push({ fn: fn, name: name });
    if (loaded) runNext();
  };
  // `setup(fn, options)` / `setup(options)`: runs `fn` at once.
  g.setup = function (fn) { if (typeof fn === 'function') fn(); };
  g.done = function () {};
  g.step_timeout = function (fn, ms) {
    var args = Array.prototype.slice.call(arguments, 2);
    return g.setTimeout(function () { fn.apply(undefined, args); }, ms);
  };
  g.garbageCollect = function () { return Promise.resolve(); };
  g.createBuffer = function (type, length, opts) {
    if (type === 'SharedArrayBuffer') return new SharedArrayBuffer(length, opts);
    return new ArrayBuffer(length, opts);
  };

  function runNext() {
    if (running) return;
    var next = queue.shift();
    if (!next) { maybeFinish(); return; }
    running = true;
    var t = new Test(next.name);
    t.onDone = function () { running = false; runNext(); };
    armTimeout(t);
    var p;
    try {
      p = next.fn(t);
    } catch (e) {
      t.finish('FAIL', describe(e));
      return;
    }
    if (!p || typeof p.then !== 'function') {
      t.finish('FAIL', 'promise_test function did not return a promise');
      return;
    }
    Promise.resolve(p).then(function () {
      if (t.status === null) t.done();
    }, function (e) {
      t.finish('FAIL', describe(e));
    });
  }
  function maybeFinish() {
    if (finished || !loaded || running || queue.length || pendingAsync) return;
    finished = true;
    timers.forEach(function (id) { realClearTimeout(id); });
    intervals.forEach(function (id) { realClearInterval(id); });
    for (var i = 0; i < results.length; i++) {
      var r = results[i];
      console.log('\u0001WPT\t' + r.status + '\t' + String(r.name).replace(/[\t\n\r]/g, ' ') + '\t' +
        String(r.message).replace(/[\t\n\r]/g, ' ').slice(0, 300));
    }
  }
  // Called by the runner after the test file evaluated.
  g.__wpt_loaded = function () { loaded = true; runNext(); };
  g.__wpt_error = function (e) {
    results.push({ status: 'FAIL', name: '(file)', message: 'harness error: ' + describe(e) });
  };
})();
