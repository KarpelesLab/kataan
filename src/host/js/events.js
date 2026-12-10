// node:events — EventEmitter (ROADMAP §4.5). Original implementation.
(function (lib, h) {
"use strict";
var g = globalThis;
var create = Object.create, defProp = Object.defineProperty;
var kCapture = Symbol("kCapture");
var errorMonitor = Symbol("events.errorMonitor");
var defaultMax = 10;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function checkListener(fn) {
  if (typeof fn !== "function") {
    throw codeError(TypeError, 'The "listener" argument must be of type function. Received ' +
      (fn === null ? "null" : typeof fn === "object" ? "an instance of " + ((fn.constructor && fn.constructor.name) || "Object") : "type " + typeof fn + " (" + String(fn) + ")"),
      "ERR_INVALID_ARG_TYPE");
  }
}
function nameOf(type) { return typeof type === "symbol" ? type.toString() : String(type); }

function EventEmitter(opts) {
  if (!(this instanceof EventEmitter)) return new EventEmitter(opts);
  EventEmitter.init.call(this, opts);
}
var captureRejections = false;
EventEmitter.init = [function (opts) {
  if (this._events === undefined || this._events === Object.getPrototypeOf(this)._events) {
    this._events = create(null);
    this._eventsCount = 0;
  }
  if (this._maxListeners === undefined) this._maxListeners = undefined;
  var capture = opts && opts.captureRejections !== undefined ? opts.captureRejections : captureRejections;
  if (capture) this[kCapture] = true;
}][0];
var proto = EventEmitter.prototype;
proto._events = undefined;
proto._eventsCount = 0;
proto._maxListeners = undefined;

function events(self) {
  if (self._events === undefined || self._events === null) {
    self._events = create(null);
    self._eventsCount = 0;
  }
  return self._events;
}

proto.setMaxListeners = function setMaxListeners(n) {
  if (typeof n !== "number" || n < 0 || n !== n) {
    throw codeError(RangeError, 'The value of "n" is out of range. It must be a non-negative number. Received ' + String(n), "ERR_OUT_OF_RANGE");
  }
  this._maxListeners = n;
  return this;
};
proto.getMaxListeners = function getMaxListeners() {
  return this._maxListeners === undefined ? EventEmitter.defaultMaxListeners : this._maxListeners;
};

function warnLeak(self, type, count) {
  var w = new Error("Possible EventEmitter memory leak detected. " + count + " " + nameOf(type) +
    " listeners added to " + "[" + ((self.constructor && self.constructor.name) || "EventEmitter") + "]" +
    ". MaxListeners is " + self.getMaxListeners() + ". Use emitter.setMaxListeners() to increase limit");
  w.name = "MaxListenersExceededWarning";
  w.emitter = self;
  w.type = type;
  w.count = count;
  if (g.process && typeof g.process.emitWarning === "function") g.process.emitWarning(w);
}

function addListener(self, type, listener, prepend) {
  checkListener(listener);
  var evs = events(self);
  if (evs.newListener !== undefined) {
    self.emit("newListener", type, listener.listener ? listener.listener : listener);
    evs = events(self);
  }
  var existing = evs[type];
  if (existing === undefined) {
    evs[type] = listener;
    self._eventsCount++;
    return self;
  }
  if (typeof existing === "function") {
    existing = evs[type] = prepend ? [listener, existing] : [existing, listener];
  } else if (prepend) {
    existing.unshift(listener);
  } else {
    existing.push(listener);
  }
  var m = self.getMaxListeners();
  if (m > 0 && existing.length > m && !existing.warned) {
    existing.warned = true;
    warnLeak(self, type, existing.length);
  }
  return self;
}

proto.addListener = function (type, listener) { return addListener(this, type, listener, false); };
// (Named as Node's: a named expression would shadow the helper.)
Object.defineProperty(proto.addListener, "name", { value: "addListener", configurable: true });
proto.on = proto.addListener;
proto.prependListener = function prependListener(type, listener) { return addListener(this, type, listener, true); };

function onceWrapper(self, type, listener) {
  var state = { fired: false, target: self, type: type, listener: listener };
  var wrapped = function () {
    if (state.fired) return undefined;
    state.target.removeListener(state.type, wrapped);
    state.fired = true;
    return listener.apply(state.target, arguments);
  };
  wrapped.listener = listener;
  return wrapped;
}
proto.once = function once(type, listener) {
  checkListener(listener);
  return this.on(type, onceWrapper(this, type, listener));
};
proto.prependOnceListener = function prependOnceListener(type, listener) {
  checkListener(listener);
  return this.prependListener(type, onceWrapper(this, type, listener));
};

proto.removeListener = function removeListener(type, listener) {
  checkListener(listener);
  var evs = this._events;
  if (!evs) return this;
  var list = evs[type];
  if (list === undefined) return this;
  var removed;
  if (list === listener || list.listener === listener) {
    removed = list;
    if (--this._eventsCount === 0) this._events = create(null);
    else delete evs[type];
  } else if (typeof list !== "function") {
    for (var i = list.length - 1; i >= 0; i--) {
      if (list[i] === listener || list[i].listener === listener) {
        removed = list[i];
        list.splice(i, 1);
        break;
      }
    }
    if (removed === undefined) return this;
    if (list.length === 1) evs[type] = list[0];
  } else {
    return this;
  }
  if (evs.removeListener !== undefined || (this._events && this._events.removeListener !== undefined)) {
    this.emit("removeListener", type, removed.listener || removed);
  }
  return this;
};
proto.off = proto.removeListener;

proto.removeAllListeners = function removeAllListeners(type) {
  var evs = this._events;
  if (!evs) return this;
  if (evs.removeListener === undefined) {
    if (arguments.length === 0) {
      this._events = create(null);
      this._eventsCount = 0;
    } else if (evs[type] !== undefined) {
      if (--this._eventsCount === 0) this._events = create(null);
      else delete evs[type];
    }
    return this;
  }
  if (arguments.length === 0) {
    var ks = Reflect.ownKeys(evs);
    for (var i = 0; i < ks.length; i++) if (ks[i] !== "removeListener") this.removeAllListeners(ks[i]);
    this.removeAllListeners("removeListener");
    this._events = create(null);
    this._eventsCount = 0;
    return this;
  }
  var list = evs[type];
  if (typeof list === "function") this.removeListener(type, list);
  else if (list !== undefined) for (var j = list.length - 1; j >= 0; j--) this.removeListener(type, list[j]);
  return this;
};

proto.emit = function emit(type) {
  var evs = this._events;
  var args = [];
  for (var i = 1; i < arguments.length; i++) args.push(arguments[i]);
  if (type === "error" && evs && evs[errorMonitor] !== undefined) this.emit.apply(this, [errorMonitor].concat(args));
  var handler = evs ? evs[type] : undefined;
  if (handler === undefined) {
    if (type === "error") {
      var er = args[0];
      if (er instanceof Error) throw er;
      var shown;
      try { shown = h.nativeUtil && h.nativeUtil.inspect ? h.nativeUtil.inspect(er) : String(er); } catch (e) { shown = String(er); }
      var err = codeError(Error, "Unhandled error. (" + shown + ")", "ERR_UNHANDLED_ERROR");
      err.context = er;
      throw err;
    }
    return false;
  }
  if (typeof handler === "function") {
    callListener(this, handler, args);
  } else {
    var copy = handler.slice();
    for (var k = 0; k < copy.length; k++) callListener(this, copy[k], args);
  }
  return true;
};
function callListener(self, fn, args) {
  var r = Reflect.apply(fn, self, args);
  if (self[kCapture] && r !== undefined && r !== null && typeof r.then === "function") {
    r.then(undefined, function (err) {
      g.process.nextTick(function () { self.emit("error", err); });
    });
  }
}

proto.listeners = function listeners(type) {
  var l = this._events ? this._events[type] : undefined;
  if (l === undefined) return [];
  if (typeof l === "function") return [l.listener || l];
  return l.map(function (f) { return f.listener || f; });
};
proto.rawListeners = function rawListeners(type) {
  var l = this._events ? this._events[type] : undefined;
  if (l === undefined) return [];
  return typeof l === "function" ? [l] : l.slice();
};
function listenerCount(type, listener) {
  var l = this._events ? this._events[type] : undefined;
  if (l === undefined) return 0;
  var all = typeof l === "function" ? [l] : l;
  if (listener === undefined) return all.length;
  return all.filter(function (f) { return f === listener || f.listener === listener; }).length;
}
proto.listenerCount = listenerCount;
proto.eventNames = function eventNames() {
  return this._eventsCount > 0 ? Reflect.ownKeys(this._events) : [];
};

defProp(EventEmitter, "defaultMaxListeners", {
  enumerable: true,
  get: function () { return defaultMax; },
  set: function (n) {
    if (typeof n !== "number" || n < 0 || n !== n) {
      throw codeError(RangeError, 'The value of "defaultMaxListeners" is out of range. It must be a non-negative number. Received ' + String(n), "ERR_OUT_OF_RANGE");
    }
    defaultMax = n;
  }
});
EventEmitter.EventEmitter = EventEmitter;
EventEmitter.errorMonitor = errorMonitor;
EventEmitter.captureRejectionSymbol = Symbol.for("nodejs.rejection");
EventEmitter.listenerCount = function (emitter, type) { return listenerCount.call(emitter, type); };
EventEmitter.getEventListeners = function getEventListeners(emitterOrTarget, type) {
  if (emitterOrTarget && typeof emitterOrTarget.listeners === "function") return emitterOrTarget.listeners(type);
  return [];
};
// (An EventTarget keeps its limit under `kMaxEventTargetListeners`.)
var kMaxEventTargetListeners = Symbol("events.maxEventTargetListeners");
var kMaxEventTargetListenersWarned = Symbol("events.maxEventTargetListenersWarned");
EventEmitter.setMaxListeners = [function (n = defaultMax, ...eventTargets) {
  if (typeof n !== "number" || n < 0 || n !== n) {
    throw codeError(RangeError, 'The value of "n" is out of range. It must be a non-negative number. Received ' + String(n), "ERR_OUT_OF_RANGE");
  }
  if (eventTargets.length === 0) EventEmitter.defaultMaxListeners = n;
  else eventTargets.forEach(function (t) {
    if (t && typeof t.setMaxListeners === "function") t.setMaxListeners(n);
    else if (t && typeof t.addEventListener === "function") { t[kMaxEventTargetListeners] = n; t[kMaxEventTargetListenersWarned] = false; }
    else throw codeError(TypeError, 'The "eventTargets" argument must be an instance of EventEmitter or EventTarget.', "ERR_INVALID_ARG_TYPE");
  });
}][0];
EventEmitter.getMaxListeners = function getMaxListeners(emitterOrTarget) {
  if (emitterOrTarget && typeof emitterOrTarget.getMaxListeners === "function") return emitterOrTarget.getMaxListeners();
  if (emitterOrTarget && typeof emitterOrTarget.addEventListener === "function") {
    var m = emitterOrTarget[kMaxEventTargetListeners];
    return m === undefined ? defaultMax : m;
  }
  throw codeError(TypeError, 'The "emitter" argument must be an instance of EventEmitter or EventTarget.', "ERR_INVALID_ARG_TYPE");
};
[["kMaxEventTargetListeners", kMaxEventTargetListeners], ["kMaxEventTargetListenersWarned", kMaxEventTargetListenersWarned]].forEach(function (kv) {
  defProp(EventEmitter, kv[0], { value: kv[1], writable: false, enumerable: false, configurable: false });
});
defProp(EventEmitter, "captureRejections", {
  enumerable: true,
  get: function () { return captureRejections; },
  set: function (v) {
    if (typeof v !== "boolean") {
      throw codeError(TypeError, 'The "EventEmitter.captureRejections" property must be of type boolean. Received type ' + typeof v, "ERR_INVALID_ARG_TYPE");
    }
    captureRejections = v;
  }
});
// addAbortListener(signal, listener): `listener` on the signal's abort (at
// once if it is aborted), undone by the returned disposable.
EventEmitter.addAbortListener = function addAbortListener(signal, listener) {
  if (!signal || typeof signal.addEventListener !== "function" || typeof signal.aborted !== "boolean") {
    throw codeError(TypeError, 'The "signal" argument must be an instance of AbortSignal.', "ERR_INVALID_ARG_TYPE");
  }
  checkListener(listener);
  var removed = false;
  if (signal.aborted) g.queueMicrotask(function () { listener(); });
  else signal.addEventListener("abort", listener, { once: true });
  var dispose = function () {
    if (removed) return;
    removed = true;
    signal.removeEventListener("abort", listener);
  };
  var d = {};
  if (Symbol.dispose) d[Symbol.dispose] = dispose;
  d[Symbol.for("nodejs.dispose")] = dispose;
  return d;
};
// EventEmitterAsyncResource: an EventEmitter whose listeners run in the
// async context of its construction (node:async_hooks loads on first use).
var EEAR;
var kResource = Symbol("kResource");
function asyncResourceClass() {
  var ah = lib.async_hooks;
  if (!ah || typeof ah.AsyncResource !== "function") {
    throw codeError(Error, "EventEmitterAsyncResource needs node:async_hooks", "ERR_METHOD_NOT_IMPLEMENTED");
  }
  return ah.AsyncResource;
}
defProp(EventEmitter, "EventEmitterAsyncResource", {
  enumerable: true,
  configurable: true,
  get: function () {
    if (EEAR) return EEAR;
    EEAR = class EventEmitterAsyncResource extends EventEmitter {
      constructor(options = undefined) {
        var name = options && typeof options.name === "string" ? options.name : new.target.name;
        super(options);
        var AR = asyncResourceClass();
        var res = new AR(name, options);
        res.eventEmitter = this;
        this[kResource] = res;
      }
      emit(event, ...args) {
        var res = this[kResource];
        return res.runInAsyncScope.apply(res, [proto.emit, this, event].concat(args));
      }
      emitDestroy() { this[kResource].emitDestroy(); }
      get asyncId() { return this[kResource].asyncId(); }
      get triggerAsyncId() { return this[kResource].triggerAsyncId(); }
      get asyncResource() { return this[kResource]; }
    };
    return EEAR;
  }
});

function abortError(signal) {
  var e = new Error("The operation was aborted");
  e.name = "AbortError";
  e.code = "ABORT_ERR";
  if (signal && signal.reason !== undefined) e.cause = signal.reason;
  return e;
}

// events.once(emitter, name[, { signal }]) — a promise of the args array.
EventEmitter.once = async function once(emitter, name, options = undefined) {
  var signal = options && options.signal;
  return await new Promise(function (resolve, reject) {
    if (signal && signal.aborted) { reject(abortError(signal)); return; }
    if (typeof emitter.addEventListener === "function" && typeof emitter.on !== "function") {
      emitter.addEventListener(name, function (ev) { resolve([ev]); }, { once: true });
      return;
    }
    var onAbort;
    var listener = function () {
      if (name !== "error") emitter.removeListener("error", onError);
      if (signal) signal.removeEventListener("abort", onAbort);
      resolve(Array.prototype.slice.call(arguments));
    };
    var onError = function (err) {
      emitter.removeListener(name, listener);
      if (signal) signal.removeEventListener("abort", onAbort);
      reject(err);
    };
    emitter.once(name, listener);
    if (name !== "error") emitter.once("error", onError);
    if (signal) {
      onAbort = function () {
        emitter.removeListener(name, listener);
        emitter.removeListener("error", onError);
        reject(abortError(signal));
      };
      signal.addEventListener("abort", onAbort, { once: true });
    }
  });
};

// events.on(emitter, name) — an async iterator of each emission's args.
EventEmitter.on = function on(emitter, name, options = undefined) {
  var signal = options && options.signal;
  var queue = [], waiting = [], error = null, done = false;
  function settle(v) {
    if (waiting.length) waiting.shift().resolve({ value: v, done: false });
    else queue.push(v);
  }
  var listener = function () { settle(Array.prototype.slice.call(arguments)); };
  var onError = function (err) {
    if (waiting.length) waiting.shift().reject(err);
    else error = err;
    cleanup();
  };
  function cleanup() {
    done = true;
    emitter.removeListener(name, listener);
    emitter.removeListener("error", onError);
    while (waiting.length) waiting.shift().resolve({ value: undefined, done: true });
  }
  emitter.on(name, listener);
  if (name !== "error") emitter.on("error", onError);
  if (signal) signal.addEventListener("abort", function () { onError(abortError(signal)); }, { once: true });
  var it = {
    next: function () {
      if (queue.length) return Promise.resolve({ value: queue.shift(), done: false });
      if (error) { var e = error; error = null; return Promise.reject(e); }
      if (done) return Promise.resolve({ value: undefined, done: true });
      return new Promise(function (resolve, reject) { waiting.push({ resolve: resolve, reject: reject }); });
    },
    return: function () { cleanup(); return Promise.resolve({ value: undefined, done: true }); },
    throw: function (err) { onError(err); return Promise.reject(err); }
  };
  it[Symbol.asyncIterator] = function () { return this; };
  return it;
};

lib.events = EventEmitter;
})
