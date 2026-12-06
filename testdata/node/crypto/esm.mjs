// node:crypto from an ES module: named imports, the default export and the
// bare `crypto` specifier resolve to the same builtin.
import crypto, { createHash, createHmac, randomUUID, webcrypto, subtle, constants, KeyObject } from 'node:crypto';
import * as ns from 'crypto';
import bare from 'crypto';

console.log(createHash('sha256').update('esm').digest('hex'));
console.log(createHmac('sha1', 'k').update('esm').digest('base64'));
console.log(typeof randomUUID(), webcrypto === globalThis.crypto, subtle === globalThis.crypto.subtle);
console.log(constants.RSA_PKCS1_PSS_PADDING, typeof KeyObject.from);
console.log(bare === crypto, ns.default === crypto, ns.createHash === createHash);
console.log(Object.keys(ns).filter((k) => k !== 'default').sort().join(','));
const digest = await subtle.digest('SHA-256', new TextEncoder().encode('esm'));
console.log(Buffer.from(digest).toString('hex') === createHash('sha256').update('esm').digest('hex'));
