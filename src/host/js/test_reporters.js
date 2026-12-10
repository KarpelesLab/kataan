// `node:test/reporters`: Node's test reporters over a stream of test events
// (`{ type, data }`, as `run()` emits them): `tap`, `dot`, `junit` (async
// generators of text), `spec` (a Transform class) and `lcov` (a Transform
// writing coverage, which Kataan's runner does not collect). Loaded on first
// use.
(function (lib) {
"use strict";
var Transform = lib.stream.Transform;

function indent(n) { return "    ".repeat(n); }
function duration(data) {
  var d = data && data.details && data.details.duration_ms;
  return typeof d === "number" ? d : 0;
}
function errorText(data) {
  var e = data && data.details && data.details.error;
  return e ? String(e && e.message !== undefined ? e.message : e) : "";
}

async function* tapReporter(source) {
  yield "TAP version 13\n";
  for await (var event of source) {
    var data = event.data || {};
    var depth = data.nesting || 0;
    switch (event.type) {
      case "test:plan":
        yield indent(depth) + "1.." + data.count + "\n";
        break;
      case "test:pass":
      case "test:fail": {
        var ok = event.type === "test:pass" ? "ok " : "not ok ";
        var directive = data.skip !== undefined ? " # SKIP" : data.todo !== undefined ? " # TODO" : "";
        yield indent(depth) + ok + data.testNumber + " - " + data.name + directive + "\n";
        yield indent(depth) + "  ---\n" + indent(depth) + "  duration_ms: " + duration(data) + "\n";
        if (event.type === "test:fail") yield indent(depth) + "  error: " + JSON.stringify(errorText(data)) + "\n";
        yield indent(depth) + "  ...\n";
        break;
      }
      case "test:diagnostic":
        yield indent(depth) + "# " + data.message + "\n";
        break;
      case "test:stdout":
      case "test:stderr":
        yield indent(depth) + "# " + String(data.message).replace(/\n$/, "").split("\n").join("\n" + indent(depth) + "# ") + "\n";
        break;
    }
  }
}

async function* dot(source) {
  var failed = [];
  var count = 0;
  for await (var event of source) {
    if (event.type === "test:pass") yield ".";
    else if (event.type === "test:fail") { yield "X"; failed.push(event.data); }
    else continue;
    if (++count % 20 === 0) yield "\n";
  }
  yield "\n";
  if (failed.length > 0) {
    yield "\nFailed tests:\n\n";
    for (var i = 0; i < failed.length; i++) yield failed[i].name + ": " + errorText(failed[i]) + "\n";
  }
}

function xmlEscape(s) {
  return String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}
async function* junitReporter(source) {
  var cases = [];
  for await (var event of source) {
    if (event.type === "test:pass" || event.type === "test:fail") cases.push(event);
  }
  var failures = cases.filter(function (c) { return c.type === "test:fail"; }).length;
  yield '<?xml version="1.0" encoding="utf-8"?>\n';
  yield '<testsuites tests="' + cases.length + '" failures="' + failures + '">\n';
  for (var i = 0; i < cases.length; i++) {
    var d = cases[i].data || {};
    var head = '\t<testcase name="' + xmlEscape(d.name) + '" time="' + (duration(d) / 1000).toFixed(6) +
      '" classname="test"';
    if (cases[i].type === "test:fail") {
      yield head + '>\n\t\t<failure message="' + xmlEscape(errorText(d)) + '" type="testCodeFailure"/>\n\t</testcase>\n';
    } else if (d.skip !== undefined) {
      yield head + '>\n\t\t<skipped type="skipped" message="' + xmlEscape(d.skip === true ? "" : d.skip) + '"/>\n\t</testcase>\n';
    } else {
      yield head + "/>\n";
    }
  }
  yield "</testsuites>\n";
}

class SpecReporter extends Transform {
  constructor() {
    super({ writableObjectMode: true });
    this.failed = [];
  }
  _transform(event, encoding, callback) {
    var data = event.data || {};
    var pad = "  ".repeat(data.nesting || 0);
    var out = "";
    if (event.type === "test:pass") {
      out = pad + "✔ " + data.name + " (" + duration(data) + "ms)" +
        (data.skip !== undefined ? " # SKIP" : data.todo !== undefined ? " # TODO" : "") + "\n";
    } else if (event.type === "test:fail") {
      this.failed.push(data);
      out = pad + "✖ " + data.name + " (" + duration(data) + "ms)\n" + pad + "  " + errorText(data) + "\n";
    } else if (event.type === "test:diagnostic") {
      out = pad + "ℹ " + data.message + "\n";
    }
    callback(null, out);
  }
  _flush(callback) {
    var out = "";
    if (this.failed.length > 0) {
      out = "\n✖ failing tests:\n\n" + this.failed.map(function (d) { return d.name + "\n  " + errorText(d) + "\n"; }).join("\n");
    }
    callback(null, out);
  }
}

class LcovReporter extends Transform {
  constructor(options) {
    super({ ...options, writableObjectMode: true });
  }
  _transform(event, encoding, callback) {
    if (event.type !== "test:coverage") { callback(null); return; }
    var files = (event.data && event.data.summary && event.data.summary.files) || [];
    var out = "TN:\n";
    files.forEach(function (f) {
      out += "SF:" + f.path + "\n";
      (f.lines || []).forEach(function (l) { out += "DA:" + l.line + "," + l.count + "\n"; });
      out += "end_of_record\n";
    });
    callback(null, out);
  }
}

var reporters = {};
Object.defineProperty(reporters, "dot", { configurable: true, enumerable: true, get: function () { return dot; } });
Object.defineProperty(reporters, "junit", { configurable: true, enumerable: true, get: function () { return junitReporter; } });
Object.defineProperty(reporters, "spec", { configurable: true, enumerable: true, value: SpecReporter, writable: false });
Object.defineProperty(reporters, "tap", { configurable: true, enumerable: true, get: function () { return tapReporter; } });
var lcov;
Object.defineProperty(reporters, "lcov", { configurable: true, enumerable: true, get: function () { return lcov || (lcov = new LcovReporter()); } });
return reporters;
})
