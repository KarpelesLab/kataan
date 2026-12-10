// `node:os`, completed on its first load: the eager half is native
// (src/host/node.rs); this adds the rest of Node 22's surface onto the same
// object (and, on Linux, reads the figures the native half cannot from
// `/proc` and `/sys`), and returns it.
(function (lib, h) {
"use strict";
var g = globalThis;
var os = h.nativeOs;
var defProp = Object.defineProperty;
var LINUX = os.platform() === "linux" || os.platform() === "android";
var WINDOWS = os.platform() === "win32";

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function read(path) {
  if (!LINUX) return null;
  try { return String(lib.fs.readFileSync(path, "latin1")); } catch (e) { return null; }
}
function data(key, value, writable) {
  defProp(os, key, { value: value, writable: writable !== false, enumerable: true, configurable: true });
}

// Linux's own figures, where the native half has placeholders.
if (LINUX) {
  var native = {};
  ["hostname", "release", "version", "totalmem", "freemem", "uptime", "loadavg"].forEach(function (k) { native[k] = os[k]; });
  var meminfo = function (key) {
    var m = new RegExp("^" + key + ":\\s+(\\d+)", "m").exec(read("/proc/meminfo") || "");
    return m ? Number(m[1]) * 1024 : null;
  };
  data("hostname", function hostname() {
    var s = read("/proc/sys/kernel/hostname");
    return s ? s.trim() : native.hostname();
  });
  data("release", function release() {
    var s = read("/proc/sys/kernel/osrelease");
    return s ? s.trim() : native.release();
  });
  data("version", function version() {
    var s = read("/proc/sys/kernel/version");
    return s ? s.trim() : native.version();
  });
  data("totalmem", function totalmem() {
    var v = meminfo("MemTotal");
    return v === null ? native.totalmem() : v;
  });
  data("freemem", function freemem() {
    var v = meminfo("MemAvailable");
    return v === null ? native.freemem() : v;
  });
  data("uptime", function uptime() {
    var s = read("/proc/uptime");
    return s ? Number(s.split(" ")[0]) : native.uptime();
  });
  data("loadavg", function loadavg() {
    var s = read("/proc/loadavg");
    return s ? s.split(" ").slice(0, 3).map(Number) : native.loadavg();
  });
}

data("devNull", WINDOWS ? "\\\\.\\nul" : "/dev/null", false);
defProp(os, "EOL", { value: WINDOWS ? "\r\n" : "\n", writable: false, enumerable: true, configurable: true });
if (os.constants) defProp(os, "constants", { value: os.constants, writable: false, enumerable: true, configurable: true });

data("availableParallelism", function availableParallelism() {
  var n = os.cpus().length;
  return n > 0 ? n : 1;
});
var MACHINES = { x64: "x86_64", ia32: "i686", arm64: os.platform() === "darwin" ? "arm64" : "aarch64",
  arm: "armv7l", ppc64: "ppc64le", s390x: "s390x", riscv64: "riscv64", loong64: "loongarch64" };
data("machine", function machine() {
  var a = os.arch();
  return MACHINES[a] || a;
});

function validatePid(pid) {
  if (pid === undefined) return 0;
  if (typeof pid !== "number" || !Number.isInteger(pid)) {
    throw codeError(TypeError, 'The "pid" argument must be of type number.', "ERR_INVALID_ARG_TYPE");
  }
  return pid;
}
data("getPriority", function getPriority(pid) {
  var p = validatePid(pid);
  var stat = read("/proc/" + (p === 0 ? "self" : p) + "/stat");
  if (!stat) return 0;
  var f = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
  return Number(f[16]);
});
// (Changing a priority needs a system call Kataan does not make.)
data("setPriority", function setPriority(pid, priority) {
  throw codeError(Error, "os.setPriority() is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
});

data("userInfo", function userInfo(options) {
  var env = g.process && g.process.env ? g.process.env : {};
  var uid = -1, gid = -1, shell = null;
  var username = env.USER || env.LOGNAME || env.USERNAME || "";
  var status = read("/proc/self/status");
  if (status) {
    var u = /^Uid:\s+(\d+)/m.exec(status), gg = /^Gid:\s+(\d+)/m.exec(status);
    if (u) uid = Number(u[1]);
    if (gg) gid = Number(gg[1]);
    var passwd = read("/etc/passwd") || "";
    passwd.split("\n").some(function (line) {
      var f = line.split(":");
      if (f.length >= 7 && Number(f[2]) === uid) {
        username = f[0];
        shell = f[6];
        return true;
      }
      return false;
    });
  } else if (!WINDOWS) {
    shell = env.SHELL || null;
  }
  var info = { __proto__: null, uid: uid, gid: gid, username: username, homedir: os.homedir(), shell: shell };
  if (options && options.encoding === "buffer" && g.Buffer) {
    info.username = g.Buffer.from(info.username);
    info.homedir = g.Buffer.from(info.homedir);
    if (info.shell !== null) info.shell = g.Buffer.from(info.shell);
  }
  return info;
});

// The interfaces' addresses: on Linux from `/proc/net` (IPv4 by the local
// routes, IPv6 from `if_inet6`) and `/sys/class/net`; elsewhere, the
// loopback interface only.
function hex32(s) { return parseInt(s.slice(6, 8) + s.slice(4, 6) + s.slice(2, 4) + s.slice(0, 2), 16) >>> 0; }
function ipv4(n) { return [n >>> 24, (n >>> 16) & 255, (n >>> 8) & 255, n & 255].join("."); }
function bits(mask) { var c = 0; while (mask) { c += mask & 1; mask >>>= 1; } return c; }
function ipv6(hex) {
  var groups = [];
  for (var i = 0; i < 32; i += 4) groups.push(parseInt(hex.slice(i, i + 4), 16).toString(16));
  var s = groups.join(":");
  // The longest run of zero groups, as `::`.
  var best = null;
  var re = /(^|:)0(:0)+(:|$)/g, m;
  while ((m = re.exec(s)) !== null) if (!best || m[0].length > best[0].length) best = m;
  if (best) s = s.slice(0, best.index) + "::" + s.slice(best.index + best[0].length);
  return s;
}
function ipv6Mask(prefix) {
  var groups = [];
  for (var i = 0; i < 8; i++) {
    var b = Math.max(0, Math.min(16, prefix - i * 16));
    groups.push((b === 0 ? 0 : (0xffff << (16 - b)) & 0xffff).toString(16));
  }
  return ipv6(groups.map(function (x) { return ("0000" + x).slice(-4); }).join(""));
}
function macOf(name) {
  var s = read("/sys/class/net/" + name + "/address");
  return s ? s.trim() : "00:00:00:00:00:00";
}
data("networkInterfaces", function networkInterfaces() {
  var out = { __proto__: null };
  function add(name, entry) { (out[name] || (out[name] = [])).push(entry); }
  var routes = read("/proc/net/route");
  var trie = read("/proc/net/fib_trie");
  if (routes !== null && trie !== null) {
    var table = routes.split("\n").slice(1).filter(Boolean).map(function (l) {
      var f = l.trim().split(/\s+/);
      return { name: f[0], dest: hex32(f[1]), mask: hex32(f[7]) };
    }).filter(function (r) { return r.mask !== 0; });
    var locals = [];
    var lines = trie.split("\n");
    for (var i = 0; i + 1 < lines.length; i++) {
      var m = /\|--\s+(\d+\.\d+\.\d+\.\d+)/.exec(lines[i]);
      if (m && /\/32 host LOCAL/.test(lines[i + 1]) && locals.indexOf(m[1]) < 0) locals.push(m[1]);
    }
    locals.forEach(function (addr) {
      var n = addr.split(".").reduce(function (a, b) { return (a * 256 + Number(b)) >>> 0; }, 0);
      var loop = (n >>> 24) === 127;
      var route = null;
      table.forEach(function (r) { if (((n & r.mask) >>> 0) === r.dest && (!route || bits(r.mask) > bits(route.mask))) route = r; });
      var name = loop ? "lo" : route ? route.name : null;
      if (!name) return;
      var mask = loop ? 0xff000000 : route.mask;
      add(name, { address: addr, netmask: ipv4(mask >>> 0), family: "IPv4", mac: macOf(name),
        internal: loop, cidr: addr + "/" + bits(mask >>> 0) });
    });
    (read("/proc/net/if_inet6") || "").split("\n").filter(Boolean).forEach(function (l) {
      var f = l.trim().split(/\s+/);
      var addr = ipv6(f[0]), prefix = parseInt(f[2], 16), name = f[5];
      add(name, { address: addr, netmask: ipv6Mask(prefix), family: "IPv6", mac: macOf(name),
        internal: name === "lo", cidr: addr + "/" + prefix, scopeid: addr.slice(0, 4) === "fe80" ? parseInt(f[1], 16) : 0 });
    });
    return out;
  }
  var lo = WINDOWS ? "Loopback Pseudo-Interface 1" : os.platform() === "darwin" ? "lo0" : "lo";
  add(lo, { address: "127.0.0.1", netmask: "255.0.0.0", family: "IPv4", mac: "00:00:00:00:00:00", internal: true, cidr: "127.0.0.1/8" });
  add(lo, { address: "::1", netmask: "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", family: "IPv6", mac: "00:00:00:00:00:00", internal: true, cidr: "::1/128", scopeid: 0 });
  return out;
});

// As Node's, the value-returning functions convert to their value
// (`` `${os.arch}` ``).
["arch", "availableParallelism", "endianness", "freemem", "homedir", "hostname", "machine", "platform",
  "release", "tmpdir", "totalmem", "type", "uptime", "version"].forEach(function (k) {
  var fn = os[k];
  if (typeof fn === "function") defProp(fn, Symbol.toPrimitive, { value: (0, function () { return fn(); }), writable: true, enumerable: true, configurable: true });
});

// (Node's carry their unwrapped form, as `withoutStackTrace`.)
[["homedir", "getHomeDirectory"], ["hostname", "getHostname"], ["uptime", "getUptime"]].forEach(function (e) {
  var fn = os[e[0]];
  if (typeof fn !== "function") return;
  var bare = function () { return fn(); };
  defProp(bare, "name", { value: e[1], configurable: true });
  defProp(fn, "withoutStackTrace", { value: bare, writable: true, enumerable: true, configurable: true });
});

return os;
})
