// The builtin aliases and subpaths, `builtinModules`, `util.types`,
// `node:console`'s `Console`, `node:stream/web` and `node:constants`.
'use strict';
const Module = require('module');
const util = require('util');
const path = require('path');
const os = require('os');
const fs = require('fs');

// --- registry
const mine = ['console', 'constants', 'path/posix', 'path/win32', 'punycode', 'stream/consumers',
  'stream/web', 'sys', 'tty', 'util/types', 'v8'];
for (const n of mine) {
  console.log(n, Module.builtinModules.includes(n), Module.isBuiltin(n), Module.isBuiltin('node:' + n));
}
console.log('test', Module.builtinModules.includes('test'), Module.builtinModules.includes('node:test'),
  Module.isBuiltin('test'), Module.isBuiltin('node:test'));
console.log('sorted', Module.builtinModules.join() === Module.builtinModules.slice().sort().join());
try { require('test'); } catch (e) { console.log('require test:', e.code); }

// --- the same objects
console.log('util/types', require('util/types') === util.types, require('node:util/types') === util.types);
console.log('path/posix', require('path/posix') === path.posix, require('node:path/posix') === path.posix);
console.log('path/win32', require('path/win32') === path.win32, require('node:path/win32') === path.win32);
console.log('sys', require('sys') === util, require('node:sys') === util);
console.log('console', require('console') === console, require('node:console') === console);
console.log(require('path/win32').join('a', 'b'), require('path/posix').join('a', 'b'));

// --- util.types
console.log(Object.keys(util.types).sort().join());
const t = util.types;
async function af() {}
function* gf() {}
async function* agf() {}
console.log('isAsyncFunction', t.isAsyncFunction(af), t.isAsyncFunction(async () => {}), t.isAsyncFunction(agf),
  t.isAsyncFunction(gf), t.isAsyncFunction(function () {}), t.isAsyncFunction(1));
console.log('isGeneratorFunction', t.isGeneratorFunction(gf), t.isGeneratorFunction(agf), t.isGeneratorFunction(af),
  t.isGeneratorFunction(() => {}), t.isGeneratorFunction({}));
console.log('isGeneratorObject', t.isGeneratorObject(gf()), t.isGeneratorObject(agf()), t.isGeneratorObject({}),
  t.isGeneratorObject([][Symbol.iterator]()));
console.log('isExternal', t.isExternal({}), t.isExternal(null));
console.log('isKeyObject', t.isKeyObject({}), t.isKeyObject(null), t.isCryptoKey({}), t.isCryptoKey(1));
console.log('isModuleNamespaceObject', t.isModuleNamespaceObject({}), t.isModuleNamespaceObject(Object.create(null)));

// --- console
console.log(Object.keys(console).sort().join());
const { Console } = require('console');
const { Writable } = require('stream');
let out = '', err = '';
const sink = (f) => new Writable({ write(c, e, cb) { f(String(c)); cb(); } });
const c = new Console({ stdout: sink((s) => { out += s; }), stderr: sink((s) => { err += s; }) });
console.log(Object.keys(c).join());
console.log(c instanceof Console, console instanceof Console, {} instanceof Console, Console.name, Console.length);
c.log('a %s %d', 'b', 1);
c.info({ x: [1, 2] });
c.group('G');
c.debug('in group');
c.group();
c.dirxml('deeper', 2);
c.groupEnd();
c.groupEnd();
c.count();
c.count();
c.count('k');
c.countReset();
c.count();
c.table([{ a: 1, b: 'x' }, { a: 22 }]);
c.table([[1, 2], [3]]);
c.table('not tabular');
c.dir({ a: { b: { c: { d: 1 } } } }, { depth: 0 });
c.error('to %s', 'stderr');
c.warn(new Error('w').message);
c.assert(true, 'never');
c.assert(false, 'failed %d', 7);
c.assert(false);
const { log } = c;
log('detached');
console.log(JSON.stringify(out));
console.log(JSON.stringify(err));
const fn = Console(sink(() => {}));
console.log(fn instanceof Console, typeof fn.log);
for (const bad of [() => new Console({}), () => new Console({ stdout: sink(() => {}), stderr: {} }),
  () => new Console({ stdout: sink(() => {}), groupIndentation: -1 })]) {
  try { bad(); } catch (e) { console.log(e.name, e.code, e.message); }
}
let indented = '';
const c4 = new Console({ stdout: sink((s) => { indented += s; }), groupIndentation: 4 });
c4.group('x');
c4.log('y\nz');
console.log(JSON.stringify(indented));

// --- stream/web
const web = require('stream/web');
console.log(Object.keys(web).sort().join());
console.log(Object.keys(web).every((k) => web[k] === globalThis[k]));

// --- constants
const constants = require('constants');
console.log(Object.getPrototypeOf(constants), Object.isFrozen(constants));
console.log(JSON.stringify(Object.getOwnPropertyDescriptor(constants, 'O_RDONLY')));
const groups = [os.constants.dlopen, os.constants.errno, os.constants.priority, os.constants.signals, fs.constants];
console.log(groups.every((g) => Object.keys(g).every((k) => constants[k] === g[k])));
console.log(constants.SIGINT, constants.SIGTERM, constants.SIGKILL, constants.ENOENT, constants.EACCES,
  constants.O_RDONLY, constants.S_IFDIR, constants.PRIORITY_HIGH);
console.log(Object.keys(os.constants).join(), os.constants.UV_UDP_REUSEADDR, JSON.stringify(os.constants.priority));
