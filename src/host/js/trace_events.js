// node:trace_events (ROADMAP §4.5): `createTracing` / `getEnabledCategories`.
// kataan writes no trace log: a Tracing object only records which categories
// it enables, as Node does when started without `--trace-event-categories`.
// Loaded on first use.
(function (lib, h) {
"use strict";

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  Object.defineProperty(e, "code", { value: code, writable: true, configurable: true, enumerable: true });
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
  return "type " + typeof v + " (" + (typeof v === "string" ? "'" + v + "'" : String(v)) + ")";
}

// Every enabled category, with how many enabled Tracing objects name it.
var enabled = new Map();

var kCategories = Symbol("categories");
var kEnabled = Symbol("enabled");

class Tracing {
  constructor(categories) {
    this[kCategories] = categories;
    this[kEnabled] = false;
  }
  enable() {
    if (this[kEnabled]) return;
    this[kEnabled] = true;
    this[kCategories].forEach(function (c) { enabled.set(c, (enabled.get(c) || 0) + 1); });
  }
  disable() {
    if (!this[kEnabled]) return;
    this[kEnabled] = false;
    this[kCategories].forEach(function (c) {
      var n = (enabled.get(c) || 1) - 1;
      if (n === 0) enabled.delete(c);
      else enabled.set(c, n);
    });
  }
  get enabled() { return this[kEnabled]; }
  get categories() { return this[kCategories].join(","); }
}
var inspectKey = Symbol.for("nodejs.util.inspect.custom");
Object.defineProperty(Tracing.prototype, inspectKey, {
  configurable: true,
  writable: true,
  value: function (depth, options, inspect) {
    if (typeof inspect !== "function") inspect = globalThis.util && globalThis.util.inspect;
    var view = new View();
    view.enabled = this.enabled;
    view.categories = this.categories;
    return typeof inspect === "function" ? inspect(view, options) : "Tracing";
  }
});
// (What a Tracing object inspects as: its state, under its class's name.)
var View = (function () { return class Tracing {}; })();

function createTracing(options) {
  if (options === null || typeof options !== "object") {
    throw codeError(TypeError, "The \"options\" argument must be of type object. Received " + describe(options), "ERR_INVALID_ARG_TYPE");
  }
  var cats = options.categories;
  if (!Array.isArray(cats)) {
    throw codeError(TypeError, "The \"options.categories\" property must be an instance of Array. Received " + describe(cats), "ERR_INVALID_ARG_TYPE");
  }
  if (cats.length === 0) {
    throw codeError(TypeError, "At least one category is required", "ERR_TRACE_EVENTS_CATEGORY_REQUIRED");
  }
  for (var i = 0; i < cats.length; i++) {
    if (typeof cats[i] !== "string") {
      throw codeError(TypeError, "The \"options.categories[" + i + "]\" property must be of type string. Received " + describe(cats[i]), "ERR_INVALID_ARG_TYPE");
    }
  }
  return new Tracing(cats.slice());
}

function getEnabledCategories() {
  if (enabled.size === 0) return undefined;
  return Array.from(enabled.keys()).sort().join(",");
}

return { createTracing: createTracing, getEnabledCategories: getEnabledCategories };
})
