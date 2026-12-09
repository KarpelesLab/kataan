// The new builtins from an ES module: named and default imports.
import { serialize, deserialize, Serializer } from 'node:v8';
import v8 from 'v8';
import { isatty, WriteStream } from 'node:tty';
import { isDate, isAsyncFunction } from 'node:util/types';
import { join as pjoin, sep } from 'node:path/posix';
import { join as wjoin } from 'path/win32';
import { text, json } from 'node:stream/consumers';
import { ReadableStream, TextEncoderStream } from 'node:stream/web';
import { Console, log } from 'node:console';
import { O_RDONLY, SIGINT } from 'node:constants';
import constants from 'constants';
import punycode, { toASCII } from 'node:punycode';
import { inspect } from 'node:sys';
import * as types from 'util/types';

console.log(deserialize(serialize({ a: [1] })).a[0], typeof Serializer, v8.serialize === serialize);
console.log(isatty(-1), typeof WriteStream);
console.log(isDate(new Date()), isAsyncFunction(async () => {}), types.isMap(new Map()));
console.log(pjoin('a', 'b'), sep, wjoin('a', 'b'));
console.log(await text(new ReadableStream({ start(c) { c.enqueue('hi'); c.close(); } })));
console.log(JSON.stringify(await json(['{"k":', '2}'])), typeof TextEncoderStream);
console.log(typeof Console, log === console.log);
console.log(O_RDONLY, SIGINT, constants.O_RDONLY);
console.log(toASCII('bücher.de'), punycode.toUnicode('xn--bcher-kva.de'));
console.log(inspect({ x: 1 }));
