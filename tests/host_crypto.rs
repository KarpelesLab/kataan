//! §4.4 WebCrypto (`crypto.subtle`, `crypto.getRandomValues`,
//! `crypto.randomUUID`) — integration tests.
//!
//! Each test installs the web globals, timers and `crypto`, runs an async
//! snippet, drives the event loop so its promises settle, and asserts on the
//! captured `console.log` lines.
//!
//! Known-answer vectors are from the standards (FIPS 180 "abc", RFC 4231
//! HMAC, RFC 6070-style / RFC 7914 PBKDF2, RFC 5869 HKDF, the GCM spec's test
//! case 3, RFC 3394 AES-KW). The `V` fixture holds keys, signatures and
//! ciphertexts produced once by Node.js 22's WebCrypto (deterministic outputs
//! are compared byte for byte; randomized ones — ECDSA, PSS, OAEP — are
//! verified/decrypted here). Node is not needed to run these tests.

use kataan::nbexec::Interp;
use kataan::parser::Parser;

/// Node-generated fixture (see the module docs).
const V: &str = r#"{"rsaJwk":{"key_ops":["sign"],"ext":true,"kty":"RSA","n":"kbOrd2RnxTDAzLktr5ipn7YsIrCZ5OZfkpbuIHujqHSyrcyDlgRxMZUw1oJZseNSsUA3VNOK4FQNcq6AD31ouomlWl60Kgmgg4E47Mz-Xw9aDTNEKDKpynrSpdGfD4aDTDjMAsjurNorYmYdI6N6Mcyuf39DzVhLxbt0kFAr6CAYa5Tn5D_Pg_1mpzIftdRI_BHD2vk5U1VgBcMa_kIrBJn9VtVJtiIkTLRLZyRA5ELh7aFUpkHnjxgmJu8UwATIFsbLF8E3mXC8gLXPFJsK0-qYns4yVdH3AddtfxbU16GCuEosATdx6C6-rkXxGCi0dPHUUil2Y0FFKovmCRbnqw","e":"AQAB","d":"CxvMZOvuJXtUF8e-k0wWaADhreYSYFYCz2WxKMovGMwyRfdOc6-fBGLAOHqeZWZUNa4UXzlJtf9yjwh9kbDEEq96letGh-CisPlh4lwMFin7eaoroMz2uQ39kCWX9P0SdvXq8q4TKcabLC4Q5q4IxlHkCVXQpjqnJvTl1uLl62qkPdWjxi5uktcmNn90oZvjqyA6e0kOxznfXiSzgXszeAlu3H8u9_cam-ftJyOdCYC2juF0beX6SYxOshIOGLxSNmVql1oDYhKEFOTHZms3rUMeRAn-GdTn1FQCOOxTbgl5aCuoPpvyJoZa5jyVTYPgPXFPnKhmerX7cVtpUDMZQQ","p":"xE9n785v80UACnP6bOqSYlZe8h6nqQcoiyoviwYycyagnClaVHDSK0x0tjZaO944vdwyWNRctRqVHZEuy_JvsR-UbTdDTxEdvd21znOSC6rQrhF5h0_UTBr76jQ0Efjwbxiwg7J82MGbpqwdqkccaPzVbZnU64QS2BmZR8Al6bs","q":"vgD1loKoKppwlUJDY-g6smebpbu6Nvb9mOm2qJ7PN4wogM9PRAKRUWndoxsYS9_dqqE65ZVQ0D8Ya3tPWxH5xHnc5Ean6rbQ2h60F7D9EkNt0-pkk9_jsTENhfouVKEqFghWLYlu-Mw9bPVgE7-Iq3LW-eZ5easjUUNIwoKk4tE","dp":"u0LT7tmJyRFk_JOtqwAIK24gm-3KGV8OudHAEGoU7etHAjAgTrRgh5UjMD2gzcMpdVL7Y-kPlmKJI-8-KKZXDSsGtzgkKOQ27srzhsCP7DlBXwqkVwM7jG2hKMQrd4l0MUXn-3jjxxDInbFJiwjSfQPRw_8eMJuILkQdB2ivwck","dq":"kocQ3lLCt6BExIbGi8yzP5RxT1233N2bcwqCCAX5DgBz1-qIWY2VXfDDsR6bHSB2xTjzv8vn98FA5trAtx3kvaWxOQZYRsVXyW62OjMO57_CehQgHn4iDSskH7dxdWiYmUcylomPYCW6FUYiIvipwHae3TflZHQbl3bJLOAtopE","qi":"TztAxLteGcKV-Un7wIhCiVvc25CFHee5x0C-Xij7vTLgYHmje4lRtPRWQCrqskOT89LazbE9QHxqrATVVSkiQzl0YPc2wiI7S3Ho4hrs6LHznwiC3r1H5HkfERXWA7wDTCS3AcFAtyWiiTrUYhnaBl-yXArJve8di1XoMVunKsM","alg":"RS256"},"rsaPkcs8":"308204be020100300d06092a864886f70d0101010500048204a8308204a4020100028201010091b3ab776467c530c0ccb92daf98a99fb62c22b099e4e65f9296ee207ba3a874b2adcc83960471319530d68259b1e352b1403754d38ae0540d72ae800f7d68ba89a55a5eb42a09a0838138ecccfe5f0f5a0d33442832a9ca7ad2a5d19f0f86834c38cc02c8eeacda2b62661d23a37a31ccae7f7f43cd584bc5bb7490502be820186b94e7e43fcf83fd66a7321fb5d448fc11c3daf93953556005c31afe422b0499fd56d549b622244cb44b672440e442e1eda154a641e78f182626ef14c004c816c6cb17c1379970bc80b5cf149b0ad3ea989ece3255d1f701d76d7f16d4d7a182b84a2c013771e82ebeae45f11828b474f1d45229766341452a8be60916e7ab0203010001028201000b1bcc64ebee257b5417c7be934c166800e1ade612605602cf65b128ca2f18cc3245f74e73af9f0462c0387a9e65665435ae145f3949b5ff728f087d91b0c412af7a95eb4687e0a2b0f961e25c0c1629fb79aa2ba0ccf6b90dfd902597f4fd1276f5eaf2ae1329c69b2c2e10e6ae08c651e40955d0a63aa726f4e5d6e2e5eb6aa43dd5a3c62e6e92d726367f74a19be3ab203a7b490ec739df5e24b3817b3378096edc7f2ef7f71a9be7ed27239d0980b68ee1746de5fa498c4eb2120e18bc5236656a975a0362128414e4c7666b37ad431e4409fe19d4e7d4540238ec536e0979682ba83e9bf226865ae63c954d83e03d714f9ca8667ab5fb715b695033194102818100c44f67efce6ff345000a73fa6cea9262565ef21ea7a907288b2a2f8b06327326a09c295a5470d22b4c74b6365a3bde38bddc3258d45cb51a951d912ecbf26fb11f946d37434f111dbdddb5ce73920baad0ae1179874fd44c1afbea343411f8f06f18b083b27cd8c19ba6ac1daa471c68fcd56d99d4eb8412d8199947c025e9bb02818100be00f59682a82a9a7095424363e83ab2679ba5bbba36f6fd98e9b6a89ecf378c2880cf4f4402915169dda31b184bdfddaaa13ae59550d03f186b7b4f5b11f9c479dce446a7eab6d0da1eb417b0fd12436dd3ea6493dfe3b1310d85fa2e54a12a1608562d896ef8cc3d6cf56013bf88ab72d6f9e67979ab23514348c282a4e2d102818100bb42d3eed989c91164fc93adab00082b6e209bedca195f0eb9d1c0106a14edeb470230204eb460879523303da0cdc3297552fb63e90f96628923ef3e28a6570d2b06b7382428e436eecaf386c08fec39415f0aa457033b8c6da128c42b7789743145e7fb78e3c710c89db1498b08d27d03d1c3ff1e309b882e441d0768afc1c902818100928710de52c2b7a044c486c68bccb33f94714f5db7dcdd9b730a820805f90e0073d7ea88598d955df0c3b11e9b1d2076c538f3bfcbe7f7c140e6dac0b71de4bda5b139065846c557c96eb63a330ee7bfc27a14201e7e220d2b241fb77175689899473296898f6025ba15462222f8a9c0769edd37e564741b9776c92ce02da2910281804f3b40c4bb5e19c295f949fbc08842895bdcdb90851de7b9c740be5e28fbbd32e06079a37b8951b4f456402aeab24393f3d2dacdb13d407c6aac04d555292243397460f736c2223b4b71e8e21aece8b1f39f0882debd47e4791f1115d603bc034c24b701c140b725a2893ad46219da065fb25c0ac9bdef1d8b55e8315ba72ac3","rsaSpki":"30820122300d06092a864886f70d01010105000382010f003082010a028201010091b3ab776467c530c0ccb92daf98a99fb62c22b099e4e65f9296ee207ba3a874b2adcc83960471319530d68259b1e352b1403754d38ae0540d72ae800f7d68ba89a55a5eb42a09a0838138ecccfe5f0f5a0d33442832a9ca7ad2a5d19f0f86834c38cc02c8eeacda2b62661d23a37a31ccae7f7f43cd584bc5bb7490502be820186b94e7e43fcf83fd66a7321fb5d448fc11c3daf93953556005c31afe422b0499fd56d549b622244cb44b672440e442e1eda154a641e78f182626ef14c004c816c6cb17c1379970bc80b5cf149b0ad3ea989ece3255d1f701d76d7f16d4d7a182b84a2c013771e82ebeae45f11828b474f1d45229766341452a8be60916e7ab0203010001","rsaPkcs1Sig":"4dbb21cd2edc9349d16c677d81447694b766f0a618eae9581222568b449363fb02c798a4f25895894ddd17662f602985f410f1f643eb54a19ffc5b20e3d4d1c2d491d1ec5b052923af73aeedf0e06c80d963c77114912422fb647b440a48fea6354e598a89c0536714ef1532f5abac2c29bd1934e294cc864d8aa52a4f559804161aba1bd1743db8647419cf60856fb87a6140d6c46329c4a5b569d40ad7a23c18792f982994b398427c4992d6a22921db5eb5152d45726792526361823e8cbb92db9218af9e824ca0ea69750e926fffd610b639dfc688e1532d50494a03d0a758818dd871defc65360b14136718a8038e4ce0db8f70bffc78bcb9bc2e310f43","rsaPssSig":"2ed564566d0be6b3272d470e5e93dfc4ab49c695d4143cd8f8c79e054cbe8aadb1597ba88c0ce12a6a68aa78e7ce0176584c38af99cda87b24c0c32f680ce235b1c3dab62a71b066dc2b90378cc190fa616029b5eef16762402abcc030096fd56750df2b453b8bebc8a5a6eb6c1599bcba70cf57978e6905c739f28808bbcb747ce111f0744a59ea7efb1432cfca08be776bb19b0ee19fafc64cb7952bce7e4963d84f92d6a46d2dd3bfaa574cba38a6a6e847ce420ee4b621e61409fdc8dc9493aed90912f9faa1b450490478db030099e30b12ef02e799ec97d3164eacff03f39aa2ab1018dd9134aaf402e41d1e0b8004d1f78d8ea0e47d18c9d4d8891fb6","rsaOaepCt":"574230fb76342b1d545151dd66c2c2edac7eb8bf4aa6646ef293f8255025bbde1175acb298557cc11ccd2cc43460db806106933058c2a2ca4ee9fd6a5bdf576e704f2cdb9ad993102afb423a901c14ff32810194d16129b0a2a17f308a941efe073c1f61f2bcaf36829af34bf0970d519af20965ddfccad37f6d4b3c35fbc4cc5357e5d8914eafbda19531c572df029762aceafa6145713ed205cce693530f32e9bcbebef74de9169ed096c367abe5bcfa7f2f73c488d65713f73d14995a379e57f80b8a701abe91a15deeb6ca33b99ccab4456e5b3d63daad3d38d60cf09ccb843b647347971ab80dcb591f05b0da556c9bc312f5a7941d9f128fadc661afeb","P-256":{"jwk":{"key_ops":["sign"],"ext":true,"kty":"EC","x":"uUS_T8guRweUVSVZy3BzCIHb0NmZKMH8XCPJOMMtRLw","y":"OD-YfC9ll4mAViMjUtVw3eiCfZRSD9FgsIAJaYxJmb4","crv":"P-256","d":"5cJorH-Lfnm6IK9vOPzgOnm6fbC2_0FUmEq76OUEIDI"},"pkcs8":"308187020100301306072a8648ce3d020106082a8648ce3d030107046d306b0201010420e5c268ac7f8b7e79ba20af6f38fce03a79ba7db0b6ff4154984abbe8e5042032a14403420004b944bf4fc82e470794552559cb70730881dbd0d99928c1fc5c23c938c32d44bc383f987c2f6597898056232352d570dde8827d94520fd160b08009698c4999be","spki":"3059301306072a8648ce3d020106082a8648ce3d03010703420004b944bf4fc82e470794552559cb70730881dbd0d99928c1fc5c23c938c32d44bc383f987c2f6597898056232352d570dde8827d94520fd160b08009698c4999be","raw":"04b944bf4fc82e470794552559cb70730881dbd0d99928c1fc5c23c938c32d44bc383f987c2f6597898056232352d570dde8827d94520fd160b08009698c4999be","sig":"60c0927379bacee5085da4aae72ea7459d2601c3bb6b2d0ac5d41e825b2b8eb89196f1251051c50218385ef2e7a708008e49c616d3bca1ca32417a3f80df7771"},"P-384":{"jwk":{"key_ops":["sign"],"ext":true,"kty":"EC","x":"QDoXlokjiwgxEyD9fUwhBxxfe6HZSrQdt3FruMNRSbq-IBE9x1PmFRGff7CNkqbS","y":"z-2K7pn9kvNp0YJNdWp0aG-IlqdfWJldRAGP-ZZaa21GmYrz8WXJJS9z68m4T9XQ","crv":"P-384","d":"fJCUzBBsd0_1SkHphiZbEfM35V-Ei-l2dD44q4foGH9qN7BRcG5mAry2HrWFOVgt"},"pkcs8":"3081b6020100301006072a8648ce3d020106052b8104002204819e30819b02010104307c9094cc106c774ff54a41e986265b11f337e55f848be976743e38ab87e8187f6a37b051706e6602bcb61eb58539582da16403620004403a179689238b08311320fd7d4c21071c5f7ba1d94ab41db7716bb8c35149babe20113dc753e615119f7fb08d92a6d2cfed8aee99fd92f369d1824d756a74686f8896a75f58995d44018ff9965a6b6d46998af3f165c9252f73ebc9b84fd5d0","spki":"3076301006072a8648ce3d020106052b8104002203620004403a179689238b08311320fd7d4c21071c5f7ba1d94ab41db7716bb8c35149babe20113dc753e615119f7fb08d92a6d2cfed8aee99fd92f369d1824d756a74686f8896a75f58995d44018ff9965a6b6d46998af3f165c9252f73ebc9b84fd5d0","raw":"04403a179689238b08311320fd7d4c21071c5f7ba1d94ab41db7716bb8c35149babe20113dc753e615119f7fb08d92a6d2cfed8aee99fd92f369d1824d756a74686f8896a75f58995d44018ff9965a6b6d46998af3f165c9252f73ebc9b84fd5d0","sig":"2d08cbd44771405943ff075af73d1cdc44e5caad98489dab97e096c4473b74c2356fa176f952adcc4b6a294c09adc8ace6f4ef53dd8ff0cd4212a26569ebaa6bf6d3bcef7e410661cd8ed98af96aeb0c90b190ac658212fbeb5cbc0529b695cf"},"ecdh":{"a":{"key_ops":["deriveBits"],"ext":true,"kty":"EC","x":"WzxRKY0qoV5l8tv-TSSDHnOjr5tEgfUrI8sbb9zVt7c","y":"NgNklfpSzu0Y6LQuWgEZOMuBP2mOq2fJ3nPWbdDC0mQ","crv":"P-256","d":"KZu3RPmexEiYsAfpFDm5oCNAYZ7loGViYmU6YOlgSek"},"bPub":"044dfd2232547aa11e76ad8d6b801ebfb54e91a13f0a4f58daf791aae25b0884d65b88fddddbbb99a4245cab8aff65070103638725cb131416c188e587db38af15","shared":"5480d4b4bdd3ff66a748141009d12e5a0d94cd1f77c8c930485b319585787973"},"cbc":"cf96862a7dbcc09c937f578eef0ea0e674ad77bae040263d9ca88af8a1734bd3","ctr":"3c441f32ce07822364d7a2990e50bb1390dcf07a729615b8537aaafb90b8ec834be90bda27f92f1d","kw":"82411ff6087a66d62017515ba203110bc2feec094cbfe525b4c31eda5f938881e80df16191cb167d","gcm96":"7a7b92125bb64503569e5cc2ae70d918185065ffb22e94423f60ac57"}"#;

/// Runs `body` inside an async function (with `S` = `crypto.subtle`, `V` =
/// the fixture and `hex`/`unhex`/`te` helpers in scope), settles the event
/// loop and returns the console lines. An escaping rejection prints
/// `UNCAUGHT <name> <message>`.
fn run(body: &str) -> Vec<String> {
    let src = format!(
        "const V = {V};\n\
         const S = crypto.subtle; const te = new TextEncoder();\n\
         const hex = b => new Uint8Array(b).toHex();\n\
         const unhex = s => Uint8Array.fromHex(s);\n\
         const fail = async (p) => {{ try {{ await p; return 'resolved'; }} catch (e) {{ return e.name; }} }};\n\
         (async () => {{\n{body}\n}})().catch(e => console.log('UNCAUGHT', e && e.name, e && e.message));\n"
    );
    let program = Parser::parse_program(&src).expect("parse snippet");
    let mut interp = Interp::new();
    kataan::host::web::install(&mut interp);
    kataan::host::timers::install(&mut interp);
    kataan::host::subtle::install(&mut interp);
    interp.run(&program).expect("run snippet");
    kataan::host::timers::run_event_loop(&mut interp).expect("event loop");
    interp
        .output()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn check(body: &str, expected: &[&str]) {
    let got = run(body);
    assert_eq!(got, expected, "snippet:\n{body}");
}

#[test]
fn digest_fips180_abc() {
    check(
        r"
        for (const h of ['SHA-1', 'sha-256', {name: 'SHA-384'}, 'SHA-512'])
          console.log(hex(await S.digest(h, te.encode('abc'))));
        console.log(hex(await S.digest('SHA-256', new ArrayBuffer(0))));
        const d = await S.digest('SHA-256', new DataView(te.encode('xabcx').buffer, 1, 3));
        console.log(d instanceof ArrayBuffer, hex(d).slice(0, 8));
        ",
        &[
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "true ba7816bf",
        ],
    );
}

#[test]
fn hmac_rfc4231() {
    check(
        r"
        const k1 = new Uint8Array(20).fill(0x0b);
        for (const h of ['SHA-256', 'SHA-384', 'SHA-512']) {
          const k = await S.importKey('raw', k1, {name: 'HMAC', hash: h}, false, ['sign', 'verify']);
          const sig = await S.sign('HMAC', k, te.encode('Hi There'));
          console.log(hex(sig), await S.verify('HMAC', k, sig, te.encode('Hi There')),
            await S.verify('HMAC', k, sig, te.encode('Hi there')));
        }
        const jefe = await S.importKey('raw', te.encode('Jefe'), {name: 'HMAC', hash: 'SHA-256'}, false, ['sign']);
        console.log(hex(await S.sign('HMAC', jefe, te.encode('what do ya want for nothing?'))));
        ",
        &[
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7 true false",
            "afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59cfaea9ea9076ede7f4af152e8b2fa9cb6 true false",
            "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854 true false",
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ],
    );
}

#[test]
fn hmac_keys_generate_and_jwk() {
    check(
        r"
        const k = await S.generateKey({name: 'HMAC', hash: 'SHA-512'}, true, ['verify', 'sign', 'sign']);
        console.log(k.type, k.extractable, k.algorithm.name, k.algorithm.hash.name, k.algorithm.length, k.usages.join());
        console.log(new Uint8Array(await S.exportKey('raw', k)).length);
        const jwk = await S.exportKey('jwk', k);
        console.log(jwk.kty, jwk.alg, jwk.ext, jwk.key_ops.join(), jwk.k.length);
        const back = await S.importKey('jwk', jwk, {name: 'HMAC', hash: 'SHA-512'}, true, ['sign']);
        const m = te.encode('m');
        console.log(hex(await S.sign('HMAC', back, m)) === hex(await S.sign('HMAC', k, m)));
        console.log(await fail(S.importKey('jwk', {...jwk, alg: 'HS256'}, {name: 'HMAC', hash: 'SHA-512'}, true, ['sign'])));
        console.log(Object.prototype.toString.call(k), k instanceof CryptoKey);
        try { new CryptoKey(); } catch (e) { console.log(e.name); }
        ",
        &[
            "secret true HMAC SHA-512 1024 verify,sign",
            "128",
            "oct HS512 true verify,sign 171",
            "true",
            "DataError",
            "[object CryptoKey] true",
            "TypeError",
        ],
    );
}

#[test]
fn pbkdf2_and_hkdf_vectors() {
    check(
        r"
        const pw = await S.importKey('raw', te.encode('password'), 'PBKDF2', false, ['deriveBits']);
        console.log(hex(await S.deriveBits({name: 'PBKDF2', hash: 'SHA-256', salt: te.encode('salt'), iterations: 1}, pw, 256)));
        console.log(hex(await S.deriveBits({name: 'PBKDF2', hash: 'SHA-256', salt: te.encode('salt'), iterations: 4096}, pw, 256)));
        console.log(hex(await S.deriveBits({name: 'PBKDF2', hash: 'SHA-1', salt: te.encode('salt'), iterations: 2}, pw, 160)));
        const ikm = await S.importKey('raw', new Uint8Array(22).fill(0x0b), 'HKDF', false, ['deriveBits', 'deriveKey']);
        console.log(hex(await S.deriveBits({name: 'HKDF', hash: 'SHA-256',
          salt: unhex('000102030405060708090a0b0c'), info: unhex('f0f1f2f3f4f5f6f7f8f9')}, ikm, 336)));
        const ak = await S.deriveKey({name: 'HKDF', hash: 'SHA-256', salt: new Uint8Array(0), info: new Uint8Array(0)},
          ikm, {name: 'AES-GCM', length: 128}, true, ['encrypt']);
        console.log(ak.algorithm.name, ak.algorithm.length, ak.usages.join());
        console.log(await fail(S.deriveBits({name: 'PBKDF2', hash: 'SHA-256', salt: te.encode('s'), iterations: 0}, pw, 256)));
        console.log(await fail(S.deriveBits({name: 'HKDF', hash: 'SHA-256', salt: te.encode('s'), info: te.encode('')}, ikm, 7)));
        console.log(await fail(S.importKey('raw', te.encode('p'), 'PBKDF2', true, ['deriveBits'])));
        console.log(await fail(S.exportKey('raw', pw)));
        ",
        &[
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
            "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957",
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
            "AES-GCM 128 encrypt",
            "OperationError",
            "OperationError",
            "SyntaxError",
            "InvalidAccessError",
        ],
    );
}

#[test]
fn aes_gcm_known_answer_and_tamper() {
    check(
        r"
        const k = await S.importKey('raw', unhex('feffe9928665731c6d6a8f9467308308'), 'AES-GCM', false, ['encrypt', 'decrypt']);
        const p = unhex('d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255');
        const iv = unhex('cafebabefacedbaddecaf888');
        const ct = await S.encrypt({name: 'AES-GCM', iv}, k, p);
        console.log(hex(ct));
        console.log(hex(await S.decrypt({name: 'AES-GCM', iv}, k, ct)) === hex(p));
        const bad = new Uint8Array(ct); bad[bad.length - 1] ^= 1;
        console.log(await fail(S.decrypt({name: 'AES-GCM', iv}, k, bad)));
        console.log(await fail(S.encrypt({name: 'AES-GCM', iv, tagLength: 100}, k, p)));
        const k2 = await S.importKey('raw', Uint8Array.from({length: 16}, (_, i) => i), 'AES-GCM', false, ['encrypt', 'decrypt']);
        const iv2 = Uint8Array.from({length: 12}, (_, i) => 0xf0 + i);
        const c2 = await S.encrypt({name: 'AES-GCM', iv: iv2, additionalData: te.encode('aad'), tagLength: 96}, k2, te.encode('kataan webcrypto'));
        console.log(hex(c2) === V.gcm96);
        console.log(new TextDecoder().decode(await S.decrypt({name: 'AES-GCM', iv: iv2, additionalData: te.encode('aad'), tagLength: 96}, k2, c2)));
        console.log(await fail(S.decrypt({name: 'AES-GCM', iv: iv2, additionalData: te.encode('aaX'), tagLength: 96}, k2, c2)));
        ",
        &[
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f59854d5c2af327cd64a62cf35abd2ba6fab4",
            "true",
            "OperationError",
            "OperationError",
            "true",
            "kataan webcrypto",
            "OperationError",
        ],
    );
}

#[test]
fn aes_cbc_ctr_kw() {
    check(
        r"
        const raw = Uint8Array.from({length: 16}, (_, i) => i);
        const iv = Uint8Array.from({length: 16}, (_, i) => 0xf0 + i);
        const msg = te.encode('kataan webcrypto');
        const cbc = await S.importKey('raw', raw, 'AES-CBC', true, ['encrypt', 'decrypt']);
        const c = await S.encrypt({name: 'AES-CBC', iv}, cbc, msg);
        console.log(hex(c) === V.cbc, new TextDecoder().decode(await S.decrypt({name: 'AES-CBC', iv}, cbc, c)));
        console.log(await fail(S.decrypt({name: 'AES-CBC', iv}, cbc, new Uint8Array(15))));
        console.log(await fail(S.encrypt({name: 'AES-CBC', iv: new Uint8Array(8)}, cbc, msg)));
        const ctr = await S.importKey('raw', raw, 'AES-CTR', false, ['encrypt', 'decrypt']);
        const counter = new Uint8Array(16).fill(0xff);
        const x = await S.encrypt({name: 'AES-CTR', counter, length: 8}, ctr, new Uint8Array(40));
        console.log(hex(x) === V.ctr);
        console.log(hex(await S.decrypt({name: 'AES-CTR', counter, length: 8}, ctr, x)) === hex(new Uint8Array(40)));
        console.log(await fail(S.encrypt({name: 'AES-CTR', counter, length: 1}, ctr, new Uint8Array(48))));
        const kek = await S.importKey('raw', raw, 'AES-KW', false, ['wrapKey', 'unwrapKey']);
        const data = await S.importKey('raw', unhex('00112233445566778899aabbccddeeff'), 'AES-CBC', true, ['encrypt']);
        console.log(hex(await S.wrapKey('raw', data, kek, 'AES-KW')));
        const hm = await S.importKey('raw', new Uint8Array(32).fill(7), {name: 'HMAC', hash: 'SHA-256'}, true, ['sign']);
        const w = await S.wrapKey('raw', hm, kek, 'AES-KW');
        console.log(hex(w) === V.kw);
        const un = await S.unwrapKey('raw', w, kek, 'AES-KW', {name: 'HMAC', hash: 'SHA-256'}, true, ['sign']);
        console.log(hex(await S.exportKey('raw', un)) === hex(new Uint8Array(32).fill(7)));
        const bad = new Uint8Array(w); bad[0] ^= 1;
        console.log(await fail(S.unwrapKey('raw', bad, kek, 'AES-KW', {name: 'HMAC', hash: 'SHA-256'}, true, ['sign'])));
        const jw = await S.exportKey('jwk', cbc);
        console.log(jw.alg, jw.k);
        console.log(await fail(S.importKey('raw', new Uint8Array(20), 'AES-CBC', false, ['encrypt'])));
        console.log(await fail(S.generateKey({name: 'AES-CBC', length: 100}, false, ['encrypt'])));
        ",
        &[
            "true kataan webcrypto",
            "OperationError",
            "OperationError",
            "true",
            "true",
            "OperationError",
            "1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5",
            "true",
            "true",
            "OperationError",
            "A128CBC AAECAwQFBgcICQoLDA0ODw",
            "DataError",
            "OperationError",
        ],
    );
}

#[test]
fn wrap_jwk_with_aes_gcm() {
    check(
        r"
        const wk = await S.generateKey({name: 'AES-GCM', length: 256}, false, ['wrapKey', 'unwrapKey']);
        const ec = await S.generateKey({name: 'ECDSA', namedCurve: 'P-256'}, true, ['sign', 'verify']);
        const iv = new Uint8Array(12);
        const w = await S.wrapKey('jwk', ec.privateKey, wk, {name: 'AES-GCM', iv});
        const back = await S.unwrapKey('jwk', w, wk, {name: 'AES-GCM', iv}, {name: 'ECDSA', namedCurve: 'P-256'}, false, ['sign']);
        const sig = await S.sign({name: 'ECDSA', hash: 'SHA-256'}, back, te.encode('m'));
        console.log(back.type, back.extractable, await S.verify({name: 'ECDSA', hash: 'SHA-256'}, ec.publicKey, sig, te.encode('m')));
        ",
        &["private false true"],
    );
}

#[test]
fn ecdsa_node_keys_and_signatures() {
    check(
        r"
        const msg = te.encode('kataan webcrypto');
        for (const [crv, h] of [['P-256', 'SHA-256'], ['P-384', 'SHA-384']]) {
          const v = V[crv];
          const sk = await S.importKey('jwk', v.jwk, {name: 'ECDSA', namedCurve: crv}, true, ['sign']);
          const pk = await S.importKey('spki', unhex(v.spki), {name: 'ECDSA', namedCurve: crv}, true, ['verify']);
          const pk2 = await S.importKey('raw', unhex(v.raw), {name: 'ECDSA', namedCurve: crv}, true, ['verify']);
          const sk2 = await S.importKey('pkcs8', unhex(v.pkcs8), {name: 'ECDSA', namedCurve: crv}, true, ['sign']);
          console.log(crv, await S.verify({name: 'ECDSA', hash: h}, pk, unhex(v.sig), msg),
            await S.verify({name: 'ECDSA', hash: h}, pk2, unhex(v.sig), te.encode('other')));
          const mine = await S.sign({name: 'ECDSA', hash: h}, sk2, msg);
          console.log(new Uint8Array(mine).length, await S.verify({name: 'ECDSA', hash: h}, pk, mine, msg));
          console.log(hex(await S.exportKey('spki', pk2)) === v.spki, hex(await S.exportKey('raw', pk)) === v.raw);
          const j = await S.exportKey('jwk', sk2);
          console.log(j.kty, j.crv, j.x === v.jwk.x, j.y === v.jwk.y, j.d === v.jwk.d, j.key_ops.join());
          const p8 = await S.exportKey('pkcs8', sk);
          const sk3 = await S.importKey('pkcs8', p8, {name: 'ECDSA', namedCurve: crv}, true, ['sign']);
          console.log((await S.exportKey('jwk', sk3)).d === v.jwk.d);
          console.log(await fail(S.exportKey('raw', sk)), await fail(S.exportKey('spki', sk)));
        }
        console.log(await fail(S.importKey('spki', unhex(V['P-256'].spki), {name: 'ECDSA', namedCurve: 'P-384'}, true, ['verify'])));
        console.log(await fail(S.importKey('jwk', V['P-256'].jwk, {name: 'ECDSA', namedCurve: 'P-384'}, true, ['sign'])));
        console.log(await fail(S.importKey('raw', new Uint8Array(65), {name: 'ECDSA', namedCurve: 'P-256'}, true, ['verify'])));
        console.log(await fail(S.generateKey({name: 'ECDSA', namedCurve: 'P-192'}, true, ['sign'])));
        ",
        &[
            "P-256 true false",
            "64 true",
            "true true",
            "EC P-256 true true true sign",
            "true",
            "InvalidAccessError InvalidAccessError",
            "P-384 true false",
            "96 true",
            "true true",
            "EC P-384 true true true sign",
            "true",
            "InvalidAccessError InvalidAccessError",
            "DataError",
            "DataError",
            "DataError",
            "NotSupportedError",
        ],
    );
}

#[test]
fn ecdh_shared_secret_and_derive_key() {
    check(
        r"
        const a = await S.importKey('jwk', {...V.ecdh.a, key_ops: undefined}, {name: 'ECDH', namedCurve: 'P-256'}, false, ['deriveBits', 'deriveKey']);
        const b = await S.importKey('raw', unhex(V.ecdh.bPub), {name: 'ECDH', namedCurve: 'P-256'}, true, []);
        console.log(hex(await S.deriveBits({name: 'ECDH', public: b}, a, 256)) === V.ecdh.shared);
        console.log(hex(await S.deriveBits({name: 'ECDH', public: b}, a, 12)) === (V.ecdh.shared.slice(0, 2) + (parseInt(V.ecdh.shared.slice(2, 4), 16) & 0xf0).toString(16).padStart(2, '0')));
        console.log(await fail(S.deriveBits({name: 'ECDH', public: b}, a, 512)));
        const k = await S.deriveKey({name: 'ECDH', public: b}, a, {name: 'HMAC', hash: 'SHA-256', length: 256}, true, ['sign']);
        console.log(hex(await S.exportKey('raw', k)) === V.ecdh.shared);
        const x = await S.generateKey({name: 'ECDH', namedCurve: 'P-384'}, true, ['deriveBits']);
        const y = await S.generateKey({name: 'ECDH', namedCurve: 'P-384'}, true, ['deriveBits']);
        const s1 = hex(await S.deriveBits({name: 'ECDH', public: y.publicKey}, x.privateKey, 384));
        const s2 = hex(await S.deriveBits({name: 'ECDH', public: x.publicKey}, y.privateKey, 384));
        console.log(s1 === s2, s1.length, x.publicKey.usages.length, x.privateKey.usages.join());
        console.log(await fail(S.deriveBits({name: 'ECDH', public: y.publicKey}, a, 256)));
        console.log(await fail(S.deriveBits({name: 'ECDH', public: x.privateKey}, y.privateKey, 256)));
        ",
        &[
            "true",
            "true",
            "OperationError",
            "true",
            "true 96 0 deriveBits",
            "InvalidAccessError",
            "InvalidAccessError",
        ],
    );
}

#[test]
fn rsa_node_keys() {
    check(
        r"
        const msg = te.encode('kataan webcrypto');
        const sk = await S.importKey('jwk', V.rsaJwk, {name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256'}, true, ['sign']);
        console.log(sk.algorithm.modulusLength, sk.algorithm.publicExponent.join(), sk.algorithm.hash.name);
        console.log(hex(await S.sign('RSASSA-PKCS1-v1_5', sk, msg)) === V.rsaPkcs1Sig);
        const pk = await S.importKey('spki', unhex(V.rsaSpki), {name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256'}, true, ['verify']);
        console.log(await S.verify('RSASSA-PKCS1-v1_5', pk, unhex(V.rsaPkcs1Sig), msg),
          await S.verify('RSASSA-PKCS1-v1_5', pk, unhex(V.rsaPkcs1Sig), te.encode('x')));
        console.log(hex(await S.exportKey('spki', pk)) === V.rsaSpki);
        const j = await S.exportKey('jwk', sk);
        console.log(['n', 'e', 'd', 'p', 'q', 'dp', 'dq', 'qi'].every(m => j[m] === V.rsaJwk[m]), j.alg);
        const p8 = await S.importKey('pkcs8', unhex(V.rsaPkcs8), {name: 'RSASSA-PKCS1-v1_5', hash: 'SHA-256'}, true, ['sign']);
        console.log(hex(await S.sign('RSASSA-PKCS1-v1_5', p8, msg)) === V.rsaPkcs1Sig);
        const pss = await S.importKey('spki', unhex(V.rsaSpki), {name: 'RSA-PSS', hash: 'SHA-256'}, false, ['verify']);
        console.log(await S.verify({name: 'RSA-PSS', saltLength: 32}, pss, unhex(V.rsaPssSig), msg),
          await S.verify({name: 'RSA-PSS', saltLength: 20}, pss, unhex(V.rsaPssSig), msg));
        const pssSk = await S.importKey('pkcs8', unhex(V.rsaPkcs8), {name: 'RSA-PSS', hash: 'SHA-256'}, false, ['sign']);
        const mine = await S.sign({name: 'RSA-PSS', saltLength: 32}, pssSk, msg);
        console.log(await S.verify({name: 'RSA-PSS', saltLength: 32}, pss, mine, msg));
        const dec = await S.importKey('pkcs8', unhex(V.rsaPkcs8), {name: 'RSA-OAEP', hash: 'SHA-256'}, false, ['decrypt']);
        console.log(new TextDecoder().decode(await S.decrypt({name: 'RSA-OAEP', label: te.encode('lbl')}, dec, unhex(V.rsaOaepCt))));
        console.log(await fail(S.decrypt({name: 'RSA-OAEP', label: te.encode('xxx')}, dec, unhex(V.rsaOaepCt))));
        const enc = await S.importKey('jwk', {kty: 'RSA', n: V.rsaJwk.n, e: V.rsaJwk.e}, {name: 'RSA-OAEP', hash: 'SHA-256'}, true, ['encrypt']);
        const ct = await S.encrypt({name: 'RSA-OAEP'}, enc, msg);
        console.log(new TextDecoder().decode(await S.decrypt({name: 'RSA-OAEP'}, dec, ct)));
        console.log(await fail(S.importKey('jwk', V.rsaJwk, {name: 'RSA-PSS', hash: 'SHA-256'}, true, ['sign'])));
        console.log(await fail(S.importKey('spki', unhex(V.rsaSpki), {name: 'RSA-OAEP', hash: 'SHA-256'}, true, ['decrypt'])));
        console.log(await fail(S.exportKey('raw', pk)));
        ",
        &[
            "2048 1,0,1 SHA-256",
            "true",
            "true false",
            "true",
            "true RS256",
            "true",
            "true false",
            "true",
            "kataan webcrypto",
            "OperationError",
            "kataan webcrypto",
            "DataError",
            "SyntaxError",
            "NotSupportedError",
        ],
    );
}

#[test]
fn rsa_generate_round_trip() {
    check(
        r"
        const kp = await S.generateKey({name: 'RSA-OAEP', modulusLength: 1024,
          publicExponent: new Uint8Array([1, 0, 1]), hash: 'SHA-1'}, true, ['encrypt', 'decrypt', 'wrapKey']);
        console.log(kp.publicKey.type, kp.privateKey.type, kp.publicKey.usages.join(), kp.privateKey.usages.join(),
          kp.publicKey.extractable, kp.privateKey.algorithm.modulusLength);
        const ct = await S.encrypt('RSA-OAEP', kp.publicKey, te.encode('hi'));
        console.log(new Uint8Array(ct).length, new TextDecoder().decode(await S.decrypt('RSA-OAEP', kp.privateKey, ct)));
        const j = await S.exportKey('jwk', kp.privateKey);
        console.log(j.alg, Object.keys(j).filter(k => k.length <= 2).sort().join());
        ",
        &[
            "public private encrypt,wrapKey decrypt true 1024",
            "128 hi",
            "RSA-OAEP d,dp,dq,e,n,p,q,qi",
        ],
    );
}

#[test]
fn error_shapes() {
    check(
        r"
        const k = await S.generateKey({name: 'AES-GCM', length: 128}, false, ['encrypt']);
        const iv = new Uint8Array(12);
        console.log(await fail(S.digest('MD5', new Uint8Array(1))));
        console.log(await fail(S.digest({}, new Uint8Array(1))));
        console.log(await fail(S.digest('SHA-256', 'not bytes')));
        console.log(await fail(S.decrypt({name: 'AES-GCM', iv}, k, new Uint8Array(32)))); // no 'decrypt' usage
        console.log(await fail(S.encrypt({name: 'AES-CBC', iv: new Uint8Array(16)}, k, new Uint8Array(1))));
        console.log(await fail(S.exportKey('raw', k)));
        console.log(await fail(S.sign('HMAC', k, new Uint8Array(1))));
        console.log(await fail(S.encrypt({name: 'AES-GCM', iv}, {}, new Uint8Array(1))));
        console.log(await fail(S.generateKey({name: 'AES-GCM', length: 128}, false, ['sign'])));
        console.log(await fail(S.generateKey({name: 'AES-GCM', length: 128}, false, [])));
        console.log(await fail(S.generateKey({name: 'AES-GCM', length: 128}, false, ['bogus'])));
        console.log(await fail(S.importKey('pem', new Uint8Array(16), 'AES-GCM', false, ['encrypt'])));
        console.log(await fail(S.importKey('spki', new Uint8Array(16), 'AES-GCM', false, ['encrypt'])));
        console.log(await fail(S.importKey('raw', new Uint8Array(16), 'AES-GCM', false, ['encrypt'])) );
        const e = await S.digest('nope', new Uint8Array(1)).catch(e => e);
        console.log(e instanceof DOMException, e.code, typeof S.digest(), S.digest.length, S.importKey.length);
        console.log(Object.prototype.toString.call(S), crypto.subtle === S);
        ",
        &[
            "NotSupportedError",
            "TypeError",
            "TypeError",
            "InvalidAccessError",
            "InvalidAccessError",
            "InvalidAccessError",
            "InvalidAccessError",
            "TypeError",
            "SyntaxError",
            "SyntaxError",
            "TypeError",
            "TypeError",
            "NotSupportedError",
            "resolved",
            "true 9 object 2 5",
            "[object SubtleCrypto] true",
        ],
    );
}

#[test]
fn random_values_and_uuid() {
    check(
        r"
        const a = crypto.getRandomValues(new Uint8Array(32));
        console.log(a.length, a.some(x => x !== 0));
        const u = crypto.randomUUID();
        console.log(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(u), u !== crypto.randomUUID());
        try { crypto.getRandomValues(new Uint8Array(65537)); } catch (e) { console.log(e.name); }
        try { crypto.getRandomValues(new Float64Array(1)); } catch (e) { console.log(e.name); }
        ",
        &[
            "32 true",
            "true true",
            "QuotaExceededError",
            "TypeMismatchError",
        ],
    );
}

/// RFC 8032 §7.1 TEST 1 and RFC 7748 §6.1 keys, with their PKCS#8 / SPKI /
/// JWK encodings as Node.js 22's WebCrypto exports them.
const OKP: &str = r#"{
  "ed": {"seed": "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
    "pkcs8": "302e020100300506032b6570042204209d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
    "spki": "302a300506032b6570032100d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
    "raw": "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
    "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo", "d": "nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A",
    "sig": "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"},
  "x": {"pkcs8": "302e020100300506032b656e0422042077076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
    "spki": "302a300506032b656e0321008520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a",
    "x": "hSDwCYkwp1R0i33ctD73Wg2_Og0mOBr066SpjqqbTmo", "d": "dwdtCnMYpX08FsFyUbJmRd9ML4frwJkqsXf7pR25LCo",
    "bobPub": "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f",
    "bobPriv": "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
    "shared": "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"}
}"#;

#[test]
fn ed25519_rfc8032_and_formats() {
    check(
        &format!(
            r"
        const O = {OKP}.ed;
        const sk = await S.importKey('pkcs8', unhex(O.pkcs8), 'Ed25519', true, ['sign']);
        console.log(sk.type, sk.algorithm.name, sk.usages.join(), sk.extractable);
        console.log(hex(await S.sign('Ed25519', sk, new Uint8Array(0))) === O.sig);
        const pk = await S.importKey('raw', unhex(O.raw), {{name: 'Ed25519'}}, true, ['verify']);
        console.log(await S.verify('Ed25519', pk, unhex(O.sig), new Uint8Array(0)));
        console.log(await S.verify('Ed25519', pk, unhex(O.sig), new Uint8Array(1)));
        console.log(await S.verify('Ed25519', pk, unhex(O.sig).slice(1), new Uint8Array(0)));
        console.log(hex(await S.exportKey('spki', pk)) === O.spki, hex(await S.exportKey('pkcs8', sk)) === O.pkcs8);
        const jwk = await S.exportKey('jwk', sk);
        console.log(jwk.kty, jwk.crv, jwk.x === O.x, jwk.d === O.d, jwk.key_ops.join(), jwk.ext, jwk.alg);
        const pj = await S.exportKey('jwk', pk);
        console.log(pj.x === O.x, pj.d, pj.key_ops.join());
        const sk2 = await S.importKey('jwk', {{kty: 'OKP', crv: 'Ed25519', x: O.x, d: O.d}}, 'Ed25519', false, ['sign']);
        const pk2 = await S.importKey('spki', unhex(O.spki), 'Ed25519', false, ['verify']);
        console.log(hex(await S.sign('Ed25519', sk2, te.encode('hi'))) === hex(await S.sign('Ed25519', sk, te.encode('hi'))));
        console.log(await S.verify('Ed25519', pk2, await S.sign('Ed25519', sk2, te.encode('hi')), te.encode('hi')));
        const g = await S.generateKey('Ed25519', true, ['sign', 'verify']);
        console.log(g.publicKey.usages.join(), g.privateKey.usages.join(), g.publicKey.algorithm.name);
        const m = te.encode('message');
        console.log(await S.verify('Ed25519', g.publicKey, await S.sign('Ed25519', g.privateKey, m), m));
        console.log(hex(await S.exportKey('raw', g.publicKey)).length);
        console.log(await fail(S.importKey('raw', new Uint8Array(31), 'Ed25519', true, ['verify'])));
        console.log(await fail(S.generateKey('Ed25519', true, ['encrypt'])));
        console.log(await fail(S.importKey('jwk', {{kty: 'OKP', crv: 'Ed25519', x: O.x, d: O.x}}, 'Ed25519', true, ['sign'])));
        console.log(await fail(S.importKey('jwk', {{kty: 'OKP', crv: 'X25519', x: O.x}}, 'Ed25519', true, ['verify'])));
        console.log(await fail(S.importKey('spki', unhex(O.spki.slice(0, -2)), 'Ed25519', true, ['verify'])));
        console.log(await fail(S.importKey('pkcs8', unhex({OKP}.x.pkcs8), 'Ed25519', true, ['sign'])));
        console.log(await fail(S.exportKey('raw', sk)));
        console.log(await fail(S.sign('Ed25519', pk, m)));
        "
        ),
        &[
            "private Ed25519 sign true",
            "true",
            "true",
            "false",
            "false",
            "true true",
            "OKP Ed25519 true true sign true undefined",
            "true undefined verify",
            "true",
            "true",
            "verify sign Ed25519",
            "true",
            "64",
            "DataError",
            "SyntaxError",
            "DataError",
            "DataError",
            "DataError",
            "DataError",
            "InvalidAccessError",
            "InvalidAccessError",
        ],
    );
}

#[test]
fn x25519_rfc7748_and_derive() {
    check(
        &format!(
            r"
        const O = {OKP}.x;
        const alice = await S.importKey('pkcs8', unhex(O.pkcs8), 'X25519', true, ['deriveBits', 'deriveKey']);
        const bobPub = await S.importKey('raw', unhex(O.bobPub), 'X25519', true, []);
        console.log(alice.algorithm.name, alice.usages.join(), bobPub.type, bobPub.usages.length);
        console.log(hex(await S.deriveBits({{name: 'X25519', public: bobPub}}, alice, 256)) === O.shared);
        console.log(hex(await S.deriveBits({{name: 'X25519', public: bobPub}}, alice, null)) === O.shared);
        console.log(hex(await S.deriveBits({{name: 'X25519', public: bobPub}}, alice, 12)));
        // Bob's side, from a JWK private key built from his raw scalar.
        const alicePub = await S.importKey('spki', unhex(O.spki), 'X25519', true, []);
        const bob = await S.importKey('pkcs8', unhex('302e020100300506032b656e04220420' + O.bobPriv), 'X25519', false, ['deriveBits']);
        console.log(hex(await S.deriveBits({{name: 'X25519', public: alicePub}}, bob, 256)) === O.shared);
        const jwk = await S.exportKey('jwk', alice);
        console.log(jwk.kty, jwk.crv, jwk.x === O.x, jwk.d === O.d, jwk.key_ops.join());
        console.log(hex(await S.exportKey('spki', alicePub)) === O.spki, hex(await S.exportKey('pkcs8', alice)) === O.pkcs8);
        const a2 = await S.importKey('jwk', {{kty: 'OKP', crv: 'X25519', x: O.x, d: O.d}}, 'X25519', false, ['deriveKey']);
        const aes = await S.deriveKey({{name: 'X25519', public: bobPub}}, a2, {{name: 'AES-GCM', length: 256}}, true, ['encrypt']);
        console.log(aes.algorithm.name, hex(await S.exportKey('raw', aes)) === O.shared);
        const g1 = await S.generateKey('X25519', true, ['deriveBits']);
        const g2 = await S.generateKey({{name: 'X25519'}}, false, ['deriveBits']);
        console.log(g1.publicKey.usages.length, g1.privateKey.usages.join());
        const s1 = hex(await S.deriveBits({{name: 'X25519', public: g2.publicKey}}, g1.privateKey, 256));
        const s2 = hex(await S.deriveBits({{name: 'X25519', public: g1.publicKey}}, g2.privateKey, 256));
        console.log(s1 === s2, s1.length);
        const zero = await S.importKey('raw', new Uint8Array(32), 'X25519', true, []);
        console.log(await fail(S.deriveBits({{name: 'X25519', public: zero}}, alice, 256)));
        console.log(await fail(S.deriveBits({{name: 'X25519', public: bobPub}}, alice, 512)));
        console.log(await fail(S.importKey('raw', unhex(O.bobPub), 'X25519', true, ['deriveBits'])));
        const ed = await S.generateKey('Ed25519', true, ['sign', 'verify']);
        console.log(await fail(S.deriveBits({{name: 'X25519', public: ed.publicKey}}, alice, 256)));
        console.log(await fail(S.sign('Ed25519', alice, new Uint8Array(1))));
        "
        ),
        &[
            "X25519 deriveBits,deriveKey public 0",
            "true",
            "true",
            "4a50",
            "true",
            "OKP X25519 true true deriveBits,deriveKey",
            "true true",
            "AES-GCM true",
            "0 deriveBits",
            "true 64",
            "OperationError",
            "OperationError",
            "SyntaxError",
            "InvalidAccessError",
            "InvalidAccessError",
        ],
    );
}

#[test]
fn expensive_operations_run_off_the_loop() {
    // PBKDF2, RSA key generation and large digests run on worker threads:
    // timers and promise chains started after them keep running (the 'tick'
    // line comes first), and their results still match.
    check(
        r"
        const pw = await S.importKey('raw', te.encode('password'), 'PBKDF2', false, ['deriveBits']);
        const slow = S.deriveBits({name: 'PBKDF2', hash: 'SHA-256', salt: te.encode('salt'), iterations: 300000}, pw, 256);
        const gen = S.generateKey({name: 'RSASSA-PKCS1-v1_5', modulusLength: 2048,
            publicExponent: new Uint8Array([1, 0, 1]), hash: 'SHA-256'}, false, ['sign', 'verify']);
        let settled = false;
        Promise.all([slow, gen]).then(() => { settled = true; });
        let ticks = 0;
        await new Promise(r => setTimeout(r, 0));
        for (let i = 0; i < 100; i++) { await null; ticks++; }
        console.log('tick', ticks, settled);
        console.log('pbkdf2', hex(await slow).length);
        const k = await gen;
        console.log('rsa', k.privateKey.algorithm.modulusLength);
        const sig = await S.sign('RSASSA-PKCS1-v1_5', k.privateKey, te.encode('m'));
        console.log(await S.verify('RSASSA-PKCS1-v1_5', k.publicKey, sig, te.encode('m')));
        const big = new Uint8Array(1 << 20);
        const pending = S.digest('SHA-256', big);
        big.fill(1); // the input is copied when digest() is called
        console.log(hex(await pending));
        ",
        &[
            "tick 100 false",
            "pbkdf2 64",
            "rsa 2048",
            "true",
            "30e14955ebf1352266dc2ff8067e68104607e750abb9d3b36582b8af909fcb58",
        ],
    );
}
