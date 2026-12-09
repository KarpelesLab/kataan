// node:domain (deprecated in Node, still used): error routing for the
// asynchronous work started while a domain is active. Original
// implementation over the hooks Node's observable behavior needs:
//
// - EventEmitters made while a domain is active belong to it (a
//   non-enumerable `domain`); `emit` runs inside the emitter's domain, and an
//   'error' nobody listens for goes to the domain instead (`domainEmitter`,
//   `domainThrown: false`);
// - as in Node, through node:async_hooks: an async hook pairs every host
//   resource made while a domain is active (timers, immediates, nextTicks,
//   native I/O requests and sockets) with it, and its callback runs inside
//   the domain (`before` enters, `after` leaves; a throw leaves it entered
//   for the capture below);
// - the active domain also rides the engine's async context (an
//   AsyncLocalStorage), so an `await` continuation or a promise reaction
//   sees it as `process.domain`, and a promise rejected with no handler
//   while a domain is active goes to the domain's 'error' listeners (as
//   `emit('error', reason)`, without `domainThrown`) instead of
//   'unhandledRejection' (`process.js`: `Symbol.for("kataan.domainRejection")`);
// - `queueMicrotask` and promise reactions (`then` / `catch` / `finally`)
//   run their callback inside the domain active when they were queued;
// - a throw nothing catches while a domain is active goes to that domain's
//   'error' listeners (`domainThrown: true`) through the process's capture
//   hook (`process.js`: `Symbol.for("kataan.domainCapture")`), after which
//   the domain stack is empty, as each callback starts with none. A domain
//   without 'error' listeners leaves the error to 'uncaughtException' / the
//   fatal path.
//
// As in Node 22, `domain.add(timer)` sets the timer's `domain` but does not
// run its callback in the domain. Not matched: inside an `await`
// continuation `domain._stack` is empty (Node enters the domain there too).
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

// The active domain is the stack's top, as in Node, and rides the engine's
// async context too (`als`), for the code that runs later in a context made
// while it was active: an `await` continuation or a promise reaction (which
// Node enters the domain for through promise hooks). `ownFrame` is the
// async context this module last set: while it is still current, the stack
// says it all (`none`: what `process.domain` is with an empty stack —
// `undefined` once left, `null` after an error); once the engine or the
// host has switched to another context, that context's domain is active.
var ah = lib.async_hooks;
var als = new ah.AsyncLocalStorage();
var acGet = h.asyncContext;
var ownFrame, none = null;
function current() {
  if (stack.length) return stack[stack.length - 1];
  if (acGet() !== ownFrame) {
    var d = als.getStore();
    if (d instanceof Domain) return d;
  }
  return none;
}
// Tells the async context about a change of the stack.
function setActive() {
  if (stack.length) als.enterWith(stack[stack.length - 1]);
  else {
    none = undefined;
    als.enterWith(null);
  }
  ownFrame = acGet();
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
  setActive();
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
  als.enterWith(null);
  ownFrame = acGet();
  none = null;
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
    var saved = stack.slice(), savedNone = none;
    var at = stack.lastIndexOf(d);
    if (at >= 0) stack.splice(at);
    else stack.length = 0;
    setActive();
    if (stack.length === 0) none = null;
    d.emit("error", er);
    stack.length = 0;
    Array.prototype.push.apply(stack, saved);
    setActive();
    none = savedNone;
    return false;
  }
  d.enter();
  var r = apply(baseEmit, this, arguments);
  d.exit();
  return r;
};

// The host's resources (timers, immediates, nextTicks, I/O requests and
// sockets) made while a domain is active run their callbacks in it. (The
// engine's promises are not paired: their reactions are wrapped below, and
// the async context carries the domain across `await`.)
var pairing = new Map();
ah.createHook({
  init: function (id, type, trigger, resource) {
    if (type === "PROMISE") return;
    var d = current();
    if (!d) return;
    pairing.set(id, d);
    if (resource !== null && typeof resource === "object") {
      try {
        defProp(resource, "domain", { value: d, writable: true, configurable: true, enumerable: false });
      } catch (e) { /* frozen */ }
    }
  },
  before: function (id) {
    var d = pairing.get(id);
    if (d !== undefined) d.enter();
  },
  after: function (id) {
    var d = pairing.get(id);
    if (d !== undefined) d.exit();
  },
  destroy: function (id) { pairing.delete(id); }
}).enable();

// (The wrappers keep the originals' name, length and extra properties, such
// as `util.promisify.custom`.)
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
// A microtask runs in its domain, but a throw there is not the domain's
// (it is an uncaught exception): the domain is left either way.
function inDomainFinally(d, fn) {
  return function () {
    d.enter();
    try { return apply(fn, this, arguments); } finally { d.exit(); }
  };
}
if (typeof g.queueMicrotask === "function") {
  var baseQueue = g.queueMicrotask;
  g.queueMicrotask = keepShape(function queueMicrotask(cb) {
    var d = current();
    return apply(baseQueue, this, [d && typeof cb === "function" ? inDomainFinally(d, cb) : cb]);
  }, baseQueue);
}

if (proc) {
  defProp(proc, Symbol.for("kataan.domainCapture"), {
    value: function (er) {
      var d = current();
      if (!d || typeof d._errorHandler !== "function") {
        // (No domain is active: as after a handled one, none is set.)
        if (stack.length === 0) clearStack();
        return false;
      }
      return d._errorHandler(er);
    },
    configurable: true
  });
  // A rejection nothing handled, made while a domain was active (`context`:
  // the async context then): the domain's 'error' listeners take it.
  defProp(proc, Symbol.for("kataan.domainRejection"), {
    value: function (reason, context) {
      var d = context instanceof Map ? context.get(als) : undefined;
      if (!(d instanceof Domain) || EE.prototype.listenerCount.call(d, "error") === 0) return false;
      d.emit("error", reason);
      return true;
    },
    configurable: true
  });
  // `process.domain`: the active domain (an accessor, as in Node).
  defProp(proc, "domain", {
    get: current,
    set: function (d) {
      stack.length = 0;
      if (d) stack.push(d);
      setActive();
      if (!d) none = d;
    },
    enumerable: true,
    configurable: true
  });
}

exportsObj = {
  Domain: Domain,
  _stack: stack,
  create: function create() { return new Domain(); },
  createDomain: function createDomain() { return new Domain(); }
};
defProp(exportsObj, "active", {
  get: current,
  set: function (d) { proc.domain = d; },
  enumerable: true,
  configurable: true
});
exportsObj.createDomain = exportsObj.create;
return exportsObj;
})
