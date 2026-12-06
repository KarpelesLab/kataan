// Primitive values through console.log and util.inspect.
const util = require('util');
const vals = [
  0, -0, 1, -1, 1.5, -2.25, 1e21, 1e-7, 123456789012, NaN, Infinity, -Infinity,
  0.1 + 0.2, 2 ** 53, Number.MAX_VALUE, Number.MIN_VALUE,
  10n, -5n, 12345678901234567890n,
  true, false, undefined, null,
  Symbol(), Symbol('desc'), Symbol.iterator, Symbol.for('reg'), Symbol('a b\nc'),
  '', 'abc', "it's", 'say "hi"', 'both \' and "', 'all \' " `', "all ' \" ` ${x}",
  'tab\there', 'nl\nhere', 'cr\rhere', 'nul\0x', 'bell\x07', 'esc\x1b[0m', 'del\x7f',
  'c1\x85\x9f', 'nbsp\xa0ok', 'back\\slash', 'v\vf\fb\b', 'unicode é ü 中文 😀',
  'lone \ud800 high', 'lone \udc00 low',
];
for (const v of vals) {
  console.log(util.inspect(v));
}
console.log(vals.slice(0, 16));
console.log(0, -0, 1.5, 10n, true, undefined, null, Symbol('x'));
console.log('top level string is bare', 'abc', "it's");
console.log(['nested strings are quoted', "it's", 'say "hi"']);
console.log(util.inspect('x'.repeat(10), { maxStringLength: 4 }));
console.log(util.inspect('x'.repeat(10), { maxStringLength: 9 }));
console.log(util.inspect(['abcdefgh'], { maxStringLength: 3 }));
console.log(util.inspect('hello', { maxStringLength: 0 }));
console.log(util.inspect(1234567.891, { numericSeparator: true }));
console.log(util.inspect(-1234567, { numericSeparator: true }));
console.log(util.inspect(123, { numericSeparator: true }));
console.log(util.inspect(1234, { numericSeparator: true }));
console.log(util.inspect(0.0001234, { numericSeparator: true }));
console.log(util.inspect(1.23456789, { numericSeparator: true }));
console.log(util.inspect(1e21, { numericSeparator: true }));
console.log(util.inspect(NaN, { numericSeparator: true }));
console.log(util.inspect(123456789n, { numericSeparator: true }));
console.log(util.inspect(-123456789n, { numericSeparator: true }));
console.log(util.inspect([1000000, 2000.5, 30n ** 5n], { numericSeparator: true }));
