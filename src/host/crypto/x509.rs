//! `X509Certificate` for `node:crypto`: what a certificate says, in the
//! forms Node prints (OpenSSL's one-line-per-RDN names, `DNS:` / `IP
//! Address:` alternative names, `Mon DD HH:MM:SS YYYY GMT` dates, colon-hex
//! fingerprints), and signature verification against a public key, over
//! `purecrypto`'s X.509 parser.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use purecrypto::der::{Reader, parse_oid};
use purecrypto::x509::{AnyPublicKey, Certificate};

use super::hash::{Alg, digest};
use super::{NodeError, R, arg, bytes};
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;

/// Short names of the attribute types OpenSSL knows.
fn attr_name(oid: &[u64]) -> Option<&'static str> {
    Some(match oid {
        [2, 5, 4, 3] => "CN",
        [2, 5, 4, 4] => "SN",
        [2, 5, 4, 5] => "serialNumber",
        [2, 5, 4, 6] => "C",
        [2, 5, 4, 7] => "L",
        [2, 5, 4, 8] => "ST",
        [2, 5, 4, 9] => "street",
        [2, 5, 4, 10] => "O",
        [2, 5, 4, 11] => "OU",
        [2, 5, 4, 12] => "title",
        [2, 5, 4, 13] => "description",
        [2, 5, 4, 15] => "businessCategory",
        [2, 5, 4, 17] => "postalCode",
        [2, 5, 4, 42] => "GN",
        [2, 5, 4, 43] => "initials",
        [2, 5, 4, 44] => "generationQualifier",
        [2, 5, 4, 46] => "dnQualifier",
        [2, 5, 4, 65] => "pseudonym",
        [2, 5, 4, 97] => "organizationIdentifier",
        [1, 2, 840, 113_549, 1, 9, 1] => "emailAddress",
        [0, 9, 2342, 19_200_300, 100, 1, 1] => "UID",
        [0, 9, 2342, 19_200_300, 100, 1, 25] => "DC",
        [1, 3, 6, 1, 4, 1, 311, 60, 2, 1, 1] => "jurisdictionL",
        [1, 3, 6, 1, 4, 1, 311, 60, 2, 1, 2] => "jurisdictionST",
        [1, 3, 6, 1, 4, 1, 311, 60, 2, 1, 3] => "jurisdictionC",
        _ => return None,
    })
}

fn dotted(oid: &[u64]) -> String {
    oid.iter()
        .map(|a| alloc::format!("{a}"))
        .collect::<Vec<_>>()
        .join(".")
}

/// The text of a directory string (UTF8 / Printable / IA5 / T61 / BMP /
/// Universal).
fn dir_string(tag: u8, v: &[u8]) -> String {
    match tag {
        0x1e => {
            let units: Vec<u16> = v
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        0x1c => v
            .as_chunks::<4>()
            .0
            .iter()
            .filter_map(|c| char::from_u32(u32::from_be_bytes(*c)))
            .collect(),
        0x14 => v.iter().map(|&b| char::from(b)).collect(),
        _ => String::from_utf8_lossy(v).into_owned(),
    }
}

/// A `Name` as Node prints it: `type=value` per RDN, one per line
/// (multi-valued RDNs joined by `+`).
fn name_text(der: &[u8]) -> Option<String> {
    let mut r = Reader::new(der);
    let mut seq = r.read_sequence().ok()?;
    let mut lines = Vec::new();
    while !seq.is_empty() {
        let set = seq.read_tlv(0x31).ok()?;
        let mut s = Reader::new(set);
        let mut parts = Vec::new();
        while !s.is_empty() {
            let mut atv = s.read_sequence().ok()?;
            let oid = parse_oid(atv.read_oid().ok()?).ok()?;
            let (tag, v) = atv.read_any().ok()?;
            let k = attr_name(&oid).map_or_else(|| dotted(&oid), String::from);
            parts.push(alloc::format!("{k}={}", dir_string(tag, v)));
        }
        lines.push(parts.join(" + "));
    }
    Some(lines.join("\n"))
}

/// The `CN` values of a `Name`.
fn common_names(der: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut r = Reader::new(der);
    let Ok(mut seq) = r.read_sequence() else {
        return out;
    };
    while let Ok(set) = seq.read_tlv(0x31) {
        let mut s = Reader::new(set);
        while let Ok(mut atv) = s.read_sequence() {
            let oid = atv.read_oid().ok().and_then(|o| parse_oid(o).ok());
            if let (Some(oid), Ok((tag, v))) = (oid, atv.read_any())
                && oid == [2, 5, 4, 3]
            {
                out.push(dir_string(tag, v));
            }
        }
    }
    out
}

/// The parts of a `TBSCertificate` Node shows: serial, issuer, subject
/// (raw `Name` DER, tag and length included).
struct Tbs {
    serial: Vec<u8>,
    issuer: Vec<u8>,
    subject: Vec<u8>,
}

fn tbs(der: &[u8]) -> Option<Tbs> {
    let mut r = Reader::new(der);
    let mut cert = r.read_sequence().ok()?;
    let mut t = cert.read_sequence().ok()?;
    if t.peek_tag() == Some(0xa0) {
        t.read_tlv(0xa0).ok()?;
    }
    let serial = t.read_integer_bytes().ok()?.to_vec();
    t.read_sequence().ok()?;
    let issuer = t.read_element().ok()?.to_vec();
    t.read_sequence().ok()?;
    let subject = t.read_element().ok()?.to_vec();
    Some(Tbs {
        serial,
        issuer,
        subject,
    })
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Unix seconds as OpenSSL's `ASN1_TIME_print` shows them.
fn asn1_time(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    alloc::format!(
        "{} {:>2} {:02}:{:02}:{:02} {} GMT",
        MONTHS[(m - 1) as usize],
        d,
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        y
    )
}

fn colon_hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| alloc::format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn ip_text(b: &[u8]) -> String {
    match b.len() {
        4 => alloc::format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]),
        16 => b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| alloc::format!("{:X}", u16::from_be_bytes(*c)))
            .collect::<Vec<_>>()
            .join(":"),
        _ => String::from("<invalid>"),
    }
}

/// `prefix:name` as Node prints a subject alternative name: as is when it
/// is "safe", else (a `,` `"` `\\` `'` or a control character, or for an
/// IA5String anything outside printable ASCII) the whole entry as a JSON
/// string, so a crafted name cannot pose as entries of its own (Node's fix
/// for CVE-2021-44532; `tls.checkServerIdentity` splits on that).
fn alt_name(prefix: &str, name: &[u8], utf8: bool) -> String {
    let safe = name.iter().all(|&c| {
        !matches!(c, b'"' | b'\\' | b',' | b'\'')
            && if utf8 {
                c >= b' ' && c != 0x7f
            } else {
                (b' '..=b'~').contains(&c)
            }
    });
    if safe {
        return alloc::format!("{prefix}:{}", String::from_utf8_lossy(name));
    }
    let mut out = alloc::format!("\"{prefix}:");
    let mut bytes = Vec::with_capacity(name.len());
    for &c in name {
        match c {
            b'\\' => bytes.extend_from_slice(b"\\\\"),
            b'"' => bytes.extend_from_slice(b"\\\""),
            _ if ((b' '..=b'~').contains(&c) && c != b',') || (utf8 && c & 0x80 != 0) => {
                bytes.push(c)
            }
            _ => bytes.extend_from_slice(alloc::format!("\\u{c:04x}").as_bytes()),
        }
    }
    out.push_str(&String::from_utf8_lossy(&bytes));
    out.push('"');
    out
}

/// One `GeneralName` as OpenSSL prints it, plus (kind, value) for the host
/// checks.
fn general_name(tag: u8, v: &[u8]) -> (String, Option<(u8, String)>) {
    match tag {
        0x81 => {
            let s = String::from_utf8_lossy(v).into_owned();
            (alt_name("email", v, false), Some((1, s)))
        }
        0x82 => {
            let s = String::from_utf8_lossy(v).into_owned();
            (alt_name("DNS", v, false), Some((2, s)))
        }
        0x86 => {
            let s = String::from_utf8_lossy(v).into_owned();
            (alt_name("URI", v, false), Some((6, s)))
        }
        0x87 => {
            let s = ip_text(v);
            (alloc::format!("IP Address:{s}"), Some((7, s)))
        }
        0x88 => (
            alloc::format!(
                "Registered ID:{}",
                parse_oid(v).map(|o| dotted(&o)).unwrap_or_default()
            ),
            None,
        ),
        0xa4 => (
            alt_name(
                "DirName",
                name_text(v)
                    .unwrap_or_default()
                    .replace('\n', "/")
                    .as_bytes(),
                true,
            ),
            None,
        ),
        _ => (String::from("othername:<unsupported>"), None),
    }
}

/// `x509Parse(der)` → `{ subject, issuer, validFrom, validTo, validFromMs,
/// validToMs, serialNumber, fingerprint, fingerprint256, fingerprint512,
/// subjectAltName?, infoAccess?, keyUsage?, ca, spki, names, subjectCN,
/// issuerRaw, subjectRaw }`, or throws for a malformed certificate.
fn x509_parse(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let der = bytes(cx, arg(a, 0))?;
    let bad = |cx: &mut Ctx<'_>| {
        NodeError::ossl(
            "ERR_OSSL_ASN1_WRONG_TAG",
            "0680007B",
            "asn1 encoding routines",
            "wrong tag",
        )
        .throw(cx)
    };
    let Ok(c) = Certificate::from_der(der.clone()) else {
        return Err(bad(cx));
    };
    let Some(t) = tbs(&der) else {
        return Err(bad(cx));
    };
    let o = cx.new_object();
    let set_s = |cx: &mut Ctx<'_>, k: &str, v: &str| {
        let s = cx.string(v);
        cx.set(o, k, s);
    };
    set_s(cx, "subject", &name_text(&t.subject).unwrap_or_default());
    set_s(cx, "issuer", &name_text(&t.issuer).unwrap_or_default());
    if let Ok(v) = c.validity() {
        let nb = v.not_before.to_unix_checked().unwrap_or(0);
        let na = v.not_after.to_unix_checked().unwrap_or(0);
        set_s(cx, "validFrom", &asn1_time(nb));
        set_s(cx, "validTo", &asn1_time(na));
        cx.set(o, "validFromMs", NanBox::number(nb as f64 * 1000.0));
        cx.set(o, "validToMs", NanBox::number(na as f64 * 1000.0));
    }
    // BN_bn2hex: whole bytes, upper case, leading zero bytes dropped.
    let serial = {
        let start = t
            .serial
            .iter()
            .position(|&b| b != 0)
            .unwrap_or(t.serial.len().saturating_sub(1));
        t.serial[start..]
            .iter()
            .map(|b| alloc::format!("{b:02X}"))
            .collect::<String>()
    };
    set_s(cx, "serialNumber", &serial);
    for (k, alg) in [
        ("fingerprint", purecrypto::hash::HashAlgorithm::Sha1),
        ("fingerprint256", purecrypto::hash::HashAlgorithm::Sha256),
        ("fingerprint512", purecrypto::hash::HashAlgorithm::Sha512),
    ] {
        let d = digest(Alg::Fixed(alg), &der, 0);
        set_s(cx, k, &colon_hex(&d));
    }
    let mut ca = false;
    let mut names: Vec<(u8, String)> = Vec::new();
    for ext in c.extensions().unwrap_or_default() {
        match ext.oid.as_slice() {
            [2, 5, 29, 17] => {
                let mut texts = Vec::new();
                if let Ok(mut s) = Reader::new(&ext.value).read_sequence() {
                    while let Ok((tag, v)) = s.read_any() {
                        let (text, n) = general_name(tag, v);
                        texts.push(text);
                        names.extend(n);
                    }
                }
                set_s(cx, "subjectAltName", &texts.join(", "));
            }
            [1, 3, 6, 1, 5, 5, 7, 1, 1] => {
                let mut lines: Vec<String> = Vec::new();
                if let Ok(mut s) = Reader::new(&ext.value).read_sequence() {
                    while let Ok(mut ad) = s.read_sequence() {
                        let method = ad.read_oid().ok().and_then(|o| parse_oid(o).ok());
                        let Ok((tag, v)) = ad.read_any() else { break };
                        let m = match method.as_deref() {
                            Some([1, 3, 6, 1, 5, 5, 7, 48, 1]) => String::from("OCSP"),
                            Some([1, 3, 6, 1, 5, 5, 7, 48, 2]) => String::from("CA Issuers"),
                            Some(o) => dotted(o),
                            None => String::new(),
                        };
                        lines.push(alloc::format!("{m} - {}", general_name(tag, v).0));
                    }
                }
                set_s(cx, "infoAccess", &lines.join("\n"));
            }
            [2, 5, 29, 37] => {
                let mut v = Vec::new();
                if let Ok(mut s) = Reader::new(&ext.value).read_sequence() {
                    while let Ok(o) = s.read_oid() {
                        if let Ok(o) = parse_oid(o) {
                            v.push(cx.string(&dotted(&o)));
                        }
                    }
                }
                let arr = cx.new_array(v);
                cx.set(o, "keyUsage", arr);
            }
            [2, 5, 29, 19] => {
                if let Ok(mut s) = Reader::new(&ext.value).read_sequence() {
                    ca = s.peek_tag() == Some(0x01) && s.read_boolean().unwrap_or(false);
                }
            }
            _ => {}
        }
    }
    cx.set(o, "ca", NanBox::boolean(ca));
    if let Ok(spki) = c.spki_der() {
        let v = cx.new_uint8_array(spki.to_vec());
        cx.set(o, "spki", v);
    }
    let mut nv = Vec::with_capacity(names.len());
    for (k, v) in &names {
        let pair = vec![NanBox::number(f64::from(*k)), cx.string(v)];
        nv.push(cx.new_array(pair));
    }
    let nv = cx.new_array(nv);
    cx.set(o, "names", nv);
    let cns: Vec<NanBox> = common_names(&t.subject)
        .iter()
        .map(|n| cx.string(n))
        .collect();
    let cns = cx.new_array(cns);
    cx.set(o, "subjectCN", cns);
    let ir = cx.new_uint8_array(t.issuer.clone());
    cx.set(o, "issuerRaw", ir);
    let sr = cx.new_uint8_array(t.subject.clone());
    cx.set(o, "subjectRaw", sr);
    Ok(o)
}

/// `x509Verify(der, spki)` → whether the certificate's signature verifies
/// with the public key `spki`.
fn x509_verify(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let der = bytes(cx, arg(a, 0))?;
    let spki = bytes(cx, arg(a, 1))?;
    let ok = Certificate::from_der(der).is_ok_and(|c| {
        AnyPublicKey::from_spki_der(&spki).is_ok_and(|k| c.verify_signature_with(&k).is_ok())
    });
    Ok(cx.boolean(ok))
}

/// `pemDecode(text, label)` → the DER of each `label` block in `text`.
fn pem_decode(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let text = cx.to_string(arg(a, 0))?;
    let label = cx.to_string(arg(a, 1))?;
    let begin = alloc::format!("-----BEGIN {label}-----");
    let end = alloc::format!("-----END {label}-----");
    let mut out = Vec::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find(&begin) {
        let body = &rest[i + begin.len()..];
        let Some(j) = body.find(&end) else { break };
        let b64: String = body[..j].chars().filter(|c| !c.is_whitespace()).collect();
        if let Some(d) = super::super::support::b64_decode(&b64) {
            out.push(cx.new_uint8_array(d));
        }
        rest = &body[j + end.len()..];
    }
    Ok(cx.new_array(out))
}

pub(super) const PRIMS: &[(&str, super::Prim)] = &[
    ("x509Parse", x509_parse),
    ("x509Verify", x509_verify),
    ("pemDecode", pem_decode),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openssl_dates() {
        assert_eq!(asn1_time(0), "Jan  1 00:00:00 1970 GMT");
        assert_eq!(asn1_time(1_709_251_199), "Feb 29 23:59:59 2024 GMT");
        assert_eq!(asn1_time(4_102_444_800), "Jan  1 00:00:00 2100 GMT");
    }

    #[test]
    fn alt_names_quoted_when_unsafe() {
        assert_eq!(alt_name("DNS", b"example.com", false), "DNS:example.com");
        assert_eq!(
            alt_name("email", b"a@b.c, DNS:victim.com", false),
            "\"email:a@b.c\\u002c DNS:victim.com\""
        );
        assert_eq!(
            alt_name("URI", b"http://x/\"q\\\n\xe9", false),
            "\"URI:http://x/\\\"q\\\\\\u000a\\u00e9\""
        );
        assert_eq!(
            alt_name("DirName", "CN=caf\u{e9}".as_bytes(), true),
            "DirName:CN=caf\u{e9}"
        );
        assert_eq!(
            alt_name("DirName", b"CN=a,O=b", true),
            "\"DirName:CN=a\\u002cO=b\""
        );
    }
}
