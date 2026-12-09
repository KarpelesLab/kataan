// node:repl and node:inspector(/promises) from an ES module: their named
// exports.
import { start, REPLServer, Recoverable, writer, builtinModules } from 'node:repl';
import { url, Session, console as ic } from 'node:inspector';
import { Session as PSession } from 'node:inspector/promises';
import repl from 'repl';

console.log(typeof start, typeof REPLServer, typeof Recoverable, typeof writer, Array.isArray(builtinModules));
console.log(repl.start === start, url(), typeof Session, typeof PSession, typeof ic.log);
