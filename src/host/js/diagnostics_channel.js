// node:diagnostics_channel (ROADMAP §4.5): named channels, their stores
// (`bindStore` / `runStores`, over node:async_hooks' AsyncLocalStorage) and
// tracing channels. Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var apply = Reflect.apply;
var defineProperty = Object.defineProperty;
var getPrototypeOf = Object.getPrototypeOf;
var setPrototypeOf = Object.setPrototypeOf;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  defineProperty(e, "code", { value: code, writable: true, configurable: true, enumerable: true });
  return e;
}
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + (v.name || "anonymous");
  if (typeof v === "object") {
    var c = v.constructor;
    return c && c.name ? "an instance of " + c.name : "an instance of Object";
  }
  var shown = typeof v === "string" ? "'" + v + "'" : typeof v === "symbol" ? v.toString() : String(v);
  return "type " + typeof v + " (" + shown + ")";
}
function validateFunction(fn, name) {
  if (typeof fn !== "function") {
    throw codeError(TypeError, "The \"" + name + "\" argument must be of type function. Received " + describe(fn), "ERR_INVALID_ARG_TYPE");
  }
}
// A throw from a subscriber or a store transform is reported as uncaught
// on the next tick; publishing carries on.
function reportLater(err) {
  g.process.nextTick(function () { throw err; });
}

// A channel with no subscriber and no store is a `Channel`; one with either
// is switched to `ActiveChannel`'s prototype (and back once both are gone),
// so publishing on an idle channel costs one empty call.
class Channel {
  constructor(name) {
    this._subscribers = undefined;
    this._stores = undefined;
    this.name = name;
  }
  static [Symbol.hasInstance](v) {
    if (v === null || (typeof v !== "object" && typeof v !== "function")) return false;
    var p = getPrototypeOf(v);
    return p === Channel.prototype || p === ActiveChannel.prototype;
  }
  subscribe(subscription) {
    validateFunction(subscription, "subscription");
    activate(this);
    this.subscribe(subscription);
  }
  unsubscribe() { return false; }
  bindStore(store, transform) {
    activate(this);
    this.bindStore(store, transform);
  }
  unbindStore() { return false; }
  get hasSubscribers() { return false; }
  publish() {}
  runStores(data, fn, thisArg) {
    var args = [];
    for (var i = 3; i < arguments.length; i++) args.push(arguments[i]);
    return apply(fn, thisArg, args);
  }
}

class ActiveChannel {
  subscribe(subscription) {
    validateFunction(subscription, "subscription");
    // (Copied on write: a publish in progress keeps its list.)
    this._subscribers = this._subscribers.concat([subscription]);
  }
  unsubscribe(subscription) {
    var i = this._subscribers.indexOf(subscription);
    if (i < 0) return false;
    var next = this._subscribers.slice();
    next.splice(i, 1);
    this._subscribers = next;
    deactivateIfIdle(this);
    return true;
  }
  bindStore(store, transform) {
    var next = new Map(this._stores);
    next.set(store, transform);
    this._stores = next;
  }
  unbindStore(store) {
    if (!this._stores.has(store)) return false;
    var next = new Map(this._stores);
    next.delete(store);
    this._stores = next;
    deactivateIfIdle(this);
    return true;
  }
  get hasSubscribers() { return true; }
  publish(data) {
    var subs = this._subscribers;
    for (var i = 0; i < subs.length; i++) {
      try {
        subs[i](data, this.name);
      } catch (err) {
        reportLater(err);
      }
    }
  }
  runStores(data, fn, thisArg) {
    var args = [];
    for (var i = 3; i < arguments.length; i++) args.push(arguments[i]);
    var self = this;
    var run = function () {
      self.publish(data);
      return apply(fn, thisArg, args);
    };
    this._stores.forEach(function (transform, store) {
      run = enterStore(store, data, run, transform);
    });
    return run();
  }
}

function enterStore(store, data, next, transform) {
  return function () {
    var value = data;
    if (typeof transform === "function") {
      try {
        value = transform(data);
      } catch (err) {
        reportLater(err);
        return next();
      }
    }
    return store.run(value, next);
  };
}

function activate(ch) {
  if (getPrototypeOf(ch) === ActiveChannel.prototype) return;
  ch._subscribers = [];
  ch._stores = new Map();
  setPrototypeOf(ch, ActiveChannel.prototype);
}

function deactivateIfIdle(ch) {
  if (ch._subscribers.length > 0 || ch._stores.size > 0) return;
  ch._subscribers = undefined;
  ch._stores = undefined;
  setPrototypeOf(ch, Channel.prototype);
}

var channels = new Map();

function validateName(name, what) {
  if (typeof name !== "string" && typeof name !== "symbol") {
    throw codeError(TypeError, "The \"" + what + "\" argument must be one of type string or symbol. Received " + describe(name), "ERR_INVALID_ARG_TYPE");
  }
}

function channel(name) {
  var ch = channels.get(name);
  if (ch !== undefined) return ch;
  validateName(name, "channel");
  ch = new Channel(name);
  channels.set(name, ch);
  return ch;
}

function hasSubscribers(name) {
  var ch = channels.get(name);
  return ch !== undefined && ch.hasSubscribers;
}

function subscribe(name, subscription) {
  channel(name).subscribe(subscription);
}

function unsubscribe(name, subscription) {
  var ch = channels.get(name);
  return ch !== undefined && ch.unsubscribe(subscription);
}

// ---- tracing channels ------------------------------------------------------

var TRACE_EVENTS = ["start", "end", "asyncStart", "asyncEnd", "error"];

class TracingChannel {
  constructor(nameOrChannels) {
    var self = this;
    if (typeof nameOrChannels === "string") {
      TRACE_EVENTS.forEach(function (ev) {
        defineProperty(self, ev, { value: channel("tracing:" + nameOrChannels + ":" + ev), configurable: true, writable: true });
      });
    } else if (nameOrChannels !== null && typeof nameOrChannels === "object") {
      TRACE_EVENTS.forEach(function (ev) {
        var ch = nameOrChannels[ev];
        if (!(ch instanceof Channel)) {
          throw codeError(TypeError, "The \"nameOrChannels." + ev + "\" property must be an instance of Channel. Received " + describe(ch), "ERR_INVALID_ARG_TYPE");
        }
        defineProperty(self, ev, { value: ch, configurable: true, writable: true });
      });
    } else {
      throw codeError(TypeError, "The \"nameOrChannels\" argument must be of type string or an instance of TracingChannel or Object. Received " + describe(nameOrChannels), "ERR_INVALID_ARG_TYPE");
    }
  }
  get hasSubscribers() {
    return this.start.hasSubscribers || this.end.hasSubscribers ||
      this.asyncStart.hasSubscribers || this.asyncEnd.hasSubscribers ||
      this.error.hasSubscribers;
  }
  subscribe(handlers) {
    for (var i = 0; i < TRACE_EVENTS.length; i++) {
      var ev = TRACE_EVENTS[i];
      if (handlers[ev]) this[ev].subscribe(handlers[ev]);
    }
  }
  unsubscribe(handlers) {
    var done = true;
    for (var i = 0; i < TRACE_EVENTS.length; i++) {
      var ev = TRACE_EVENTS[i];
      if (!handlers[ev]) continue;
      if (!this[ev].unsubscribe(handlers[ev])) done = false;
    }
    return done;
  }
  traceSync(fn, context, thisArg) {
    var args = [];
    for (var i = 3; i < arguments.length; i++) args.push(arguments[i]);
    if (!this.hasSubscribers) return apply(fn, thisArg, args);
    if (context === undefined) context = {};
    var end = this.end, error = this.error;
    return this.start.runStores(context, function () {
      try {
        var result = apply(fn, thisArg, args);
        context.result = result;
        return result;
      } catch (err) {
        context.error = err;
        error.publish(context);
        throw err;
      } finally {
        end.publish(context);
      }
    });
  }
  tracePromise(fn, context, thisArg) {
    var args = [];
    for (var i = 3; i < arguments.length; i++) args.push(arguments[i]);
    if (!this.hasSubscribers) return apply(fn, thisArg, args);
    if (context === undefined) context = {};
    var end = this.end, error = this.error, asyncStart = this.asyncStart, asyncEnd = this.asyncEnd;
    var onFulfilled = function (result) {
      context.result = result;
      asyncStart.publish(context);
      asyncEnd.publish(context);
      return result;
    };
    var onRejected = function (err) {
      context.error = err;
      error.publish(context);
      asyncStart.publish(context);
      asyncEnd.publish(context);
      return Promise.reject(err);
    };
    return this.start.runStores(context, function () {
      try {
        var p = apply(fn, thisArg, args);
        if (!(p instanceof Promise)) p = Promise.resolve(p);
        return Promise.prototype.then.call(p, onFulfilled, onRejected);
      } catch (err) {
        context.error = err;
        error.publish(context);
        throw err;
      } finally {
        end.publish(context);
      }
    });
  }
  traceCallback(fn, position, context, thisArg) {
    var args = [];
    for (var i = 4; i < arguments.length; i++) args.push(arguments[i]);
    if (!this.hasSubscribers) return apply(fn, thisArg, args);
    if (position === undefined) position = -1;
    if (context === undefined) context = {};
    var end = this.end, error = this.error, asyncStart = this.asyncStart, asyncEnd = this.asyncEnd;
    var at = position < 0 ? args.length + position : position;
    var callback = args[at];
    validateFunction(callback, "callback");
    args.splice(at, 1, function wrappedCallback(err, res) {
      if (err) {
        context.error = err;
        error.publish(context);
      } else {
        context.result = res;
      }
      var self = this, cbArgs = arguments;
      return asyncStart.runStores(context, function () {
        try {
          return apply(callback, self, cbArgs);
        } finally {
          asyncEnd.publish(context);
        }
      });
    });
    return this.start.runStores(context, function () {
      try {
        return apply(fn, thisArg, args);
      } catch (err) {
        context.error = err;
        error.publish(context);
        throw err;
      } finally {
        end.publish(context);
      }
    });
  }
}

function tracingChannel(nameOrChannels) {
  return new TracingChannel(nameOrChannels);
}

return {
  channel: channel,
  hasSubscribers: hasSubscribers,
  subscribe: subscribe,
  tracingChannel: tracingChannel,
  unsubscribe: unsubscribe,
  Channel: Channel
};
})
