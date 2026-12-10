// node:util's inspect / format / formatWithOptions, and the formatting
// behind console.log / dir / table (ROADMAP §4.3 / §4.5).
//
// An original implementation of the output Node 22 produces: the same
// layout rules (breakLength, `compact` levels, grouping of short array
// items into aligned columns, depth cut-offs, `<ref *N>` / `[Circular *N]`),
// recorded against Node in testdata/node/inspect/. Evaluated lazily, on the
// first call that needs more than a primitive printed (src/host/inspect.rs).
//
// `nat` holds the few native probes JS cannot express: `kind(v)` (the
// internal slot an object carries: "Map", "Error", "Number", ...),
// `proxy(v)` (undefined, null when revoked, else [target, handler]),
// `promise(v)` ([0 pending | 1 fulfilled | 2 rejected, result]),
// `boxed(v)` (a wrapper's primitive) and `fast(ctx, value, recurseTimes,
// customSymbol)` (plain objects and arrays formatted natively, or
// undefined).
(function (nat) {
  'use strict';

  // Intrinsics, captured once so a script that patches globals later does
  // not change how values print.
  var ObjectKeys = Object.keys;
  var getOwnNames = Object.getOwnPropertyNames;
  var getOwnSymbols = Object.getOwnPropertySymbols;
  var getOwnDesc = Object.getOwnPropertyDescriptor;
  var getProto = Object.getPrototypeOf;
  var defineProp = Object.defineProperty;
  var hasOwnFn = Object.prototype.hasOwnProperty;
  var isEnumFn = Object.prototype.propertyIsEnumerable;
  var objToString = Object.prototype.toString;
  var fnToString = Function.prototype.toString;
  var isArray = Array.isArray;
  var SymbolToString = Symbol.prototype.toString;
  var SymIterator = Symbol.iterator;
  var SymToStringTag = Symbol.toStringTag;
  var SymToPrimitive = Symbol.toPrimitive;
  var dateGetTime = Date.prototype.getTime;
  var dateToISO = Date.prototype.toISOString;
  var dateToString = Date.prototype.toString;
  var reToString = RegExp.prototype.toString;
  var errToString = Error.prototype.toString;
  var mathMin = Math.min, mathMax = Math.max, mathSqrt = Math.sqrt,
    mathRound = Math.round, mathFloor = Math.floor, mathTrunc = Math.trunc;
  var mapEntries = Map.prototype.entries;
  var setValues = Set.prototype.values;
  var mapSize = getOwnDesc(Map.prototype, 'size').get;
  var setSize = getOwnDesc(Set.prototype, 'size').get;
  var TypedArrayProto = getProto(Uint8Array.prototype);
  var taLength = getOwnDesc(TypedArrayProto, 'length').get;
  var abByteLength = getOwnDesc(ArrayBuffer.prototype, 'byteLength').get;
  var U8 = Uint8Array;
  var JSONStringify = JSON.stringify;
  var NumberParseInt = Number.parseInt;
  var NumberParseFloat = Number.parseFloat;
  var ObjectProto = Object.prototype;
  var ArrayProto = Array.prototype;
  var ObjectCtor = Object;
  var ArrayCtor = Array;
  var GeneratorFunctionProto = getProto(function* () {});
  var AsyncFunctionProto = getProto(async function () {});
  var AsyncGeneratorFunctionProto = getProto(async function* () {});
  var fnProtos = [GeneratorFunctionProto, AsyncFunctionProto, AsyncGeneratorFunctionProto];

  function hasOwn(o, k) { return hasOwnFn.call(o, k); }
  function isEnumerable(o, k) { return isEnumFn.call(o, k); }
  function repeat(s, n) { return n > 0 ? s.repeat(n) : ''; }

  var customSymbol = Symbol.for('nodejs.util.inspect.custom');

  // -------------------------------------------------------------------
  // Options, colors and styles.
  // -------------------------------------------------------------------

  var defaultOptions = {
    showHidden: false,
    depth: 2,
    colors: false,
    customInspect: true,
    showProxy: false,
    maxArrayLength: 100,
    maxStringLength: 10000,
    breakLength: 80,
    compact: 3,
    sorted: false,
    getters: false,
    numericSeparator: false,
  };

  var colors = { __proto__: null };
  function color(name, open, close) { colors[name] = [open, close]; }
  color('reset', 0, 0); color('bold', 1, 22); color('dim', 2, 22);
  color('italic', 3, 23); color('underline', 4, 24); color('blink', 5, 25);
  color('inverse', 7, 27); color('hidden', 8, 28); color('strikethrough', 9, 29);
  color('doubleunderline', 21, 24);
  color('black', 30, 39); color('red', 31, 39); color('green', 32, 39);
  color('yellow', 33, 39); color('blue', 34, 39); color('magenta', 35, 39);
  color('cyan', 36, 39); color('white', 37, 39);
  color('bgBlack', 40, 49); color('bgRed', 41, 49); color('bgGreen', 42, 49);
  color('bgYellow', 43, 49); color('bgBlue', 44, 49); color('bgMagenta', 45, 49);
  color('bgCyan', 46, 49); color('bgWhite', 47, 49);
  color('framed', 51, 54); color('overlined', 53, 55);
  color('gray', 90, 39); color('redBright', 91, 39); color('greenBright', 92, 39);
  color('yellowBright', 93, 39); color('blueBright', 94, 39);
  color('magentaBright', 95, 39); color('cyanBright', 96, 39);
  color('whiteBright', 97, 39);
  color('bgGray', 100, 49); color('bgRedBright', 101, 49);
  color('bgGreenBright', 102, 49); color('bgYellowBright', 103, 49);
  color('bgBlueBright', 104, 49); color('bgMagentaBright', 105, 49);
  color('bgCyanBright', 106, 49); color('bgWhiteBright', 107, 49);
  // Aliases are non-enumerable getters/setters onto their target.
  function alias(name, target) {
    defineProp(colors, name, {
      get: function () { return this[target]; },
      set: function (v) { this[target] = v; },
      configurable: true,
      enumerable: false,
    });
  }
  alias('grey', 'gray'); alias('blackBright', 'gray'); alias('bgGrey', 'bgGray');
  alias('bgBlackBright', 'bgGray'); alias('faint', 'dim');
  alias('crossedout', 'strikethrough'); alias('strikeThrough', 'strikethrough');
  alias('crossedOut', 'strikethrough'); alias('conceal', 'hidden');
  alias('swapColors', 'inverse'); alias('swapcolors', 'inverse');
  alias('doubleUnderline', 'doubleunderline');

  var styles = {
    __proto__: null,
    special: 'cyan',
    number: 'yellow',
    bigint: 'yellow',
    boolean: 'yellow',
    undefined: 'grey',
    null: 'bold',
    string: 'green',
    symbol: 'green',
    date: 'magenta',
    regexp: 'red',
    module: 'underline',
  };

  function stylizeWithColor(str, styleType) {
    var style = styles[styleType];
    if (style !== undefined) {
      var c = colors[style];
      if (c !== undefined) return '\u001b[' + c[0] + 'm' + str + '\u001b[' + c[1] + 'm';
    }
    return str;
  }
  function stylizeNoColor(str) { return str; }

  // The styles `nat.fast` colors with, in its palette's order.
  var paletteStyles = ['special', 'number', 'bigint', 'boolean', 'undefined', 'null',
    'string', 'symbol', 'date', 'regexp', 'module', 'name'];
  var sgrCode = /^\d{1,4}(?:;\d{0,4})*$/;
  // The escapes stylizeWithColor prints, per style (`undefined` twice for
  // an uncolored one); undefined when a code is not one removeColors
  // strips whole, which nat.fast's own stripping could not match. Kept
  // (with a new `paletteId` for nat.fast's own cache) until a style or its
  // codes change.
  var palette, paletteId = 0, paletteKey = [];
  function makePalette() {
    var key = [];
    var same = paletteKey.length !== 0;
    for (var i = 0; i < paletteStyles.length; i++) {
      var style = styles[paletteStyles[i]];
      var c = style === undefined ? undefined : colors[style];
      var open = c !== null && typeof c === 'object' ? c[0] : c;
      var close = c !== null && typeof c === 'object' ? c[1] : undefined;
      key.push(style, open, close);
      if (same && (paletteKey[3 * i] !== style || paletteKey[3 * i + 1] !== open ||
          paletteKey[3 * i + 2] !== close)) same = false;
    }
    if (same) return palette;
    var out = [];
    for (var j = 0; j < paletteStyles.length; j++) {
      var st = key[3 * j];
      var o = key[3 * j + 1], cl = key[3 * j + 2];
      var cc = st === undefined ? undefined : colors[st];
      if (cc === undefined) {
        out.push(undefined, undefined);
        continue;
      }
      if (cc === null || typeof cc !== 'object') return undefined;
      if (typeof o === 'number' || typeof o === 'string') o = '' + o; else return undefined;
      if (typeof cl === 'number' || typeof cl === 'string') cl = '' + cl; else return undefined;
      if (!sgrCode.test(o) || !sgrCode.test(cl)) return undefined;
      out.push('\u001b[' + o + 'm', '\u001b[' + cl + 'm');
    }
    paletteKey = key;
    palette = out;
    paletteId++;
    return out;
  }

  // ANSI escape sequences (CSI and OSC forms).
  var ansiRe = new RegExp('[\\u001B\\u009B][[\\]()#;?]*' +
    '(?:(?:(?:(?:;[-a-zA-Z\\d\\/\\#&.:=?%@~_]+)*' +
    '|[a-zA-Z\\d]+(?:;[-a-zA-Z\\d\\/\\#&.:=?%@~_]*)*)?' +
    '(?:\\u0007|\\u001B\\u005C|\\u009C))' +
    '|(?:(?:\\d{1,4}(?:;\\d{0,4})*)?[\\dA-PR-TZcf-ntqry=><~]))', 'g');
  function stripVTControlCharacters(str) {
    if (typeof str !== 'string') {
      throw typeError('ERR_INVALID_ARG_TYPE',
        'The "str" argument must be of type string.' + received(str));
    }
    return str.replace(ansiRe, '');
  }
  function removeColors(str) { return str.replace(ansiRe, ''); }

  // Display width in terminal cells: wide East Asian characters and most
  // emoji count two, combining marks and zero-width characters none.
  function isWide(cp) {
    return (cp >= 0x1100 && cp <= 0x115f) || cp === 0x2329 || cp === 0x232a ||
      (cp >= 0x2e80 && cp <= 0x3247 && cp !== 0x303f) ||
      (cp >= 0x3250 && cp <= 0x4dbf) || (cp >= 0x4e00 && cp <= 0xa4c6) ||
      (cp >= 0xa960 && cp <= 0xa97c) || (cp >= 0xac00 && cp <= 0xd7a3) ||
      (cp >= 0xf900 && cp <= 0xfaff) || (cp >= 0xfe10 && cp <= 0xfe19) ||
      (cp >= 0xfe30 && cp <= 0xfe6b) || (cp >= 0xff01 && cp <= 0xff60) ||
      (cp >= 0xffe0 && cp <= 0xffe6) || (cp >= 0x1b000 && cp <= 0x1b001) ||
      (cp >= 0x1f200 && cp <= 0x1f251) || (cp >= 0x1f300 && cp <= 0x1f64f) ||
      (cp >= 0x1f900 && cp <= 0x1f9ff) || (cp >= 0x20000 && cp <= 0x3fffd);
  }
  function isZeroWidth(cp) {
    return cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f) ||
      (cp >= 0x300 && cp <= 0x36f) || (cp >= 0x200b && cp <= 0x200f) ||
      (cp >= 0x20d0 && cp <= 0x20ff) || (cp >= 0xfe00 && cp <= 0xfe0f) ||
      (cp >= 0xfe20 && cp <= 0xfe2f) || (cp >= 0xe0100 && cp <= 0xe01ef);
  }
  function getStringWidth(str, removeControlChars) {
    if (removeControlChars !== false) str = removeColors(str);
    var width = 0;
    for (var i = 0; i < str.length; i++) {
      var cp = str.codePointAt(i);
      if (cp > 0xffff) i++;
      if (cp < 0x7f && cp > 0x1f) { width++; continue; }
      if (isZeroWidth(cp)) continue;
      width += isWide(cp) ? 2 : 1;
    }
    return width;
  }

  function typeError(code, msg) {
    var e = new TypeError(msg);
    e.code = code;
    return e;
  }
  function received(v) {
    if (v == null) return ' Received ' + v;
    if (typeof v === 'function') return ' Received function ' + (v.name || '<anonymous>');
    if (typeof v === 'object') {
      if (v.constructor && v.constructor.name) return ' Received an instance of ' + v.constructor.name;
      return ' Received ' + inspect(v, { depth: -1 });
    }
    var shown = inspect(v, { colors: false });
    if (shown.length > 28) shown = shown.slice(0, 25) + '...';
    return ' Received type ' + typeof v + ' (' + shown + ')';
  }

  // -------------------------------------------------------------------
  // Primitives.
  // -------------------------------------------------------------------

  // Escapes for the code units that are printed escaped in a quoted string.
  var meta = [];
  (function () {
    for (var i = 0; i < 0xa0; i++) {
      if (i < 0x20 || i >= 0x7f) {
        meta[i] = '\\x' + (i < 16 ? '0' : '') + i.toString(16).toUpperCase();
      }
    }
    meta[8] = '\\b'; meta[9] = '\\t'; meta[10] = '\\n'; meta[12] = '\\f';
    meta[13] = '\\r'; meta[39] = "\\'"; meta[92] = '\\\\';
  })();

  // Quotes `str` the way Node picks quotes: single by default, double when
  // the text has single quotes but no double ones, a backtick when it has
  // both but no backtick or `${`; escapes control characters, the chosen
  // quote (only when single), backslashes and lone surrogates.
  function strEscape(str) {
    var quote = 39; // '
    if (str.indexOf("'") !== -1) {
      if (str.indexOf('"') === -1) quote = 34;
      else if (str.indexOf('`') === -1 && str.indexOf('${') === -1) quote = 96;
    }
    var out = '';
    var last = 0;
    var n = str.length;
    for (var i = 0; i < n; i++) {
      var c = str.charCodeAt(i);
      if ((c === 39 && quote === 39) || c === 92 || c < 32 || (c > 126 && c < 160)) {
        out += str.slice(last, i) + meta[c];
        last = i + 1;
      } else if (c >= 0xd800 && c <= 0xdfff) {
        if (c <= 0xdbff && i + 1 < n) {
          var d = str.charCodeAt(i + 1);
          if (d >= 0xdc00 && d <= 0xdfff) { i++; continue; }
        }
        out += str.slice(last, i) + '\\u' + c.toString(16);
        last = i + 1;
      }
    }
    if (last === 0) out = str;
    else if (last < n) out += str.slice(last);
    var q = String.fromCharCode(quote);
    return q + out + q;
  }

  // Splits after each '\n', keeping the newline with its line.
  function splitNewlines(str) {
    var lines = [];
    var start = 0;
    for (;;) {
      var nl = str.indexOf('\n', start);
      if (nl === -1 || nl === str.length - 1) { lines.push(str.slice(start)); return lines; }
      lines.push(str.slice(start, nl + 1));
      start = nl + 1;
    }
  }

  function groupDigits(intStr) {
    var start = intStr[0] === '-' ? 1 : 0;
    var out = '';
    var i = intStr.length;
    for (; i >= start + 4; i -= 3) out = '_' + intStr.slice(i - 3, i) + out;
    return i === intStr.length ? intStr : intStr.slice(0, i) + out;
  }
  function groupFraction(fracStr) {
    var out = '';
    var i = 0;
    for (; i < fracStr.length - 3; i += 3) out += fracStr.slice(i, i + 3) + '_';
    return i === 0 ? fracStr : out + fracStr.slice(i);
  }

  function formatNumber(fn, n, separator) {
    if (!separator) {
      if (n === 0 && 1 / n < 0) return fn('-0', 'number');
      return fn('' + n, 'number');
    }
    var int = mathTrunc(n);
    var intStr = String(int);
    if (int === n) {
      if (!isFinite(n) || intStr.indexOf('e') !== -1) return fn(intStr, 'number');
      return fn(groupDigits(intStr), 'number');
    }
    if (n !== n) return fn(intStr, 'number');
    return fn(groupDigits(intStr) + '.' + groupFraction(String(n).slice(intStr.length + 1)), 'number');
  }

  function formatBigInt(fn, n, separator) {
    var s = String(n);
    return fn((separator ? groupDigits(s) : s) + 'n', 'bigint');
  }

  function formatPrimitive(fn, value, ctx) {
    switch (typeof value) {
      case 'string': {
        var trailer = '';
        if (value.length > ctx.maxStringLength) {
          var more = value.length - ctx.maxStringLength;
          value = value.slice(0, mathMax(0, ctx.maxStringLength));
          trailer = '... ' + more + ' more character' + (more > 1 ? 's' : '');
        }
        if (ctx.compact !== true && value.length > 16 &&
            value.length > ctx.breakLength - ctx.indentationLvl - 4) {
          var lines = splitNewlines(value);
          var parts = [];
          for (var i = 0; i < lines.length; i++) parts.push(fn(strEscape(lines[i]), 'string'));
          return parts.join(' +\n' + repeat(' ', ctx.indentationLvl + 2)) + trailer;
        }
        return fn(strEscape(value), 'string') + trailer;
      }
      case 'number': return formatNumber(fn, value, ctx.numericSeparator);
      case 'bigint': return formatBigInt(fn, value, ctx.numericSeparator);
      case 'boolean': return fn('' + value, 'boolean');
      case 'undefined': return fn('undefined', 'undefined');
      default: return fn(SymbolToString.call(value), 'symbol');
    }
  }

  // -------------------------------------------------------------------
  // Objects.
  // -------------------------------------------------------------------

  var OBJECT = 0, ARRAY = 1, ARRAY_EXTRAS = 2;
  var keyIdent = /^[a-zA-Z_][a-zA-Z_0-9]*$/;
  var indexKey = /^(0|[1-9][0-9]*)$/;

  // The constructors of the builtins whose instances print without their
  // prototypes' properties and whose toString counts as built in.
  var builtinNames = {
    __proto__: null,
  };
  getOwnNames(globalThis).forEach(function (name) {
    if (/^[A-Z][a-zA-Z0-9]+$/.test(name)) {
      var d = getOwnDesc(globalThis, name);
      if (d && typeof d.value === 'function') builtinNames[name] = true;
    }
  });
  ['Object', 'Function', 'Array', 'Number', 'Boolean', 'String', 'Symbol',
    'Date', 'Promise', 'RegExp', 'Error', 'Map', 'Set', 'WeakMap', 'WeakSet',
    'ArrayBuffer', 'DataView', 'BigInt'].forEach(function (n) { builtinNames[n] = true; });

  // The constructor names `showHidden`'s listing of prototype properties
  // stops at (Node's `builtInObjects`: the globals V8 had when Node
  // started, as Node 22 names them — a fixed list, so classes a program
  // defines are never among them).
  var protoStops = { __proto__: null };
  ['AggregateError', 'Array', 'ArrayBuffer', 'Atomics', 'BigInt', 'BigInt64Array',
    'BigUint64Array', 'Boolean', 'DataView', 'Date', 'Error', 'EvalError',
    'FinalizationRegistry', 'Float32Array', 'Float64Array', 'Function', 'Infinity',
    'Int16Array', 'Int32Array', 'Int8Array', 'Intl', 'JSON', 'Map', 'Math', 'NaN',
    'Number', 'Object', 'Promise', 'Proxy', 'RangeError', 'ReferenceError', 'Reflect',
    'RegExp', 'Set', 'String', 'Symbol', 'SyntaxError', 'TypeError', 'URIError',
    'Uint16Array', 'Uint32Array', 'Uint8Array', 'Uint8ClampedArray', 'WeakMap',
    'WeakRef', 'WeakSet'].forEach(function (n) { protoStops[n] = true; });

  // (A `DOMException` is no native error to V8: once its prototype is
  // gone it prints as an object, named by its class — a subclass's
  // instance as an `Object`.)
  function kindOf(v) {
    var k = nat.kind(v);
    if (k === 'Error' && getProto(v) === null) return nat.domException(v) || k;
    return k;
  }

  function isError(v, kind) {
    if (kind === 'Error') return true;
    try { return v instanceof Error; } catch (e) { return false; }
  }

  // `protoProps` (an array, under `showHidden`): where the constructor is
  // found past the first prototype, or names no builtin, the properties of
  // the prototypes on the way are added to it (`addPrototypeProperties`).
  function getConstructorName(obj, ctx, recurseTimes, protoProps) {
    // Fast path: a plain object or array whose prototype is the intrinsic
    // one, with that prototype's `constructor` untouched.
    var p0 = getProto(obj);
    if ((p0 === ObjectProto || p0 === ArrayProto) && !hasOwn(obj, 'constructor')) {
      if (p0.constructor === (p0 === ObjectProto ? ObjectCtor : ArrayCtor)) {
        return p0 === ObjectProto ? 'Object' : 'Array';
      }
    }
    var first;
    var start = obj;
    while (obj !== null && obj !== undefined) {
      var desc = getOwnDesc(obj, 'constructor');
      if (desc !== undefined && typeof desc.value === 'function' && desc.value.name !== '' &&
          isInstance(start, desc.value)) {
        if (protoProps !== undefined && (first !== obj || !protoStops[desc.value.name])) {
          addPrototypeProperties(ctx, start, first || start, recurseTimes, protoProps);
        }
        return String(desc.value.name);
      }
      obj = getProto(obj);
      if (first === undefined) first = obj;
    }
    if (first === null) return null;
    var res = internalName(start);
    if (recurseTimes > ctx.depth && ctx.depth !== null) return res + ' <Complex prototype>';
    var protoName = getConstructorName(first, ctx, recurseTimes + 1);
    if (protoName === null) {
      return res + ' <' + inspect(first, {
        customInspect: false, depth: -1, colors: ctx.colors, compact: ctx.compact,
        breakLength: ctx.breakLength,
      }) + '>';
    }
    return res + ' <' + protoName + '>';
  }
  // The non-function properties of up to three prototypes of `main` from
  // `obj` (stopping at a builtin's), but `constructor` and the keys `main`
  // or a nearer prototype has, formatted into `output` (faint under
  // `colors`).
  function addPrototypeProperties(ctx, main, obj, recurseTimes, output) {
    var depth = 0;
    var keys;
    var keySet;
    do {
      if (depth !== 0 || main === obj) {
        obj = getProto(obj);
        if (obj === null) return;
        var d = getOwnDesc(obj, 'constructor');
        if (d !== undefined && typeof d.value === 'function' && protoStops[d.value.name]) return;
      }
      if (depth === 0) {
        keySet = new Set();
      } else {
        for (var j = 0; j < keys.length; j++) keySet.add(keys[j]);
      }
      keys = getOwnNames(obj).concat(getOwnSymbols(obj));
      ctx.seen.push(main);
      for (var i = 0; i < keys.length; i++) {
        var key = keys[i];
        if (key === 'constructor' || hasOwn(main, key) || (depth !== 0 && keySet.has(key))) continue;
        var desc = getOwnDesc(obj, key);
        if (typeof desc.value === 'function') continue;
        var value = formatProperty(ctx, obj, recurseTimes, key, OBJECT, desc, main);
        output.push(ctx.colors ? '\u001b[2m' + value + '\u001b[22m' : value);
      }
      ctx.seen.pop();
    } while (++depth !== 3);
  }
  function isInstance(o, C) {
    try { return o instanceof C; } catch (e) { return false; }
  }
  // The engine's class name for an object whose prototype chain names none.
  function internalName(o) {
    var k = kindOf(o);
    if (k === 'DOMException') return k;
    if (k === 'Error') return nat.errorClass(o) || 'Error';
    if (typeof o === 'function') return 'Function';
    if (isArray(o)) return 'Array';
    return k && k !== 'Arguments' ? k : 'Object';
  }

  function getPrefix(constructor, tag, fallback, size) {
    if (size === undefined) size = '';
    if (constructor === null) {
      if (tag !== '' && fallback !== tag) return '[' + fallback + size + ': null prototype] [' + tag + '] ';
      return '[' + fallback + size + ': null prototype] ';
    }
    if (tag !== '' && constructor !== tag) return constructor + size + ' [' + tag + '] ';
    return constructor + size + ' ';
  }

  function getKeys(value, showHidden) {
    var keys;
    var symbols = getOwnSymbols(value);
    if (showHidden) {
      keys = getOwnNames(value);
      // (V8 gives a sloppy-mode function own `arguments` and `caller`, both
      // null, after its `name`.)
      if (typeof value === 'function' && nat.legacyFn(value) &&
          !hasOwn(value, 'arguments') && !hasOwn(value, 'caller')) {
        var at = keys.indexOf('prototype');
        if (at === -1) at = keys.indexOf('name') + 1 || keys.indexOf('length') + 1;
        keys.splice(at, 0, 'arguments', 'caller');
      }
      for (var i = 0; i < symbols.length; i++) keys.push(symbols[i]);
    } else {
      try { keys = ObjectKeys(value); } catch (e) { keys = getOwnNames(value); }
      for (var j = 0; j < symbols.length; j++) {
        if (isEnumerable(value, symbols[j])) keys.push(symbols[j]);
      }
    }
    return keys;
  }

  // Own keys that are not array indices (strings first, then symbols).
  function nonIndexKeys(value, showHidden) {
    if (!showHidden && isArray(value)) {
      var ks = ObjectKeys(value);
      if (ks.length === value.length) {
        var syms = getOwnSymbols(value);
        if (syms.length === 0) return [];
      }
    }
    var names = getOwnNames(value);
    var out = [];
    for (var i = 0; i < names.length; i++) {
      var k = names[i];
      if (indexKey.test(k) && +k < 4294967295) continue;
      if (!showHidden && !isEnumerable(value, k)) continue;
      out.push(k);
    }
    var symbols = getOwnSymbols(value);
    for (var j = 0; j < symbols.length; j++) {
      if (showHidden || isEnumerable(value, symbols[j])) out.push(symbols[j]);
    }
    return out;
  }

  function formatValue(ctx, value, recurseTimes, typedArray) {
    if (typeof value !== 'object' && typeof value !== 'function') {
      return formatPrimitive(ctx.stylize, value, ctx);
    }
    if (value === null) return ctx.stylize('null', 'null');
    // Plain objects and arrays of primitives (and of such objects) are
    // formatted natively (src/host/inspect_fast.rs), to the same text.
    if (ctx.fast && ctx.circular === undefined && typedArray === undefined) {
      var quick = nat.fast(ctx, value, recurseTimes, customSymbol, fnProtos);
      if (quick !== undefined) return quick;
    }
    var context = value;
    var kind = kindOf(value);
    var proxy = kind === 'Proxy' ? nat.proxy(value) : undefined;
    if (proxy !== undefined) {
      if (proxy === null || proxy[0] === null) return ctx.stylize('<Revoked Proxy>', 'special');
      if (ctx.showProxy) return formatProxy(ctx, proxy, recurseTimes);
      value = proxy[0];
      // A proxy of a proxy: show the innermost target.
      for (var guard = 0; guard < 1000; guard++) {
        var inner = nat.proxy(value);
        if (inner === undefined) break;
        if (inner === null || inner[0] === null) return ctx.stylize('<Revoked Proxy>', 'special');
        value = inner[0];
      }
      kind = kindOf(value);
    }
    if (ctx.customInspect) {
      var custom;
      try { custom = value[customSymbol]; } catch (e) { custom = undefined; }
      // (The built-in Buffer.prototype.inspect prints what formatBuffer does.)
      if (custom === undefined || (kind === 'Uint8Array' && custom === nat.bufferInspect())) {
        if (kind === 'Uint8Array' && isBuffer(value)) return formatBuffer(ctx, value);
        if (kind === undefined) custom = webInspector(value);
      }
      if (typeof custom === 'function' && custom !== inspect &&
          !(value.constructor && value.constructor.prototype === value)) {
        var depth = ctx.depth === null ? null : ctx.depth - recurseTimes;
        var ret = custom.call(context, depth, userOptions(ctx), inspect);
        if (ret !== context) {
          if (typeof ret !== 'string') return formatValue(ctx, ret, recurseTimes);
          return ret.split('\n').join('\n' + repeat(' ', ctx.indentationLvl));
        }
      }
    }
    if (ctx.seen.indexOf(value) !== -1) {
      var index = 1;
      if (ctx.circular === undefined) {
        ctx.circular = new Map();
        ctx.circular.set(value, index);
      } else {
        index = ctx.circular.get(value);
        if (index === undefined) {
          index = ctx.circular.size + 1;
          ctx.circular.set(value, index);
        }
      }
      return ctx.stylize('[Circular *' + index + ']', 'special');
    }
    return formatRaw(ctx, value, recurseTimes, typedArray, kind);
  }

  // The inspectors Node's own web classes carry (the host's versions of
  // these classes have none): URL, URLSearchParams, AbortController /
  // AbortSignal, Blob / File, Headers, TextEncoder.
  function withDepth(opts, delta) {
    var o = {};
    var ks = ObjectKeys(opts);
    for (var i = 0; i < ks.length; i++) o[ks[i]] = opts[ks[i]];
    if (delta !== 0) o.depth = opts.depth == null ? null : opts.depth + delta;
    return o;
  }
  function plainInspect(build, delta) {
    return function (depth, opts) {
      if (typeof depth === 'number' && depth < 0) return this;
      var proto = getProto(this);
      var name = proto && typeof proto.constructor === 'function' ? proto.constructor.name : 'Object';
      return name + ' ' + inspect(build(this), withDepth(opts, delta));
    };
  }
  var webInspectors = {
    __proto__: null,
    URL: plainInspect(function (u) {
      return {
        href: u.href, origin: u.origin, protocol: u.protocol, username: u.username,
        password: u.password, host: u.host, hostname: u.hostname, port: u.port,
        pathname: u.pathname, search: u.search, searchParams: u.searchParams, hash: u.hash,
      };
    }, 0),
    URLSearchParams: function (depth, opts) {
      if (typeof depth === 'number' && depth < 0) return opts.stylize('[Object]', 'special');
      var inner = withDepth(opts, 0);
      if (depth !== null) inner.depth = depth - 1;
      var out = [];
      var self = this;
      self.forEach(function (v, k) { out.push(inspect(k, inner) + ' => ' + inspect(v, inner)); });
      var length = -2;
      for (var i = 0; i < out.length; i++) length += removeColors(out[i]).length + 2;
      var name = self.constructor.name;
      if (length > opts.breakLength) return name + ' {\n  ' + out.join(',\n  ') + ' }';
      if (out.length) return name + ' { ' + out.join(', ') + ' }';
      return name + ' {}';
    },
    AbortSignal: plainInspect(function (s) { return { aborted: s.aborted }; }, -1),
    AbortController: plainInspect(function (c) { return { signal: c.signal }; }, -1),
    Blob: function (depth, opts) {
      if (depth < 0) return this;
      return 'Blob ' + inspect({ size: this.size, type: this.type }, withDepth(opts, -1));
    },
    File: function (depth, opts) {
      if (depth < 0) return this;
      return 'File ' + inspect({ size: this.size, type: this.type, name: this.name,
        lastModified: this.lastModified }, withDepth(opts, -1));
    },
    TextEncoder: function (depth, opts) {
      if (typeof depth === 'number' && depth < 0) return this;
      return inspect({ encoding: this.encoding }, opts);
    },
    Headers: function (depth, opts) {
      var o = withDepth(opts, 0);
      if (o.depth == null) o.depth = depth;
      var entries = {};
      this.forEach(function (v, k) { entries[k] = v; });
      return 'Headers ' + formatWithOptions(o, entries);
    },
  };
  function webInspector(value) {
    var proto = getProto(value);
    if (proto === null) return undefined;
    var ctor = proto.constructor;
    if (typeof ctor !== 'function') return undefined;
    var f = webInspectors[ctor.name];
    if (f === undefined || globalThis[ctor.name] !== ctor) return undefined;
    return f;
  }

  // Node's Buffer prints through its own inspector: `<Buffer 68 69>`.
  function isBuffer(v) {
    var B = globalThis.Buffer;
    if (typeof B !== 'function' || kindOf(v) !== 'Uint8Array') return false;
    var proto = B.prototype;
    for (var p = getProto(v); p !== null; p = getProto(p)) {
      if (p === proto) return true;
    }
    return false;
  }

  function formatBuffer(ctx, buf, bare) {
    var length = taLength.call(buf);
    // (buffer.INSPECT_MAX_BYTES, 50 unless set; a fractional one shows its
    // whole bytes and counts the rest as Node does.)
    var max = nat.bufferMax();
    var shown = mathTrunc(mathMin(max, length));
    var str = '';
    for (var i = 0; i < shown; i++) {
      var b = buf[i];
      str += (i === 0 ? '' : ' ') + (b < 16 ? '0' : '') + b.toString(16);
    }
    var remaining = length - max;
    if (remaining > 0) str += ' ... ' + remaining + ' more byte' + (remaining > 1 ? 's' : '');
    // (The host's Buffer copies a few prototype methods onto each instance,
    // src/host/node.rs `OWN_OVERRIDES`; those are not the user's keys.)
    var proto = globalThis.Buffer.prototype;
    var keys = nonIndexKeys(buf, ctx.showHidden).filter(function (k) {
      return !((k === 'toString' || k === 'slice' || k === 'fill') && buf[k] === proto[k]);
    });
    if (keys.length !== 0 && !bare) {
      var obj = { __proto__: null };
      for (var k = 0; k < keys.length; k++) obj[keys[k]] = buf[keys[k]];
      var o = userOptions(ctx);
      o.breakLength = Infinity;
      o.compact = true;
      if (length !== 0) str += ', ';
      str += inspect(obj, o).slice(27, -2);
    }
    var ctor = buf.constructor;
    var name = ctor && typeof ctor.name === 'string' ? ctor.name : 'Buffer';
    return '<' + name + ' ' + str + '>';
  }

  function userOptions(ctx) {
    var ret = {
      stylize: ctx.stylize,
      showHidden: ctx.showHidden,
      depth: ctx.depth,
      colors: ctx.colors,
      customInspect: ctx.customInspect,
      showProxy: ctx.showProxy,
      maxArrayLength: ctx.maxArrayLength,
      maxStringLength: ctx.maxStringLength,
      breakLength: ctx.breakLength,
      compact: ctx.compact,
      sorted: ctx.sorted,
      getters: ctx.getters,
      numericSeparator: ctx.numericSeparator,
    };
    if (ctx.userOptions !== undefined) {
      var extra = ctx.userOptions;
      var ks = ObjectKeys(extra);
      for (var i = 0; i < ks.length; i++) ret[ks[i]] = extra[ks[i]];
    }
    return ret;
  }

  function formatProxy(ctx, proxy, recurseTimes) {
    if (recurseTimes > ctx.depth && ctx.depth !== null) return ctx.stylize('Proxy [Array]', 'special');
    recurseTimes += 1;
    ctx.indentationLvl += 2;
    var res = [formatValue(ctx, proxy[0], recurseTimes), formatValue(ctx, proxy[1], recurseTimes)];
    ctx.indentationLvl -= 2;
    return reduceToSingleString(ctx, res, '', ['Proxy [', ']'], ARRAY_EXTRAS, recurseTimes);
  }

  function formatRaw(ctx, value, recurseTimes, typedArray, kind) {
    var keys;
    var protoProps;
    if (ctx.showHidden && (recurseTimes <= ctx.depth || ctx.depth === null)) protoProps = [];
    var constructor = getConstructorName(value, ctx, recurseTimes, protoProps);
    if (protoProps !== undefined && protoProps.length === 0) protoProps = undefined;
    var tag;
    try { tag = value[SymToStringTag]; } catch (e) { tag = undefined; }
    if (typeof tag !== 'string' ||
        (tag !== '' && (ctx.showHidden ? hasOwn(value, SymToStringTag) : isEnumerable(value, SymToStringTag)))) {
      tag = '';
    }
    var base = '';
    var formatter = emptyList;
    var braces;
    var noIterator = true;
    var extrasType = OBJECT;
    var hasIterator;
    try { hasIterator = SymIterator in value; } catch (e) { hasIterator = false; }

    if (hasIterator || constructor === null) {
      noIterator = false;
      if (isArray(value)) {
        var prefix = (constructor !== 'Array' || tag !== '')
          ? getPrefix(constructor, tag, 'Array', '(' + value.length + ')') : '';
        keys = nonIndexKeys(value, ctx.showHidden);
        braces = [prefix + '[', ']'];
        if (value.length === 0 && keys.length === 0) return braces[0] + ']';
        extrasType = ARRAY_EXTRAS;
        formatter = formatArray;
      } else if (kind === 'Set') {
        var ssize = setSize.call(value);
        var sprefix = getPrefix(constructor, tag, 'Set', '(' + ssize + ')');
        keys = getKeys(value, ctx.showHidden);
        formatter = formatSet;
        if (ssize === 0 && keys.length === 0) return sprefix + '{}';
        braces = [sprefix + '{', '}'];
      } else if (kind === 'Map') {
        var msize = mapSize.call(value);
        var mprefix = getPrefix(constructor, tag, 'Map', '(' + msize + ')');
        keys = getKeys(value, ctx.showHidden);
        formatter = formatMap;
        if (msize === 0 && keys.length === 0) return mprefix + '{}';
        braces = [mprefix + '{', '}'];
      } else if (isTypedKind(kind)) {
        keys = nonIndexKeys(value, ctx.showHidden);
        var tlen = taLength.call(value);
        var tprefix = getPrefix(constructor, tag, kind, '(' + tlen + ')');
        braces = [tprefix + '[', ']'];
        if (tlen === 0 && keys.length === 0 && !ctx.showHidden) return braces[0] + ']';
        formatter = function (c, v, r) { return formatTypedArray(c, v, tlen, r); };
        extrasType = ARRAY_EXTRAS;
      } else if (kind === 'Map Iterator' || kind === 'Set Iterator') {
        keys = getKeys(value, ctx.showHidden);
        var ibraces = ['[' + tag + '] {', '}'];
        braces = ibraces;
        formatter = function (c, v, r) { return formatIterator(c, v, r, ibraces); };
      } else {
        noIterator = true;
      }
    }
    if (noIterator) {
      keys = getKeys(value, ctx.showHidden);
      braces = ['{', '}'];
      if (typeof value === 'function') {
        base = getFunctionBase(value, constructor, tag);
        if (keys.length === 0 && protoProps === undefined) return ctx.stylize(base, 'special');
      } else if (constructor === 'Object') {
        if (kind === 'Arguments') braces[0] = '[Arguments] {';
        else if (tag !== '') braces[0] = getPrefix(constructor, tag, 'Object') + '{';
        if (keys.length === 0 && protoProps === undefined) return braces[0] + '}';
      } else if (kind === 'RegExp') {
        base = reToString.call(constructor !== null ? value : new RegExp(value));
        var rprefix = getPrefix(constructor, tag, 'RegExp');
        if (rprefix !== 'RegExp ') base = rprefix + base;
        if (keys.length === 0 || (recurseTimes > ctx.depth && ctx.depth !== null)) {
          return ctx.stylize(base, 'regexp');
        }
      } else if (kind === 'Date') {
        var t = dateGetTime.call(value);
        base = t !== t ? dateToString.call(value) : dateToISO.call(value);
        var dprefix = getPrefix(constructor, tag, 'Date');
        if (dprefix !== 'Date ') base = dprefix + base;
        if (keys.length === 0) return ctx.stylize(base, 'date');
      } else if (isError(value, kind)) {
        base = formatError(value, constructor, tag, ctx, keys);
        if (keys.length === 0) return base;
      } else if (kind === 'ArrayBuffer' || kind === 'SharedArrayBuffer') {
        var aprefix = getPrefix(constructor, tag, kind);
        if (typedArray === undefined) {
          formatter = formatArrayBuffer;
        } else if (keys.length === 0 && protoProps === undefined) {
          return aprefix + '{ byteLength: ' + formatNumber(ctx.stylize, bufferByteLength(value, kind), false) + ' }';
        }
        braces[0] = aprefix + '{';
        keys.unshift('byteLength');
      } else if (kind === 'DataView') {
        braces[0] = getPrefix(constructor, tag, 'DataView') + '{';
        keys.unshift('byteLength', 'byteOffset', 'buffer');
      } else if (kind === 'Promise') {
        braces[0] = getPrefix(constructor, tag, 'Promise') + '{';
        formatter = formatPromise;
      } else if (kind === 'WeakSet') {
        braces[0] = getPrefix(constructor, tag, 'WeakSet') + '{';
        formatter = ctx.showHidden ? formatWeakSet : formatWeakUnknown;
      } else if (kind === 'WeakMap') {
        braces[0] = getPrefix(constructor, tag, 'WeakMap') + '{';
        formatter = ctx.showHidden ? formatWeakMap : formatWeakUnknown;
      } else if (constructor === null && isModuleNamespace(value)) {
        braces[0] = '[Module: null prototype] {';
        formatter = formatNamespace;
      } else if (kind === 'Number' || kind === 'String' || kind === 'Boolean' ||
                 kind === 'Symbol' || kind === 'BigInt') {
        base = getBoxedBase(value, ctx, keys, constructor, tag, kind);
        if (keys.length === 0) return base;
      } else {
        var oname = kind === 'DOMException' ? kind : 'Object';
        if (keys.length === 0 && protoProps === undefined) return getPrefix(constructor, tag, oname) + '{}';
        braces[0] = getPrefix(constructor, tag, oname) + '{';
      }
    }

    if (recurseTimes > ctx.depth && ctx.depth !== null) {
      // (`getCtxStyle`: a null-prototype object is named by its kind.)
      var internal = constructor === null ? internalName(value) : 'Object';
      var name = getPrefix(constructor, tag, internal === tag ? 'Object' : internal).slice(0, -1);
      if (constructor !== null) name = '[' + name + ']';
      return ctx.stylize(name, 'special');
    }
    recurseTimes += 1;
    ctx.seen.push(value);
    ctx.currentDepth = recurseTimes;
    var output;
    try {
      output = formatter(ctx, value, recurseTimes);
      for (var i = 0; i < keys.length; i++) {
        output.push(formatProperty(ctx, value, recurseTimes, keys[i], extrasType));
      }
      if (protoProps !== undefined) {
        for (var pp = 0; pp < protoProps.length; pp++) output.push(protoProps[pp]);
      }
    } catch (err) {
      if (isStackOverflow(err)) {
        ctx.seen.pop();
        return ctx.stylize('[' + getPrefix(constructor, tag, 'Object').slice(0, -1) +
          ': Inspection interrupted prematurely. Maximum call stack size exceeded.]', 'special');
      }
      throw err;
    }
    if (ctx.circular !== undefined) {
      var idx = ctx.circular.get(value);
      if (idx !== undefined) {
        var ref = ctx.stylize('<ref *' + idx + '>', 'special');
        if (ctx.compact !== true) base = base === '' ? ref : ref + ' ' + base;
        else braces[0] = ref + ' ' + braces[0];
      }
    }
    ctx.seen.pop();
    if (ctx.sorted) {
      var cmp = ctx.sorted === true ? undefined : ctx.sorted;
      if (extrasType === OBJECT) {
        output = output.sort(cmp);
      } else if (keys.length > 1) {
        var sortedPart = output.slice(output.length - keys.length).sort(cmp);
        output.splice.apply(output, [output.length - keys.length, keys.length].concat(sortedPart));
      }
    }
    return reduceToSingleString(ctx, output, base, braces, extrasType, recurseTimes, value);
  }

  function isStackOverflow(err) {
    return err instanceof RangeError && /call stack|too much recursion|stack/i.test(String(err.message));
  }

  function isTypedKind(kind) {
    return kind !== undefined && kind.length > 5 && kind.slice(-5) === 'Array' && kind !== 'Array';
  }

  function isModuleNamespace(v) {
    try {
      var d = getOwnDesc(v, SymToStringTag);
      return d !== undefined && d.value === 'Module' && !d.writable && !d.configurable;
    } catch (e) {
      return false;
    }
  }

  function bufferByteLength(v, kind) {
    if (kind === 'ArrayBuffer') {
      try { return abByteLength.call(v); } catch (e) { return 0; }
    }
    try { return v.byteLength; } catch (e) { return 0; }
  }

  function emptyList() { return []; }

  function getFunctionBase(value, constructor, tag) {
    var src = '';
    try { src = fnToString.call(value); } catch (e) { src = ''; }
    if (src.slice(0, 5) === 'class' && src.slice(-1) === '}') {
      var body = src.slice(5, -1);
      var brace = body.indexOf('{');
      if (brace !== -1 && (body.slice(0, brace).indexOf('(') === -1 ||
          /^(\s+[^(]*?)\s*{/.test(body.replace(/(\/\/.*?\n)|(\/\*(.|\n)*?\*\/)/g, '')))) {
        return getClassBase(value, constructor, tag);
      }
    }
    var type = 'Function';
    var proto = getProto(value);
    if (proto === GeneratorFunctionProto) type = 'GeneratorFunction';
    else if (proto === AsyncFunctionProto) type = 'AsyncFunction';
    else if (proto === AsyncGeneratorFunctionProto) type = 'AsyncGeneratorFunction';
    var base = '[' + type;
    if (constructor === null) base += ' (null prototype)';
    var name = value.name;
    if (name === '' || typeof name !== 'string') base += ' (anonymous)';
    else base += ': ' + name;
    base += ']';
    if (constructor !== type && constructor !== null) base += ' ' + constructor;
    if (tag !== '' && constructor !== tag) base += ' [' + tag + ']';
    return base;
  }

  function getClassBase(value, constructor, tag) {
    var name = (hasOwn(value, 'name') && value.name) || '(anonymous)';
    var base = 'class ' + name;
    if (constructor !== 'Function' && constructor !== null) base += ' [' + constructor + ']';
    if (tag !== '' && constructor !== tag) base += ' [' + tag + ']';
    if (constructor !== null) {
      var superName = getProto(value).name;
      if (superName) base += ' extends ' + superName;
    } else {
      base += ' extends [null prototype]';
    }
    return '[' + base + ']';
  }

  function getBoxedBase(value, ctx, keys, constructor, tag, kind) {
    var prim = nat.boxed(value);
    if (kind === 'String') keys.splice(0, prim.length);
    var base = '[' + kind;
    if (kind !== constructor) {
      base += constructor === null ? ' (null prototype)' : ' (' + constructor + ')';
    }
    base += ': ' + formatPrimitive(stylizeNoColor, prim, ctx) + ']';
    if (tag !== '' && tag !== constructor) base += ' [' + tag + ']';
    if (keys.length !== 0 || ctx.stylize === stylizeNoColor) return base;
    return ctx.stylize(base, kind.toLowerCase());
  }

  // --- errors -----------------------------------------------------------

  function stackString(err) {
    var s;
    try { s = err.stack; } catch (e) { s = undefined; }
    if (s) return String(s);
    try { return errToString.call(err); } catch (e) { return 'Error'; }
  }

  function formatError(err, constructor, tag, ctx, keys) {
    var name;
    var message;
    try { name = err.name != null ? String(err.name) : 'Error'; } catch (e) { name = 'Error'; }
    try { message = err.message; } catch (e) { message = undefined; }
    var stack = stackString(err);
    // Drop name / message / stack own keys already shown by the stack
    // (`includes` converts the value).
    if (!ctx.showHidden && keys.length !== 0) {
      var dup = ['name', 'message', 'stack'];
      for (var d = 0; d < dup.length; d++) {
        var at = keys.indexOf(dup[d]);
        if (at !== -1 && stack.indexOf(String(err[dup[d]])) !== -1) keys.splice(at, 1);
      }
    }
    var hasCause;
    try { hasCause = 'cause' in err; } catch (e) { hasCause = false; }
    if (hasCause && (keys.length === 0 || keys.indexOf('cause') === -1)) keys.push('cause');
    var errors;
    try { errors = err.errors; } catch (e) { errors = undefined; }
    if (isArray(errors) && (keys.length === 0 || keys.indexOf('errors') === -1)) keys.push('errors');

    stack = improveStack(stack, constructor, name, tag);

    var pos = (message && stack.indexOf(message)) || -1;
    if (pos !== -1) pos += message.length;
    var framesAt = stack.indexOf('\n    at', pos);
    if (framesAt === -1) {
      stack = '[' + stack + ']';
    } else {
      var head = stack.slice(0, framesAt);
      var lines = stackFrames(ctx, err, stack.slice(framesAt + 1));
      if (ctx.colors) {
        // Node's own frames dimmed, each package name after a
        // `node_modules` in the `module` style.
        for (var i = 0; i < lines.length; i++) {
          var line = lines[i];
          var core = coreModuleRe.exec(line);
          if (core !== null && isBuiltinModule(core[1])) {
            head += '\n' + ctx.stylize(line, 'undefined');
          } else {
            var marked = '';
            var pos = 0;
            var nm;
            nodeModulesRe.lastIndex = 0;
            while ((nm = nodeModulesRe.exec(line)) !== null) {
              marked += line.slice(pos, nm.index + 14) + ctx.stylize(nm[1], 'module');
              pos = nm.index + nm[0].length;
            }
            head += '\n' + (pos === 0 ? line : marked + line.slice(pos));
          }
        }
      } else {
        head += '\n' + lines.join('\n');
      }
      stack = head;
    }
    if (ctx.indentationLvl !== 0) {
      stack = stack.split('\n').join('\n' + repeat(' ', ctx.indentationLvl));
    }
    return stack;
  }

  var coreModuleRe = /^ {4}at (?:[^/\\(]+ \(|)node:(.+):\d+:\d+\)?$/;
  var nodeModulesRe = /[/\\]node_modules[/\\](.+?)(?=[/\\])/g;
  // Node 22's public builtin module ids (and any internal one).
  var nodeBuiltins = { __proto__: null };
  ('_http_agent _http_client _http_common _http_incoming _http_outgoing _http_server ' +
    '_stream_duplex _stream_passthrough _stream_readable _stream_transform _stream_wrap ' +
    '_stream_writable _tls_common _tls_wrap assert assert/strict async_hooks buffer ' +
    'child_process cluster console constants crypto dgram diagnostics_channel dns ' +
    'dns/promises domain events fs fs/promises http http2 https inspector inspector/promises ' +
    'module net os path path/posix path/win32 perf_hooks process punycode querystring ' +
    'readline readline/promises repl stream stream/consumers stream/promises stream/web ' +
    'string_decoder sys timers timers/promises tls trace_events tty url util util/types v8 ' +
    'vm wasi worker_threads zlib test test/reporters sqlite sea').split(' ').forEach(function (n) {
    nodeBuiltins[n] = true;
  });
  function isBuiltinModule(id) {
    return id.slice(0, 9) === 'internal/' || nodeBuiltins[id] === true;
  }

  function improveStack(stack, constructor, name, tag) {
    var len = name.length;
    if (constructor === null ||
        (name.slice(-5) === 'Error' && stack.slice(0, len) === name &&
         (stack.length === len || stack[len] === ':' || stack[len] === '\n'))) {
      var fallback = 'Error';
      if (constructor === null) {
        var m = /^([A-Z][a-z_ A-Z0-9[\]()-]+)(?::|\n {4}at)/.exec(stack) ||
          /^([a-z_A-Z0-9-]*Error)$/.exec(stack);
        fallback = (m && m[1]) || '';
        len = fallback.length;
        fallback = fallback || 'Error';
      }
      var prefix = getPrefix(constructor, tag, fallback).slice(0, -1);
      if (name !== prefix) {
        if (prefix.indexOf(name) !== -1) {
          stack = len === 0 ? prefix + ': ' + stack : prefix + stack.slice(len);
        } else {
          stack = prefix + ' [' + name + ']' + stack.slice(len);
        }
      }
    }
    return stack;
  }

  function stackFrames(ctx, err, framesText) {
    var frames = framesText.split('\n');
    var cause;
    try { cause = err.cause; } catch (e) { cause = undefined; }
    if (cause != null && typeof cause === 'object' && isError(cause, kindOf(cause))) {
      var causeStack = stackString(cause);
      var at = causeStack.indexOf('\n    at');
      if (at !== -1) {
        var causeFrames = causeStack.slice(at + 1).split('\n');
        var r = identicalRange(frames, causeFrames);
        if (r.len > 0) {
          var skipped = r.len - 2;
          var msg = '    ... ' + skipped + ' lines matching cause stack trace ...';
          frames.splice(r.offset + 1, skipped, ctx.stylize(msg, 'undefined'));
        }
      }
    }
    return frames;
  }

  // The longest run (over three frames) of `a` that also appears in `b`
  // with at least four frames left there.
  function identicalRange(a, b) {
    for (var i = 0; i < a.length - 3; i++) {
      var pos = b.indexOf(a[i]);
      if (pos !== -1) {
        var rest = b.length - pos;
        if (rest > 3) {
          var len = 1;
          var maxLen = mathMin(a.length - i, rest);
          while (maxLen > len && a[i + len] === b[pos + len]) len++;
          if (len > 3) return { len: len, offset: i };
        }
      }
    }
    return { len: 0, offset: 0 };
  }

  // --- list formatters --------------------------------------------------

  function moreItems(n) { return '... ' + n + ' more item' + (n > 1 ? 's' : ''); }

  function formatArray(ctx, value, recurseTimes) {
    var length = value.length;
    var max = mathMin(mathMax(0, ctx.maxArrayLength), length);
    var output = [];
    for (var i = 0; i < max; i++) {
      var desc = getOwnDesc(value, i);
      if (desc === undefined) return formatSparse(ctx, value, recurseTimes, max, output, i);
      output.push(formatProperty(ctx, value, recurseTimes, i, ARRAY, desc));
    }
    if (length - max > 0) output.push(moreItems(length - max));
    return output;
  }

  // An array with holes: runs of missing indices print as `<N empty items>`.
  function formatSparse(ctx, value, recurseTimes, max, output, i) {
    var keys = ObjectKeys(value);
    var index = i;
    for (; i < keys.length && output.length < max; i++) {
      var key = keys[i];
      var num = +key;
      if (num > 4294967294) break;
      if ('' + index !== key) {
        if (!indexKey.test(key)) break;
        var empty = num - index;
        output.push(ctx.stylize('<' + empty + ' empty item' + (empty > 1 ? 's' : '') + '>', 'undefined'));
        index = num;
        if (output.length === max) break;
      }
      output.push(formatProperty(ctx, value, recurseTimes, key, ARRAY));
      index++;
    }
    var remaining = value.length - index;
    if (output.length !== max) {
      if (remaining > 0) {
        output.push(ctx.stylize('<' + remaining + ' empty item' + (remaining > 1 ? 's' : '') + '>', 'undefined'));
      }
    } else if (remaining > 0) {
      output.push(moreItems(remaining));
    }
    return output;
  }

  function formatTypedArray(ctx, value, length, recurseTimes) {
    var max = mathMin(mathMax(0, ctx.maxArrayLength), length);
    var remaining = length - max;
    var output = [];
    var isBig = length > 0 && typeof value[0] === 'bigint';
    for (var i = 0; i < max; i++) {
      output.push(isBig ? formatBigInt(ctx.stylize, value[i], ctx.numericSeparator)
        : formatNumber(ctx.stylize, value[i], ctx.numericSeparator));
    }
    if (remaining > 0) output.push(moreItems(remaining));
    if (ctx.showHidden) {
      ctx.indentationLvl += 2;
      var extra = ['BYTES_PER_ELEMENT', 'length', 'byteLength', 'byteOffset', 'buffer'];
      for (var k = 0; k < extra.length; k++) {
        output.push('[' + extra[k] + ']: ' + formatValue(ctx, value[extra[k]], recurseTimes, true));
      }
      ctx.indentationLvl -= 2;
    }
    return output;
  }

  function formatArrayBuffer(ctx, value) {
    var bytes;
    try { bytes = new U8(value); } catch (e) { return [ctx.stylize('(detached)', 'special')]; }
    var n = mathMin(ctx.maxArrayLength, bytes.length);
    var hex = '';
    for (var i = 0; i < n; i++) {
      var b = bytes[i];
      hex += (i === 0 ? '' : ' ') + (b < 16 ? '0' : '') + b.toString(16);
    }
    var remaining = bytes.length - ctx.maxArrayLength;
    if (remaining > 0) hex += ' ... ' + remaining + ' more byte' + (remaining > 1 ? 's' : '');
    return [ctx.stylize('[Uint8Contents]', 'special') + ': <' + hex + '>'];
  }

  function formatSet(ctx, value, recurseTimes) {
    var size = setSize.call(value);
    var max = mathMin(mathMax(0, ctx.maxArrayLength), size);
    var output = [];
    ctx.indentationLvl += 2;
    var it = setValues.call(value);
    for (var i = 0; i < max; i++) {
      var step = it.next();
      if (step.done) break;
      output.push(formatValue(ctx, step.value, recurseTimes));
    }
    if (size - max > 0) output.push(moreItems(size - max));
    ctx.indentationLvl -= 2;
    return output;
  }

  function formatMap(ctx, value, recurseTimes) {
    var size = mapSize.call(value);
    var max = mathMin(mathMax(0, ctx.maxArrayLength), size);
    var output = [];
    ctx.indentationLvl += 2;
    var it = mapEntries.call(value);
    for (var i = 0; i < max; i++) {
      var step = it.next();
      if (step.done) break;
      output.push(formatValue(ctx, step.value[0], recurseTimes) + ' => ' +
        formatValue(ctx, step.value[1], recurseTimes));
    }
    if (size - max > 0) output.push(moreItems(size - max));
    ctx.indentationLvl -= 2;
    return output;
  }

  function formatPromise(ctx, value, recurseTimes) {
    var st = nat.promise(value);
    if (st[0] === 0) return [ctx.stylize('<pending>', 'special')];
    ctx.indentationLvl += 2;
    var str = formatValue(ctx, st[1], recurseTimes);
    ctx.indentationLvl -= 2;
    return [st[0] === 2 ? ctx.stylize('<rejected>', 'special') + ' ' + str : str];
  }

  function formatWeakUnknown(ctx) { return [ctx.stylize('<items unknown>', 'special')]; }
  // A WeakSet's / WeakMap's live entries (`showHidden`), sorted unless
  // `sorted` sorts them.
  function formatWeakSet(ctx, value, recurseTimes) {
    var items = nat.weakEntries(value);
    var max = mathMin(mathMax(ctx.maxArrayLength, 0), items.length);
    var output = [];
    ctx.indentationLvl += 2;
    for (var i = 0; i < max; i++) output.push(formatValue(ctx, items[i], recurseTimes));
    ctx.indentationLvl -= 2;
    if (!ctx.sorted) output.sort();
    if (items.length > max) output.push(moreItems(items.length - max));
    return output;
  }
  function formatWeakMap(ctx, value, recurseTimes) {
    var items = nat.weakEntries(value);
    var n = items.length / 2;
    var max = mathMin(mathMax(ctx.maxArrayLength, 0), n);
    var output = [];
    ctx.indentationLvl += 2;
    for (var i = 0; i < max; i++) {
      output.push(formatValue(ctx, items[i * 2], recurseTimes) + ' => ' +
        formatValue(ctx, items[i * 2 + 1], recurseTimes));
    }
    ctx.indentationLvl -= 2;
    if (!ctx.sorted) output.sort();
    if (n > max) output.push(moreItems(n - max));
    return output;
  }
  // A Map / Set iterator's remaining items (`[Map Entries]` for pairs).
  function formatIterator(ctx, value, recurseTimes, braces) {
    var pv = nat.iteratorPreview(value);
    if (pv === undefined) return [ctx.stylize('<items unknown>', 'special')];
    var items = pv[0];
    var output = [];
    var max = mathMax(ctx.maxArrayLength, 0);
    var i, n, remaining;
    ctx.indentationLvl += 2;
    if (pv[1]) {
      braces[0] = braces[0].replace(/ Iterator\] \{$/, ' Entries] {');
      n = items.length / 2;
      remaining = n - max;
      for (i = 0; i < mathMin(max, n); i++) {
        var pair = [formatValue(ctx, items[i * 2], recurseTimes),
          formatValue(ctx, items[i * 2 + 1], recurseTimes)];
        output.push(reduceToSingleString(ctx, pair, '', ['[', ']'], ARRAY_EXTRAS, recurseTimes));
      }
    } else {
      n = items.length;
      remaining = n - max;
      for (i = 0; i < mathMin(max, n); i++) output.push(formatValue(ctx, items[i], recurseTimes));
    }
    ctx.indentationLvl -= 2;
    if (remaining > 0) output.push(moreItems(remaining));
    return output;
  }

  function formatNamespace(ctx, value, recurseTimes) {
    var names = getOwnNames(value);
    var output = [];
    for (var i = 0; i < names.length; i++) {
      try {
        output.push(formatProperty(ctx, value, recurseTimes, names[i], OBJECT));
      } catch (e) {
        output.push(names[i] + ': ' + ctx.stylize('<uninitialized>', 'special'));
      }
    }
    return output;
  }

  // (`original`: the object a prototype's property is listed for, whose
  // getter it calls.)
  function formatProperty(ctx, value, recurseTimes, key, type, desc, original) {
    var name, str;
    var extra = ' ';
    desc = desc || getOwnDesc(value, key);
    if (desc === undefined) {
      // (A sloppy function's `arguments` / `caller`, which V8 has own.)
      desc = typeof value === 'function' && (key === 'arguments' || key === 'caller')
        ? { value: null, enumerable: false } : { value: value[key], enumerable: true };
    }
    if (desc.value !== undefined) {
      var diff = (ctx.compact !== true || type !== OBJECT) ? 2 : 3;
      ctx.indentationLvl += diff;
      str = formatValue(ctx, desc.value, recurseTimes);
      if (diff === 3 && ctx.breakLength < getStringWidth(str, ctx.colors)) {
        extra = '\n' + repeat(' ', ctx.indentationLvl);
      }
      ctx.indentationLvl -= diff;
    } else if (desc.get !== undefined) {
      var label = desc.set !== undefined ? 'Getter/Setter' : 'Getter';
      var s = ctx.stylize;
      var g = ctx.getters;
      if (g && (g === true || (g === 'get' && desc.set === undefined) ||
                (g === 'set' && desc.set !== undefined))) {
        try {
          var got = desc.get.call(original === undefined ? value : original);
          ctx.indentationLvl += 2;
          if (got === null) {
            str = s('[' + label + ':', 'special') + ' ' + s('null', 'null') + s(']', 'special');
          } else if (typeof got === 'object') {
            str = s('[' + label + ']', 'special') + ' ' + formatValue(ctx, got, recurseTimes);
          } else {
            str = s('[' + label + ':', 'special') + ' ' + formatPrimitive(s, got, ctx) + s(']', 'special');
          }
          ctx.indentationLvl -= 2;
        } catch (err) {
          str = s('[' + label + ':', 'special') + ' <Inspection threw (' + err.message + ')>' + s(']', 'special');
        }
      } else {
        str = s('[' + label + ']', 'special');
      }
    } else if (desc.set !== undefined) {
      str = ctx.stylize('[Setter]', 'special');
    } else {
      str = ctx.stylize('undefined', 'undefined');
    }
    if (type === ARRAY) return str;
    if (typeof key === 'symbol') {
      name = '[' + ctx.stylize(escapeKey(SymbolToString.call(key)), 'symbol') + ']';
    } else if (key === '__proto__') {
      name = "['__proto__']";
    } else if (desc.enumerable === false) {
      name = '[' + escapeKey(key) + ']';
    } else if (keyIdent.test(key)) {
      name = ctx.stylize(key, 'name');
    } else {
      name = ctx.stylize(strEscape(key), 'string');
    }
    return name + ':' + extra + str;
  }

  // Escapes control characters in a key shown without quotes.
  function escapeKey(s) {
    var out = '';
    for (var i = 0; i < s.length; i++) {
      var c = s.charCodeAt(i);
      if (c < 32 || c === 39 || c === 92 || (c > 126 && c < 160)) out += meta[c];
      else out += s[i];
    }
    return out;
  }

  // --- layout -----------------------------------------------------------

  function isBelowBreakLength(ctx, output, start, base) {
    var total = output.length + start;
    if (total + output.length > ctx.breakLength) return false;
    for (var i = 0; i < output.length; i++) {
      total += ctx.colors ? removeColors(output[i]).length : output[i].length;
      if (total > ctx.breakLength) return false;
    }
    return base === '' || base.indexOf('\n') === -1;
  }

  function reduceToSingleString(ctx, output, base, braces, extrasType, recurseTimes, value) {
    if (ctx.compact !== true) {
      if (typeof ctx.compact === 'number' && ctx.compact >= 1) {
        var entries = output.length;
        if (extrasType === ARRAY_EXTRAS && entries > 6) output = groupArrayElements(ctx, output, value);
        if (ctx.currentDepth - recurseTimes < ctx.compact && entries === output.length) {
          var start = output.length + ctx.indentationLvl + braces[0].length + base.length + 10;
          if (isBelowBreakLength(ctx, output, start, base)) {
            var joined = output.join(', ');
            if (joined.indexOf('\n') === -1) {
              return (base ? base + ' ' : '') + braces[0] + ' ' + joined + ' ' + braces[1];
            }
          }
        }
      }
      var ind = '\n' + repeat(' ', ctx.indentationLvl);
      return (base ? base + ' ' : '') + braces[0] + ind + '  ' + output.join(',' + ind + '  ') + ind + braces[1];
    }
    if (isBelowBreakLength(ctx, output, 0, base)) {
      return braces[0] + (base ? ' ' + base : '') + ' ' + output.join(', ') + ' ' + braces[1];
    }
    var indentation = repeat(' ', ctx.indentationLvl);
    var ln = base === '' && braces[0].length === 1 ? ' ' : (base ? ' ' + base : '') + '\n' + indentation + '  ';
    return braces[0] + ln + output.join(',\n' + indentation + '  ') + ' ' + braces[1];
  }

  // Lays short array entries out in aligned columns (numbers right-aligned).
  function groupArrayElements(ctx, output, value) {
    var totalLength = 0;
    var maxLength = 0;
    var outputLength = output.length;
    if (ctx.maxArrayLength < output.length) outputLength--;
    var separatorSpace = 2;
    var dataLen = new Array(outputLength);
    for (var i = 0; i < outputLength; i++) {
      var len = getStringWidth(output[i], ctx.colors);
      dataLen[i] = len;
      totalLength += len + separatorSpace;
      if (maxLength < len) maxLength = len;
    }
    var actualMax = maxLength + separatorSpace;
    if (actualMax * 3 + ctx.indentationLvl < ctx.breakLength &&
        (totalLength / actualMax > 5 || maxLength <= 6)) {
      var averageBias = mathSqrt(actualMax - totalLength / output.length);
      var biasedMax = mathMax(actualMax - 3 - averageBias, 1);
      var columns = mathMin(
        mathRound(mathSqrt(2.5 * biasedMax * outputLength) / biasedMax),
        mathFloor((ctx.breakLength - ctx.indentationLvl) / actualMax),
        ctx.compact * 4,
        15);
      if (columns <= 1) return output;
      var tmp = [];
      var maxLineLength = [];
      for (var c = 0; c < columns; c++) {
        var lineLength = 0;
        for (var j = c; j < output.length; j += columns) {
          if (dataLen[j] > lineLength) lineLength = dataLen[j];
        }
        maxLineLength.push(lineLength + separatorSpace);
      }
      var padStart = true;
      if (value !== undefined) {
        for (var v = 0; v < output.length; v++) {
          var item = value[v];
          if (typeof item !== 'number' && typeof item !== 'bigint') { padStart = false; break; }
        }
      }
      for (var row = 0; row < outputLength; row += columns) {
        var max = mathMin(row + columns, outputLength);
        var str = '';
        var k = row;
        for (; k < max - 1; k++) {
          var padding = maxLineLength[k - row] + output[k].length - dataLen[k];
          str += padStart ? (output[k] + ', ').padStart(padding, ' ') : (output[k] + ', ').padEnd(padding, ' ');
        }
        if (padStart) {
          var lastPad = maxLineLength[k - row] + output[k].length - dataLen[k] - separatorSpace;
          str += output[k].padStart(lastPad, ' ');
        } else {
          str += output[k];
        }
        tmp.push(str);
      }
      if (ctx.maxArrayLength < output.length) tmp.push(output[outputLength]);
      output = tmp;
    }
    return output;
  }

  // -------------------------------------------------------------------
  // Public entry points.
  // -------------------------------------------------------------------

  function makeContext(opts, legacy) {
    var ctx = {
      indentationLvl: 0,
      seen: [],
      currentDepth: 0,
      stylize: stylizeNoColor,
      showHidden: defaultOptions.showHidden,
      depth: defaultOptions.depth,
      colors: defaultOptions.colors,
      customInspect: defaultOptions.customInspect,
      showProxy: defaultOptions.showProxy,
      maxArrayLength: defaultOptions.maxArrayLength,
      maxStringLength: defaultOptions.maxStringLength,
      breakLength: defaultOptions.breakLength,
      compact: defaultOptions.compact,
      sorted: defaultOptions.sorted,
      getters: defaultOptions.getters,
      numericSeparator: defaultOptions.numericSeparator,
    };
    // The legacy `inspect(value, showHidden, depth, colors)` arguments
    // after the first two.
    if (legacy !== undefined) {
      if (legacy[0] !== undefined) ctx.depth = legacy[0];
      if (legacy.length > 1 && legacy[1] !== undefined) ctx.colors = legacy[1];
    }
    if (typeof opts === 'boolean') {
      ctx.showHidden = opts;
    } else if (opts) {
      var ks = ObjectKeys(opts);
      for (var i = 0; i < ks.length; i++) {
        var k = ks[i];
        if (hasOwn(defaultOptions, k) || k === 'stylize') ctx[k] = opts[k];
        else if (ctx.userOptions === undefined) ctx.userOptions = opts;
      }
    }
    if (ctx.colors) ctx.stylize = stylizeWithColor;
    if (ctx.maxArrayLength === null) ctx.maxArrayLength = Infinity;
    if (ctx.maxStringLength === null) ctx.maxStringLength = Infinity;
    // `nat.fast` reproduces every option but a custom `stylize` (colors
    // through the palette resolved here) and a `sorted` comparator, which
    // it declines on its own.
    var pal;
    if (ctx.stylize === stylizeWithColor) pal = makePalette();
    ctx.palette = pal;
    ctx.paletteId = paletteId;
    ctx.fast = ctx.stylize === stylizeNoColor || pal !== undefined;
    return ctx;
  }

  // (A rest parameter rather than `arguments`: no arguments object per
  // call, and `inspect.length` stays 2.)
  function inspect(value, opts, ...legacy) {
    var ctx = makeContext(opts, legacy.length > 0 ? legacy : undefined);
    return formatValue(ctx, value, 0);
  }
  defineProp(inspect, 'custom', { value: customSymbol, enumerable: true, writable: true, configurable: true });
  defineProp(inspect, 'defaultOptions', {
    get: function () { return defaultOptions; },
    set: function (options) {
      if (options === null || typeof options !== 'object') {
        throw typeError('ERR_INVALID_ARG_TYPE',
          'The "options" argument must be of type object.' + received(options));
      }
      var ks = ObjectKeys(options);
      for (var i = 0; i < ks.length; i++) defaultOptions[ks[i]] = options[ks[i]];
    },
    enumerable: false,
    configurable: true,
  });
  inspect.colors = colors;
  inspect.styles = styles;

  // Whether `%s` prints `value` with String() (a user toString or
  // Symbol.toPrimitive) or inspects it (a builtin's toString).
  function hasBuiltInToString(value) {
    var px = nat.proxy(value);
    if (px !== undefined) {
      if (px === null || px[0] === null) return true;
      value = px[0];
    }
    if (typeof value[SymToPrimitive] === 'function') return false;
    if (typeof value.toString !== 'function') return true;
    if (hasOwn(value, 'toString')) return false;
    var p = value;
    do { p = getProto(p); } while (p !== null && !hasOwn(p, 'toString'));
    if (p === null) return true;
    var d = getOwnDesc(p, 'constructor');
    return d !== undefined && typeof d.value === 'function' && builtinNames[d.value.name] === true;
  }

  function tryStringify(v) {
    try {
      return JSONStringify(v);
    } catch (err) {
      if (err && err.name === 'TypeError' && /circular/i.test(String(err.message))) return '[Circular]';
      throw err;
    }
  }

  function withOptions(base, extra) {
    var o = {};
    var ks;
    var i;
    if (base) { ks = ObjectKeys(base); for (i = 0; i < ks.length; i++) o[ks[i]] = base[ks[i]]; }
    ks = ObjectKeys(extra);
    for (i = 0; i < ks.length; i++) o[ks[i]] = extra[ks[i]];
    return o;
  }

  function formatWithOptionsInternal(opts, args) {
    var first = args[0];
    var a = 0;
    var str = '';
    var join = '';
    if (typeof first === 'string') {
      if (args.length === 1) return first;
      var lastPos = 0;
      var tempStr;
      for (var i = 0; i < first.length - 1; i++) {
        if (first.charCodeAt(i) !== 37) continue; // '%'
        var next = first.charCodeAt(++i);
        if (a + 1 !== args.length) {
          switch (next) {
            case 115: { // s
              var sv = args[++a];
              if (typeof sv === 'number') tempStr = formatNumber(stylizeNoColor, sv, false);
              else if (typeof sv === 'bigint') tempStr = formatBigInt(stylizeNoColor, sv, false);
              else if (typeof sv !== 'object' || sv === null || !hasBuiltInToString(sv)) tempStr = String(sv);
              else tempStr = inspect(sv, withOptions(opts, { depth: 0, colors: false, compact: 3 }));
              break;
            }
            case 106: tempStr = tryStringify(args[++a]); break; // j
            case 100: { // d
              var dv = args[++a];
              if (typeof dv === 'bigint') tempStr = formatBigInt(stylizeNoColor, dv, false);
              else if (typeof dv === 'symbol') tempStr = 'NaN';
              else tempStr = formatNumber(stylizeNoColor, Number(dv), false);
              break;
            }
            case 79: tempStr = inspect(args[++a], opts); break; // O
            case 111: // o
              tempStr = inspect(args[++a], withOptions(opts, { showHidden: true, showProxy: true, depth: 4 }));
              break;
            case 105: { // i
              var iv = args[++a];
              if (typeof iv === 'bigint') tempStr = formatBigInt(stylizeNoColor, iv, false);
              else if (typeof iv === 'symbol') tempStr = 'NaN';
              else tempStr = formatNumber(stylizeNoColor, NumberParseInt(iv), false);
              break;
            }
            case 102: { // f
              var fv = args[++a];
              if (typeof fv === 'symbol') tempStr = 'NaN';
              else tempStr = formatNumber(stylizeNoColor, NumberParseFloat(fv), false);
              break;
            }
            case 99: a += 1; tempStr = ''; break; // c
            case 37: str += first.slice(lastPos, i); lastPos = i + 1; continue; // %
            default: continue;
          }
          if (lastPos !== i - 1) str += first.slice(lastPos, i - 1);
          str += tempStr;
          lastPos = i + 1;
        } else if (next === 37) {
          str += first.slice(lastPos, i);
          lastPos = i + 1;
        }
      }
      if (lastPos !== 0) {
        a++;
        join = ' ';
        if (lastPos < first.length) str += first.slice(lastPos);
      }
    }
    while (a < args.length) {
      var value = args[a];
      str += join;
      str += typeof value !== 'string' ? inspect(value, opts) : value;
      join = ' ';
      a++;
    }
    return str;
  }

  function format() {
    var args = new Array(arguments.length);
    for (var i = 0; i < args.length; i++) args[i] = arguments[i];
    return formatWithOptionsInternal(undefined, args);
  }

  function formatWithOptions(opts) {
    if (opts === null || typeof opts !== 'object') {
      throw typeError('ERR_INVALID_ARG_TYPE',
        'The "inspectOptions" argument must be of type object.' + received(opts));
    }
    var args = new Array(arguments.length - 1);
    for (var i = 1; i < arguments.length; i++) args[i - 1] = arguments[i];
    return formatWithOptionsInternal(opts, args);
  }

  // --- console.table ----------------------------------------------------

  function renderRow(row, widths) {
    var out = '│ ';
    for (var i = 0; i < row.length; i++) {
      out += row[i] + repeat(' ', widths[i] - getStringWidth(row[i]));
      if (i !== row.length - 1) out += ' │ ';
    }
    return out + ' │';
  }

  function renderTable(head, columns) {
    var rows = [];
    var widths = head.map(function (h) { return getStringWidth(h); });
    var longest = 0;
    for (var c = 0; c < columns.length; c++) longest = mathMax(longest, columns[c].length);
    for (var i = 0; i < head.length; i++) {
      var column = columns[i];
      for (var j = 0; j < longest; j++) {
        if (rows[j] === undefined) rows[j] = [];
        var cell = hasOwn(column, j) ? column[j] : '';
        rows[j][i] = cell;
        widths[i] = mathMax(widths[i] || 0, getStringWidth(cell));
      }
    }
    var divider = widths.map(function (w) { return repeat('─', w + 2); });
    var out = '┌' + divider.join('┬') + '┐\n' + renderRow(head, widths) + '\n' +
      '├' + divider.join('┼') + '┤\n';
    for (var r = 0; r < rows.length; r++) out += renderRow(rows[r], widths) + '\n';
    return out + '└' + divider.join('┴') + '┘';
  }

  // The text console.table prints, or undefined when the data is not
  // tabular (console.log is used then).
  function table(data, properties, baseOpts) {
    if (data === null || typeof data !== 'object') return undefined;
    var cellOf = function (v) {
      var depth = v !== null && typeof v === 'object' && !isArray(v) && ObjectKeys(v).length > 2 ? -1 : 0;
      return inspect(v, withOptions({ depth: depth, maxArrayLength: 3, breakLength: Infinity }, baseOpts || {}));
    };
    var indexArray = function (n) {
      var out = [];
      for (var i = 0; i < n; i++) out.push(cellOf(i));
      return out;
    };
    var kind = kindOf(data);
    if (kind === 'Map') {
      var ks = [], vs = [], n = 0;
      var it = mapEntries.call(data);
      for (var step = it.next(); !step.done; step = it.next()) {
        ks.push(cellOf(step.value[0]));
        vs.push(cellOf(step.value[1]));
        n++;
      }
      return renderTable(['(iteration index)', 'Key', 'Values'], [indexArray(n), ks, vs]);
    }
    if (kind === 'Set') {
      var values = [], m = 0;
      var sit = setValues.call(data);
      for (var st = sit.next(); !st.done; st = sit.next()) { values.push(cellOf(st.value)); m++; }
      return renderTable(['(iteration index)', 'Values'], [indexArray(m), values]);
    }
    var map = { __proto__: null };
    var hasPrimitives = false;
    var valuesColumn = [];
    var indexKeys = ObjectKeys(data);
    for (var i = 0; i < indexKeys.length; i++) {
      var item = data[indexKeys[i]];
      var primitive = item === null || (typeof item !== 'function' && typeof item !== 'object');
      if (properties === undefined && primitive) {
        hasPrimitives = true;
        valuesColumn[i] = cellOf(item);
      } else {
        var keys = properties || ObjectKeys(item);
        for (var k = 0; k < keys.length; k++) {
          var key = keys[k];
          if (map[key] === undefined) map[key] = [];
          if ((primitive && properties) || !hasOwn(item, key)) map[key][i] = '';
          else map[key][i] = cellOf(item[key]);
        }
      }
    }
    var head = ObjectKeys(map);
    var cols = head.map(function (h) { return map[h]; });
    if (hasPrimitives) { head.push('Values'); cols.push(valuesColumn); }
    head.unshift('(index)');
    cols.unshift(indexKeys);
    return renderTable(head, cols);
  }

  return {
    inspect: inspect,
    format: format,
    formatWithOptions: formatWithOptions,
    formatWithOptionsInternal: formatWithOptionsInternal,
    inspectBuffer: function (buf, options) {
      // (Called without options, as `buf.inspect()`, it shows the bytes only.)
      var bare = options === null || typeof options !== 'object';
      return formatBuffer(makeContext(bare ? undefined : options), buf, bare);
    },
    stripVTControlCharacters: stripVTControlCharacters,
    table: table,
    getStringWidth: getStringWidth,
  };
})
