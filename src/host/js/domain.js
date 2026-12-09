// node:domain (deprecated in Node, still used): error routing for the
// asynchronous work started while a domain is active. Original
// implementation over the hooks Node's observable behavior needs:
//
// - EventEmitters made while a domain is active belong to it (a
//   non-enumerable `domain`); `emit` runs inside the emitter's domain, and an
//   'error' nobody listens for goes to the domain instead (`domainEmitter`,
//   `domainThrown: false`);
// - `setTimeout` / `setInterval` / `setImmediate` (the globals and
//   `node:timers`), `process.nextTick`, `queueMicrotask` and promise
//   reactions (`then` / `catch` / `finally`) capture the active domain and
//   run their callback inside it;
// - a throw nothing catches while a domain is active goes to that domain's
//   'error' listeners (`domainThrown: true`) through the process's capture
//   hook (`process.js`: `Symbol.for("kataan.domainCapture")`), after which
//   the domain stack is empty, as each callback starts with none. A domain
//   without 'error' listeners leaves the error to 'uncaughtException' / the
//   fatal path.
//
// Not matched: Node propagates domains through async_hooks, so a resource
// this module does not wrap (a native I/O callback that never goes through
// an EventEmitter made inside the domain, an `await` continuation) runs
// outside it here; `domain.add(timer)` only records the timer as a member.
// `Domain.prototype.dispose` is gone in Node 22, and so it is here.
(function (lib, h) {
"use strict";
var g = globalThis;
var proc = g.process;
var EE = lib.events;
var defProp = Object.defineProperty;
var apply = Function.prototype.call.bind(Function.prototype.apply);

if (proc && typeof proc.hasUncaughtExceptionCaptureCallback === "function" &&
    proc.hasUncaughtExceptionCaptureCallback()) {
  var ce = new Error("A callback was registered through process.setUncaughtExceptionCaptureCallback(), which is mutually exclusive with using the `domain` module");
  ce.code = "ERR_DOMAIN_CALLBACK_NOT_AVAILABLE";
  throw ce;
}

var stack = [];
var exportsObj;

function setActive() {
  var top = stack.length ? stack[stack.length - 1] : undefined;
  exportsObj.active = top;
  if (proc) proc.domain = top;
}
function setDomain(obj, d) {
  if (Object.prototype.hasOwnProperty.call(obj, "domain")) obj.domain = d;
  else defProp(obj, "domain", { value: d, writable: true, configurable: true, enumerable: false });
}

function Domain() {
  EE.call(this);
  this.members = [];
}
Object.setPrototypeOf(Domain.prototype, EE.prototype);
Object.setPrototypeOf(Domain, EE);
Domain.prototype.members = undefined;

Domain.prototype.enter = function enter() {
  stack.push(this);
  exportsObj.active = this;
  if (proc) proc.domain = this;
};
// Leaves this domain and every domain entered after it.
Domain.prototype.exit = function exit() {
  var i = stack.lastIndexOf(this);
  if (i < 0) return;
  stack.splice(i);
  setActive();
};
Domain.prototype.add = function add(ee) {
  if (ee.domain === this) return;
  if (ee.domain && typeof ee.domain.remove === "function") ee.domain.remove(ee);
  setDomain(ee, this);
  this.members.push(ee);
};
Domain.prototype.remove = function remove(ee) {
  setDomain(ee, null);
  var i = this.members.indexOf(ee);
  if (i >= 0) this.members.splice(i, 1);
};
Domain.prototype.run = function run(fn) {
  var args = Array.prototype.slice.call(arguments, 1);
  this.enter();
  var r = apply(fn, this, args);
  this.exit();
  return r;
};
function inDomain(d, fn) {
  return function () {
    d.enter();
    var r = apply(fn, this, arguments);
    d.exit();
    return r;
  };
}
Domain.prototype.bind = function bind(cb) {
  var bound = inDomain(this, cb);
  defProp(bound, "domain", { value: this, writable: true, configurable: true, enumerable: true });
  return bound;
};
Domain.prototype.intercept = function intercept(cb) {
  var self = this;
  var f = function (er) {
    if (er instanceof Error) {
      er.domainBound = cb;
      er.domainThrown = false;
      defProp(er, "domain", { value: self, writable: true, configurable: true, enumerable: false });
      self.emit("error", er);
      return undefined;
    }
    self.enter();
    var r = apply(cb, this, Array.prototype.slice.call(arguments, 1));
    self.exit();
    return r;
  };
  defProp(f, "domain", { value: this, writable: true, configurable: true, enumerable: true });
  return f;
};
// A throw nothing caught while this domain was the active one: its 'error'
// listeners take it. Returns whether they did.
// The listeners run with this domain (the top of the stack) left; the
// stack is empty after them, as each callback starts with none.
function clearStack() {
  stack.length = 0;
  exportsObj.active = null;
  if (proc) proc.domain = null;
}
Domain.prototype._errorHandler = function _errorHandler(er) {
  if (EE.prototype.listenerCount.call(this, "error") === 0) {
    // ('uncaughtException' listeners run with no domain; a fatal error
    // leaves this one active for the 'exit' listeners.)
    if (proc && proc.listenerCount("uncaughtException") > 0) clearStack();
    return false;
  }
  if ((typeof er === "object" && er !== null) || typeof er === "function") {
    defProp(er, "domain", { value: this, writable: true, configurable: true, enumerable: false });
    er.domainThrown = true;
  }
  if (stack[stack.length - 1] === this) stack.pop();
  setActive();
  this.emit("error", er);
  clearStack();
  return true;
};

// ------------------------------------------------------------ the hooks
EE.usingDomains = true;
var baseInit = EE.init;
EE.init = function init(opts) {
  defProp(this, "domain", { value: null, writable: true, configurable: true, enumerable: false });
  var active = exportsObj.active;
  if (active && !(this instanceof Domain)) this.domain = active;
  return apply(baseInit, this, arguments);
};
var baseEmit = EE.prototype.emit;
EE.prototype.emit = function emit(type) {
  var d = this.domain;
  if (!d || !(d instanceof Domain) || this === proc) return apply(baseEmit, this, arguments);
  if (type === "error" && EE.prototype.listenerCount.call(this, "error") === 0) {
    var er = arguments[1];
    if ((typeof er === "object" && er !== null) || typeof er === "function") {
      er.domainEmitter = this;
      defProp(er, "domain", { value: d, writable: true, configurable: true, enumerable: false });
      er.domainThrown = false;
    }
    // The domain's handler runs below it on the stack (with no domain when
    // it was not entered), then the stack comes back.
    var saved = stack.slice();
    var at = stack.lastIndexOf(d);
    if (at >= 0) stack.splice(at);
    else stack.length = 0;
    setActive();
    if (stack.length === 0) { exportsObj.active = null; if (proc) proc.domain = null; }
    d.emit("error", er);
    stack.length = 0;
    Array.prototype.push.apply(stack, saved);
    setActive();
    return false;
  }
  d.enter();
  var r = apply(baseEmit, this, arguments);
  d.exit();
  return r;
};

// The schedulers: the callback runs inside the domain active when it was
// scheduled. (The wrappers keep the originals' name, length and extra
// properties, such as `util.promisify.custom`.)
function keepShape(wrapper, orig) {
  var keys = Reflect.ownKeys(orig);
  for (var i = 0; i < keys.length; i++) {
    var k = keys[i];
    if (k === "prototype" || k === "caller" || k === "arguments") continue;
    var desc = Object.getOwnPropertyDescriptor(orig, k);
    try { defProp(wrapper, k, desc); } catch (e) { /* not configurable */ }
  }
  // (A native function's name and length need not be own data properties.)
  defProp(wrapper, "name", { value: orig.name, configurable: true });
  defProp(wrapper, "length", { value: orig.length, configurable: true });
  return wrapper;
}
function wrapScheduler(orig) {
  if (typeof orig !== "function" || orig.__kataanDomain) return orig;
  var w = keepShape(function () {
    var d = proc && proc.domain;
    if (d && typeof arguments[0] === "function") arguments[0] = inDomain(d, arguments[0]);
    return apply(orig, this, arguments);
  }, orig);
  defProp(w, "__kataanDomain", { value: true });
  return w;
}
var schedulers = ["setTimeout", "setInterval", "setImmediate"];
var wrapped = new Map();
schedulers.forEach(function (n) {
  if (typeof g[n] === "function") {
    var w = wrapScheduler(g[n]);
    wrapped.set(g[n], w);
    g[n] = w;
  }
});
try {
  var cjs = g[Symbol.for("kataan.cjs")];
  var timers = cjs && cjs.builtin("timers");
  if (timers) {
    schedulers.forEach(function (n) {
      var f = timers[n];
      if (typeof f === "function") timers[n] = wrapped.get(f) || wrapScheduler(f);
    });
  }
} catch (e) { /* no node:timers */ }
if (proc && typeof proc.nextTick === "function") proc.nextTick = wrapScheduler(proc.nextTick);
// A microtask or a promise reaction runs in its domain, but a throw there
// is not the domain's (a microtask's is an uncaught exception, a reaction's
// a rejection): the domain is left either way.
function inDomainFinally(d, fn) {
  return function () {
    d.enter();
    try { return apply(fn, this, arguments); } finally { d.exit(); }
  };
}
// (The microtask may be queued through a promise reaction, which must
// not enter the domain around the job that reports the throw.)
var queueing = false;
if (typeof g.queueMicrotask === "function") {
  var baseQueue = g.queueMicrotask;
  g.queueMicrotask = keepShape(function queueMicrotask(cb) {
    var d = proc && proc.domain;
    queueing = true;
    try {
      return apply(baseQueue, this, [d && typeof cb === "function" ? inDomainFinally(d, cb) : cb]);
    } finally { queueing = false; }
  }, baseQueue);
}
var baseThen = Promise.prototype.then;
defProp(Promise.prototype, "then", {
  value: keepShape(function then(onFulfilled, onRejected) {
    var d = !queueing && proc && proc.domain;
    if (d) {
      if (typeof onFulfilled === "function") onFulfilled = inDomainFinally(d, onFulfilled);
      if (typeof onRejected === "function") onRejected = inDomainFinally(d, onRejected);
    }
    return apply(baseThen, this, [onFulfilled, onRejected]);
  }, baseThen),
  writable: true, configurable: true, enumerable: false
});

if (proc) {
  defProp(proc, Symbol.for("kataan.domainCapture"), {
    value: function (er) {
      var d = proc.domain;
      if (!d || typeof d._errorHandler !== "function") {
        // (No domain is active: as after a handled one, none is set.)
        if (stack.length === 0) { exportsObj.active = null; proc.domain = null; }
        return false;
      }
      return d._errorHandler(er);
    },
    configurable: true
  });
}

exportsObj = {
  Domain: Domain,
  _stack: stack,
  active: null,
  create: function create() { return new Domain(); },
  createDomain: function createDomain() { return new Domain(); }
};
exportsObj.createDomain = exportsObj.create;
return exportsObj;
})
