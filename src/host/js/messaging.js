// EventTarget / Event / MessageEvent and MessageChannel / MessagePort /
// BroadcastChannel for the kataan host runtime (ROADMAP §4.3), written
// against the DOM and HTML Living Standards, with Node's additions on
// MessagePort (EventEmitter-style `on` / `once` / `off`, `ref` / `unref`,
// listeners that start and ref a port). The transport (a registry of ports
// shared by every thread, structured clones) is src/host/messaging.rs, whose
// primitives this factory takes. Each global is defined only when absent.
(function (h) {
  'use strict';
  var g = globalThis;
  var hasOwn = Object.prototype.hasOwnProperty;
  function define(name, value) {
    // (A global the script defined before a deferred install keeps its own
    // value: src/host/lazy.rs.)
    if (hasOwn.call(g, name)) return;
    Object.defineProperty(g, name, { value: value, writable: true, configurable: true });
  }
  function tag(cls, name) {
    Object.defineProperty(cls.prototype, Symbol.toStringTag, { value: name, configurable: true });
  }
  function domError(msg, name) {
    return new g.DOMException(msg, name);
  }
  function now() {
    return g.performance && typeof g.performance.now === 'function' ? g.performance.now() : Date.now();
  }

  // ---------------------------------------------------------------- Event
  var EV = new WeakMap();
  function ev(e) {
    var s = EV.get(e);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  }
  class Event {
    constructor(type, init) {
      if (arguments.length === 0) throw new TypeError("The \"type\" argument must be specified");
      init = init == null ? {} : init;
      EV.set(this, {
        type: String(type), bubbles: !!init.bubbles, cancelable: !!init.cancelable,
        composed: !!init.composed, defaultPrevented: false, target: null,
        currentTarget: null, phase: 0, stop: false, stopNow: false, passive: false,
        dispatching: false, trusted: false, timeStamp: now()
      });
    }
    get type() { return ev(this).type; }
    get bubbles() { return ev(this).bubbles; }
    get cancelable() { return ev(this).cancelable; }
    get composed() { return ev(this).composed; }
    get defaultPrevented() { return ev(this).defaultPrevented; }
    get target() { return ev(this).target; }
    get currentTarget() { return ev(this).currentTarget; }
    get srcElement() { return ev(this).target; }
    get eventPhase() { return ev(this).phase; }
    get isTrusted() { return ev(this).trusted; }
    get timeStamp() { return ev(this).timeStamp; }
    get returnValue() { return !ev(this).defaultPrevented; }
    set returnValue(v) { if (!v) this.preventDefault(); }
    get cancelBubble() { return ev(this).stop; }
    set cancelBubble(v) { if (v) ev(this).stop = true; }
    composedPath() {
      var s = ev(this);
      return s.dispatching && s.currentTarget ? [s.currentTarget] : [];
    }
    preventDefault() {
      var s = ev(this);
      if (s.cancelable && !s.passive) s.defaultPrevented = true;
    }
    stopPropagation() { ev(this).stop = true; }
    stopImmediatePropagation() { var s = ev(this); s.stop = true; s.stopNow = true; }
  }
  var PHASES = ['NONE', 'CAPTURING_PHASE', 'AT_TARGET', 'BUBBLING_PHASE'];
  for (var pi = 0; pi < PHASES.length; pi++) {
    Object.defineProperty(Event, PHASES[pi], { value: pi, enumerable: true });
    Object.defineProperty(Event.prototype, PHASES[pi], { value: pi, enumerable: true });
  }
  tag(Event, 'Event');

  class MessageEvent extends Event {
    constructor(type, init) {
      if (arguments.length === 0) throw new TypeError("The \"type\" argument must be specified");
      super(type, init);
      init = init == null ? {} : init;
      var s = ev(this);
      s.data = init.data === undefined ? null : init.data;
      s.origin = init.origin === undefined ? '' : String(init.origin);
      s.lastEventId = init.lastEventId === undefined ? '' : String(init.lastEventId);
      s.source = init.source === undefined ? null : init.source;
      s.ports = Object.freeze(init.ports === undefined ? [] : Array.from(init.ports));
    }
    get data() { return ev(this).data; }
    get origin() { return ev(this).origin; }
    get lastEventId() { return ev(this).lastEventId; }
    get source() { return ev(this).source; }
    get ports() { return ev(this).ports; }
  }
  tag(MessageEvent, 'MessageEvent');

  // ---------------------------------------------------------- EventTarget
  var LISTENERS = new WeakMap();
  // Subclass hooks: called with (target, type, count) after a listener is
  // added or removed.
  var kAdded = Symbol('added'), kRemoved = Symbol('removed');
  function listOf(t, type, make) {
    var m = LISTENERS.get(t);
    if (!m) {
      if (!make) return null;
      m = new Map();
      LISTENERS.set(t, m);
    }
    var l = m.get(type);
    if (!l && make) { l = []; m.set(type, l); }
    return l || null;
  }
  function flatten(opts) {
    if (typeof opts === 'boolean') return { capture: opts };
    if (opts == null) return { capture: false };
    return {
      capture: !!opts.capture, once: !!opts.once, passive: !!opts.passive,
      signal: opts.signal
    };
  }
  function removeEntry(t, type, entry) {
    var l = listOf(t, type, false);
    if (!l) return;
    var i = l.indexOf(entry);
    if (i < 0) return;
    entry.removed = true;
    l.splice(i, 1);
    if (typeof t[kRemoved] === 'function') t[kRemoved](type, l.length);
  }
  class EventTarget {
    constructor() { LISTENERS.set(this, new Map()); }
    addEventListener(type, callback, options) {
      if (arguments.length < 2) throw new TypeError('The "type" and "listener" arguments must be specified');
      if (callback == null) return;
      if (typeof callback !== 'function' && typeof callback !== 'object') {
        throw new TypeError('The "listener" argument must be an instance of EventListener.');
      }
      var o = flatten(options);
      type = String(type);
      if (o.signal && o.signal.aborted) return;
      var l = listOf(this, type, true);
      for (var i = 0; i < l.length; i++) {
        if (l[i].callback === callback && l[i].capture === o.capture) return;
      }
      var entry = { callback: callback, capture: o.capture, once: !!o.once, passive: !!o.passive, removed: false };
      l.push(entry);
      if (o.signal) {
        var self = this;
        o.signal.addEventListener('abort', function () { removeEntry(self, type, entry); }, { once: true });
      }
      if (typeof this[kAdded] === 'function') this[kAdded](type, l.length);
    }
    removeEventListener(type, callback, options) {
      var o = flatten(options);
      var l = listOf(this, String(type), false);
      if (!l) return;
      for (var i = 0; i < l.length; i++) {
        if (l[i].callback === callback && l[i].capture === o.capture) {
          removeEntry(this, String(type), l[i]);
          return;
        }
      }
    }
    dispatchEvent(event) {
      var s = EV.get(event);
      if (!s) throw new TypeError('The "event" argument must be an instance of Event.');
      if (s.dispatching) throw domError('The event is already being dispatched.', 'InvalidStateError');
      s.dispatching = true;
      s.target = this;
      s.currentTarget = this;
      s.phase = 2;
      var l = listOf(this, s.type, false);
      var list = l ? l.slice() : [];
      for (var i = 0; i < list.length; i++) {
        var e = list[i];
        if (e.removed) continue;
        if (e.once) removeEntry(this, s.type, e);
        s.passive = e.passive;
        try {
          if (typeof e.callback === 'function') e.callback.call(this, event);
          else if (e.callback && typeof e.callback.handleEvent === 'function') e.callback.handleEvent(event);
        } catch (err) {
          reportError(err);
        }
        s.passive = false;
        if (s.stopNow) break;
      }
      s.dispatching = false;
      s.currentTarget = null;
      s.phase = 0;
      return !s.defaultPrevented;
    }
  }
  tag(EventTarget, 'EventTarget');
  // A listener's throw is reported, not propagated (as an uncaught
  // exception, after the dispatch).
  function reportError(err) {
    if (typeof g.queueMicrotask === 'function') g.queueMicrotask(function () { throw err; });
  }

  // `on<type>` event handler attributes.
  function handlerAttribute(proto, type, onSet) {
    var HANDLERS = new WeakMap();
    Object.defineProperty(proto, 'on' + type, {
      configurable: true, enumerable: true,
      get: function () { var e = HANDLERS.get(this); return e ? e.fn : null; },
      set: function (fn) {
        var old = HANDLERS.get(this);
        if (old) { this.removeEventListener(type, old.listener); HANDLERS.delete(this); }
        if (typeof fn === 'function' || (fn !== null && typeof fn === 'object')) {
          var entry = { fn: fn, listener: function (e) { return typeof fn === 'function' ? fn.call(this, e) : undefined; } };
          HANDLERS.set(this, entry);
          this.addEventListener(type, entry.listener);
        }
        if (onSet) onSet(this, fn);
      }
    });
  }

  // Node's EventEmitter-style methods on an EventTarget (NodeEventTarget):
  // a `message` listener gets the message itself.
  var EMITTED = new WeakMap();
  function nodeStyle(proto) {
    function wrap(self, type, fn, once) {
      var m = EMITTED.get(self);
      if (!m) { m = []; EMITTED.set(self, m); }
      var w = function (e) {
        if (once) self.off(type, fn);
        var arg = (type === 'message' || type === 'messageerror') && e instanceof MessageEvent ? e.data : e;
        return fn.call(self, arg);
      };
      m.push({ type: type, fn: fn, w: w });
      return w;
    }
    proto.on = proto.addListener = function on(type, fn) {
      this.addEventListener(type, wrap(this, String(type), fn, false));
      return this;
    };
    proto.once = function once(type, fn) {
      this.addEventListener(type, wrap(this, String(type), fn, true));
      return this;
    };
    proto.off = proto.removeListener = function off(type, fn) {
      var m = EMITTED.get(this);
      type = String(type);
      if (m) {
        for (var i = 0; i < m.length; i++) {
          if (m[i].type === type && m[i].fn === fn) {
            var w = m[i].w;
            m.splice(i, 1);
            this.removeEventListener(type, w);
            break;
          }
        }
      }
      return this;
    };
    proto.removeAllListeners = function removeAllListeners(type) {
      var m = LISTENERS.get(this);
      if (!m) return this;
      var types = type === undefined ? Array.from(m.keys()) : [String(type)];
      for (var i = 0; i < types.length; i++) {
        var l = (m.get(types[i]) || []).slice();
        for (var j = 0; j < l.length; j++) removeEntry(this, types[i], l[j]);
      }
      var em = EMITTED.get(this);
      if (em) EMITTED.set(this, em.filter(function (x) { return type !== undefined && x.type !== String(type); }));
      return this;
    };
    proto.emit = function emit(type, arg) {
      var e = arg instanceof Event ? arg : new MessageEvent(String(type), { data: arg });
      return this.dispatchEvent(e);
    };
    proto.listenerCount = function listenerCount(type) {
      var l = listOf(this, String(type), false);
      return l ? l.length : 0;
    };
    proto.eventNames = function eventNames() {
      var m = LISTENERS.get(this);
      var out = [];
      if (m) m.forEach(function (l, k) { if (l.length) out.push(k); });
      return out;
    };
    proto.setMaxListeners = function setMaxListeners() { return this; };
    proto.getMaxListeners = function getMaxListeners() { return Infinity; };
  }

  // ----------------------------------------------------------- MessagePort
  var PORT = new WeakMap();   // port -> state
  var BY_ID = new Map();      // id -> port (ports that may get events here)
  var CONSTRUCTING = false;
  function portState(p) {
    var s = PORT.get(p);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  }
  function makePort(id) {
    CONSTRUCTING = true;
    var p;
    try { p = new MessagePort(); } finally { CONSTRUCTING = false; }
    h.cloneTag(p, "MessagePort");
    PORT.set(p, { id: id, closed: false, detached: false, started: false, listeners: 0, refed: true, active: false });
    BY_ID.set(id, p);
    return p;
  }
  function syncRef(p) {
    var s = PORT.get(p);
    var want = !s.closed && !s.detached && s.refed && s.listeners > 0;
    if (want !== s.active) { s.active = want; h.portRef(s.id, want); }
  }
  function transferList(t) {
    if (t === undefined || t === null) return undefined;
    if (typeof t === 'object' && !Array.isArray(t) && typeof t[Symbol.iterator] !== 'function') {
      return t.transfer === undefined ? undefined : t.transfer;
    }
    return t;
  }
  function closeLocally(p) {
    var s = PORT.get(p);
    if (!s || s.closed) return;
    s.closed = true;
    syncRef(p);
    BY_ID.delete(s.id);
  }
  class MessagePort extends EventTarget {
    constructor() {
      if (!CONSTRUCTING) throw new TypeError('Constructor cannot be called');
      super();
    }
    postMessage(message, transfer) {
      var s = portState(this);
      if (arguments.length === 0) {
        var e = new TypeError('The "message" argument must be specified');
        e.code = 'ERR_MISSING_ARGS';
        throw e;
      }
      var list = transferList(transfer);
      if (list !== undefined && list !== null) {
        var arr = Array.from(list);
        if (arr.indexOf(this) >= 0) throw domError('Transfer list contains source port', 'DataCloneError');
        list = arr;
      }
      if (s.closed || s.detached) {
        // (Still serialized: a DataCloneError is thrown either way.)
        h.portPost(-1, message, list);
        return;
      }
      h.portPost(s.id, message, list);
    }
    start() {
      var s = portState(this);
      if (s.started || s.closed || s.detached) return;
      s.started = true;
      h.portStart(s.id);
    }
    close() {
      var s = portState(this);
      if (s.closed) return;
      var detached = s.detached;
      closeLocally(this);
      if (detached) return;
      h.portClose(s.id);
      var self = this;
      g.process && g.process.nextTick
        ? g.process.nextTick(function () { self.dispatchEvent(new Event('close')); })
        : g.queueMicrotask(function () { self.dispatchEvent(new Event('close')); });
    }
    ref() { var s = portState(this); s.refed = true; syncRef(this); return this; }
    unref() { var s = portState(this); s.refed = false; syncRef(this); return this; }
    hasRef() { var s = portState(this); return s.active; }
    [kAdded](type, n) {
      if (type !== 'message' && type !== 'messageerror') return;
      var s = PORT.get(this);
      s.listeners++;
      if (s.listeners === 1) { s.refed = true; this.start(); }
      syncRef(this);
    }
    [kRemoved](type, n) {
      if (type !== 'message' && type !== 'messageerror') return;
      var s = PORT.get(this);
      s.listeners = Math.max(0, s.listeners - 1);
      syncRef(this);
    }
  }
  handlerAttribute(MessagePort.prototype, 'message');
  handlerAttribute(MessagePort.prototype, 'messageerror');
  nodeStyle(MessagePort.prototype);
  tag(MessagePort, 'MessagePort');

  class MessageChannel {
    constructor() {
      var ids = h.portPair();
      var p1 = makePort(ids[0]), p2 = makePort(ids[1]);
      Object.defineProperty(this, 'port1', { value: p1, enumerable: true, configurable: true });
      Object.defineProperty(this, 'port2', { value: p2, enumerable: true, configurable: true });
    }
  }
  tag(MessageChannel, 'MessageChannel');

  // ------------------------------------------------------ BroadcastChannel
  var BC = new WeakMap();
  var BC_BY_ID = new Map();
  function bcState(b) {
    var s = BC.get(b);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  }
  function bcSync(b) {
    var s = BC.get(b);
    var want = !s.closed && s.refed && s.listeners > 0;
    if (want !== s.active) { s.active = want; h.portRef(s.id, want); }
  }
  class BroadcastChannel extends EventTarget {
    constructor(name) {
      if (arguments.length === 0) throw new TypeError('The "name" argument must be specified');
      super();
      var id = h.bcOpen(String(name));
      BC.set(this, { id: id, name: String(name), closed: false, refed: true, listeners: 0, active: false });
      BC_BY_ID.set(id, this);
    }
    get name() { return bcState(this).name; }
    postMessage(message) {
      var s = bcState(this);
      if (arguments.length === 0) {
        var e = new TypeError('The "message" argument must be specified');
        e.code = 'ERR_MISSING_ARGS';
        throw e;
      }
      if (s.closed) throw domError('BroadcastChannel is closed.', 'InvalidStateError');
      h.bcPost(s.id, message);
    }
    close() {
      var s = bcState(this);
      if (s.closed) return;
      s.closed = true;
      bcSync(this);
      BC_BY_ID.delete(s.id);
      h.bcClose(s.id);
    }
    ref() { var s = bcState(this); s.refed = true; bcSync(this); return this; }
    unref() { var s = bcState(this); s.refed = false; bcSync(this); return this; }
    [kAdded](type) {
      if (type !== 'message' && type !== 'messageerror') return;
      BC.get(this).listeners++;
      bcSync(this);
    }
    [kRemoved](type) {
      if (type !== 'message' && type !== 'messageerror') return;
      var s = BC.get(this);
      s.listeners = Math.max(0, s.listeners - 1);
      bcSync(this);
    }
  }
  handlerAttribute(BroadcastChannel.prototype, 'message');
  handlerAttribute(BroadcastChannel.prototype, 'messageerror');
  tag(BroadcastChannel, 'BroadcastChannel');

  // ------------------------------------------------------------- delivery
  h.hubInit(function (kind, id, value) {
    var target = BY_ID.get(id) || BC_BY_ID.get(id);
    if (!target) return;
    if (kind === 'close') {
      closeLocally(target);
      target.dispatchEvent(new Event('close'));
      return;
    }
    var ports = [];
    collectPorts(value, ports, 0);
    target.dispatchEvent(new MessageEvent(kind, { data: value, ports: ports }));
  });
  // The ports a message carried (MessageEvent.ports): those at the top level
  // of the value or of an array or plain object in it.
  function collectPorts(v, out, depth) {
    if (v === null || typeof v !== 'object' || depth > 2) return;
    if (PORT.has(v)) { if (out.indexOf(v) < 0) out.push(v); return; }
    if (Array.isArray(v)) { for (var i = 0; i < v.length; i++) collectPorts(v[i], out, depth + 1); return; }
    if (Object.getPrototypeOf(v) === Object.prototype) {
      var ks = Object.keys(v);
      for (var j = 0; j < ks.length; j++) collectPorts(v[ks[j]], out, depth + 1);
    }
  }

  // The clone steps of a port: transferable, never serializable.
  h.cloneRegister('MessagePort', function (port, forTransfer) {
    var s = portState(port);
    if (!forTransfer) {
      throw domError('Object that needs transfer was found in message but not listed in transferList', 'DataCloneError');
    }
    if (s.detached || s.closed) throw domError('MessagePort in transfer list is already detached', 'DataCloneError');
    s.detached = true;
    syncRef(port);
    BY_ID.delete(s.id);
    h.portDetach(s.id);
    return s.id;
  }, function (id) {
    h.portAdopt(id);
    return makePort(id);
  });

  define('Event', Event);
  define('EventTarget', EventTarget);
  define('MessageEvent', MessageEvent);
  define('MessagePort', MessagePort);
  define('MessageChannel', MessageChannel);
  define('BroadcastChannel', BroadcastChannel);

  // For worker_threads (src/host/js/worker_threads.js).
  Object.defineProperty(g, Symbol.for('kataan.messaging'), {
    value: {
      makePort: makePort,
      portId: function (p) { return portState(p).id; },
      isPort: function (p) { return PORT.has(p); },
      receive: function (p) {
        var s = portState(p);
        if (s.closed || s.detached) return undefined;
        var r = h.portReceive(s.id);
        return r === undefined ? undefined : { message: r[0] };
      },
      markUntransferable: h.markUntransferable,
      isUntransferable: h.isUntransferable,
      nodeStyle: nodeStyle
    },
    configurable: true
  });
})
