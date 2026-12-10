// The JS half of WebCrypto `crypto.subtle` (W3C Web Cryptography API shape):
// algorithm normalization, key-usage rules, `CryptoKey` objects, JWK
// encoding and promise plumbing. The cryptography itself — and every byte of
// key material — stays in Rust (`P`, the primitives built by `prims.rs`).
(function (P, crypto) {
  'use strict';
  var g = globalThis;
  var U8 = Uint8Array;
  var fromBase64 = U8.fromBase64;
  var toBase64 = U8.prototype.toBase64;
  var WM = WeakMap;
  var isView = ArrayBuffer.isView;

  function E(name, msg) { return new DOMException(msg, name); }
  // Calls primitive `f(...args, cb)` — which may finish on a worker thread —
  // and returns a promise settled by its `cb(error, value)`.
  function job(f) {
    var args = Array.prototype.slice.call(arguments, 1);
    return new Promise(function (resolve, reject) {
      args.push(function (e, v) { if (e !== undefined) reject(e); else resolve(v); });
      f.apply(P, args);
    });
  }
  function isObj(v) { return v !== null && (typeof v === 'object' || typeof v === 'function'); }

  // ---------------------------------------------------------------------------
  // Algorithm registry
  // ---------------------------------------------------------------------------
  var SHA = ['SHA-1', 'SHA-256', 'SHA-384', 'SHA-512'];
  var AES = ['AES-GCM', 'AES-CBC', 'AES-CTR', 'AES-KW'];
  var EC = ['ECDSA', 'ECDH'];
  var RSA = ['RSASSA-PKCS1-v1_5', 'RSA-PSS', 'RSA-OAEP'];
  var KDF = ['PBKDF2', 'HKDF'];
  var OKP = ['Ed25519', 'X25519'];
  var CANON = {};
  SHA.concat(['HMAC'], AES, EC, RSA, KDF, OKP).forEach(function (n) { CANON[n.toUpperCase()] = n; });
  var OPS = {
    digest: SHA,
    sign: ['HMAC', 'ECDSA', 'RSASSA-PKCS1-v1_5', 'RSA-PSS', 'Ed25519'],
    verify: ['HMAC', 'ECDSA', 'RSASSA-PKCS1-v1_5', 'RSA-PSS', 'Ed25519'],
    encrypt: ['AES-GCM', 'AES-CBC', 'AES-CTR', 'RSA-OAEP'],
    decrypt: ['AES-GCM', 'AES-CBC', 'AES-CTR', 'RSA-OAEP'],
    generateKey: ['HMAC'].concat(AES, EC, RSA, OKP),
    importKey: ['HMAC'].concat(AES, EC, RSA, KDF, OKP),
    deriveBits: ['PBKDF2', 'HKDF', 'ECDH', 'X25519'],
    wrapKey: ['AES-KW'],
    getKeyLength: ['HMAC'].concat(AES, KDF)
  };
  var CURVES = ['P-256', 'P-384', 'P-521'];
  var USAGES = ['encrypt', 'decrypt', 'sign', 'verify', 'deriveKey', 'deriveBits', 'wrapKey', 'unwrapKey'];

  // Normalize `alg` for `op`: `{ name, p }` where `p` is the dictionary.
  function normalize(alg, op) {
    var p;
    if (typeof alg === 'string') p = { name: alg };
    else if (isObj(alg)) p = alg;
    else throw new TypeError('Algorithm: expected a string or an object');
    var raw = p.name;
    if (raw === undefined) throw new TypeError("Algorithm: missing required member 'name'");
    var name = CANON[String(raw).toUpperCase()];
    if (!name || OPS[op].indexOf(name) < 0) {
      throw E('NotSupportedError', 'Unrecognized algorithm name');
    }
    return { name: name, p: p };
  }
  function required(p, member, what) {
    var v = p[member];
    if (v === undefined) {
      throw new TypeError((what || 'Algorithm') + ": missing required member '" + member + "'");
    }
    return v;
  }
  function hashOf(p) { return normalize(required(p, 'hash'), 'digest').name; }
  function blockBits(hash) { return hash === 'SHA-384' || hash === 'SHA-512' ? 1024 : 512; }
  function unsignedLong(v, what) {
    var n = Number(v);
    if (!isFinite(n)) throw new TypeError(what + ' is not a finite number');
    n = Math.trunc(n) % 4294967296;
    if (n < 0) n += 4294967296;
    return n;
  }
  function bufferSource(v, what) {
    if (v instanceof ArrayBuffer || isView(v)) return v;
    if (typeof SharedArrayBuffer === 'function' && v instanceof SharedArrayBuffer) return v;
    throw new TypeError(what + ' is not a BufferSource');
  }
  function copyBytes(v) {
    if (v instanceof ArrayBuffer) return new U8(v.slice(0));
    return new U8(new U8(v.buffer, v.byteOffset, v.byteLength));
  }

  // ---------------------------------------------------------------------------
  // CryptoKey
  // ---------------------------------------------------------------------------
  var SLOTS = new WM();
  function CryptoKey() { throw new TypeError('Illegal constructor'); }
  function slotOf(k, what) {
    var s = isObj(k) ? SLOTS.get(k) : undefined;
    if (!s) throw new TypeError((what || 'key') + ' is not of type CryptoKey');
    return s;
  }
  ['type', 'extractable', 'algorithm', 'usages'].forEach(function (name) {
    Object.defineProperty(CryptoKey.prototype, name, {
      get: function () { return slotOf(this)[name]; },
      enumerable: true, configurable: true
    });
  });
  Object.defineProperty(CryptoKey.prototype, Symbol.toStringTag,
    { value: 'CryptoKey', configurable: true });
  var inspectCustom = Symbol.for('nodejs.util.inspect.custom');
  Object.defineProperty(CryptoKey.prototype, inspectCustom, {
    value: {
      [inspectCustom](depth, options) {
        if (depth < 0) return this;
        var inspect = arguments[2];
        var s = slotOf(this);
        var o = { type: s.type, extractable: s.extractable, algorithm: s.algorithm, usages: s.usages };
        if (typeof inspect !== 'function') return o;
        var opts = Object.assign({}, options);
        if (opts.depth !== null && opts.depth !== undefined) opts.depth = depth - 1;
        return 'CryptoKey ' + inspect(o, opts);
      }
    }[inspectCustom],
    writable: true, configurable: true
  });
  Object.defineProperty(CryptoKey, 'prototype', { writable: false });
  function makeKey(type, extractable, algorithm, usages) {
    var k = Object.create(CryptoKey.prototype);
    SLOTS.set(k, { type: type, extractable: !!extractable, algorithm: algorithm, usages: usages });
    return k;
  }

  // `usages` → a recognized-usage list (TypeError for a non-KeyUsage value).
  function toUsages(v) {
    if (!isObj(v) || typeof v[Symbol.iterator] !== 'function') {
      throw new TypeError('keyUsages is not a sequence');
    }
    var out = [];
    for (var u of v) {
      u = String(u);
      if (USAGES.indexOf(u) < 0) throw new TypeError("'" + u + "' is not a valid KeyUsage");
      out.push(u);
    }
    return out;
  }
  // Every usage must be in `allowed`; returns them de-duplicated.
  function checkUsages(usages, allowed) {
    for (var i = 0; i < usages.length; i++) {
      if (allowed.indexOf(usages[i]) < 0) throw E('SyntaxError', 'Unsupported key usage: ' + usages[i]);
    }
    return intersect(usages, allowed);
  }
  // The usages also in `allowed`, de-duplicated, in the caller's order.
  function intersect(usages, allowed) {
    return usages.filter(function (u, i) { return allowed.indexOf(u) >= 0 && usages.indexOf(u) === i; });
  }
  function needUsage(key, s, alg, usage) {
    if (s.algorithm.name !== alg) {
      throw E('InvalidAccessError', 'The requested operation is not valid for the provided key');
    }
    if (s.usages.indexOf(usage) < 0) {
      throw E('InvalidAccessError', 'The requested operation is not valid for the provided key');
    }
  }
  function nonEmpty(type, usages) {
    if ((type === 'secret' || type === 'private') && usages.length === 0) {
      throw E('SyntaxError', 'Usages cannot be empty when creating a key.');
    }
  }

  // ---------------------------------------------------------------------------
  // JWK helpers
  // ---------------------------------------------------------------------------
  function b64u(bytes) { return toBase64.call(bytes, { alphabet: 'base64url', omitPadding: true }); }
  function unb64u(s, member) {
    if (typeof s !== 'string') throw E('DataError', "JWK member '" + member + "' is missing or not a string");
    try {
      return fromBase64(s, { alphabet: 'base64url', lastChunkHandling: 'loose' });
    } catch (e) {
      throw E('DataError', "JWK member '" + member + "' is not valid base64url");
    }
  }
  function jwkCommon(jwk, kty, extractable, usages, use) {
    if (!isObj(jwk)) throw new TypeError('keyData is not a JsonWebKey');
    if (jwk.kty !== kty) throw E('DataError', "The JWK 'kty' member is not '" + kty + "'");
    if (usages.length && jwk.use !== undefined && jwk.use !== use) {
      throw E('DataError', "The JWK 'use' member is not '" + use + "'");
    }
    if (jwk.key_ops !== undefined) {
      var ops = Array.from(jwk.key_ops);
      for (var i = 0; i < usages.length; i++) {
        if (ops.indexOf(usages[i]) < 0) {
          throw E('DataError', "The JWK 'key_ops' member does not contain '" + usages[i] + "'");
        }
      }
    }
    if (jwk.ext === false && extractable) {
      throw E('DataError', "The JWK 'ext' member is false but the key is extractable");
    }
  }
  function checkJwkAlg(jwk, expected) {
    if (jwk.alg !== undefined && jwk.alg !== expected) {
      throw E('DataError', "The JWK 'alg' member was not '" + expected + "'");
    }
  }
  var HASH_SUFFIX = { 'SHA-1': '1', 'SHA-256': '256', 'SHA-384': '384', 'SHA-512': '512' };
  function rsaJwkAlg(name, hash) {
    var sfx = HASH_SUFFIX[hash];
    if (name === 'RSASSA-PKCS1-v1_5') return 'RS' + sfx;
    if (name === 'RSA-PSS') return 'PS' + sfx;
    return hash === 'SHA-1' ? 'RSA-OAEP' : 'RSA-OAEP-' + sfx;
  }
  function aesJwkAlg(name, bits) { return 'A' + bits + name.slice(4); }
  var ECDSA_ALG = { 'P-256': 'ES256', 'P-384': 'ES384', 'P-521': 'ES512' };

  // ---------------------------------------------------------------------------
  // Operations (synchronous; the public methods wrap them in promises)
  // ---------------------------------------------------------------------------
  function digest(alg, data) {
    var a = normalize(alg, 'digest');
    return job(P.digest, a.name, bufferSource(data, 'data'));
  }

  function aesLength(p, err) {
    var len = unsignedLong(required(p, 'length'), 'length') & 0xffff;
    if (len !== 128 && len !== 192 && len !== 256) {
      throw E(err, 'AES key length must be 128, 192 or 256 bits');
    }
    return len;
  }
  var AES_USAGES = {
    'AES-GCM': ['encrypt', 'decrypt', 'wrapKey', 'unwrapKey'],
    'AES-CBC': ['encrypt', 'decrypt', 'wrapKey', 'unwrapKey'],
    'AES-CTR': ['encrypt', 'decrypt', 'wrapKey', 'unwrapKey'],
    'AES-KW': ['wrapKey', 'unwrapKey']
  };
  var RSA_USAGES = {
    'RSASSA-PKCS1-v1_5': [['sign'], ['verify']],
    'RSA-PSS': [['sign'], ['verify']],
    'RSA-OAEP': [['decrypt', 'unwrapKey'], ['encrypt', 'wrapKey']]
  };
  var EC_USAGES = {
    ECDSA: [['sign'], ['verify']],
    ECDH: [['deriveKey', 'deriveBits'], []],
    Ed25519: [['sign'], ['verify']],
    X25519: [['deriveKey', 'deriveBits'], []]
  };

  function generateKey(alg, extractable, usages) {
    var a = normalize(alg, 'generateKey');
    usages = toUsages(usages);
    extractable = !!extractable;
    var p = a.p, key, len;
    switch (a.name) {
      case 'HMAC': {
        var hash = hashOf(p);
        len = p.length === undefined ? blockBits(hash) : unsignedLong(p.length, 'length');
        usages = checkUsages(usages, ['sign', 'verify']);
        if (len === 0) throw E('OperationError', 'HMAC key length must not be 0');
        nonEmpty('secret', usages);
        key = makeKey('secret', extractable, { name: 'HMAC', hash: { name: hash }, length: len }, usages);
        P.generateSecret(key, Math.ceil(len / 8));
        return key;
      }
      case 'AES-GCM': case 'AES-CBC': case 'AES-CTR': case 'AES-KW': {
        usages = checkUsages(usages, AES_USAGES[a.name]);
        len = aesLength(p, 'OperationError');
        nonEmpty('secret', usages);
        key = makeKey('secret', extractable, { name: a.name, length: len }, usages);
        P.generateSecret(key, len / 8);
        return key;
      }
      case 'ECDSA': case 'ECDH': {
        var rules = EC_USAGES[a.name];
        checkUsages(usages, rules[0].concat(rules[1]));
        var curve = String(required(p, 'namedCurve'));
        if (CURVES.indexOf(curve) < 0) throw E('NotSupportedError', 'Unsupported namedCurve');
        var algo = { name: a.name, namedCurve: curve };
        var priv = makeKey('private', extractable, algo, intersect(usages, rules[0]));
        var pub = makeKey('public', true, { name: a.name, namedCurve: curve }, intersect(usages, rules[1]));
        nonEmpty('private', slotOf(priv).usages);
        P.ecGenerate(priv, pub, curve);
        return { publicKey: pub, privateKey: priv };
      }
      case 'Ed25519': case 'X25519': {
        var okp = EC_USAGES[a.name];
        checkUsages(usages, okp[0].concat(okp[1]));
        var oPriv = makeKey('private', extractable, { name: a.name }, intersect(usages, okp[0]));
        var oPub = makeKey('public', true, { name: a.name }, intersect(usages, okp[1]));
        nonEmpty('private', slotOf(oPriv).usages);
        P.okpGenerate(oPriv, oPub, a.name);
        return { publicKey: oPub, privateKey: oPriv };
      }
      default: { // RSA
        var r = RSA_USAGES[a.name];
        checkUsages(usages, r[0].concat(r[1]));
        var bits = unsignedLong(required(p, 'modulusLength'), 'modulusLength');
        var e = required(p, 'publicExponent');
        if (!(e instanceof U8)) throw new TypeError('publicExponent is not a Uint8Array');
        var h = hashOf(p);
        var mk = function () {
          return { name: a.name, modulusLength: bits, publicExponent: new U8(e), hash: { name: h } };
        };
        var sk = makeKey('private', extractable, mk(), intersect(usages, r[0]));
        var pk = makeKey('public', true, mk(), intersect(usages, r[1]));
        nonEmpty('private', slotOf(sk).usages);
        return job(P.rsaGenerate, sk, pk, bits, e).then(function () {
          return { publicKey: pk, privateKey: sk };
        });
      }
    }
  }

  var FORMATS = ['raw', 'spki', 'pkcs8', 'jwk'];
  function importKey(format, keyData, alg, extractable, usages) {
    format = String(format);
    if (FORMATS.indexOf(format) < 0) throw new TypeError("'" + format + "' is not a valid KeyFormat");
    if (format === 'jwk') {
      if (!isObj(keyData)) throw new TypeError('keyData is not a JsonWebKey');
    } else {
      keyData = copyBytes(bufferSource(keyData, 'keyData'));
    }
    var a = normalize(alg, 'importKey');
    usages = toUsages(usages);
    extractable = !!extractable;
    var p = a.p, key, bytes, n;
    function unsupported() { throw E('NotSupportedError', 'Unsupported key format for ' + a.name); }
    switch (a.name) {
      case 'HMAC': {
        usages = checkUsages(usages, ['sign', 'verify']);
        var hash = hashOf(p);
        if (format === 'raw') bytes = keyData;
        else if (format === 'jwk') {
          jwkCommon(keyData, 'oct', extractable, usages, 'sig');
          bytes = unb64u(keyData.k, 'k');
          checkJwkAlg(keyData, 'HS' + HASH_SUFFIX[hash]);
        } else unsupported();
        if (bytes.length === 0) throw E('DataError', 'HMAC key data must not be empty');
        var len = bytes.length * 8;
        if (p.length !== undefined) {
          var want = unsignedLong(p.length, 'length');
          if (want > len || want <= len - 8) throw E('DataError', 'Invalid HMAC key length');
          len = want;
        }
        nonEmpty('secret', usages);
        key = makeKey('secret', extractable, { name: 'HMAC', hash: { name: hash }, length: len }, usages);
        P.importSecret(key, bytes);
        return key;
      }
      case 'AES-GCM': case 'AES-CBC': case 'AES-CTR': case 'AES-KW': {
        usages = checkUsages(usages, AES_USAGES[a.name]);
        if (format === 'raw') bytes = keyData;
        else if (format === 'jwk') {
          jwkCommon(keyData, 'oct', extractable, usages, 'enc');
          bytes = unb64u(keyData.k, 'k');
        } else unsupported();
        n = bytes.length * 8;
        if (n !== 128 && n !== 192 && n !== 256) throw E('DataError', 'Invalid AES key length');
        if (format === 'jwk') checkJwkAlg(keyData, aesJwkAlg(a.name, n));
        nonEmpty('secret', usages);
        key = makeKey('secret', extractable, { name: a.name, length: n }, usages);
        P.importSecret(key, bytes);
        return key;
      }
      case 'PBKDF2': case 'HKDF': {
        if (format !== 'raw') unsupported();
        usages = checkUsages(usages, ['deriveKey', 'deriveBits']);
        if (extractable) throw E('SyntaxError', a.name + ' keys are not extractable');
        nonEmpty('secret', usages);
        key = makeKey('secret', false, { name: a.name }, usages);
        P.importSecret(key, keyData);
        return key;
      }
      case 'ECDSA': case 'ECDH': {
        var rules = EC_USAGES[a.name];
        var curve = String(required(p, 'namedCurve'));
        if (CURVES.indexOf(curve) < 0) throw E('NotSupportedError', 'Unsupported namedCurve');
        var algo = { name: a.name, namedCurve: curve };
        var isPrivate;
        if (format === 'jwk') {
          isPrivate = keyData.d !== undefined;
          usages = checkUsages(usages, isPrivate ? rules[0] : rules[1]);
          jwkCommon(keyData, 'EC', extractable, usages, 'sig');
          if (a.name === 'ECDH' && usages.length && keyData.use !== undefined && keyData.use !== 'enc') {
            throw E('DataError', "The JWK 'use' member is not 'enc'");
          }
          if (keyData.crv !== curve) throw E('DataError', "The JWK 'crv' member does not match namedCurve");
          if (a.name === 'ECDSA') checkJwkAlg(keyData, ECDSA_ALG[curve]);
          key = makeKey(isPrivate ? 'private' : 'public', extractable, algo, usages);
          P.ecImportJwk(key, curve, unb64u(keyData.x, 'x'), unb64u(keyData.y, 'y'),
            isPrivate ? unb64u(keyData.d, 'd') : undefined);
        } else {
          isPrivate = format === 'pkcs8';
          usages = checkUsages(usages, isPrivate ? rules[0] : rules[1]);
          key = makeKey(isPrivate ? 'private' : 'public', extractable, algo, usages);
          P.ecImport(key, curve, format, keyData);
        }
        nonEmpty(slotOf(key).type, usages);
        return key;
      }
      case 'Ed25519': case 'X25519': {
        var okp = EC_USAGES[a.name];
        var okPriv;
        if (format === 'jwk') {
          okPriv = keyData.d !== undefined;
          usages = checkUsages(usages, okPriv ? okp[0] : okp[1]);
          jwkCommon(keyData, 'OKP', extractable, usages, a.name === 'Ed25519' ? 'sig' : 'enc');
          if (keyData.crv !== a.name) throw E('DataError', "The JWK 'crv' member is not '" + a.name + "'");
          if (a.name === 'Ed25519' && keyData.alg !== undefined && keyData.alg !== 'Ed25519' &&
              keyData.alg !== 'EdDSA') {
            throw E('DataError', "The JWK 'alg' member was not 'Ed25519'");
          }
          key = makeKey(okPriv ? 'private' : 'public', extractable, { name: a.name }, usages);
          P.okpImportJwk(key, a.name, unb64u(keyData.x, 'x'),
            okPriv ? unb64u(keyData.d, 'd') : undefined);
        } else {
          okPriv = format === 'pkcs8';
          usages = checkUsages(usages, okPriv ? okp[0] : okp[1]);
          key = makeKey(okPriv ? 'private' : 'public', extractable, { name: a.name }, usages);
          P.okpImport(key, a.name, format, keyData);
        }
        nonEmpty(slotOf(key).type, usages);
        return key;
      }
      default: { // RSA
        var r = RSA_USAGES[a.name];
        var h = hashOf(p);
        var priv;
        if (format === 'raw') unsupported();
        if (format === 'jwk') {
          priv = keyData.d !== undefined;
          usages = checkUsages(usages, priv ? r[0] : r[1]);
          jwkCommon(keyData, 'RSA', extractable, usages, a.name === 'RSA-OAEP' ? 'enc' : 'sig');
          checkJwkAlg(keyData, rsaJwkAlg(a.name, h));
          key = makeKey(priv ? 'private' : 'public', extractable, null, usages);
          var opt = function (m) { return keyData[m] === undefined ? undefined : unb64u(keyData[m], m); };
          P.rsaImportJwk(key, unb64u(keyData.n, 'n'), unb64u(keyData.e, 'e'), opt('d'),
            opt('p'), opt('q'), opt('dp'), opt('dq'), opt('qi'));
        } else {
          priv = format === 'pkcs8';
          usages = checkUsages(usages, priv ? r[0] : r[1]);
          key = makeKey(priv ? 'private' : 'public', extractable, null, usages);
          P.rsaImport(key, format, keyData);
        }
        var info = P.rsaInfo(key);
        slotOf(key).algorithm = { name: a.name, modulusLength: info[0], publicExponent: info[1], hash: { name: h } };
        nonEmpty(slotOf(key).type, usages);
        return key;
      }
    }
  }

  function exportKey(format, key) {
    format = String(format);
    if (FORMATS.indexOf(format) < 0) throw new TypeError("'" + format + "' is not a valid KeyFormat");
    var s = slotOf(key);
    var name = s.algorithm.name;
    if (!s.extractable) throw E('InvalidAccessError', 'key is not extractable');
    var jwk;
    if (name === 'HMAC' || AES.indexOf(name) >= 0) {
      if (format === 'raw') return P.exportSecret(key).buffer;
      if (format !== 'jwk') throw E('NotSupportedError', 'Unsupported export format for ' + name);
      var k = P.exportSecret(key);
      jwk = { kty: 'oct', k: b64u(k) };
      jwk.alg = name === 'HMAC' ? 'HS' + HASH_SUFFIX[s.algorithm.hash.name] : aesJwkAlg(name, k.length * 8);
    } else if (EC.indexOf(name) >= 0) {
      if (format !== 'jwk') return P.ecExport(key, format);
      var parts = P.ecExportJwk(key);
      jwk = { kty: 'EC', crv: s.algorithm.namedCurve, x: b64u(parts[0]), y: b64u(parts[1]) };
      if (parts[2]) jwk.d = b64u(parts[2]);
    } else if (OKP.indexOf(name) >= 0) {
      if (format !== 'jwk') return P.okpExport(key, format);
      var op = P.okpExportJwk(key);
      jwk = { kty: 'OKP', crv: name, x: b64u(op[0]) };
      if (op[1]) jwk.d = b64u(op[1]);
    } else if (RSA.indexOf(name) >= 0) {
      if (format === 'raw') throw E('NotSupportedError', 'Unsupported export format for ' + name);
      if (format !== 'jwk') return P.rsaExport(key, format);
      var c = P.rsaExportJwk(key);
      jwk = { kty: 'RSA', n: b64u(c[0]), e: b64u(c[1]) };
      if (c.length > 2) {
        jwk.d = b64u(c[2]); jwk.p = b64u(c[3]); jwk.q = b64u(c[4]);
        jwk.dp = b64u(c[5]); jwk.dq = b64u(c[6]); jwk.qi = b64u(c[7]);
      }
      jwk.alg = rsaJwkAlg(name, s.algorithm.hash.name);
    } else {
      throw E('NotSupportedError', 'Unsupported export format for ' + name);
    }
    jwk.key_ops = s.usages.slice();
    jwk.ext = s.extractable;
    return jwk;
  }

  function signOrVerify(verify, alg, key, signature, data) {
    var a = normalize(alg, verify ? 'verify' : 'sign');
    var s = slotOf(key);
    if (verify) signature = copyBytes(bufferSource(signature, 'signature'));
    data = bufferSource(data, 'data');
    needUsage(key, s, a.name, verify ? 'verify' : 'sign');
    switch (a.name) {
      case 'HMAC':
        return verify ? P.hmacVerify(key, s.algorithm.hash.name, signature, data)
          : P.hmacSign(key, s.algorithm.hash.name, data);
      case 'Ed25519':
        return verify ? P.edVerify(key, signature, data) : P.edSign(key, data);
      case 'ECDSA': {
        var h = hashOf(a.p);
        return verify ? P.ecdsaVerify(key, h, signature, data) : P.ecdsaSign(key, h, data);
      }
      default: {
        var pss = a.name === 'RSA-PSS';
        var salt = pss ? unsignedLong(required(a.p, 'saltLength'), 'saltLength') : 0;
        var hh = s.algorithm.hash.name;
        return verify ? P.rsaVerify(key, pss ? 'pss' : 'pkcs1', hh, salt, signature, data)
          : job(P.rsaSign, key, pss ? 'pss' : 'pkcs1', hh, salt, data);
      }
    }
  }

  // Encrypt/decrypt without the usage check (shared with wrap/unwrap).
  function cipher(enc, a, key, data) {
    var p = a.p;
    switch (a.name) {
      case 'AES-CBC':
        return P.aesCbc(enc, key, bufferSource(required(p, 'iv'), 'iv'), data);
      case 'AES-CTR':
        return P.aesCtr(key, bufferSource(required(p, 'counter'), 'counter'),
          unsignedLong(required(p, 'length'), 'length') & 0xff, data);
      case 'AES-GCM': {
        var iv = bufferSource(required(p, 'iv'), 'iv');
        var aad = p.additionalData === undefined ? undefined : bufferSource(p.additionalData, 'additionalData');
        var tag = p.tagLength === undefined ? 128 : unsignedLong(p.tagLength, 'tagLength') & 0xff;
        if ([32, 64, 96, 104, 112, 120, 128].indexOf(tag) < 0) {
          throw E('OperationError', tag + ' is not a valid AES-GCM tag length');
        }
        return P.aesGcm(enc, key, iv, aad, tag, data);
      }
      case 'AES-KW':
        return P.aesKw(enc, key, data);
      default: { // RSA-OAEP
        var label = p.label === undefined ? undefined : bufferSource(p.label, 'label');
        return job(P.rsaOaep, enc, key, slotOf(key).algorithm.hash.name, label, data);
      }
    }
  }
  function encryptOrDecrypt(enc, alg, key, data) {
    var a = normalize(alg, enc ? 'encrypt' : 'decrypt');
    var s = slotOf(key);
    data = copyBytes(bufferSource(data, 'data'));
    needUsage(key, s, a.name, enc ? 'encrypt' : 'decrypt');
    return cipher(enc, a, key, data);
  }

  function lengthOrNull(v) { return v === undefined || v === null ? null : unsignedLong(v, 'length'); }
  function derive(a, key, length) {
    var p = a.p;
    switch (a.name) {
      case 'PBKDF2': case 'HKDF': {
        if (length === null || length % 8 !== 0) throw E('OperationError', 'Invalid length');
        var h = hashOf(p);
        var salt = bufferSource(required(p, 'salt'), 'salt');
        if (a.name === 'PBKDF2') {
          var it = unsignedLong(required(p, 'iterations'), 'iterations');
          if (it === 0) throw E('OperationError', 'iterations must not be zero');
          return job(P.pbkdf2, key, h, salt, it, length);
        }
        return P.hkdf(key, h, salt, bufferSource(required(p, 'info'), 'info'), length);
      }
      default: { // ECDH, X25519
        var pub = required(p, 'public');
        var ps = slotOf(pub, 'public');
        var ks = slotOf(key);
        if (ps.type !== 'public') throw E('InvalidAccessError', 'algorithm.public is not a public key');
        if (ps.algorithm.name !== ks.algorithm.name || ps.algorithm.namedCurve !== ks.algorithm.namedCurve) {
          throw E('InvalidAccessError', 'algorithm.public does not match the base key');
        }
        var secret = a.name === 'X25519' ? P.x25519(key, pub) : P.ecdh(key, pub);
        if (length === null) return secret;
        if (length > secret.byteLength * 8) throw E('OperationError', 'length is too large');
        var out = new U8(secret, 0, Math.ceil(length / 8)).slice();
        if (length % 8) out[out.length - 1] &= (0xff << (8 - length % 8)) & 0xff;
        return out.buffer;
      }
    }
  }
  function deriveBits(alg, key, length) {
    var a = normalize(alg, 'deriveBits');
    var s = slotOf(key, 'baseKey');
    length = lengthOrNull(length);
    needUsage(key, s, a.name, 'deriveBits');
    return derive(a, key, length);
  }
  function keyLength(alg) {
    var a = normalize(alg, 'getKeyLength');
    if (a.name === 'HMAC') {
      var h = hashOf(a.p);
      if (a.p.length === undefined) return blockBits(h);
      var n = unsignedLong(a.p.length, 'length');
      if (n === 0) throw new TypeError('HMAC length must not be 0');
      return n;
    }
    if (AES.indexOf(a.name) >= 0) return aesLength(a.p, 'OperationError');
    return null;
  }
  function deriveKey(alg, key, derivedType, extractable, usages) {
    var a = normalize(alg, 'deriveBits');
    normalize(derivedType, 'importKey');
    var len = keyLength(derivedType);
    var s = slotOf(key, 'baseKey');
    needUsage(key, s, a.name, 'deriveKey');
    return Promise.resolve(derive(a, key, len)).then(function (bits) {
      return importKey('raw', bits, derivedType, extractable, usages);
    });
  }

  function wrapKey(format, key, wrappingKey, alg) {
    var a;
    try { a = normalize(alg, 'wrapKey'); } catch (e) { a = normalize(alg, 'encrypt'); }
    var ws = slotOf(wrappingKey, 'wrappingKey');
    slotOf(key);
    needUsage(wrappingKey, ws, a.name, 'wrapKey');
    var exported = exportKey(format, key);
    var bytes = format === 'jwk' ? new g.TextEncoder().encode(JSON.stringify(exported)) : exported;
    return cipher(true, a, wrappingKey, bytes);
  }
  function unwrapKey(format, wrapped, unwrappingKey, alg, unwrappedAlg, extractable, usages) {
    var a;
    try { a = normalize(alg, 'wrapKey'); } catch (e) { a = normalize(alg, 'decrypt'); }
    wrapped = copyBytes(bufferSource(wrapped, 'wrappedKey'));
    var us = slotOf(unwrappingKey, 'unwrappingKey');
    needUsage(unwrappingKey, us, a.name, 'unwrapKey');
    return Promise.resolve(cipher(false, a, unwrappingKey, wrapped)).then(function (bytes) {
      var data = bytes;
      if (format === 'jwk') {
        try { data = JSON.parse(new g.TextDecoder().decode(bytes)); } catch (e) {
          throw E('DataError', 'The unwrapped key is not a valid JWK');
        }
      }
      return importKey(format, data, unwrappedAlg, extractable, usages);
    });
  }

  // ---------------------------------------------------------------------------
  // SubtleCrypto
  // ---------------------------------------------------------------------------
  function SubtleCrypto() { throw new TypeError('Illegal constructor'); }
  var subtle = Object.create(SubtleCrypto.prototype);
  function method(name, length, fn) {
    var f = {
      [name]: async function () {
        return fn.apply(undefined, arguments);
      }
    }[name];
    Object.defineProperty(f, 'length', { value: length, configurable: true });
    Object.defineProperty(SubtleCrypto.prototype, name,
      { value: f, writable: true, enumerable: true, configurable: true });
  }
  method('encrypt', 3, function (alg, key, data) { return encryptOrDecrypt(true, alg, key, data); });
  method('decrypt', 3, function (alg, key, data) { return encryptOrDecrypt(false, alg, key, data); });
  method('sign', 3, function (alg, key, data) { return signOrVerify(false, alg, key, undefined, data); });
  method('verify', 4, function (alg, key, sig, data) { return signOrVerify(true, alg, key, sig, data); });
  method('digest', 2, digest);
  method('generateKey', 3, generateKey);
  method('deriveKey', 5, deriveKey);
  method('deriveBits', 2, deriveBits);
  method('importKey', 5, importKey);
  method('exportKey', 2, exportKey);
  method('wrapKey', 4, wrapKey);
  method('unwrapKey', 7, unwrapKey);
  Object.defineProperty(SubtleCrypto.prototype, Symbol.toStringTag,
    { value: 'SubtleCrypto', configurable: true });
  Object.defineProperty(SubtleCrypto, 'prototype', { writable: false });

  Object.defineProperty(Object.getPrototypeOf(crypto), 'subtle', {
    get: function () { return subtle; }, enumerable: true, configurable: true
  });
  // (A global the script defined before a deferred install keeps its own
  // value: src/host/lazy.rs.)
  var own = Object.prototype.hasOwnProperty;
  if (!own.call(g, 'SubtleCrypto'))
    Object.defineProperty(g, 'SubtleCrypto', { value: SubtleCrypto, writable: true, configurable: true });
  if (!own.call(g, 'CryptoKey'))
    Object.defineProperty(g, 'CryptoKey', { value: CryptoKey, writable: true, configurable: true });
})
