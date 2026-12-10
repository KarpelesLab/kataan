// node:repl — a read-eval-print loop over node:readline. Original
// implementation. Each input runs as a global Script through the native
// `h.replRun` (src/host/repl.rs), so top-level `let` / `const` / `class`
// bindings persist between inputs; an input that needs top-level `await`
// is rewritten by `h.replAwait` to run in an async function.
//
// Unless `useGlobal` is set (as the `kataan` CLI's REPL sets it, like
// Node's), inputs run in a `node:vm` context of their own: a fresh realm
// whose global gets the main global's non-built-in properties (`process`,
// `Buffer`, the timers, …), a `console` writing to the REPL's output,
// `require` / `module` and the builtin modules; `.clear` replaces it.
//
// Differences from Node:
//   - lines that arrive while an input is still being evaluated (one
//     awaiting at its top level) wait for it, where Node evaluates them
//     meanwhile and prints their results first;
//   - no line editing, history file, tab completion or preview of our own:
//     a TTY input is read in the terminal's line mode;
//   - errors that escape later (thrown by a timer an input set, or a
//     rejection nothing handled) are caught by process-wide
//     'uncaughtException' / 'unhandledRejection' listeners while the REPL is
//     open, whatever code they come from (Node scopes this to the code the
//     REPL ran, with a domain).
(function (lib, h) {
"use strict";
var g = globalThis;
var cjs = __kataan_cjs;
var Interface = lib.readline.Interface;
function util() { return cjs.builtin("util"); }

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + (v.name || "anonymous");
  if (typeof v === "object") return "an instance of " + ((v.constructor && v.constructor.name) || "Object");
  return "type " + typeof v + " (" + (typeof v === "string" ? "'" + v + "'" : String(v)) + ")";
}

var REPL_MODE_SLOPPY = Symbol("repl-sloppy");
var REPL_MODE_STRICT = Symbol("repl-strict");

// An error that more input may fix: the REPL keeps buffering lines.
// (A function with a writable prototype inheriting SyntaxError's, as Node's.)
function Recoverable(err) {
  this.err = err;
}
Object.setPrototypeOf(Recoverable.prototype, SyntaxError.prototype);
Object.setPrototypeOf(Recoverable, SyntaxError);

function writer(obj) { return util().inspect(obj, writer.options); }
(function () {
  var defaults = util().inspect.defaultOptions || {};
  writer.options = Object.assign({}, defaults, { showProxy: true });
})();

// The builtin modules a REPL exposes as globals (`fs`, `http`, …).
var builtinModules = (function () {
  var all = cjs.builtin("module").builtinModules || [];
  var skip = { test: 1, sqlite: 1, sea: 1 };
  return all.filter(function (n) {
    return n.indexOf("/") < 0 && n.charAt(0) !== "_" && n.slice(0, 5) !== "node:" && !skip[n];
  });
})();

var resourceNumber = 0;
function resourceName() { return "REPL" + (++resourceNumber); }

// Whether `e`, a parse failure of `code`, can be completed by more input.
function isRecoverable(e, code) {
  var m = e && e.message;
  if (m === "Unexpected end of input" || m === "Unterminated template literal") return true;
  if (m === "missing ) after argument list" && e.replAtEnd) return true;
  if (m === "Invalid or unexpected token") {
    var t = code.replace(/\s+$/, "");
    // An unterminated comment, or a string continued on the next line.
    if (t.lastIndexOf("/*") > t.lastIndexOf("*/")) return true;
    if (t.charAt(t.length - 1) === "\\") return true;
  }
  return false;
}

// Runs `code` as a global Script (in `context` when it is a vm context);
// `cb(err, value)`.
function defaultEval(code, context, file, cb) {
  var self = this;
  var where = context !== g && context !== null && typeof context === "object" ? context : null;
  var src = code, wrapped = false;
  // `{ a: 1 }` is an object literal, not a block, when it parses as one.
  if (/^\s*\{/.test(src) && /\}\s*$/.test(src) && !/;\s*$/.test(src)) {
    src = "(" + src.trim() + ")\n";
    wrapped = true;
  }
  var strict = self && self.replMode === REPL_MODE_STRICT;
  var prefix = strict ? "'use strict'; void 0;\n" : "";
  var result;
  for (;;) {
    try {
      result = h.replRun(prefix + src, file, where);
    } catch (e) {
      if (e instanceof SyntaxError && typeof e.replStart === "number") {
        if (wrapped) { wrapped = false; src = code; continue; }
        if (/\bawait\b/.test(code)) {
          var rewritten = h.replAwait(prefix + code);
          if (rewritten !== null && typeof rewritten === "object") {
            // (Not valid even with top-level `await`: more may complete it.)
            if (isRecoverable(rewritten, code)) { cb(new Recoverable(rewritten)); return; }
          } else if (rewritten !== null) {
            var p;
            try {
              p = h.replRun(rewritten, file, where);
            } catch (e2) { cb(thrown(e2)); return; }
            Promise.resolve(p).then(function (r) { cb(null, r ? r.value : undefined); }, function (e3) { cb(thrown(e3)); });
            return;
          }
        }
        if (isRecoverable(e, code)) { cb(new Recoverable(e)); return; }
        // (Where it failed, for the report's caret; offsets in `code`.)
        markSyntax(e, prefix.length, code);
      }
      cb(thrown(e));
      return;
    }
    break;
  }
  cb(null, result);
}

var kSyntaxAt = Symbol("replSyntaxAt");
function markSyntax(e, skip, code) {
  var at = [e.replStart - skip, e.replEnd - skip, code];
  delete e.replStart;
  delete e.replEnd;
  delete e.replAtEnd;
  try { Object.defineProperty(e, kSyntaxAt, { value: at, configurable: true }); } catch (x) { /* frozen */ }
}

// A falsy thrown value, boxed so the eval callback still sees an error.
function Thrown(value) { this.value = value; }
function thrown(e) { return e ? e : new Thrown(e); }

// The stack of an error a REPL input (or its eval) threw, as Node shows
// it: without the last frame of an anonymous function (an input's own top
// level, `at REPLn:l:c`) and everything below it — or without any frame
// when none is anonymous.
function trimStack(stack) {
  var lines = String(stack).split("\n");
  var first = 1;
  while (first < lines.length && !/^\s+at /.test(lines[first])) first++;
  for (var j = lines.length - 1; j >= first; j--) {
    if (/^\s+at (?:async )?(?:(?!node:)[^\s()]+:\d+:\d+|<anonymous>)$/.test(lines[j])) return lines.slice(0, j).join("\n");
  }
  return lines.slice(0, first).join("\n");
}

function isError(e) {
  return e !== null && typeof e === "object" && (e instanceof Error || typeof e.stack === "string" && typeof e.message === "string");
}

// ------------------------------------------------------------ REPLServer
function REPLServer(prompt, stream, evalFn, useGlobal, ignoreUndefined, replMode) {
  if (!(this instanceof REPLServer)) return new REPLServer(prompt, stream, evalFn, useGlobal, ignoreUndefined, replMode);
  var options;
  if (prompt !== null && typeof prompt === "object") {
    options = Object.assign({}, prompt);
  } else {
    options = { prompt: prompt, stream: stream, eval: evalFn, useGlobal: useGlobal, ignoreUndefined: ignoreUndefined, replMode: replMode };
  }
  var input = options.input || options.stream || g.process.stdin;
  var output = options.output || options.stream || g.process.stdout;
  var terminal = options.terminal !== undefined ? !!options.terminal : !!(output && output.isTTY);
  if (options.eval !== undefined && typeof options.eval !== "function") {
    throw codeError(TypeError, 'The "options.eval" property must be of type function. Received ' + describe(options.eval), "ERR_INVALID_ARG_TYPE");
  }
  var promptText = options.prompt === undefined ? "> " : String(options.prompt);
  Interface.call(this, { input: input, output: output, terminal: terminal, prompt: promptText, historySize: options.historySize });
  var self = this;
  this._initialPrompt = promptText;
  this.useColors = options.useColors !== undefined ? !!options.useColors : terminal && !!(output && output.isTTY);
  this.useGlobal = !!options.useGlobal;
  this.ignoreUndefined = !!options.ignoreUndefined;
  this.replMode = options.replMode || REPL_MODE_SLOPPY;
  if (this.replMode !== REPL_MODE_SLOPPY && this.replMode !== REPL_MODE_STRICT) {
    throw codeError(TypeError, "The property 'options.replMode' must be one of: Symbol(repl-sloppy), Symbol(repl-strict). Received " + String(this.replMode), "ERR_INVALID_ARG_VALUE");
  }
  this.breakEvalOnSigint = !!options.breakEvalOnSigint;
  this.underscoreAssigned = false;
  this.last = undefined;
  this.underscoreErrAssigned = false;
  this.lastError = undefined;
  this.editorMode = false;
  this.commands = Object.create(null);
  this._bufferedCommand = "";
  this._busy = false;
  this._queue = [];
  this.eval = options.eval || defaultEval;
  if (options.writer) this.writer = options.writer;
  else if (this.useColors) {
    this.writer = function (obj) { return util().inspect(obj, Object.assign({}, writer.options, { colors: true })); };
  } else this.writer = writer;
  defineDefaultCommands(this);
  this.resetContext(true);
  this.on("line", function (cmd) {
    if (self._busy) { self._queue.push(cmd); return; }
    self._replLine(String(cmd));
  });
  // Errors that escape later (a timer an input set, a rejection nothing
  // handled) are printed, and the REPL goes on, while it is open.
  var onAsyncError = function (e) {
    if (self.closed) return;
    self._report(e);
    if (!self._busy) self.displayPrompt();
  };
  g.process.on("uncaughtException", onAsyncError);
  g.process.on("unhandledRejection", onAsyncError);
  this.on("close", function () {
    g.process.removeListener("uncaughtException", onAsyncError);
    g.process.removeListener("unhandledRejection", onAsyncError);
    self.emit("exit");
  });
  this.displayPrompt();
}
Object.setPrototypeOf(REPLServer.prototype, Interface.prototype);
Object.setPrototypeOf(REPLServer, Interface);

// The names a fresh vm context's global already has (its own built-ins),
// which a REPL context does not take from the main global.
var contextBuiltins = null;
function vm() { return cjs.builtin("vm"); }

REPLServer.prototype.createContext = function () {
  if (this.useGlobal) return g;
  var ctx = vm().createContext();
  if (contextBuiltins === null) {
    contextBuiltins = new Set(vm().runInContext("Object.getOwnPropertyNames(globalThis)", ctx));
  }
  var names = Object.getOwnPropertyNames(g);
  for (var i = 0; i < names.length; i++) {
    var name = names[i];
    if (contextBuiltins.has(name)) continue;
    var d = Object.getOwnPropertyDescriptor(g, name);
    if (d) Object.defineProperty(ctx, name, d);
  }
  // (The context's own `globalThis`, as `global` reads in Node's.)
  ctx.global = vm().runInContext("globalThis", ctx);
  var Console = cjs.builtin("console").Console;
  Object.defineProperty(ctx, "console", { configurable: true, writable: true, value: new Console(this.output) });
  // (Its own `require` / `module`, made below.)
  delete ctx.require;
  delete ctx.module;
  delete ctx.exports;
  return ctx;
};

// Points the REPL at a fresh state: `_` / `_error`, `require`, the builtin
// modules as globals. (`quiet`: the constructor's own call, no 'reset'.)
REPLServer.prototype.resetContext = function () {
  var quiet = arguments[0];
  var self = this;
  var ctx = this.createContext();
  this.context = ctx;
  this.lines = [];
  this.lines.level = [];
  this.underscoreAssigned = false;
  this.last = undefined;
  this.underscoreErrAssigned = false;
  this.lastError = undefined;
  Object.defineProperty(ctx, "_", {
    configurable: true,
    get: function () { return self.last; },
    set: function (v) {
      self.last = v;
      if (!self.underscoreAssigned) {
        self.underscoreAssigned = true;
        self.output.write("Expression assignment to _ now disabled.\n");
      }
    }
  });
  Object.defineProperty(ctx, "_error", {
    configurable: true,
    get: function () { return self.lastError; },
    set: function (v) {
      self.lastError = v;
      if (!self.underscoreErrAssigned) {
        self.underscoreErrAssigned = true;
        self.output.write("Expression assignment to _error now disabled.\n");
      }
    }
  });
  if (!("require" in ctx)) {
    var req = cjs.createRequire(cwdFile());
    Object.defineProperty(ctx, "require", { configurable: true, writable: true, value: req });
  }
  if (!("module" in ctx)) {
    var mod = { exports: {}, id: "<repl>", filename: null, loaded: false, children: [], paths: [] };
    Object.defineProperty(ctx, "module", { configurable: true, writable: true, value: mod });
    Object.defineProperty(ctx, "exports", { configurable: true, writable: true, value: mod.exports });
  }
  builtinModules.forEach(function (name) {
    if (name in ctx) return;
    Object.defineProperty(ctx, name, {
      configurable: true,
      get: function () {
        var v = cjs.builtin(name);
        Object.defineProperty(ctx, name, { configurable: true, writable: true, value: v });
        return v;
      },
      set: function (v) {
        Object.defineProperty(ctx, name, { configurable: true, writable: true, enumerable: true, value: v });
      }
    });
  });
  if (quiet !== true) this.emit("reset", ctx);
};

function cwdFile() {
  var d = g.process && typeof g.process.cwd === "function" ? g.process.cwd() : "/";
  var sep = d.indexOf("\\") >= 0 ? "\\" : "/";
  return d + (d.charAt(d.length - 1) === sep ? "" : sep) + "repl";
}

REPLServer.prototype.clearBufferedCommand = function clearBufferedCommand() {
  this._bufferedCommand = "";
};

REPLServer.prototype.setPrompt = function setPrompt(prompt) {
  this._initialPrompt = String(prompt);
  Interface.prototype.setPrompt.call(this, prompt);
};

REPLServer.prototype.displayPrompt = function (preserveCursor) {
  var prompt = this._initialPrompt;
  if (this._bufferedCommand.length) prompt = "... " + "  ".repeat(this.lines.level.length);
  else if (this.editorMode) prompt = "";
  Interface.prototype.setPrompt.call(this, prompt);
  if (this.closed) return;
  this.prompt(preserveCursor);
};

REPLServer.prototype.defineCommand = function (keyword, cmd) {
  if (typeof cmd === "function") cmd = { action: cmd };
  else if (cmd === null || typeof cmd !== "object" || typeof cmd.action !== "function") {
    throw codeError(TypeError, 'The "cmd.action" property must be of type function. Received ' + describe(cmd && cmd.action), "ERR_INVALID_ARG_TYPE");
  }
  this.commands[keyword] = cmd;
};

REPLServer.prototype.parseREPLKeyword = function parseREPLKeyword(keyword, rest) {
  var cmd = this.commands[keyword];
  if (cmd) {
    cmd.action.call(this, rest);
    return true;
  }
  return false;
};

REPLServer.prototype.setupHistory = function setupHistory(path, cb) {
  if (typeof cb === "function") g.process.nextTick(cb, null, this);
};

REPLServer.prototype.complete = function () {
  var line = arguments[0], cb = arguments[1];
  if (typeof cb === "function") cb(null, [[], line]);
};
// A completion callback for the editor mode: `callback` gets the results.
REPLServer.prototype.completeOnEditorMode = [function (callback) {
  return function (err, results) { callback(err, results); };
}][0];
REPLServer.prototype.close = function close() {
  return Interface.prototype.close.apply(this, arguments);
};

// The lines the REPL has evaluated (`.save` writes them).
REPLServer.prototype._memory = function (cmd) {
  if (cmd) this.lines.push(cmd);
};

REPLServer.prototype._replLine = function (cmd) {
  var self = this;
  if (this.editorMode) {
    if (cmd === "\u0004") { this._finishEditor(); return; }
    this._bufferedCommand += cmd + "\n";
    return;
  }
  var trimmed = cmd.trim();
  if (trimmed.charAt(0) === "." && trimmed.charAt(1) !== "." && isNaN(parseFloat(trimmed))) {
    var m = /^\.([^\s]+)\s*(.*)$/.exec(trimmed);
    if (m && this.parseREPLKeyword(m[1], m[2])) return;
    if (!this._bufferedCommand) {
      this.output.write("Invalid REPL keyword\n");
      this.displayPrompt();
      return;
    }
  }
  if (!trimmed && !this._bufferedCommand) {
    // (Node evaluates it too: it takes a resource number.)
    resourceName();
    this.displayPrompt();
    return;
  }
  this._evaluate(this._bufferedCommand + cmd + "\n", cmd);
};

// Evaluates `code` (whose last line is `cmd`) and reports.
REPLServer.prototype._evaluate = function (code, cmd) {
  var self = this;
  var done = false;
  this._busy = true;
  var finish = function (e, ret) {
    if (done) return;
    done = true;
    self._memory(cmd);
    if (e instanceof Recoverable) {
      self._bufferedCommand += cmd + "\n";
      self._resume();
      return;
    }
    self.clearBufferedCommand();
    self.lines.level = [];
    if (e) self._report(e instanceof Thrown ? e.value : e);
    else if (!self.ignoreUndefined || ret !== undefined) {
      if (!self.underscoreAssigned) self.last = ret;
      self.output.write(self.writer(ret) + "\n");
    }
    self._resume();
  };
  try {
    this.eval(code, this.context, resourceName(), finish);
  } catch (e) {
    finish(thrown(e));
  }
};

// Shows the prompt again and takes the lines that came meanwhile.
REPLServer.prototype._resume = function () {
  this._busy = false;
  if (this.closed) return;
  this.displayPrompt();
  while (!this._busy && this._queue.length && !this.closed) this._replLine(String(this._queue.shift()));
};

// Prints an error an input threw (`Uncaught …`), as `_error`.
REPLServer.prototype._report = function (e) {
  if (!this.underscoreErrAssigned) this.lastError = e;
  var text;
  try {
    if (isError(e)) {
      var head = "";
      var at = e[kSyntaxAt];
      if (at) head = syntaxHead(at[2], at[0], at[1]);
      var stack = at ? e.name + ": " + e.message : trimStack(e.stack || (e.name + ": " + e.message));
      // (Through the writer, with the trimmed stack; a lone `[Error: …]`
      // loses its brackets, as Node shows it.)
      var own = Object.getOwnPropertyDescriptor(e, "stack");
      try {
        Object.defineProperty(e, "stack", { value: stack, configurable: true, writable: true, enumerable: false });
        text = String(this.writer(e));
      } finally {
        if (own) Object.defineProperty(e, "stack", own);
        else delete e.stack;
      }
      if (text.charAt(0) === "[" && text.charAt(text.length - 1) === "]") text = text.slice(1, -1);
      text = head + "Uncaught " + text;
    } else {
      text = "Uncaught " + this.writer(e);
    }
  } catch (x) {
    text = "Uncaught exception";
  }
  this.output.write(text + "\n");
};

// The failing line of a syntax error and a caret under where it failed.
function syntaxHead(code, start, end) {
  if (!(start >= 0) || start > code.length) return "";
  var ls = code.lastIndexOf("\n", start - 1) + 1;
  var le = code.indexOf("\n", start);
  if (le < 0) le = code.length;
  var n = Math.max(1, Math.min(end, le) - start);
  return code.slice(ls, le) + "\n" + " ".repeat(start - ls) + "^".repeat(n) + "\n\n";
}

REPLServer.prototype._finishEditor = function () {
  this.editorMode = false;
  var code = this._bufferedCommand;
  this._bufferedCommand = "";
  if (code.trim()) this._evaluate(code, code.replace(/\n$/, ""));
  else this.displayPrompt();
};

// Ends `.editor` mode (Ctrl+D), as Node's `write(null, { ctrl: true, name:
// 'd' })` does; other key writes are line input.
REPLServer.prototype.write = function write(data, key) {
  if (this.editorMode && key && key.ctrl && key.name === "d") { this._finishEditor(); return; }
  if (this.editorMode && key && key.ctrl && key.name === "c") {
    this.editorMode = false;
    this._bufferedCommand = "";
    this.output.write("\n");
    this.displayPrompt();
    return;
  }
  if (data === null || data === undefined) return;
  Interface.prototype.write.call(this, data);
};

function defineDefaultCommands(repl) {
  repl.defineCommand("break", {
    help: "Sometimes you get stuck, this gets you out",
    action: function () {
      this.clearBufferedCommand();
      this.displayPrompt();
    }
  });
  repl.defineCommand("clear", {
    help: repl.useGlobal ? "Alias for .break" : "Break, and also clear the local context",
    action: function () {
      this.clearBufferedCommand();
      if (!this.useGlobal) {
        this.output.write("Clearing context...\n");
        this.resetContext();
      }
      this.displayPrompt();
    }
  });
  repl.defineCommand("exit", {
    help: "Exit the REPL",
    action: function () { this.close(); }
  });
  repl.defineCommand("help", {
    help: "Print this help message",
    action: function () {
      var cmds = this.commands;
      var names = Object.keys(cmds).sort();
      var longest = names.reduce(function (n, k) { return Math.max(n, k.length); }, 0);
      var self = this;
      names.forEach(function (name) {
        var help = cmds[name].help || "";
        self.output.write("." + name + (help ? " ".repeat(longest - name.length + 3) + help : "") + "\n");
      });
      this.output.write("\nPress Ctrl+C to abort current expression, Ctrl+D to exit the REPL\n");
      this.displayPrompt();
    }
  });
  repl.defineCommand("save", {
    help: "Save all evaluated commands in this REPL session to a file",
    action: function (file) {
      try {
        lib.fs.writeFileSync(file, this.lines.join("\n"));
        this.output.write("Session saved to: " + file + "\n");
      } catch (e) {
        this.output.write("Failed to save: " + file + "\n");
      }
      this.displayPrompt();
    }
  });
  repl.defineCommand("load", {
    help: "Load JS from a file into the REPL session",
    action: function (file) {
      var data;
      try {
        if (!lib.fs.statSync(file).isFile()) {
          this.output.write("Failed to load: " + file + " is not a valid file\n");
          this.displayPrompt();
          return;
        }
        data = lib.fs.readFileSync(file, "utf8");
      } catch (e) {
        this.output.write("Failed to load: " + file + "\n");
        this.displayPrompt();
        return;
      }
      this.clearBufferedCommand();
      this._evaluate(data.replace(/\n?$/, "\n"), data.replace(/\n$/, ""));
      // (Node shows the prompt once more after a load.)
      this.displayPrompt();
    }
  });
  if (repl.terminal) {
    repl.defineCommand("editor", {
      help: "Enter editor mode",
      action: function () {
        this.editorMode = true;
        this.clearBufferedCommand();
        this.output.write("// Entering editor mode (Ctrl+D to finish, Ctrl+C to cancel)\n");
        this.displayPrompt();
      }
    });
  }
}

function start(prompt, source, evalFn, useGlobal, ignoreUndefined, replMode) {
  return new REPLServer(prompt, source, evalFn, useGlobal, ignoreUndefined, replMode);
}

var exportsObj = {
  REPLServer: REPLServer,
  REPL_MODE_SLOPPY: REPL_MODE_SLOPPY,
  REPL_MODE_STRICT: REPL_MODE_STRICT,
  Recoverable: Recoverable,
  start: start,
  writer: writer
};
// (An accessor, as Node's.)
Object.defineProperty(exportsObj, "builtinModules", {
  get: function () { return builtinModules; },
  set: function (v) { Object.defineProperty(exportsObj, "builtinModules", { value: v, writable: true, enumerable: true, configurable: true }); },
  enumerable: true,
  configurable: true
});
return exportsObj;
})
