// node:perf_hooks (ROADMAP §4.5): the performance timeline (marks,
// measures, observers, `timerify`), histograms (`createHistogram`,
// `monitorEventLoopDelay`) and `eventLoopUtilization`. Loaded on first use.
//
// `performance` is the global object (src/host/web.rs), upgraded in place on
// load: it becomes a `Performance`, and its timeline moves here (the marks
// and measures made before are carried over).
//
// The histograms count values in HdrHistogram's buckets (three significant
// digits by default), so their statistics and percentiles are those of Node.
(function (lib, h) {
"use strict";
var g = globalThis;
var apply = Reflect.apply;
var defineProperty = Object.defineProperty;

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
  var shown = typeof v === "string" ? "'" + v + "'" : String(v);
  if (typeof v === "bigint") shown += "n";
  return "type " + typeof v + " (" + shown + ")";
}
function argType(name, expected, v) {
  return codeError(TypeError, "The \"" + name + "\" argument must be of type " + expected + ". Received " + describe(v), "ERR_INVALID_ARG_TYPE");
}
function outOfRange(name, range, v) {
  return codeError(RangeError, "The value of \"" + name + "\" is out of range. It must be " + range + ". Received " + String(v), "ERR_OUT_OF_RANGE");
}
function illegal() {
  return codeError(TypeError, "Illegal constructor", "ERR_ILLEGAL_CONSTRUCTOR");
}
function missing(what, plural) {
  return codeError(TypeError, "The " + what + (plural ? " arguments" : " argument") + " must be specified", "ERR_MISSING_ARGS");
}
function domError(msg, name) {
  if (typeof g.DOMException === "function") return new g.DOMException(msg, name);
  var e = new Error(msg);
  e.name = name;
  return e;
}
// The WebIDL shape: members enumerable (all but `skip`), explicit lengths,
// a read-only `prototype`, @@toStringTag when `tag` is given.
function webidl(cls, tag, lengths, skip) {
  var proto = cls.prototype;
  Object.getOwnPropertyNames(proto).forEach(function (k) {
    if (k === "constructor" || (skip && skip.indexOf(k) >= 0)) return;
    var d = Object.getOwnPropertyDescriptor(proto, k);
    d.enumerable = true;
    defineProperty(proto, k, d);
  });
  if (lengths) {
    Object.keys(lengths).forEach(function (k) {
      var f = k === "constructor" ? cls : proto[k];
      defineProperty(f, "length", { value: lengths[k], configurable: true });
    });
  }
  defineProperty(cls, "prototype", { writable: false });
  if (tag) defineProperty(proto, Symbol.toStringTag, { value: tag, configurable: true });
}
function clone(v) {
  if (v === undefined || v === null) return null;
  return typeof g.structuredClone === "function" ? g.structuredClone(v) : v;
}

var perf = g.performance;
var rawNow = perf.now.bind(perf);
var timeOrigin = perf.timeOrigin;
var priorEntries = typeof perf.getEntries === "function" ? perf.getEntries() : [];
function now() { return rawNow(); }

// ---- entries ---------------------------------------------------------------

var kData = Symbol("kataan.perfEntry");
var kToken = Symbol("kataan.perfToken"); // what internal constructions pass

function data(entry) {
  var d = entry !== null && typeof entry === "object" ? entry[kData] : undefined;
  if (d === undefined) throw codeError(TypeError, "Value of \"this\" must be of type PerformanceEntry", "ERR_INVALID_THIS");
  return d;
}
function setData(entry, d) {
  defineProperty(entry, kData, { value: d });
}

class PerformanceEntry {
  constructor(token) {
    if (token !== kToken) throw illegal();
  }
  get name() { return data(this).name; }
  get entryType() { return data(this).entryType; }
  get startTime() { return data(this).startTime; }
  get duration() { return data(this).duration; }
  toJSON() {
    var d = data(this);
    return { name: d.name, entryType: d.entryType, startTime: d.startTime, duration: d.duration, detail: d.detail };
  }
}
webidl(PerformanceEntry, null, { constructor: 0 });

function makeEntry(Ctor, name, entryType, startTime, duration, detail) {
  var e = Object.create(Ctor.prototype);
  setData(e, { name: name, entryType: entryType, startTime: startTime, duration: duration, detail: detail });
  return e;
}

class PerformanceMark extends PerformanceEntry {
  constructor(name, options) {
    super(kToken);
    if (arguments.length === 0) throw missing("\"name\"");
    name = String(name);
    if (options !== undefined && (options === null || typeof options !== "object")) {
      throw argType("options", "object", options);
    }
    var startTime = options !== undefined && options.startTime !== undefined ? options.startTime : now();
    if (typeof startTime !== "number") throw argType("options.startTime", "number", startTime);
    if (startTime < 0) throw codeError(TypeError, "Performance.mark: startTime cannot be negative", "ERR_PERFORMANCE_INVALID_TIMESTAMP");
    var detail = options !== undefined ? clone(options.detail) : null;
    setData(this, { name: name, entryType: "mark", startTime: startTime, duration: 0, detail: detail });
  }
  get detail() { return data(this).detail; }
  toJSON() { return PerformanceEntry.prototype.toJSON.call(this); }
}
webidl(PerformanceMark, "PerformanceMark", { constructor: 1 }, ["toJSON"]);

class PerformanceMeasure extends PerformanceEntry {
  constructor(token) {
    super(token);
  }
  get detail() { return data(this).detail; }
  toJSON() { return PerformanceEntry.prototype.toJSON.call(this); }
}
webidl(PerformanceMeasure, "PerformanceMeasure", { constructor: 0 }, ["toJSON"]);

// (No fetch records resource timings here: the class is for `instanceof`
// and for entries a script builds with `markResourceTiming`.)
var RESOURCE_FIELDS = ["initiatorType", "nextHopProtocol", "workerStart", "redirectStart",
  "redirectEnd", "fetchStart", "domainLookupStart", "domainLookupEnd", "connectStart",
  "connectEnd", "secureConnectionStart", "requestStart", "responseStart", "responseEnd",
  "transferSize", "encodedBodySize", "decodedBodySize", "deliveryType", "responseStatus"];
class PerformanceResourceTiming extends PerformanceEntry {
  constructor(token) {
    super(token);
  }
  get name() { return data(this).name; }
  get startTime() { return data(this).startTime; }
  get duration() { return data(this).duration; }
  toJSON() {
    var d = data(this), out = { name: d.name, entryType: d.entryType, startTime: d.startTime, duration: d.duration };
    for (var i = 0; i < RESOURCE_FIELDS.length; i++) out[RESOURCE_FIELDS[i]] = this[RESOURCE_FIELDS[i]];
    return out;
  }
}
RESOURCE_FIELDS.forEach(function (k) {
  defineProperty(PerformanceResourceTiming.prototype, k, {
    get: function () {
      var r = data(this).resource || {};
      if (r[k] !== undefined) return r[k];
      return k === "initiatorType" || k === "nextHopProtocol" || k === "deliveryType" ? "" : 0;
    },
    configurable: true
  });
});
webidl(PerformanceResourceTiming, "PerformanceResourceTiming", { constructor: 0 },
  ["name", "startTime", "duration"]);

// The timeline: marks and measures, in insertion order.
var buffer = [];
var observers = [];
var pendingFlush = false;

function enqueue(entry) {
  var type = data(entry).entryType;
  for (var i = 0; i < observers.length; i++) {
    var o = observers[i];
    if (o._types.has(type)) {
      o._records.push(entry);
      schedule();
    }
  }
}

function schedule() {
  if (pendingFlush) return;
  pendingFlush = true;
  g.setImmediate(function () {
    pendingFlush = false;
    var list = observers.slice();
    for (var i = 0; i < list.length; i++) {
      var o = list[i];
      if (o._records.length === 0) continue;
      var records = o._records;
      o._records = [];
      apply(o._callback, o, [new PerformanceObserverEntryList(kToken, records), o]);
    }
  });
}

function sorted(list) {
  return list.slice().sort(function (a, b) { return data(a).startTime - data(b).startTime; });
}
function byName(list, name, type) {
  name = String(name);
  return sorted(list.filter(function (e) {
    var d = data(e);
    return d.name === name && (type === undefined || d.entryType === type);
  }));
}
function byType(list, type) {
  type = String(type);
  return sorted(list.filter(function (e) { return data(e).entryType === type; }));
}

function addEntry(entry) {
  buffer.push(entry);
  enqueue(entry);
  return entry;
}

priorEntries.forEach(function (e) {
  if (!e || (e.entryType !== "mark" && e.entryType !== "measure")) return;
  var Ctor = e.entryType === "mark" ? PerformanceMark : PerformanceMeasure;
  buffer.push(makeEntry(Ctor, String(e.name), e.entryType, Number(e.startTime) || 0, Number(e.duration) || 0, null));
});

// ---- node timing -------------------------------------------------------------

// (As Node's: the milestones are own properties of the one instance.)
class PerformanceNodeTiming extends PerformanceEntry {
  constructor(token) {
    super(token);
    var self = this;
    ["name", "entryType", "startTime"].forEach(function (k) {
      defineProperty(self, k, { value: k === "startTime" ? 0 : "node", enumerable: true, configurable: true });
    });
    var getters = {
      duration: function () { return now(); },
      nodeStart: function () { return 0; },
      v8Start: function () { return 0; },
      environment: function () { return 0; },
      loopStart: function () {
        var t = h.loopTiming();
        return t[1] < 0 ? -1 : Math.max(0, now() - t[1]);
      },
      loopExit: function () { return -1; },
      bootstrapComplete: function () { return 0; },
      idleTime: function () { return h.loopTiming()[0]; },
      uvMetricsInfo: function () { return { loopCount: 0, events: 0, eventsWaiting: 0 }; }
    };
    Object.keys(getters).forEach(function (k) {
      defineProperty(self, k, { get: getters[k], enumerable: true, configurable: true });
    });
  }
  toJSON() {
    return {
      name: "node", entryType: "node", startTime: 0, duration: this.duration,
      nodeStart: 0, v8Start: 0, bootstrapComplete: 0, environment: 0,
      loopStart: this.loopStart, loopExit: -1, idleTime: this.idleTime
    };
  }
}
var nodeTiming = new PerformanceNodeTiming(kToken);

function markTime(name) {
  if (typeof name === "number") return name;
  name = String(name);
  for (var i = buffer.length - 1; i >= 0; i--) {
    var d = data(buffer[i]);
    if (d.entryType === "mark" && d.name === name) return d.startTime;
  }
  var milestone = nodeTiming[name];
  if (typeof milestone === "number" && name !== "duration") return milestone;
  throw domError("The \"" + name + "\" performance mark has not been set", "SyntaxError");
}

function eventLoopUtilization(util1, util2) {
  var t = h.loopTiming();
  if (t[1] < 0) return { idle: 0, active: 0, utilization: 0 };
  if (util2) {
    var di = util1.idle - util2.idle, da = util1.active - util2.active;
    return { idle: di, active: da, utilization: da / (di + da) };
  }
  var idle = t[0];
  var active = Math.max(0, t[1] - idle);
  if (!util1) return { idle: idle, active: active, utilization: active / (idle + active) };
  var idleDelta = idle - util1.idle, activeDelta = active - util1.active;
  return { idle: idleDelta, active: activeDelta, utilization: activeDelta / (idleDelta + activeDelta) };
}

// ---- timerify ----------------------------------------------------------------

var timerified = new WeakMap();

function timerify(fn, options) {
  if (typeof fn !== "function") throw argType("fn", "function", fn);
  if (options !== undefined && (options === null || typeof options !== "object")) {
    throw argType("options", "object", options);
  }
  var histogram = options !== undefined ? options.histogram : undefined;
  if (histogram !== undefined && !(histogram instanceof RecordableHistogram)) {
    throw argType("options.histogram", "RecordableHistogram", histogram);
  }
  if (histogram === undefined && timerified.has(fn)) return timerified.get(fn);
  var wrapped = function () {
    var start = now();
    var result = new.target ? Reflect.construct(fn, arguments, fn) : apply(fn, this, arguments);
    var end = now();
    var dur = end - start;
    if (histogram !== undefined) histogram.record(Math.max(1, Math.round(dur * 1e6)));
    if (observers.length > 0) {
      enqueue(makeEntry(PerformanceEntry, fn.name, "function", start, dur, Array.prototype.slice.call(arguments)));
    }
    return result;
  };
  defineProperty(wrapped, "name", { value: "timerified " + fn.name, configurable: true });
  defineProperty(wrapped, "length", { value: fn.length, configurable: true });
  if (histogram === undefined) timerified.set(fn, wrapped);
  return wrapped;
}

// ---- Performance -------------------------------------------------------------

function Performance() { throw illegal(); }
var PerfProto = Performance.prototype;
// (An EventTarget, as Node's.)
if (typeof g.EventTarget === "function") {
  Object.setPrototypeOf(Performance, g.EventTarget);
  Object.setPrototypeOf(PerfProto, g.EventTarget.prototype);
}
var perfMethods = {
  clearMarks: function clearMarks(name) {
    buffer = buffer.filter(function (e) {
      var d = data(e);
      return d.entryType !== "mark" || (name !== undefined && d.name !== String(name));
    });
  },
  clearMeasures: function clearMeasures(name) {
    buffer = buffer.filter(function (e) {
      var d = data(e);
      return d.entryType !== "measure" || (name !== undefined && d.name !== String(name));
    });
  },
  clearResourceTimings: function clearResourceTimings() {},
  eventLoopUtilization: eventLoopUtilization,
  getEntries: function getEntries() { return sorted(buffer); },
  getEntriesByName: function getEntriesByName(name, type) {
    if (arguments.length === 0) throw missing("\"name\"");
    return byName(buffer, name, type);
  },
  getEntriesByType: function getEntriesByType(type) {
    if (arguments.length === 0) throw missing("\"type\"");
    return byType(buffer, type);
  },
  mark: function mark(name, options) {
    if (arguments.length === 0) throw missing("\"name\"");
    return addEntry(new PerformanceMark(name, options));
  },
  markResourceTiming: function markResourceTiming() {},
  measure: function measure(name, startOrOptions, endMark) {
    if (arguments.length === 0) throw missing("\"name\"");
    name = String(name);
    var start, end, detail = null;
    if (startOrOptions !== null && typeof startOrOptions === "object") {
      var o = startOrOptions;
      if (endMark !== undefined) throw codeError(TypeError, "The \"endMark\" argument must not be specified with options", "ERR_INVALID_ARG_VALUE");
      var hasStart = o.start !== undefined, hasEnd = o.end !== undefined, hasDur = o.duration !== undefined;
      var dur = hasDur ? Number(o.duration) : undefined;
      end = hasEnd ? markTime(o.end) : hasStart && hasDur ? markTime(o.start) + dur : now();
      start = hasStart ? markTime(o.start) : hasDur && hasEnd ? end - dur : 0;
      detail = clone(o.detail);
    } else {
      end = endMark !== undefined ? markTime(endMark) : now();
      start = startOrOptions !== undefined ? markTime(startOrOptions) : 0;
    }
    return addEntry(makeEntry(PerformanceMeasure, name, "measure", start, end - start, detail));
  },
  now: function now() { return rawNow(); },
  setResourceTimingBufferSize: function setResourceTimingBufferSize() {},
  timerify: timerify,
  toJSON: function toJSON() {
    return { nodeTiming: nodeTiming, timeOrigin: timeOrigin, eventLoopUtilization: eventLoopUtilization() };
  }
};
// (Node's own additions are not enumerable.)
var NODE_ONLY = ["eventLoopUtilization", "markResourceTiming", "timerify"];
var PERF_LENGTHS = { clearMarks: 0, clearMeasures: 0, getEntriesByName: 1, mark: 1,
  markResourceTiming: 7, measure: 1, setResourceTimingBufferSize: 1, timerify: 1 };
Object.keys(perfMethods).forEach(function (k) {
  var f = perfMethods[k];
  if (PERF_LENGTHS[k] !== undefined) defineProperty(f, "length", { value: PERF_LENGTHS[k], configurable: true });
  defineProperty(PerfProto, k, { value: f, writable: true, configurable: true, enumerable: NODE_ONLY.indexOf(k) < 0 });
});
defineProperty(PerfProto, "nodeTiming", { value: nodeTiming, writable: true, configurable: true });
defineProperty(PerfProto, "timeOrigin", { get: function () { return timeOrigin; }, configurable: true, enumerable: true });
var onBufferFull = null;
defineProperty(PerfProto, "onresourcetimingbufferfull", {
  get: function () { return onBufferFull; },
  set: function (v) { onBufferFull = typeof v === "function" || (v !== null && typeof v === "object") ? v : null; },
  configurable: true, enumerable: true
});
defineProperty(PerfProto, Symbol.toStringTag, { value: "Performance", configurable: true });
defineProperty(Performance, "prototype", { writable: false });

// The upgrade of the global object: its own timeline methods give way to the
// prototype's.
Object.getOwnPropertyNames(perf).forEach(function (k) {
  if (k in perfMethods || k === "timeOrigin" || k === "nodeTiming") {
    try { delete perf[k]; } catch (e) { /* (a frozen object keeps its own) */ }
  }
});
Object.setPrototypeOf(perf, PerfProto);

// ---- observers -----------------------------------------------------------------

var SUPPORTED = Object.freeze(["dns", "function", "gc", "http", "http2", "mark", "measure", "net", "resource"]);

class PerformanceObserverEntryList {
  constructor(token, records) {
    if (token !== kToken) throw illegal();
    defineProperty(this, "_records", { value: sorted(records) });
  }
  getEntries() { return this._records.slice(); }
  getEntriesByType(type) { return byType(this._records, type); }
  getEntriesByName(name, type) { return byName(this._records, name, type); }
}
webidl(PerformanceObserverEntryList, "PerformanceObserverEntryList",
  { constructor: 0, getEntriesByName: 1 });

class PerformanceObserver {
  constructor(callback) {
    if (typeof callback !== "function") throw argType("callback", "function", callback);
    defineProperty(this, "_callback", { value: callback });
    defineProperty(this, "_types", { value: new Set() });
    defineProperty(this, "_records", { value: [], writable: true });
  }
  observe(options) {
    if (options === undefined) options = {};
    if (options === null || typeof options !== "object") throw argType("options", "object", options);
    var types = options.entryTypes, type = options.type;
    if (types === undefined && type === undefined) {
      throw missing("\"options.entryTypes\" and \"options.type\"", true);
    }
    if (types !== undefined && type !== undefined) {
      throw codeError(TypeError, "The property 'options.entryTypes' can not be used with 'options.type'", "ERR_INVALID_ARG_VALUE");
    }
    var self = this;
    this._types.clear();
    var list = types !== undefined ? types : [type];
    if (!Array.isArray(list)) throw codeError(TypeError, "The \"options.entryTypes\" property must be an instance of Array. Received " + describe(list), "ERR_INVALID_ARG_TYPE");
    list.forEach(function (t) {
      if (SUPPORTED.indexOf(t) >= 0) self._types.add(t);
    });
    if (this._types.size === 0) {
      this.disconnect();
      return;
    }
    if (observers.indexOf(this) < 0) observers.push(this);
    if (type !== undefined && options.buffered) {
      buffer.forEach(function (e) {
        if (self._types.has(data(e).entryType)) self._records.push(e);
      });
      if (this._records.length > 0) schedule();
    }
  }
  disconnect() {
    var i = observers.indexOf(this);
    if (i >= 0) observers.splice(i, 1);
    this._records = [];
  }
  takeRecords() {
    var r = this._records;
    this._records = [];
    return r;
  }
  static get supportedEntryTypes() { return SUPPORTED; }
}
webidl(PerformanceObserver, "PerformanceObserver", { observe: 0 });

// ---- util.inspect --------------------------------------------------------------

// Node's inspectors: `Name { ...fields }` one level deeper. Below depth 0,
// `[Name]` for the classes whose Node instances carry own (symbol) state,
// the instance's plain form for the others. (`inspect` is the function
// `util.inspect` passes its custom inspectors.)
var INSPECT = Symbol.for("nodejs.util.inspect.custom");
function setInspector(proto, bracketed, nameOf, fields) {
  var method = ({
    [INSPECT](depth, options) {
      var inspect = arguments[2];
      var name = nameOf(this);
      if (depth < 0 || typeof inspect !== "function") {
        if (!bracketed) return this;
        return options && typeof options.stylize === "function" ? options.stylize("[" + name + "]", "special") : name;
      }
      var opts = Object.assign({}, options);
      opts.depth = options.depth == null ? null : options.depth - 1;
      return name + " " + inspect(fields(this), opts);
    }
  })[INSPECT];
  defineProperty(proto, INSPECT, { value: method, writable: true, configurable: true });
}
function ctorName(self) { return self.constructor.name; }
setInspector(PerfProto, true, function () { return "Performance"; }, function (p) {
  return { nodeTiming: p.nodeTiming, timeOrigin: p.timeOrigin };
});
setInspector(PerformanceEntry.prototype, true, ctorName, function (e) { return e.toJSON(); });
setInspector(PerformanceNodeTiming.prototype, false, function () { return "PerformanceNodeTiming"; },
  function (t) { return t.toJSON(); });
setInspector(PerformanceObserver.prototype, false, function () { return "PerformanceObserver"; }, function (o) {
  return { connected: observers.indexOf(o) >= 0, pending: o._records.length > 0,
    entryTypes: Array.from(o._types), buffer: o._records };
});
setInspector(PerformanceObserverEntryList.prototype, false, function () { return "PerformanceObserverEntryList"; },
  function (l) { return l._records; });

// ---- histograms ----------------------------------------------------------------

var INT64_MAX = 9223372036854775807;
var MAX_VALUE = Number.MAX_SAFE_INTEGER;

// HdrHistogram's bucket arithmetic for `figures` significant digits and a
// lowest discernible value of 1: a value's bucket is the smallest b with
// value < subBucketCount * 2^b, and within it values are told apart in
// steps of 2^b.
function bucketOf(v, subCount) {
  var b = 0, limit = subCount;
  while (v >= limit) { b++; limit *= 2; }
  return b;
}
function lowestEquivalent(v, subCount) {
  var step = Math.pow(2, bucketOf(v, subCount));
  return Math.floor(v / step) * step;
}
function rangeOf(v, subCount) {
  return Math.pow(2, bucketOf(v, subCount));
}

var kHist = Symbol("kataan.histogram");

function newState(figures) {
  return {
    sub: Math.pow(2, Math.ceil(Math.log2(2 * Math.pow(10, figures)))),
    counts: new Map(), // lowest equivalent value -> count
    total: 0,
    min: INT64_MAX,
    max: 0,
    exceeds: 0,
    prevDelta: 0
  };
}

function hist(self) {
  var s = self !== null && typeof self === "object" ? self[kHist] : undefined;
  if (s === undefined) throw codeError(TypeError, "Value of \"this\" must be of type Histogram", "ERR_INVALID_THIS");
  return s;
}

function recordValue(s, v, n) {
  var low = lowestEquivalent(v, s.sub);
  s.counts.set(low, (s.counts.get(low) || 0) + n);
  s.total += n;
  if (v < s.min) s.min = v;
  if (v > s.max) s.max = v;
}

function keysAscending(s) {
  return Array.from(s.counts.keys()).sort(function (a, b) { return a - b; });
}

function stats(s) {
  if (s.total === 0) return { mean: NaN, stddev: NaN };
  // (Over the buckets in ascending order, each counted at its median
  // value, in HdrHistogram's order of operations.)
  var keys = keysAscending(s);
  var median = function (k) { return k + Math.floor(rangeOf(k, s.sub) / 2); };
  var sum = 0;
  keys.forEach(function (k) { sum += s.counts.get(k) * median(k); });
  var mean = sum / s.total;
  var sq = 0;
  keys.forEach(function (k) {
    var d = median(k) - mean;
    sq += d * d * s.counts.get(k);
  });
  return { mean: mean, stddev: Math.sqrt(sq / s.total) };
}

function valueAtPercentile(s, p) {
  if (s.total === 0) return 0;
  var want = Math.max(1, Math.floor((Math.min(p, 100) / 100) * s.total + 0.5));
  var keys = keysAscending(s), seen = 0;
  for (var i = 0; i < keys.length; i++) {
    seen += s.counts.get(keys[i]);
    if (seen >= want) return keys[i] + rangeOf(keys[i], s.sub) - 1;
  }
  return 0;
}

// The percentile iteration of HdrHistogram (one tick per half distance):
// 0, 50, 75, 87.5, ... until the last value, then 100.
function percentileMap(s) {
  var out = new Map();
  if (s.total === 0) {
    out.set(100, 0);
    return out;
  }
  var keys = keysAscending(s);
  // (The iteration reports each bucket by its lowest value.)
  var high = function (k) { return k; };
  var i = -1, seen = 0, level = 0;
  while (seen < s.total) {
    if (i < 0) {
      i = 0;
      seen = s.counts.get(keys[0]);
    }
    while (100 * seen / s.total < level && i + 1 < keys.length) {
      i++;
      seen += s.counts.get(keys[i]);
    }
    if (100 * seen / s.total < level) break;
    out.set(level, high(keys[i]));
    level += 100 / Math.pow(2, Math.floor(Math.log2(100 / (100 - level))) + 1);
  }
  out.set(100, high(keys[keys.length - 1]));
  return out;
}

function toBig(v) { return BigInt(Math.round(v)); }

class Histogram {
  constructor(token) {
    if (token !== kToken) throw illegal();
  }
  get count() { return hist(this).total; }
  get countBigInt() { return BigInt(hist(this).total); }
  get min() {
    var s = hist(this);
    return s.total === 0 ? INT64_MAX : lowestEquivalent(s.min, s.sub);
  }
  get minBigInt() {
    var s = hist(this);
    return s.total === 0 ? 9223372036854775807n : toBig(lowestEquivalent(s.min, s.sub));
  }
  get max() {
    var s = hist(this);
    return s.total === 0 ? 0 : lowestEquivalent(s.max, s.sub) + rangeOf(s.max, s.sub) - 1;
  }
  get maxBigInt() { return toBig(this.max); }
  get mean() { return stats(hist(this)).mean; }
  get stddev() { return stats(hist(this)).stddev; }
  get exceeds() { return hist(this).exceeds; }
  get exceedsBigInt() { return BigInt(hist(this).exceeds); }
  get percentiles() { return percentileMap(hist(this)); }
  get percentilesBigInt() {
    var m = new Map();
    percentileMap(hist(this)).forEach(function (v, k) { m.set(k, toBig(v)); });
    return m;
  }
  percentile(percentile) {
    if (typeof percentile !== "number") throw argType("percentile", "number", percentile);
    if (!(percentile > 0 && percentile <= 100)) throw outOfRange("percentile", "> 0 && <= 100", percentile);
    return valueAtPercentile(hist(this), percentile);
  }
  percentileBigInt(percentile) { return toBig(this.percentile(percentile)); }
  reset() {
    var s = hist(this);
    s.counts = new Map();
    s.total = 0;
    s.min = INT64_MAX;
    s.max = 0;
    s.exceeds = 0;
  }
  toJSON() {
    var pct = {};
    this.percentiles.forEach(function (v, k) { pct[k] = v; });
    return { count: this.count, min: this.min, max: this.max, mean: this.mean, exceeds: this.exceeds, stddev: this.stddev, percentiles: pct };
  }
}

class RecordableHistogram extends Histogram {
  constructor(token) {
    super(token);
  }
  record(val) {
    if (typeof val === "bigint") val = Number(val);
    else if (typeof val !== "number") throw argType("val", "number or bigint", val);
    if (!(val >= 1 && val <= MAX_VALUE)) throw outOfRange("val", ">= 1 && <= 9007199254740991", val);
    recordValue(hist(this), Math.floor(val), 1);
  }
  recordDelta() {
    var s = hist(this);
    var t = now();
    if (s.prevDelta !== 0) recordValue(s, Math.max(1, Math.round((t - s.prevDelta) * 1e6)), 1);
    s.prevDelta = t;
  }
  add(other) {
    var s = hist(this), o = hist(other);
    o.counts.forEach(function (n, low) {
      s.counts.set(low, (s.counts.get(low) || 0) + n);
    });
    s.total += o.total;
    if (o.total > 0) {
      if (o.min < s.min) s.min = o.min;
      if (o.max > s.max) s.max = o.max;
    }
    s.exceeds += o.exceeds;
  }
}

function createHistogram(options = {}) {
  if (options === null || typeof options !== "object") throw argType("options", "object", options);
  var figures = options.figures === undefined ? 3 : options.figures;
  if (typeof figures !== "number") throw argType("options.figures", "number", figures);
  if (!(figures >= 1 && figures <= 5) || Math.floor(figures) !== figures) throw outOfRange("options.figures", ">= 1 && <= 5", figures);
  var hst = Object.create(RecordableHistogram.prototype);
  defineProperty(hst, kHist, { value: newState(figures) });
  return hst;
}

class ELDHistogram extends Histogram {
  constructor(token) {
    super(token);
  }
  enable() {
    var self = this;
    if (this._timer !== null) return false;
    var s = hist(this);
    var last = now();
    this._timer = g.setInterval(function () {
      var t = now();
      recordValue(s, Math.max(1, Math.round((t - last) * 1e6)), 1);
      last = t;
    }, this._resolution);
    if (this._timer && typeof this._timer.unref === "function") this._timer.unref();
    void self;
    return true;
  }
  disable() {
    if (this._timer === null) return false;
    g.clearInterval(this._timer);
    this._timer = null;
    return true;
  }
}
if (Symbol.dispose) {
  defineProperty(ELDHistogram.prototype, Symbol.dispose, {
    value: function () { this.disable(); }, writable: true, configurable: true
  });
}

function monitorEventLoopDelay(options = {}) {
  if (options === null || typeof options !== "object") throw argType("options", "object", options);
  var resolution = options.resolution === undefined ? 10 : options.resolution;
  if (typeof resolution !== "number") throw argType("options.resolution", "number", resolution);
  if (!(resolution >= 1 && resolution <= 2147483647) || Math.floor(resolution) !== resolution) {
    throw outOfRange("options.resolution", ">= 1 && <= 2147483647", resolution);
  }
  var eld = Object.create(ELDHistogram.prototype);
  defineProperty(eld, kHist, { value: newState(3) });
  defineProperty(eld, "_timer", { value: null, writable: true });
  defineProperty(eld, "_resolution", { value: resolution });
  return eld;
}

var constants = {};
var GC_CONSTANTS = {
  NODE_PERFORMANCE_GC_MAJOR: 4,
  NODE_PERFORMANCE_GC_MINOR: 1,
  NODE_PERFORMANCE_GC_INCREMENTAL: 8,
  NODE_PERFORMANCE_GC_WEAKCB: 16,
  NODE_PERFORMANCE_GC_FLAGS_NO: 0,
  NODE_PERFORMANCE_GC_FLAGS_CONSTRUCT_RETAINED: 2,
  NODE_PERFORMANCE_GC_FLAGS_FORCED: 4,
  NODE_PERFORMANCE_GC_FLAGS_SYNCHRONOUS_PHANTOM_PROCESSING: 8,
  NODE_PERFORMANCE_GC_FLAGS_ALL_AVAILABLE_GARBAGE: 16,
  NODE_PERFORMANCE_GC_FLAGS_ALL_EXTERNAL_MEMORY: 32,
  NODE_PERFORMANCE_GC_FLAGS_SCHEDULE_IDLE: 64
};
// (The entry types and milestones are there too, not enumerable.)
var HIDDEN_CONSTANTS = {
  NODE_PERFORMANCE_ENTRY_TYPE_GC: 0,
  NODE_PERFORMANCE_ENTRY_TYPE_HTTP: 1,
  NODE_PERFORMANCE_ENTRY_TYPE_HTTP2: 2,
  NODE_PERFORMANCE_ENTRY_TYPE_NET: 3,
  NODE_PERFORMANCE_ENTRY_TYPE_DNS: 4,
  NODE_PERFORMANCE_MILESTONE_TIME_ORIGIN_TIMESTAMP: 0,
  NODE_PERFORMANCE_MILESTONE_TIME_ORIGIN: 1,
  NODE_PERFORMANCE_MILESTONE_ENVIRONMENT: 2,
  NODE_PERFORMANCE_MILESTONE_NODE_START: 3,
  NODE_PERFORMANCE_MILESTONE_V8_START: 4,
  NODE_PERFORMANCE_MILESTONE_LOOP_START: 5,
  NODE_PERFORMANCE_MILESTONE_LOOP_EXIT: 6,
  NODE_PERFORMANCE_MILESTONE_BOOTSTRAP_COMPLETE: 7
};
Object.keys(GC_CONSTANTS).forEach(function (k) {
  defineProperty(constants, k, { value: GC_CONSTANTS[k], enumerable: true });
});
Object.keys(HIDDEN_CONSTANTS).forEach(function (k) {
  defineProperty(constants, k, { value: HIDDEN_CONSTANTS[k] });
});

// The classes are globals too (src/host/lazy.rs loads this module for them).
var hasOwn = Object.prototype.hasOwnProperty;
[["Performance", Performance], ["PerformanceEntry", PerformanceEntry],
  ["PerformanceMark", PerformanceMark], ["PerformanceMeasure", PerformanceMeasure],
  ["PerformanceObserver", PerformanceObserver],
  ["PerformanceObserverEntryList", PerformanceObserverEntryList],
  ["PerformanceResourceTiming", PerformanceResourceTiming]].forEach(function (e) {
  if (!hasOwn.call(g, e[0])) defineProperty(g, e[0], { value: e[1], writable: true, configurable: true });
});

var exportsObj = {
  Performance: Performance,
  PerformanceEntry: PerformanceEntry,
  PerformanceMark: PerformanceMark,
  PerformanceMeasure: PerformanceMeasure,
  PerformanceObserver: PerformanceObserver,
  PerformanceObserverEntryList: PerformanceObserverEntryList,
  PerformanceResourceTiming: PerformanceResourceTiming,
  monitorEventLoopDelay: monitorEventLoopDelay,
  createHistogram: createHistogram,
  performance: perf
};
defineProperty(exportsObj, "constants", { value: constants, enumerable: true, configurable: true });
return exportsObj;
})
