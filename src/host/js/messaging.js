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
  // WebIDL members are enumerable: the named own members of `proto` (all
  // but `constructor` when `names` is absent).
  function idl(proto, names) {
    var keys = names || Object.getOwnPropertyNames(proto);
    for (var i = 0; i < keys.length; i++) {
      if (keys[i] === 'constructor') continue;
      var d = Object.getOwnPropertyDescriptor(proto, keys[i]);
      if (!d) continue;
      d.enumerable = true;
      Object.defineProperty(proto, keys[i], d);
    }
  }
  function setLength(fn, n) {
    Object.defineProperty(fn, 'length', { value: n, configurable: true });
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
    // (Legacy: re-initializes an event that is not being dispatched.)
    initEvent(type, bubbles, cancelable) {
      if (arguments.length === 0) throw new TypeError('The "type" argument must be specified');
      var s = ev(this);
      if (s.dispatching) return;
      s.type = String(type);
      s.bubbles = !!bubbles;
      s.cancelable = !!cancelable;
    }
  }
  setLength(Event, 1);
  setLength(Event.prototype.initEvent, 1);
  var PHASES = ['NONE', 'CAPTURING_PHASE', 'AT_TARGET', 'BUBBLING_PHASE'];
  for (var pi = 0; pi < PHASES.length; pi++) {
    Object.defineProperty(Event, PHASES[pi], { value: pi, enumerable: true });
  }
  idl(Event.prototype);
  tag(Event, 'Event');

  class CustomEvent extends Event {
    constructor(type, init) {
      if (arguments.length === 0) throw new TypeError('The "type" argument must be specified');
      super(type, init);
      ev(this).detail = init == null || init.detail === undefined ? null : init.detail;
    }
    get detail() { return ev(this).detail; }
  }
  setLength(CustomEvent, 1);
  idl(CustomEvent.prototype);
  tag(CustomEvent, 'CustomEvent');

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
    // (Legacy.)
    initMessageEvent(type, bubbles, cancelable, data, origin, lastEventId, source, ports) {
      if (arguments.length === 0) throw new TypeError('The "type" argument must be specified');
      var s = ev(this);
      if (s.dispatching) return;
      this.initEvent(type, bubbles, cancelable);
      s.data = data === undefined ? null : data;
      s.origin = origin === undefined ? '' : String(origin);
      s.lastEventId = lastEventId === undefined ? '' : String(lastEventId);
      s.source = source === undefined ? null : source;
      s.ports = Object.freeze(ports === undefined ? [] : Array.from(ports));
    }
  }
  setLength(MessageEvent, 1);
  setLength(MessageEvent.prototype.initMessageEvent, 1);
  idl(MessageEvent.prototype);
  tag(MessageEvent, 'MessageEvent');

  // ---------------------------------------------------------- EventTarget
  var LISTENERS = new WeakMap();
  // Subclass hooks: told (target, type, +1 / -1) after a listener is added
  // or removed (ports and channels count their message listeners).
  function listenersChanged(t, type, delta) {
    if (type !== 'message' && type !== 'messageerror') return;
    if (PORT.has(t)) portListeners(t, delta);
    else if (BC.has(t)) bcListeners(t, delta);
  }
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
    listenersChanged(t, type, -1);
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
      listenersChanged(this, type, 1);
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
  setLength(EventTarget.prototype.addEventListener, 2);
  setLength(EventTarget.prototype.removeEventListener, 2);
  idl(EventTarget.prototype);
  tag(EventTarget, 'EventTarget');
  Object.defineProperty(EventTarget, Symbol.for('nodejs.event_target'),
    { value: true, writable: true, enumerable: true, configurable: true });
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

  // Node's EventEmitter-style methods on an EventTarget (NodeEventTarget,
  // MessagePort's base): a `message` listener gets the message itself.
  var EMITTED = new WeakMap();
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
  function offImpl(self, type, fn) {
    var m = EMITTED.get(self);
    type = String(type);
    if (m) {
      for (var i = 0; i < m.length; i++) {
        if (m[i].type === type && m[i].fn === fn) {
          var w = m[i].w;
          m.splice(i, 1);
          self.removeEventListener(type, w);
          break;
        }
      }
    }
    return self;
  }
  class NodeEventTarget extends EventTarget {
    setMaxListeners(n) { return this; }
    getMaxListeners() { return Infinity; }
    eventNames() {
      var m = LISTENERS.get(this);
      var out = [];
      if (m) m.forEach(function (l, k) { if (l.length) out.push(k); });
      return out;
    }
    listenerCount(type) {
      var l = listOf(this, String(type), false);
      return l ? l.length : 0;
    }
    off(type, listener, options) { return offImpl(this, type, listener); }
    removeListener(type, listener, options) { return offImpl(this, type, listener); }
    on(type, listener) {
      this.addEventListener(type, wrap(this, String(type), listener, false));
      return this;
    }
    addListener(type, listener) {
      this.addEventListener(type, wrap(this, String(type), listener, false));
      return this;
    }
    emit(type, arg) {
      var e = arg instanceof Event ? arg : new MessageEvent(String(type), { data: arg });
      return this.dispatchEvent(e);
    }
    once(type, listener) {
      this.addEventListener(type, wrap(this, String(type), listener, true));
      return this;
    }
    removeAllListeners(type) {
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
    }
  }
  idl(NodeEventTarget.prototype);

  // ----------------------------------------------------------- MessagePort
  var PORT = new WeakMap();   // port -> state
  var BY_ID = new Map();      // id -> port (ports that may get events here)
  function portState(p) {
    var s = PORT.get(p);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  }
  function makePort(id) {
    var p = Object.create(MessagePort.prototype);
    LISTENERS.set(p, new Map());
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
  // (A plain function, as Node's: not constructible from script.)
  function MessagePort() {
    var e = new TypeError('Constructor cannot be called');
    e.code = 'ERR_CONSTRUCT_CALL_INVALID';
    throw e;
  }
  Object.setPrototypeOf(MessagePort, NodeEventTarget);
  MessagePort.prototype = Object.create(NodeEventTarget.prototype, {
    constructor: { value: MessagePort, writable: true, configurable: true }
  });
  var portMethods = {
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
    },
    start() {
      var s = portState(this);
      if (s.started || s.closed || s.detached) return;
      s.started = true;
      h.portStart(s.id);
    },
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
    },
    ref() { var s = portState(this); s.refed = true; syncRef(this); return this; },
    unref() { var s = portState(this); s.refed = false; syncRef(this); return this; },
    hasRef() { var s = portState(this); return s.active; }
  };
  setLength(portMethods.postMessage, 0);
  // (Node's are anonymous, `close` declaring one parameter.)
  setLength(portMethods.close, 1);
  Object.defineProperty(portMethods.close, 'name', { value: '', configurable: true });
  Object.defineProperty(portMethods.hasRef, 'name', { value: '', configurable: true });
  Object.keys(portMethods).forEach(function (k) {
    Object.defineProperty(MessagePort.prototype, k,
      { value: portMethods[k], writable: true, enumerable: true, configurable: true });
  });
  function portListeners(p, delta) {
    var s = PORT.get(p);
    if (delta > 0) {
      s.listeners++;
      if (s.listeners === 1) { s.refed = true; p.start(); }
    } else {
      s.listeners = Math.max(0, s.listeners - 1);
    }
    syncRef(p);
  }
  handlerAttribute(MessagePort.prototype, 'message');
  handlerAttribute(MessagePort.prototype, 'messageerror');

  class MessageChannel {
    constructor() {
      var ids = h.portPair();
      var p1 = makePort(ids[0]), p2 = makePort(ids[1]);
      Object.defineProperty(this, 'port1', { value: p1, enumerable: true, configurable: true });
      Object.defineProperty(this, 'port2', { value: p2, enumerable: true, configurable: true });
    }
  }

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
  }
  function bcListeners(b, delta) {
    var s = BC.get(b);
    s.listeners = Math.max(0, s.listeners + delta);
    bcSync(b);
  }
  handlerAttribute(BroadcastChannel.prototype, 'message');
  handlerAttribute(BroadcastChannel.prototype, 'messageerror');
  idl(BroadcastChannel.prototype, ['name', 'postMessage', 'close']);

  // ------------------------------------------------------- util.inspect
  // Node's inspectors: `Name { ...fields }` one level deeper, the bare
  // name below depth 0. (`inspect` is the function `util.inspect` passes.)
  var INSPECT = Symbol.for('nodejs.util.inspect.custom');
  function inspectAs(name, fields, depth, options, inspect) {
    if (depth < 0) return name;
    if (typeof inspect !== 'function') return name;
    var opts = Object.assign({}, options);
    if (options != null && Number.isInteger(options.depth)) opts.depth = options.depth - 1;
    return name + ' ' + inspect(fields, opts);
  }
  function setInspector(proto, method) {
    Object.defineProperty(proto, INSPECT, { value: method, writable: true, configurable: true });
  }
  setInspector(Event.prototype, ({
    [INSPECT](depth, options) {
      var s = ev(this);
      var fields = { type: s.type, defaultPrevented: s.defaultPrevented, cancelable: s.cancelable, timeStamp: s.timeStamp };
      return inspectAs(this.constructor.name, fields, depth, options, arguments[2]);
    }
  })[INSPECT]);
  setInspector(EventTarget.prototype, ({
    [INSPECT](depth, options) {
      if (!(this instanceof EventTarget)) {
        var e = new TypeError('Value of "this" must be of type EventTarget');
        e.code = 'ERR_INVALID_THIS';
        throw e;
      }
      return inspectAs(this.constructor.name, {}, depth, options, arguments[2]);
    }
  })[INSPECT]);
  setInspector(BroadcastChannel.prototype, ({
    [INSPECT](depth, options) {
      var s = bcState(this);
      return inspectAs('BroadcastChannel', { name: s.name, active: !s.closed }, depth, options, arguments[2]);
    }
  })[INSPECT]);
  // (A port prints as a copy carrying whether it is open and ref'd.)
  Object.defineProperty(MessagePort.prototype, INSPECT, {
    configurable: true,
    value: ({
      inspect() {
        var s = PORT.get(this);
        if (!s) return this;
        var open = !s.closed && !s.detached;
        return Object.assign({ __proto__: MessagePort.prototype },
          open ? { active: true, refed: s.active } : { active: false }, this);
      }
    }).inspect
  });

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

  // ------------------------------------------------------------ WebSocket
  // The interface only: this build has no WebSocket client, so constructing
  // one throws ERR_METHOD_NOT_IMPLEMENTED (after the argument checks).
  function noSocket() { throw new TypeError('Illegal invocation'); }
  class WebSocket extends EventTarget {
    constructor(url, protocols) {
      if (arguments.length === 0) {
        throw new TypeError('WebSocket constructor: 1 argument required, but 0 found.');
      }
      var e = new Error('The WebSocket client is not implemented');
      e.code = 'ERR_METHOD_NOT_IMPLEMENTED';
      throw e;
    }
    close(code, reason) { noSocket(); }
    send(data) { noSocket(); }
    get readyState() { return noSocket(); }
    get bufferedAmount() { return noSocket(); }
    get url() { return noSocket(); }
    get extensions() { return noSocket(); }
    get protocol() { return noSocket(); }
    get onopen() { return noSocket(); }
    set onopen(v) { noSocket(); }
    get onerror() { return noSocket(); }
    set onerror(v) { noSocket(); }
    get onclose() { return noSocket(); }
    set onclose(v) { noSocket(); }
    get onmessage() { return noSocket(); }
    set onmessage(v) { noSocket(); }
    get binaryType() { return noSocket(); }
    set binaryType(v) { noSocket(); }
  }
  setLength(WebSocket, 1);
  setLength(WebSocket.prototype.close, 0);
  idl(WebSocket.prototype);
  ['CONNECTING', 'OPEN', 'CLOSING', 'CLOSED'].forEach(function (k, i) {
    Object.defineProperty(WebSocket, k, { value: i, enumerable: true });
    Object.defineProperty(WebSocket.prototype, k, { value: i, enumerable: true });
  });
  tag(WebSocket, 'WebSocket');

  // ------------------------------------------------------------ Navigator
  var NAV_TOKEN = {};
  var navLanguage, navLanguages;
  class Navigator {
    constructor(token) {
      if (token !== NAV_TOKEN) {
        var e = new TypeError('Illegal constructor');
        e.code = 'ERR_ILLEGAL_CONSTRUCTOR';
        throw e;
      }
    }
    get hardwareConcurrency() { return h.hardwareConcurrency(); }
    get language() {
      if (navLanguage === undefined) {
        var loc;
        try { loc = new Intl.DateTimeFormat().resolvedOptions().locale; } catch (e) { /* no Intl */ }
        navLanguage = typeof loc === 'string' && loc ? loc : 'en-US';
      }
      return navLanguage;
    }
    get languages() {
      if (!navLanguages) navLanguages = Object.freeze([this.language]);
      return navLanguages;
    }
    get platform() {
      var p = g.process, arch = p && p.arch;
      switch (p && p.platform) {
        case 'darwin': return 'MacIntel';
        case 'win32': return 'Win32';
        case 'linux':
          return 'Linux ' + (arch === 'x64' ? 'x86_64' : arch === 'arm64' ? 'aarch64' : arch === 'ia32' ? 'i686' : arch);
        default: return p ? String(p.platform) : '';
      }
    }
    get userAgent() {
      var v = g.process && g.process.version;
      return 'Node.js/' + (typeof v === 'string' ? v.slice(1, v.indexOf('.')) : '22');
    }
  }
  setLength(Navigator, 0);
  idl(Navigator.prototype);
  Object.defineProperty(Navigator, 'prototype', { writable: false });
  var navigator = new Navigator(NAV_TOKEN);

  // `worker_threads.markAsUncloneable`: an object no clone may copy.
  var UNCLONEABLE = 'kataan.Uncloneable';
  h.cloneRegister(UNCLONEABLE, function () {
    throw domError('Cannot clone object of unsupported type.', 'DataCloneError');
  }, function () { return undefined; });

  define('Event', Event);
  define('EventTarget', EventTarget);
  // An `AbortSignal` installed before this (src/host/timers.rs) extends a
  // stand-in named `EventTarget`: it moves onto the real one.
  var AS = g.AbortSignal;
  if (typeof AS === 'function' && g.EventTarget === EventTarget) {
    var base = Object.getPrototypeOf(AS);
    if (base !== EventTarget && typeof base === 'function' && base.name === 'EventTarget') {
      Object.setPrototypeOf(AS, EventTarget);
      Object.setPrototypeOf(AS.prototype, EventTarget.prototype);
    }
  }
  define('MessageEvent', MessageEvent);
  define('CustomEvent', CustomEvent);
  define('MessagePort', MessagePort);
  define('MessageChannel', MessageChannel);
  define('BroadcastChannel', BroadcastChannel);
  define('WebSocket', WebSocket);
  define('Navigator', Navigator);
  if (!hasOwn.call(g, 'navigator')) {
    var navGetter = Object.getOwnPropertyDescriptor({ get navigator() { return navigator; } }, 'navigator').get;
    Object.defineProperty(g, 'navigator', { get: navGetter, enumerable: true, configurable: true });
  }

  // For worker_threads (src/host/js/worker_threads.js): src/host/messaging.rs
  // keeps it where scripts cannot see it.
  return {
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
    markUncloneable: function (o) { h.cloneTag(o, UNCLONEABLE); }
  };
})
