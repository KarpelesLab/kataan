// Web platform classes print through the inspectors Node gives them.
const util = require('util');
console.log(new URL('https://user:pw@example.com:8080/p/a?x=1#h'));
console.log([new URL('http://a/')]);
console.log({ u: new URL('file:///tmp/x') });
console.log(new URLSearchParams('a=1&b=2&a=3'));
console.log(new URLSearchParams());
console.log(new URLSearchParams({ long: 'x'.repeat(40), longer: 'y'.repeat(40) }));
console.log(util.inspect(new URLSearchParams('q=1'), { depth: -1 }));
console.log(new TextEncoder());
console.log(new TextDecoder());
console.log(new AbortController());
console.log(AbortSignal.abort());
console.log(new Blob(['abc'], { type: 'text/plain' }));
console.log(util.inspect({ nested: { deeper: new URL('http://h/') } }, { depth: 1 }));
