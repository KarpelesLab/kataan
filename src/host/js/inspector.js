// node:inspector and node:inspector/promises.
//
// Kataan has NO debugger: the V8 inspector protocol (Chrome DevTools
// Protocol over WebSocket or an in-process Session) is not implemented.
// The module loads, so code that probes it keeps working, and behaves as
// Node's does while no inspector is active and none can be started:
//   - url() is undefined; close() does nothing;
//   - open() throws ERR_INSPECTOR_NOT_AVAILABLE (there is nothing to open);
//   - waitForDebugger() throws ERR_INSPECTOR_NOT_ACTIVE;
//   - a Session can be made, but connect() throws ERR_INSPECTOR_NOT_AVAILABLE
//     (connectToMainThread(): ERR_INSPECTOR_NOT_WORKER on the main thread,
//     else ERR_INSPECTOR_NOT_AVAILABLE) and post() before a connection
//     throws ERR_INSPECTOR_NOT_CONNECTED (rejects with it, in the promise
//     API); disconnect() does nothing;
//   - console is the inspector's console: its methods write only to an
//     inspector frontend, so here they do nothing;
//   - the Network.* event reporters do nothing (no frontend listens).
// (A Node built without the inspector refuses `require('inspector')`
// itself with ERR_INSPECTOR_NOT_AVAILABLE; loading is the friendlier
// choice, and every call that would need the protocol still fails so.)
(function (lib) {
"use strict";
var EE = lib.events;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + (v.name || "anonymous");
  if (typeof v === "object") return v.constructor && v.constructor.name ? "an instance of " + v.constructor.name : "an instance of Object";
  var s = typeof v === "string" ? "'" + (v.length > 28 ? v.slice(0, 25) + "..." : v) + "'" : typeof v === "symbol" ? v.toString() : String(v);
  return "type " + typeof v + " (" + s + ")";
}
function invalidArg(name, type, v) {
  return codeError(TypeError, 'The "' + name + '" argument must be ' + type + ". Received " + describe(v), "ERR_INVALID_ARG_TYPE");
}
function notAvailable() { return codeError(Error, "Inspector is not available", "ERR_INSPECTOR_NOT_AVAILABLE"); }
function notConnected() { return codeError(Error, "Session is not connected", "ERR_INSPECTOR_NOT_CONNECTED"); }

function isMainThread() {
  var wt = lib.worker_threads;
  return !wt || wt.isMainThread !== false;
}

// Checks post()'s arguments as Node does, then fails: never connected.
function checkPost(method, params, callback) {
  if (typeof method !== "string") throw invalidArg("method", "of type string", method);
  if (params !== undefined && params !== null && typeof params !== "object") throw invalidArg("params", "of type object", params);
  if (callback !== undefined && typeof callback !== "function") throw invalidArg("callback", "of type function", callback);
}

// A session with the inspector: an EventEmitter that never connects.
class Session extends EE {
  connect() { throw notAvailable(); }
  connectToMainThread() {
    if (isMainThread()) throw codeError(Error, "Current thread is not a worker", "ERR_INSPECTOR_NOT_WORKER");
    throw notAvailable();
  }
  disconnect() {}
  post(method, params, callback) {
    if (typeof params === "function" && callback === undefined) { callback = params; params = undefined; }
    checkPost(method, params, callback);
    throw notConnected();
  }
}

// node:inspector/promises' Session: post() returns a promise (here, one
// that rejects).
class PromiseSession extends Session {
  post(method, params) {
    var self = this;
    return new Promise(function (resolve) {
      resolve(Session.prototype.post.call(self, method, params));
    });
  }
}
Object.defineProperty(PromiseSession, "name", { value: "Session" });

var noop = function () {};
var consoleNames = ["debug", "error", "info", "log", "warn", "dir", "dirxml", "table", "trace",
  "group", "groupCollapsed", "groupEnd", "clear", "count", "countReset", "assert", "profile",
  "profileEnd", "time", "timeLog", "timeEnd", "timeStamp", "context"];
var inspectorConsole = {};
consoleNames.forEach(function (n) {
  var f = function () {};
  Object.defineProperty(f, "name", { value: n });
  inspectorConsole[n] = f;
});

var Network = {
  requestWillBeSent: noop,
  responseReceived: noop,
  loadingFinished: noop,
  loadingFailed: noop
};

function open(port, host, wait) {
  if (port !== undefined && port !== null && typeof port !== "number" && typeof port !== "string") {
    throw invalidArg("port", "of type number or string", port);
  }
  void host; void wait;
  throw notAvailable();
}
function close() {}
function url() { return undefined; }
function waitForDebugger() {
  throw codeError(Error, "Inspector is not active", "ERR_INSPECTOR_NOT_ACTIVE");
}

function api(Session) {
  return {
    open: open,
    close: close,
    url: url,
    waitForDebugger: waitForDebugger,
    console: inspectorConsole,
    Session: Session,
    Network: Network
  };
}
var inspector = api(Session);
// `node:inspector/promises` (read by its registry entry; not an export).
Object.defineProperty(inspector, "promises", { value: api(PromiseSession), enumerable: false });
return inspector;
})
