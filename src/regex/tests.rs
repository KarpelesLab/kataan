//! Regex engine tests.

use super::Regex;
use alloc::format;
use alloc::string::ToString;

fn re(pattern: &str, flags: &str) -> Regex {
    Regex::new(pattern, flags).expect("compile ok")
}

#[test]
fn literals_and_anchors() {
    assert!(re("abc", "").is_match("xxabcyy"));
    assert!(!re("abc", "").is_match("ab c"));
    assert!(re("^abc$", "").is_match("abc"));
    assert!(!re("^abc$", "").is_match("abcd"));
    assert_eq!(re("abc", "").find_from("xxabc", 0), Some((2, 5)));
}

#[test]
fn unicode_and_hex_escapes() {
    // `\uHHHH` and `\xHH` resolve to the code point.
    assert!(re(r"A", "").is_match("A"));
    assert!(re(r"\x41", "").is_match("A"));
    assert!(re(r"σ", "").is_match("\u{03c3}"));
    assert!(!re(r"A", "").is_match("B"));
    // `\uHHHH` 4-digit form (the pattern contains a backslash-u escape).
    assert!(re("\\u0041", "").is_match("A"));
    assert!(re("\\u03c3", "").is_match("\u{03c3}"));
    assert!(!re("\\u0041", "").is_match("B"));
    // `\u{…}` code-point form (supplementary planes) — only under `u`/`v`. Without
    // the flag `\u` is the Annex B IdentityEscape `u` and `{1F600}` is literal.
    assert!(re(r"\u{1F600}", "u").is_match("\u{1F600}"));
    assert!(!re(r"\u{1F600}", "").is_match("\u{1F600}"));
    assert!(re(r"\u{1F600}", "").is_match("u{1F600}"));
    // Inside a character class.
    assert!(re(r"[A-Z]+", "").is_match("HELLO"));
    assert!(re(r"[\x61\x62]", "").is_match("b"));
    // `\t` via `\x09`.
    assert!(re(r"\x09", "").is_match("a\tb"));
    // Without the `u` flag, an ill-formed `\u` is a valid AnnexB IdentityEscape:
    // `\u00` matches the literal `u00` (`\u` → `u`, then `00`).
    assert!(re(r"\u00", "").is_match("u00"));
    // With the `u` flag it IS a compile error (strict unicode mode).
    assert!(Regex::new(r"\u00", "u").is_err());
}

#[test]
fn dot_and_classes() {
    assert!(re("a.c", "").is_match("axc"));
    assert!(!re("a.c", "").is_match("a\nc")); // `.` excludes newline
    assert!(re("a.c", "s").is_match("a\nc")); // dotall
    assert!(re("[abc]+", "").is_match("cab"));
    assert!(re("[a-z]+", "").is_match("hello"));
    assert!(!re("[a-z]+", "").is_match("123"));
    assert!(re("[^0-9]", "").is_match("a"));
    assert!(!re("[^0-9]", "").is_match("5"));
    assert!(re(r"\d{3}", "").is_match("a123b"));
    assert!(re(r"\w+", "").is_match("foo_bar"));
    assert!(re(r"\s", "").is_match("a b"));
}

#[test]
fn quantifiers() {
    assert!(re("a*", "").is_match(""));
    assert!(re("ab+c", "").is_match("abbbc"));
    assert!(!re("ab+c", "").is_match("ac"));
    assert!(re("colou?r", "").is_match("color"));
    assert!(re("colou?r", "").is_match("colour"));
    assert!(re("a{2,4}", "").is_match("aaa"));
    assert!(!re("^a{2,4}$", "").is_match("a"));
    assert!(!re("^a{2,4}$", "").is_match("aaaaa"));
    // Greedy vs lazy.
    assert_eq!(
        re("a.*b", "").captures_from("axxbxxb", 0).unwrap().whole(),
        (0, 7)
    );
    assert_eq!(
        re("a.*?b", "").captures_from("axxbxxb", 0).unwrap().whole(),
        (0, 4)
    );
}

#[test]
fn groups_and_alternation() {
    assert!(re("cat|dog", "").is_match("hotdog"));
    assert!(!re("cat|dog", "").is_match("fish"));
    let caps = re(r"(\d+)-(\d+)", "")
        .captures_from("x 12-34 y", 0)
        .unwrap();
    assert_eq!(caps.group(1), Some((2, 4)));
    assert_eq!(caps.group(2), Some((5, 7)));
    // Non-capturing group still groups for quantification.
    assert!(re("(?:ab)+", "").is_match("ababab"));
    assert_eq!(re("(?:ab)+", "").group_count(), 0);
    assert_eq!(re("(a)(b)", "").group_count(), 2);
}

#[test]
fn word_boundaries() {
    assert!(re(r"\bword\b", "").is_match("a word here"));
    assert!(!re(r"\bword\b", "").is_match("wordy"));
    assert!(re(r"\Bord", "").is_match("word"));
}

#[test]
fn case_insensitive() {
    assert!(re("hello", "i").is_match("HELLO"));
    assert!(re("[a-z]+", "i").is_match("ABC"));
    assert!(!re("hello", "").is_match("HELLO"));
}

#[test]
fn multiline() {
    assert!(re("^bar", "m").is_match("foo\nbar"));
    assert!(!re("^bar", "").is_match("foo\nbar"));
}

#[test]
fn replace() {
    assert_eq!(re("o", "g").replace("foo boo", "0"), "f00 b00");
    assert_eq!(re("o", "").replace("foo", "0"), "f0o"); // first only
    assert_eq!(
        re(r"(\w+)@(\w+)", "").replace("user@host", "$2.$1"),
        "host.user"
    );
    assert_eq!(re(r"\d+", "g").replace("a1b22c333", "#"), "a#b#c#");
}

#[test]
fn lookaround_backref_named() {
    // Lookahead / negative lookahead.
    assert_eq!(re("foo(?=bar)", "").find_from("foobar", 0), Some((0, 3)));
    assert!(!re("foo(?=bar)", "").is_match("foobaz"));
    assert!(re("foo(?!bar)", "").is_match("foobaz"));
    // Lookbehind / negative lookbehind.
    assert_eq!(re("(?<=\\$)\\d+", "").find_from("$100", 0), Some((1, 4)));
    assert!(re("(?<!\\$)\\d+", "").is_match("100"));
    // Backreference.
    assert!(re("(ab)\\1", "").is_match("abab"));
    assert!(!re("(ab)\\1", "").is_match("abcd"));
    // Named group exposes its index.
    let r = re("(?<year>\\d{4})", "");
    assert_eq!(r.group_names(), &[(1, alloc::string::String::from("year"))]);
}

#[test]
fn unicode_property_escapes() {
    // Property escapes require the `u` flag. The `&str`/`&[char]` adapters always
    // run the scalar (unicode-mode) program, so these match as property escapes.
    assert!(re("\\p{L}", "u").is_match("a"));
    assert!(!re("\\p{L}", "u").is_match("5"));
    assert!(re("\\p{L}", "u").is_match("Ω")); // Unicode-aware, not just ASCII
    assert!(re("^\\p{N}+$", "u").is_match("123"));
    assert!(re("\\p{Lu}", "u").is_match("A"));
    assert!(!re("\\p{Lu}", "u").is_match("a"));
    assert!(re("\\P{L}", "u").is_match("5")); // negated
    assert!(re("^[\\p{L}\\p{N}]+$", "u").is_match("abc123")); // in a class

    // `Property=Value` forms: General_Category, Script, Script_Extensions, with
    // canonical names, aliases (`gc`/`sc`/`scx`), and ISO 15924 short codes.
    assert!(re("^\\p{General_Category=Letter}$", "u").is_match("a"));
    assert!(re("^\\p{gc=L}$", "u").is_match("a"));
    assert!(re("^\\p{Script=Greek}+$", "u").is_match("αβ"));
    assert!(re("^\\p{sc=Latn}$", "u").is_match("a"));
    assert!(!re("^\\p{Script=Greek}$", "u").is_match("a"));
    assert!(re("^\\p{Script_Extensions=Latin}$", "u").is_match("a"));
    // Synthetic GC values: `LC`/`Cased_Letter` and POSIX-style aliases.
    assert!(re("^\\p{LC}$", "u").is_match("A"));
    assert!(re("^\\p{gc=digit}$", "u").is_match("7"));
    // Closed-form binary properties.
    assert!(re("^\\p{ASCII}$", "u").is_match("a"));
    assert!(!re("^\\p{ASCII}$", "u").is_match("é"));
    assert!(re("^\\p{ASCII_Hex_Digit}+$", "u").is_match("0aF"));
    assert!(re("^\\p{White_Space}$", "u").is_match(" "));
    assert!(re("^\\p{Alphabetic}$", "u").is_match("a"));

    // --- Validation (→ SyntaxError at compile) ---
    // Unknown property / value names must be rejected.
    assert!(Regex::new("\\p{Nonsense}", "u").is_err());
    assert!(Regex::new("\\p{Script=Nonsense}", "u").is_err());
    // A non-binary property used as a lone name must be rejected.
    assert!(Regex::new("\\p{General_Category}", "u").is_err());
    assert!(Regex::new("\\p{Script}", "u").is_err());
    // A binary property with an explicit value must be rejected.
    assert!(Regex::new("\\p{ASCII=Invalid}", "u").is_err());
    assert!(Regex::new("\\p{Alphabetic=Yes}", "u").is_err());
    // Malformed grammar.
    assert!(Regex::new("\\p{}", "u").is_err());
    assert!(Regex::new("\\p{=}", "u").is_err());
    assert!(Regex::new("\\p{=L}", "u").is_err());
    assert!(Regex::new("\\p{^L}", "u").is_err());
    assert!(Regex::new("\\p{ L }", "u").is_err()); // no whitespace folding
    assert!(Regex::new("\\pL", "u").is_err()); // braces required under `u`
    assert!(Regex::new("\\p", "u").is_err());
    assert!(Regex::new("\\p{", "u").is_err());
    // Valid binary property names with no local data still parse (no SyntaxError).
    assert!(Regex::new("\\p{Emoji}", "u").is_ok());
    assert!(Regex::new("\\p{ID_Start}", "u").is_ok());

    // Without the `u` flag, `\p`/`\P` are an Annex B IdentityEscape: the literal
    // `p`/`P`, so any "property name" text is just literal characters and never a
    // SyntaxError. (Compiled in non-unicode mode via the native program.)
    assert!(Regex::new("\\p{Nonsense}", "").is_ok());
    assert!(Regex::new("\\pL", "").is_ok());
}

#[test]
fn sticky_flag() {
    // Sticky must match at exactly the start position.
    assert!(re("\\d", "y").find_from("1a", 0).is_some());
    assert!(re("\\d", "y").find_from("a1", 0).is_none());
    // Non-sticky scans forward.
    assert!(re("\\d", "").find_from("a1", 0).is_some());
    // Sticky from a later start matches only there.
    assert_eq!(re("\\d", "y").find_from("a1", 1), Some((1, 2)));
    assert!(re("abc", "y").find_from("xabc", 0).is_none());
}

#[test]
fn errors() {
    assert!(Regex::new("(unterminated", "").is_err());
    assert!(Regex::new("[abc", "").is_err());
    assert!(Regex::new("a", "z").is_err()); // unknown flag
    assert!(Regex::new("*abc", "").is_err()); // nothing to repeat
}

#[test]
fn redos_catastrophic_terminates() {
    let subject: alloc::string::String = "a".repeat(40) + "!";
    assert!(!re("(a+)+$", "").is_match(&subject));
}

#[test]
fn redos_linear_depth_terminates() {
    let subject: alloc::string::String = "a".repeat(200_000);
    assert!(re("a*", "").is_match(&subject));
    assert_eq!(
        re("a+", "").captures_from(&subject, 0).unwrap().whole().1,
        200_000
    );
}

#[test]
fn redos_zero_width_terminates() {
    assert!(re("()*", "").is_match("abc"));
    assert!(re("(a*)*", "").is_match("aaa"));
    assert!(re("(a*)*", "").is_match(""));
    assert!(re("(|a)*", "").is_match("aa"));
}

#[test]
fn compile_blowup_rejected() {
    assert!(Regex::new("a{5,2}", "").is_err());
    assert!(Regex::new("(a{1000}){1000}", "").is_err());
    assert!(Regex::new("a{100}", "").is_ok());
    assert!(Regex::new("a{2,4}", "").is_ok());
}

/// *Quantifier* accepts arbitrarily long *DecimalDigits*, so a bound far beyond
/// any expandable size is a valid pattern, not a Syntax Error. No subject can
/// supply that many iterations of an atom that always consumes, so the compiler
/// answers it statically instead of expanding it.
#[test]
fn huge_quantifier_bound_compiles_and_never_matches() {
    let big = "9007199254740991";
    for pattern in [
        alloc::format!("b{{{big}}}"),
        alloc::format!("b{{{big},}}"),
        alloc::format!("b{{{big},{big}}}"),
        alloc::string::String::from("a{99999999999}"),
    ] {
        let r = Regex::new(&pattern, "").expect("huge bound is not a Syntax Error");
        assert!(!r.is_match(""), "{pattern}");
        assert!(!r.is_match("bbbb"), "{pattern}");
    }
    // A `max` too large to reach is indistinguishable from unbounded.
    let r = Regex::new(&alloc::format!("b{{1,{big}}}"), "").unwrap();
    assert_eq!(r.find_from("bbb", 0), Some((0, 3)));
    // The ordering check stays exact for bounds too large to represent.
    assert!(Regex::new("a{10000000000000000000000,1}", "").is_err());
    assert!(Regex::new("a{1,10000000000000000000000}", "").is_ok());
}

/// ECMA-262 RepeatMatcher step 2.b: an *optional* (min = 0) iteration that
/// consumed nothing is discarded — the iteration fails so the body backtracks
/// into its other alternatives, rather than the loop exiting with the empty
/// iteration's captures still bound.
#[test]
fn empty_optional_iteration_is_discarded() {
    // Two iterations of the star: "a" then "b". A loop that merely stopped on the
    // empty iteration would match only "a".
    let caps = re("(a?b??)*", "").captures_from("ab", 0).unwrap();
    assert_eq!(caps.whole(), (0, 2));
    assert_eq!(caps.group(1), Some((1, 2)));
    // The empty iteration must not publish its captures.
    let caps = re("(?:(?=(abc)))?a", "").captures_from("abc", 0).unwrap();
    assert_eq!(caps.group(1), None);
    // ... while an unquantified or mandatory iteration does.
    let caps = re("(?:(?=(abc))){1,1}a", "")
        .captures_from("abc", 0)
        .unwrap();
    assert_eq!(caps.group(1), Some((0, 3)));
}

/// A lazy quantifier whose body is more than a single instruction must still
/// prefer the exit branch (`simple_loop` only covers single-instruction bodies).
#[test]
fn lazy_loop_prefers_the_exit_branch() {
    assert_eq!(re("(?:ab)*?", "").find_from("abab", 0), Some((0, 0)));
    // Fewest iterations that let the continuation match: one, not two.
    assert_eq!(re("(?:ab)*?ab$", "").find_from("abab", 0), Some((0, 4)));
    assert_eq!(re("(?:ab)*?a", "").find_from("abab", 0), Some((0, 1)));
}

/// `AdvanceStringIndex`: in `u` mode a failed attempt steps over a whole
/// surrogate pair, so a lone-surrogate pattern never matches half of one.
#[test]
fn unicode_scan_advances_by_code_point() {
    let units = u16s("\u{1D306}");
    assert_eq!(re("\\udf06", "u").find_in_u16(&units, 0), None);
    assert_eq!(re("\\udf06", "").find_in_u16(&units, 0), Some((1, 2)));
}

// --- UTF-16 code-unit API (`*_in_u16`) ---

/// Encodes a `&str` to UTF-16 code units for the u16 entry points.
fn u16s(s: &str) -> alloc::vec::Vec<u16> {
    s.encode_utf16().collect()
}

#[test]
fn u16_dot_non_unicode_matches_one_code_unit() {
    // "😀" is U+1F600 → two code units. Without `u`, `.` matches one code unit,
    // so the first match is length 1 and there are two matches over the string.
    let units = u16s("😀");
    assert_eq!(units.len(), 2);
    let r = re(".", "");
    let m1 = r.find_in_u16(&units, 0).unwrap();
    assert_eq!(m1, (0, 1));
    let m2 = r.find_in_u16(&units, 1).unwrap();
    assert_eq!(m2, (1, 2));
    assert!(r.find_in_u16(&units, 2).is_none());
}

#[test]
fn u16_dot_unicode_matches_astral_as_one() {
    // With `u`, `.` matches the whole astral character (a surrogate pair) as one
    // code point, but the reported span is in code-unit indices (0..2).
    let units = u16s("😀");
    let r = re(".", "u");
    let m = r.find_in_u16(&units, 0).unwrap();
    assert_eq!(m, (0, 2));
    // Only one match: after consuming both units we're at the end.
    assert!(r.find_in_u16(&units, 2).is_none());
}

#[test]
fn u16_lone_surrogate_matches() {
    // A lone high surrogate (0xD83D) is a matchable code unit in both modes.
    let units: alloc::vec::Vec<u16> = alloc::vec![0xD83D];
    assert_eq!(re(".", "").find_in_u16(&units, 0), Some((0, 1)));
    assert_eq!(re(".", "u").find_in_u16(&units, 0), Some((0, 1)));
    // A class can match the specific lone surrogate via a `\u` escape.
    let r = re(r"\uD83D", "");
    assert_eq!(r.find_in_u16(&units, 0), Some((0, 1)));
}

#[test]
fn u16_unicode_escape_astral_in_u_mode() {
    // `\u{1F600}` in `u` mode matches the astral character as one code point.
    let units = u16s("😀");
    let r = re(r"\u{1F600}", "u");
    assert_eq!(r.find_in_u16(&units, 0), Some((0, 2)));
    // The non-u engine matches it via the surrogate-pair escapes too (the braced
    // form is not a code-point escape without the flag).
    let r2 = re(r"\uD83D\uDE00", "");
    assert_eq!(r2.find_in_u16(&units, 0), Some((0, 2)));
}

#[test]
fn u16_capture_indices_are_code_unit_based() {
    // "x😀y" → units: x(1) hi(1) lo(1) y(1) = indices 0,1,2,3.
    let units = u16s("x😀y");
    assert_eq!(units.len(), 4);
    // Capture the astral char in u mode; its span is code units 1..3.
    let r = re(r"x(.)y", "u");
    let caps = r.captures_in_u16(&units, 0).unwrap();
    assert_eq!(caps.whole(), (0, 4));
    assert_eq!(caps.group(1), Some((1, 3)));
}

#[test]
fn u16_astral_quantifier_unicode() {
    // `.+` in u mode over two astral chars consumes 4 code units.
    let units = u16s("😀😁");
    assert_eq!(units.len(), 4);
    assert_eq!(re(".+", "u").find_in_u16(&units, 0), Some((0, 4)));
    // Astral class range works in u mode.
    let r = re(r"[\u{1F600}-\u{1F610}]+", "u");
    assert_eq!(r.find_in_u16(&units, 0), Some((0, 4)));
}

#[test]
fn u16_backtracking_bomb_terminates() {
    // The step budget still bounds a catastrophic pattern over the u16 API.
    let subject: alloc::string::String = "a".repeat(40) + "!";
    let units = u16s(&subject);
    assert!(re("(a+)+$", "").find_in_u16(&units, 0).is_none());
}

#[test]
fn parser_deep_nesting_rejected() {
    let pat: alloc::string::String = "(".repeat(100_000) + "a" + &")".repeat(100_000);
    assert!(Regex::new(&pat, "").is_err());
    let ok: alloc::string::String = "(".repeat(50) + "a" + &")".repeat(50);
    assert!(Regex::new(&ok, "").is_ok());
}

#[test]
fn lazy_scalar_prog_reused_is_consistent() {
    // RE-P2: the scalar adapter program is built lazily on first `&str` use; a
    // single compiled `Regex` reused across many adapter calls must keep
    // returning identical results (the `OnceCell` is filled once, not rebuilt).
    let r = re(r"(\d+)", "");
    for _ in 0..5 {
        assert_eq!(r.captures_from("a12b", 0).unwrap().whole(), (1, 3));
        assert_eq!(r.find_from("xx99", 0), Some((2, 4)));
        assert!(r.is_match("z7"));
    }

    // The native u16 path (what the interpreter uses) and the scalar adapter path
    // agree for the same reused regex, and stay consistent over repeated calls.
    let g = re(r"(\d+)", "g");
    for _ in 0..3 {
        let units = u16s("a1b22c333");
        let mut pos = 0;
        let mut found = alloc::vec::Vec::new();
        while let Some((s, e)) = g.find_in_u16(&units, pos) {
            found.push((s, e));
            pos = if e > s { e } else { e + 1 };
        }
        assert_eq!(found, alloc::vec![(1, 2), (3, 5), (6, 9)]);
    }

    // Astral scalar atomicity through the lazily-built scalar program: an astral
    // char is one atom for `.` on the `&str` adapter path.
    let dot = re(".", "");
    assert_eq!(dot.find_from("😀x", 0), Some((0, 1)));
}

#[test]
fn positive_lookahead_captures_propagate() {
    // A positive lookahead contributes the groups its sub-match captured.
    let units = u16s("123");
    let caps = re(r"(?=(\d+))", "").captures_in_u16(&units, 0).unwrap();
    assert_eq!(caps.whole(), (0, 0)); // zero-width
    assert_eq!(caps.group(1), Some((0, 3))); // captured "123"

    // The captured group is usable by a later backreference.
    let units = u16s("abcabc");
    assert!(re(r"(?=(\w{3}))\1", "").find_in_u16(&units, 0).is_some());

    // A negative lookahead contributes nothing.
    let units = u16s("ac");
    let caps = re(r"a(?!(b))", "").captures_in_u16(&units, 0).unwrap();
    assert_eq!(caps.group(1), None);
}

#[test]
fn positive_lookbehind_captures_propagate() {
    // A positive lookbehind reports the groups of the matched substring.
    let units = u16s("foobar");
    let caps = re(r"(?<=(o)(o))bar", "")
        .captures_in_u16(&units, 0)
        .unwrap();
    assert_eq!(caps.group(1), Some((1, 2)));
    assert_eq!(caps.group(2), Some((2, 3)));

    // A negative lookbehind contributes nothing.
    let units = u16s("za");
    let caps = re(r"(?<!(x))a", "").captures_in_u16(&units, 0).unwrap();
    assert_eq!(caps.group(1), None);
}

#[test]
fn lookbehind_reverse_captures() {
    // The lookbehind body matches right-to-left (ECMAScript direction -1), so a
    // quantified group captures its rightmost/leftmost iteration per the spec.
    // Cases mirror test262 built-ins/RegExp/lookBehind/captures.js.
    let grp = |pat: &str, subj: &str, g: usize| -> Option<alloc::string::String> {
        let units = u16s(subj);
        let caps = re(pat, "").captures_in_u16(&units, 0)?;
        caps.group(g)
            .map(|(s, e)| alloc::string::String::from_utf16(&units[s..e]).unwrap())
    };

    // `(?<=(\w){3})def` over "abcdef": the group's last (reverse) iteration is "a".
    assert_eq!(grp(r"(?<=(\w){3})def", "abcdef", 1).as_deref(), Some("a"));
    // Nested groups: `(?<=(\w(\w)))def` → g1 "bc", g2 "c".
    assert_eq!(grp(r"(?<=(\w(\w)))def", "abcdef", 1).as_deref(), Some("bc"));
    assert_eq!(grp(r"(?<=(\w(\w)))def", "abcdef", 2).as_deref(), Some("c"));
    // `(?<=(\w{2}))def` → "bc".
    assert_eq!(grp(r"(?<=(\w{2}))def", "abcdef", 1).as_deref(), Some("bc"));
    // Greedy loop binds from the right: `(?<=(b+))c` over "abbbbbbc".
    assert_eq!(grp(r"(?<=(b+))c", "abbbbbbc", 1).as_deref(), Some("bbbbbb"));
    assert_eq!(grp(r"(?<=(b\d+))c", "ab1234c", 1).as_deref(), Some("b1234"));
    // Backreference inside the lookbehind (reverse order): `(?<=\1(\w))d` /i.
    let units = u16s("abcCd");
    let caps = re(r"(?<=\1(\w))d", "i").captures_in_u16(&units, 0).unwrap();
    assert_eq!(
        caps.group(1)
            .map(|(s, e)| alloc::string::String::from_utf16(&units[s..e]).unwrap()),
        Some(alloc::string::String::from("C"))
    );
    // Reverse evaluation order: `(?<=(\w+)\1)c` over "ababc" → g1 "abab".
    assert_eq!(grp(r"(?<=(\w+)\1)c", "ababc", 1).as_deref(), Some("abab"));

    // Fixed-length lookbehind still works unchanged.
    assert!(
        re(r"(?<=abc)def", "")
            .captures_in_u16(&u16s("abcdef"), 0)
            .is_some()
    );
    // Lookahead nested inside a lookbehind resets to forward matching.
    assert!(
        re(r"(?<=a(?=b))b", "")
            .captures_in_u16(&u16s("ab"), 0)
            .is_some()
    );
}

#[test]
fn group_name_validation() {
    // Valid identifier-name groups compile.
    assert!(Regex::new(r"(?<a>x)", "").is_ok());
    assert!(Regex::new(r"(?<$_>x)", "").is_ok());
    assert!(Regex::new(r"(?<A>x)", "").is_ok());
    // Invalid group names are a Syntax Error.
    assert!(Regex::new(r"(?<1a>x)", "").is_err()); // digit start
    assert!(Regex::new(r"(?<a b>x)", "").is_err()); // space
    assert!(Regex::new(r"(?<>x)", "").is_err()); // empty
}

#[test]
fn duplicate_group_names() {
    // Same alternative → Syntax Error.
    assert!(Regex::new(r"(?<a>x)(?<a>y)", "").is_err());
    // Different (mutually exclusive) alternatives → allowed (ES2025).
    assert!(Regex::new(r"(?<a>x)|(?<a>y)", "").is_ok());
    assert!(Regex::new(r"(?:(?<a>x)|(?<a>y))", "").is_ok());
    // Nested in the same alternative → Syntax Error.
    assert!(Regex::new(r"(?<a>(?<a>y))", "").is_err());
}

#[test]
fn named_backreference_validation() {
    // A reference to a declared name is fine (even forward).
    assert!(Regex::new(r"(?<a>x)\k<a>", "").is_ok());
    assert!(Regex::new(r"\k<a>(?<a>x)", "").is_ok());
    // A reference to an undefined name (when named groups exist) is an error.
    assert!(Regex::new(r"(?<a>x)\k<b>", "").is_err());
    // In `u` mode any `\k<…>` requires a matching group.
    assert!(Regex::new(r"\k<a>", "u").is_err());
    // Annex B: with no named groups (non-`u`), `\k<a>` is the literal `k<a>`.
    let r = re(r"\k<a>", "");
    assert!(r.is_match("k<a>"));
    assert!(!r.is_match("xyz"));
}

#[test]
fn unicode_mode_strict_syntax() {
    // Out-of-range / legacy numeric escapes are errors under `u`.
    assert!(Regex::new(r"\1", "u").is_err());
    assert!(Regex::new(r"\8", "u").is_err());
    assert!(Regex::new(r"(a)\1", "u").is_ok());
    // Invalid identity escapes are errors under `u`, fine under Annex B.
    assert!(Regex::new(r"\M", "u").is_err());
    assert!(re(r"\M", "").is_match("M"));
    // Lone `{`, `}`, `]` are errors under `u`, literal under Annex B.
    assert!(Regex::new(r"{", "u").is_err());
    assert!(Regex::new(r"}", "u").is_err());
    assert!(Regex::new(r"]", "u").is_err());
    assert!(re(r"}", "").is_match("}"));
    // Control and character escapes remain valid under `u`.
    assert!(Regex::new(r"\cA", "u").is_ok());
    assert!(Regex::new(r"\n\t\r\f\v\0", "u").is_ok());
    // SyntaxCharacter identity escapes are valid under `u`.
    assert!(Regex::new(r"\.\*\+\?\(\)\[\]\{\}\|\^\$\\\/", "u").is_ok());
}

#[test]
fn quantifier_on_assertion() {
    // A lookbehind is never quantifiable (both modes).
    assert!(Regex::new(r"(?<=a)?b", "").is_err());
    assert!(Regex::new(r"(?<=a)?b", "u").is_err());
    assert!(Regex::new(r"(?<=a){2}b", "u").is_err());
    // A lookahead is quantifiable under Annex B (non-`u`) but not under `u`.
    assert!(Regex::new(r"(?=a)?b", "").is_ok());
    assert!(Regex::new(r"(?=a)*b", "").is_ok());
    assert!(Regex::new(r"(?=a)?b", "u").is_err());
    // `^`, `$`, `\b`, `\B` are never quantifiable: Annex B's *Term* admits only a
    // lookahead as a *QuantifiableAssertion*, a bare *Assertion* takes no quantifier.
    for flags in ["", "u", "v", "i"] {
        for pat in [
            r"^?a", r"^*", r"$+", r"\b?a", r"\b*", r"\B+", r"^{2}", r"\b{1,2}", r"\B{0,}?",
        ] {
            assert!(
                Regex::new(pat, flags).is_err(),
                "/{pat}/{flags} must be a SyntaxError"
            );
        }
    }
    // Without `u`, a `{` that does not form a quantifier stays a literal.
    assert!(re(r"\B{", "").is_match("{"));
    assert!(re(r"a\b{", "").is_match("a{"));
    assert!(re(r"^{x", "").is_match("{x"));
    // A quantified group around an assertion is fine.
    assert!(Regex::new(r"(?:^)+", "u").is_ok());
    assert!(Regex::new(r"(?:\B)*", "").is_ok());
}

/// Under `u`/`v` a surrogate pair is one character: `\b`/`\B` and lookbehind see
/// the pair, never its halves, and no match starts or ends between them.
#[test]
fn surrogate_pairs_are_atomic_for_assertions() {
    let units = u16s("s\u{1F600}");
    // `\B` between `s` (word) and the pair (non-word) is a boundary: no match there;
    // the only `\B` position is the end.
    assert_eq!(re(r"\B", "u").find_in_u16(&units, 1), Some((3, 3)));
    assert_eq!(re(r"\B", "v").find_in_u16(&units, 1), Some((3, 3)));
    // Lookbehind steps back over the whole pair.
    let units = u16s("a\u{1F600}b");
    assert_eq!(
        re(r"(?<=\u{1F600})b", "u").find_in_u16(&units, 0),
        Some((3, 4))
    );
    assert_eq!(re(r"(?<=\ud83d)", "u").find_in_u16(&units, 0), None);
    assert_eq!(re(r"(?<=\ude00)", "v").find_in_u16(&units, 0), None);
    assert_eq!(re(r"(?<=a).", "u").find_in_u16(&units, 0), Some((1, 3)));
    let caps = re(r"(?<=(.)(.))b", "u").captures_in_u16(&units, 0).unwrap();
    assert_eq!(caps.group(1), Some((0, 1)));
    assert_eq!(caps.group(2), Some((1, 3)));
    // Without `u` the halves are separate characters.
    let caps = re(r"(?<=(.)(.))b", "").captures_in_u16(&units, 0).unwrap();
    assert_eq!(caps.group(1), Some((1, 2)));
    assert_eq!(caps.group(2), Some((2, 3)));
    // A negated class after a literal still matches a whole pair before `$`.
    assert_eq!(
        re(r"a[^x]$", "u").find_in_u16(&u16s("a\u{1F600}"), 0),
        Some((0, 3))
    );
}

/// Without `u`/`v` a literal astral character in the pattern is two code units,
/// both in a lookbehind (matched trailing unit first) and in a class (two
/// ClassAtoms, so `[😀-😁]` is an out-of-order range `\uDE00-\uD83D`).
#[test]
fn literal_astral_is_two_units_without_u() {
    let units = u16s("\u{1F600}a\u{1F600}b");
    assert_eq!(
        re("(?<!\u{1F600})\\b", "").find_in_u16(&units, 0),
        Some((3, 3))
    );
    assert_eq!(
        re("\\b(?<=\u{1F600}a)", "").find_in_u16(&units, 0),
        Some((3, 3))
    );
    assert_eq!(
        re("(?<=\u{1F600})b", "").find_in_u16(&units, 0),
        Some((5, 6))
    );
    assert_eq!(
        re("(?<=a\u{1F600})b", "i").find_in_u16(&units, 0),
        Some((5, 6))
    );
    assert_eq!(
        re("(?<=(?:\u{1F600})+)b", "").find_in_u16(&u16s("\u{1F600}\u{1F600}b"), 0),
        Some((4, 5))
    );
    // Classes: each half is its own member; a range may only use the halves.
    assert!(Regex::new("[\u{1F600}-\u{1F601}]", "").is_err());
    assert!(Regex::new("[\u{1F600}-\u{1F601}]", "u").is_ok());
    assert!(Regex::new("[a-\u{1F600}-b]", "").is_err());
    let r = re("^[a-\u{1F600}]+$", "");
    let m = |s: &str| r.find_in_u16(&u16s(s), 0).is_some();
    assert!(m("ab\u{1F600}"));
    assert!(m("\u{3000}"));
    assert!(!m("\u{E000}"));
    assert!(!m("\u{1F601}"));
    let units = u16s("\u{1F601}");
    assert_eq!(re("[\u{1F600}]", "").find_in_u16(&units, 0), Some((0, 1)));
    assert_eq!(
        re("[\u{1F600}-\u{FFFF}]", "").find_in_u16(&u16s("\u{E000}"), 0),
        Some((0, 1))
    );
    assert_eq!(re("[^\u{1F600}]", "").find_in_u16(&units, 0), Some((1, 2)));
}

/// Lookbehind captures follow the right-to-left evaluation order, also for
/// quantified groups and backreferences evaluated inside the lookbehind.
#[test]
fn lookbehind_quantified_capture_values() {
    let grp = |pat: &str, flags: &str, subj: &str, g: usize| -> Option<alloc::string::String> {
        let units = u16s(subj);
        let caps = re(pat, flags).captures_in_u16(&units, 0)?;
        caps.group(g)
            .map(|(s, e)| alloc::string::String::from_utf16(&units[s..e]).unwrap())
    };
    // Each iteration of a quantified group inside a lookbehind runs right to
    // left, so the group keeps the leftmost (last evaluated) iteration.
    assert_eq!(grp(r"(?<=(\w)+)f", "", "abcdef", 1).as_deref(), Some("a"));
    assert_eq!(grp(r"(?<=(\w){3})f", "", "abcdef", 1).as_deref(), Some("c"));
    assert_eq!(
        grp(r"(?<=(?:(\w)(\w))+)f", "", "abcdef", 1).as_deref(),
        Some("b")
    );
    assert_eq!(
        grp(r"(?<=(?:(\w)(\w))+)f", "", "abcdef", 2).as_deref(),
        Some("c")
    );
    // The right group is greedy first: it takes all it can.
    assert_eq!(
        grp(r"(?<=(\d+)(\d+))$", "", "1053", 1).as_deref(),
        Some("1")
    );
    assert_eq!(
        grp(r"(?<=(\d+)(\d+))$", "", "1053", 2).as_deref(),
        Some("053")
    );
    // A backreference to the left of its group is evaluated after it.
    assert_eq!(grp(r"(?<=\1(a))b", "", "aab", 1).as_deref(), Some("a"));
    // To the right of its group it is evaluated first, while it is still unset.
    assert_eq!(grp(r"(?<=(a)\1)b", "", "aab", 1).as_deref(), Some("a"));
    // Astral iterations under `u` stay whole.
    assert_eq!(
        grp(r"(?<=(?:x(.))+)y", "u", "x\u{1F600}x\u{1F601}y", 1).as_deref(),
        Some("\u{1F600}")
    );
    // Named groups inside a lookbehind.
    assert_eq!(
        grp(r"(?<=(?<a>\w){2})c", "", "abc", 1).as_deref(),
        Some("a")
    );
}

/// Under `iv`, class strings fold like characters: `\q{k}` matches `K` and the
/// Kelvin sign, and `[^\q{s}]` (a complement over the folded set) excludes `S`.
#[test]
fn class_strings_fold_under_iv() {
    assert!(re(r"[\q{k}]", "iv").is_match("K"));
    assert!(re(r"[\q{k}]", "iv").is_match("\u{212A}"));
    assert!(!re(r"[\q{k}]", "v").is_match("K"));
    assert!(!re(r"[^\q{s}]", "iv").is_match("S"));
    assert!(!re(r"[^\q{s}]", "iv").is_match("\u{17F}"));
    assert!(re(r"[^\q{s}]", "iv").is_match("\u{DF}"));
    // An inline `(?-i:…)` group switches folding off only inside itself.
    assert!(re(r"(?-i:a)|[b]", "iu").is_match("B"));
    assert!(re(r"(?-i:a)|\p{Ll}", "iv").is_match("B"));
}

#[test]
fn inline_modifier_groups() {
    // Add/remove i/m/s scoped to the group.
    assert!(re("(?i:A)", "").is_match("a"));
    assert!(!re("(?-i:A)", "i").is_match("a"));
    assert!(re("(?m:^a$)", "").is_match("x\na\ny"));
    assert!(re("(?s:.)", "").is_match("\n"));
    // `i` applies only inside the scope.
    assert!(re("(?i:a)b", "").is_match("Ab"));
    assert!(!re("(?i:a)b", "").is_match("AB"));
    // Nested modifiers: inner remove overrides outer add.
    assert!(!re("(?i:(?-i:a))", "").is_match("A"));
    assert!(re("(?i:(?-i:a))", "").is_match("a"));
    // Valid combined / single-sided forms stay accepted.
    assert!(Regex::new("(?i-m:a)", "").is_ok());
    assert!(Regex::new("(?-i:a)", "").is_ok());
    assert!(Regex::new("(?ims:a)", "").is_ok());
    // RemoveFlags after `-` may be empty: add-only with a trailing dash is valid.
    assert!(Regex::new("(?i-:a)", "").is_ok());
    // Syntax errors — each must be a *hard* error (not an `unsupported` deferral),
    // so that a regex *literal* is rejected at parse phase. `is_unsupported()` must
    // be false for every one.
    for src in [
        "(?-:a)",     // both sets empty
        "(?ii:a)",    // duplicate within add
        "(?i-mm:a)",  // duplicate within remove
        "(?ims-m:a)", // `m` in both add and remove
        "(?i-i:a)",   // single flag in both
        "(?d:a)",     // invalid flag (g/y/u/d/v/uppercase/etc.)
        "(?g:a)",
        "(?u:a)",
        "(?y:a)",
        "(?I:a)",
        "(?Q:a)",
        "(?1:a)",
        "(?i)", // modifier flags with no `:Disjunction`
        "(?ms-i)",
        "(?-s)",
        "(?i-)", // no colon
    ] {
        match Regex::new(src, "") {
            Ok(_) => panic!("{src} should be a SyntaxError"),
            Err(e) => assert!(!e.is_unsupported(), "{src} should be a hard SyntaxError"),
        }
    }
}

#[test]
fn ignore_case_unicode_word_carveout() {
    // Under `iu`, U+017F (ſ) and U+212A (K) count as word chars.
    assert!(re(r"\w", "iu").is_match("\u{017F}"));
    assert!(re(r"\w", "iu").is_match("\u{212A}"));
    // Without both flags, they do not.
    assert!(!re(r"\w", "u").is_match("\u{017F}"));
}

#[test]
fn case_insensitive_property() {
    // `\p{Lu}` matches lowercase under `i`; `\P{Lu}` matches uppercase under `i`.
    assert!(re(r"\p{Lu}", "iu").is_match("a"));
    assert!(re(r"\P{Lu}", "iu").is_match("A"));
    assert!(!re(r"\p{Lu}", "u").is_match("a"));
}

#[test]
fn v_flag_set_operations() {
    // Intersection, difference, union, nested classes.
    assert!(re("^[[0-9]&&[0-9]]+$", "v").is_match("123"));
    assert!(!re("^[[0-9]&&[a-z]]+$", "v").is_match("1"));
    assert!(re(r"^[\d--[0-5]]+$", "v").is_match("789"));
    assert!(!re(r"^[\d--[0-5]]+$", "v").is_match("3"));
    assert!(re(r"^[\p{ASCII}&&\p{L}]+$", "v").is_match("abc"));
    assert!(!re(r"^[\p{ASCII}&&\p{L}]+$", "v").is_match("a1"));
}

#[test]
fn v_flag_string_literals() {
    // `\q{…}` string alternatives, longest-match preferred.
    assert!(re(r"^[\q{abc|de}]+$", "v").is_match("abcde"));
    assert!(!re(r"^[\q{abc|de}]+$", "v").is_match("abccd"));
    assert!(re(r"^[[0-9]\q{ab}]+$", "v").is_match("ab9"));
}

#[test]
fn group_name_surrogate_pairs_non_unicode() {
    // In a non-`u` regex a group name may use `\u` surrogate pairs, `\u{…}` code
    // point escapes, or literal astral characters (all name U+1D453 `𝑓` …).
    // Previously a `\u`-surrogate-pair name was rejected as an invalid code point.
    assert!(Regex::new(r"(?<𝑓>fox)", "").is_ok());
    assert!(Regex::new(r"(?<\u{1d453}>fox)", "").is_ok());
    assert!(Regex::new("(?<\u{1d453}>fox)", "").is_ok());
    // Named backreference to an astral-named group.
    assert!(re(r"(?<𝑓>dog)(.*?)(\k<𝑓>)", "").is_match("dog eat dog"));
    // A lone `\u` surrogate that does not pair is still an invalid name.
    assert!(Regex::new(r"(?<\ud835x>fox)", "").is_err());
}

#[test]
fn v_flag_property_of_strings_keycap() {
    // `\p{Emoji_Keycap_Sequence}` matches the twelve `<base>U+FE0F U+20E3`
    // keycap strings (multi-code-point), and nothing else.
    let kc = "0\u{FE0F}\u{20E3}"; // 0️⃣
    let hashkc = "#\u{FE0F}\u{20E3}"; // #️⃣
    assert!(re(r"^\p{Emoji_Keycap_Sequence}$", "v").is_match(kc));
    assert!(re(r"^\p{Emoji_Keycap_Sequence}$", "v").is_match(hashkc));
    assert!(!re(r"^\p{Emoji_Keycap_Sequence}$", "v").is_match("0"));
    // As a class operand, combined with a string literal via union.
    let re1 = re(r"^[\p{Emoji_Keycap_Sequence}\q{0|2}]+$", "v");
    assert!(re1.is_match(kc));
    assert!(re1.is_match("0"));
    let mut combo = alloc::string::String::new();
    combo.push_str(kc);
    combo.push_str(hashkc);
    combo.push('0');
    assert!(re1.is_match(&combo));
    // Difference: `[0-9]` minus the keycap strings still matches bare digits
    // (a bare `0` is not a keycap sequence) but never a keycap sequence.
    let d = re(r"^[[0-9]--\p{Emoji_Keycap_Sequence}]+$", "v");
    assert!(d.is_match("019"));
    assert!(!d.is_match(kc));
    // Intersection with a string literal set keeps only the shared strings.
    let i = re(r"^[\p{Emoji_Keycap_Sequence}&&\q{0️⃣|zz}]+$", "v");
    assert!(i.is_match(kc));
    assert!(!i.is_match(hashkc));
}

#[test]
fn v_flag_property_of_strings_errors() {
    // A property of strings may not be negated…
    assert!(Regex::new(r"\P{Emoji_Keycap_Sequence}", "v").is_err());
    // …nor appear inside a negated class…
    assert!(Regex::new(r"[^\p{Emoji_Keycap_Sequence}]", "v").is_err());
    // …including the ones backed by the generated emoji tables.
    assert!(Regex::new(r"[^\p{RGI_Emoji}]", "v").is_err());
    assert!(Regex::new(r"\P{RGI_Emoji}", "v").is_err());
    // A well-formed, un-negated one is accepted.
    assert!(Regex::new(r"[\p{RGI_Emoji}]", "v").is_ok());
}

#[test]
fn v_flag_syntax_errors() {
    assert!(Regex::new(r"[^\q{ab}]", "v").is_err()); // negated class with string
    assert!(Regex::new("[a~~b]", "v").is_err()); // reserved double punctuator
    assert!(Regex::new("[a&&]", "v").is_err()); // trailing operator
    assert!(Regex::new("[(]", "v").is_err()); // unescaped reserved char
    assert!(Regex::new(r"[\(]", "v").is_ok()); // escaped is fine
}

#[test]
fn annexb_control_escape_fallback() {
    // Main pattern: `\c` not followed by an ASCII letter is a literal `\` then
    // `c` in non-`u` mode (Annex B), so `\c0` matches the text "\c0", not U+0010.
    assert!(re(r"\c0", "").is_match(r"\c0"));
    assert_eq!(re(r"\c0", "").find_from("\u{0f}\u{10}\u{11}", 0), None);
    // Followed by a non-ASCII letter (Cyrillic А): same literal fallback.
    assert!(re(r"\cА", "").is_match(r"\cА"));
    // Inside a class the invalid `\c` contributes BOTH `\` and `c` as members.
    let c = re(r"[\c ]", "");
    assert!(c.is_match("\\"));
    assert!(c.is_match("c"));
    // Inside a class, Annex B ClassControlLetter admits DecimalDigit and `_`:
    // `\c0` = 0x30 % 32 = 0x10, `\c_` = 0x5F % 32 = 0x1F.
    assert_eq!(
        re(r"[\c0]", "").find_from("\u{0f}\u{10}\u{11}", 0),
        Some((1, 2))
    );
    assert_eq!(
        re(r"[\c_]", "").find_from("\u{1e}\u{1f}\u{20}", 0),
        Some((1, 2))
    );
    // Letters still work in both modes.
    assert!(re(r"\cA", "").is_match("\u{1}"));
    assert!(re(r"\cA", "u").is_match("\u{1}"));
}

#[test]
fn annexb_legacy_octal_zero_prefixed() {
    // `\0` followed by octal digits is a LegacyOctalEscapeSequence (non-`u`).
    assert_eq!(re(r"\00", "").find_from("\u{0}", 0), Some((0, 1)));
    assert_eq!(re(r"\07", "").find_from("\u{7}", 0), Some((0, 1)));
    assert_eq!(re(r"\007", "").find_from("\u{7}", 0), Some((0, 1)));
    // At most three octal digits total: `\0111` = \x09 then literal '1'.
    assert!(re(r"\0111", "").is_match("\u{9}1"));
    // A bare `\0` (no following digit) is still NUL.
    assert_eq!(re(r"\0", "").find_from("\u{0}", 0), Some((0, 1)));
    // Under `u`, `\0` followed by a digit is a Syntax Error.
    assert!(Regex::new(r"\00", "u").is_err());
}

#[test]
fn annexb_class_range_shorthand_endpoint() {
    // Non-`u`: a `-` whose high endpoint is a class-escape shorthand does NOT
    // form a range (CharacterRangeOrUnion): `[%-\d]` = { '%', '-', \d }.
    assert_eq!(
        re(r"[%-\d]+", "").find_from("&%0123456789-&", 0),
        Some((1, 13))
    );
    // `[--\d]` = { '-', \d } (no '.' match).
    assert_eq!(
        re(r"[--\d]+", "").find_from(".-0123456789-.", 0),
        Some((1, 13))
    );
    // Under `u` the same pattern is a Syntax Error.
    assert!(Regex::new(r"[%-\d]", "u").is_err());
}

#[test]
fn v_flag_bare_dash_is_error() {
    // In `v` mode `-` is a ClassSetSyntaxCharacter and must be escaped: a bare
    // `[-]` is an early Syntax Error, while `[\-]` is a literal dash.
    assert!(Regex::new("[-]", "v").is_err());
    assert!(Regex::new(r"[\-]", "v").is_ok());
    // A genuine range still parses.
    assert!(Regex::new("[a-z]", "v").is_ok());
}

#[test]
fn whitespace_class_escape_is_not_unicode_white_space() {
    // `\s` is *WhiteSpace* ∪ *LineTerminator*, not the Unicode `White_Space`
    // property: U+0085 (NEL) has `White_Space` but is NOT `\s`, and U+FEFF
    // (ZWNBSP) is `\s` but does not have `White_Space`.
    assert!(!re(r"\s", "").is_match("\u{0085}"));
    assert!(re(r"\S", "").is_match("\u{0085}"));
    assert!(re(r"\s", "").is_match("\u{FEFF}"));
    assert!(!re(r"\S", "").is_match("\u{FEFF}"));
    for c in [
        '\t', '\n', '\u{b}', '\u{c}', '\r', ' ', '\u{a0}', '\u{1680}',
    ] {
        assert!(re(r"^\s$", "").is_match(&c.to_string()), "{c:?} is \\s");
    }
    for c in ['\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}', '\u{3000}'] {
        assert!(re(r"^\s$", "").is_match(&c.to_string()), "{c:?} is \\s");
    }
}

#[test]
fn unicode_property_tables_match_intl_version() {
    // The generated tables in `props_data` and the `intl` crate's own tables
    // must be the same UCD version, or `\p{…}` would answer from two different
    // Unicode releases depending on which property was asked for.
    assert_eq!(
        super::props_data::UNICODE_VERSION,
        intl::unicode::UNICODE_VERSION,
    );
}

#[test]
fn unicode_property_escapes_table_backed() {
    // Spot-checks across the properties served by the generated UCD tables —
    // one member and one non-member each, taken from the property definitions.
    let cases: &[(&str, char, char)] = &[
        ("ID_Start", 'ª', '_'),
        ("ID_Continue", '_', '-'),
        ("Case_Ignorable", '\'', 'a'),
        ("Changes_When_NFKC_Casefolded", 'A', 'a'),
        ("Deprecated", 'ŉ', 'a'),
        ("Emoji", '#', 'a'),
        ("Emoji_Component", '#', 'a'),
        ("Emoji_Modifier", '\u{1F3FB}', 'a'),
        ("Emoji_Modifier_Base", '\u{261D}', 'a'),
        ("Emoji_Presentation", '\u{231A}', '#'),
        ("Extended_Pictographic", '\u{00A9}', 'a'),
        ("Extender", '·', 'a'),
        ("Grapheme_Base", 'Ό', '\u{0301}'),
        ("Grapheme_Extend", '\u{05BF}', 'a'),
        ("IDS_Binary_Operator", '\u{2FF0}', 'a'),
        ("IDS_Trinary_Operator", '\u{2FF2}', 'a'),
        ("Ideographic", '\u{16FE4}', 'a'),
        ("Logical_Order_Exception", '\u{0E40}', 'a'),
        ("Pattern_Syntax", '`', 'a'),
        ("Pattern_White_Space", '\u{200E}', 'a'),
        ("Radical", '\u{2E80}', 'a'),
        ("Sentence_Terminal", '!', 'a'),
        ("Soft_Dotted", 'į', 'a'),
        ("Terminal_Punctuation", '!', 'a'),
        ("Unified_Ideograph", '\u{FA11}', 'a'),
    ];
    for &(name, yes, no) in cases {
        let r = re(&format!(r"^\p{{{name}}}$"), "u");
        assert!(
            r.is_match(&yes.to_string()),
            "\\p{{{name}}} should match {yes:?}"
        );
        assert!(
            !r.is_match(&no.to_string()),
            "\\p{{{name}}} should not match {no:?}"
        );
    }
}

#[test]
fn emoji_property_of_strings_tables() {
    // `RGI_Emoji` is the union of the six component sequence properties, and a
    // `v`-mode class matches the whole sequence (longest-first).
    assert_eq!(super::props_emoji::EMOJI_VERSION, (17, 0));
    assert!(re(r"^\p{RGI_Emoji}$", "v").is_match("\u{1F1E8}\u{1F1F6}"));
    assert!(re(r"^\p{RGI_Emoji}$", "v").is_match("\u{1F426}\u{200D}\u{2B1B}"));
    assert!(re(r"^\p{Basic_Emoji}$", "v").is_match("\u{231A}"));
    assert!(!re(r"^\p{Basic_Emoji}$", "v").is_match("a"));
    assert!(re(r"^\p{RGI_Emoji_Flag_Sequence}$", "v").is_match("\u{1F1E8}\u{1F1F6}"));
    assert!(re(r"^\p{Emoji_Keycap_Sequence}$", "v").is_match("#\u{FE0F}\u{20E3}"));
    assert!(re(r"^\p{RGI_Emoji_Modifier_Sequence}$", "v").is_match("\u{261D}\u{1F3FB}"));
    assert!(
        re(r"^\p{RGI_Emoji_Tag_Sequence}$", "v")
            .is_match("\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}")
    );
    // A property of strings may not be negated, nor used outside `v` mode.
    assert!(Regex::new(r"\P{RGI_Emoji}", "v").is_err());
    assert!(Regex::new(r"\p{RGI_Emoji}", "u").is_err());
}

/// The class-led start filter may only skip offsets that genuinely cannot
/// begin a match. A wrong filter here fails *silently* — a skipped offset is
/// indistinguishable from "no match" — so pin the exact spans, including the
/// cases most likely to be mishandled: Latin-1 and astral class members, `i`
/// folding (which lives in the matcher predicate the filter is built from),
/// alternation branches, and a leading zero-width assertion.
#[test]
fn class_start_filter_finds_the_same_matches() {
    for (pat, flags, subject, want) in [
        (r"\s+", "", "word word", Some((4, 5))),
        (r"\s+", "", "word\u{2028}x", Some((4, 5))),
        (r"[0-9]+", "", "abc123def", Some((3, 6))),
        (r"[a-c]x", "", "zzdx zzbx", Some((7, 9))),
        (r"[0-9]+", "", "no digits here", None),
        // Latin-1 and astral members must survive a 256-unit map.
        (r"[\u00e9]", "", "abc\u{e9}d", Some((3, 4))),
        (r"[\u2603]", "", "ab\u{2603}c", Some((2, 3))),
        (r"[\u{1F600}]", "u", "aa\u{1F600}b", Some((2, 3))),
        // Under `i` the fold is inside the predicate the filter is built from.
        (r"[a-c]+", "i", "ZZABCzz", Some((2, 5))),
        // Alternations union their branches' first units.
        (r"(?:[0-9]|[A-F])z", "", "qz 7z", Some((3, 5))),
        // A leading assertion is zero-width: the filter applies to what follows.
        (r"\b[0-9]+", "", "ab 12 cd", Some((3, 5))),
        // `.` accepts nearly everything, so no filter should be installed.
        (r".x", "", "aax", Some((1, 3))),
    ] {
        let r = re(pat, flags);
        let chars: alloc::vec::Vec<char> = subject.chars().collect();
        assert_eq!(r.find_in(&chars, 0), want, "/{pat}/{flags} on {subject:?}");
    }
}

/// The linear matcher must find exactly what the VM finds — same spans, same
/// groups, same preference among greedy and lazy choices — on the patterns it
/// takes over, and must decline the ones it cannot express.
#[test]
fn linear_matcher_agrees_with_the_vm() {
    for (pat, flags, linear) in [
        (r"([a-z0-9]+)@([a-z0-9.]+)", "g", true),
        (r"\d+", "g", true),
        (r"page\/(\d)9\d", "", true),
        (r"a*?b", "", true),
        (r"x{2,4}y", "", true),
        (r"x{2,4}?y", "", true),
        (r"^\w+\s*=\s*(\S*)$", "m", true),
        (r"\bfoo(b?)ar\b", "i", true),
        (r"[^,]*,([^,]*),", "", true),
        (r".+x", "s", true),
        (r"(a)(b)?", "", false),
        (r"a|b", "", true),
        (r"^\s+|\s+$", "g", true),
        (r"(https?|ftp):\/\/(\w+)", "", true),
        (r"(a|ab)(c|bcd)(d*)", "", false),
        (r"(a|ab)(b?c)(d*)", "", true),
        (r"x*(a|b)", "", false),
        (r"(?:a|b)+", "", false),
        (r"[a-z]+\u{1F600}?.", "u", true),
        (r"[A-Z]+", "iu", true),
        (r"\p{L}{2,3}?x", "u", true),
        (r"(ab)+", "", false),
        (r"a(?=b)", "", false),
        (r"(a)\1", "", false),
        (r"\d+", "u", true),
    ] {
        let fast = re(pat, flags);
        assert_eq!(fast.is_linear(), linear, "/{pat}/{flags}");
        let slow = re(pat, flags).without_linear();
        for subject in [
            "",
            "user12@host3.example.com visited /page/192?q=7",
            "aaab ab b",
            "xxxxxy xy xxy",
            "  key = value\nk=v\n",
            "Foobar FOOBAR foo bar foobarx",
            "a,b,c,,d",
            "ab\nx\nyx",
            "\u{e9}\u{2603}\u{1F600}x9",
            "  http://abc ftp://x9 abcd abcbcd ",
            "ab\u{1F600}\u{1F600}x K\u{212A}\u{17F}s",
        ] {
            let units: alloc::vec::Vec<u16> = subject.encode_utf16().collect();
            for start in 0..=units.len() {
                assert_eq!(
                    fast.captures_in_u16(&units, start),
                    slow.captures_in_u16(&units, start),
                    "/{pat}/{flags} on {subject:?} from {start}"
                );
            }
        }
    }
}

#[test]
fn find_unit_agrees_with_position() {
    // Every length up to a few groups of four, every target position, and
    // lanes whose high bit is set (which the zero-lane test must not flag).
    let pool = [0x41u16, 0x8000, 0xFFFF, 0x0040, 0x0042, 0xD83D, 0x0001, 0];
    for len in 0..14usize {
        for seed in 0..pool.len() {
            let hay: alloc::vec::Vec<u16> = (0..len)
                .map(|i| pool[(i * 3 + seed) % pool.len()])
                .collect();
            for &x in &[0x41u16, 0x8000, 0xFFFF, 0x0040, 0, 0x7FFF, 0xD83D] {
                assert_eq!(
                    super::linear::find_unit(&hay, x),
                    hay.iter().position(|&u| u == x),
                    "{hay:?} {x:#x}"
                );
            }
        }
    }
}

/// A match span (or none), in code units.
type Span = Option<(usize, usize)>;

#[test]
fn lead_run_scan_finds_the_leftmost_match() {
    // `A B* x …` patterns, scanned for the literal first: the leftmost start
    // must win even when an earlier run ends at a different literal, a run
    // spans several `x`, or the opening unit is not in `B`.
    let cases: &[(&str, &str, Span)] = &[
        ("[a-z]+@[a-z]+", "ab cd@ef", Some((3, 8))),
        ("[a-z]+@[a-z]+", "@@a@b", Some((2, 5))),
        ("[a-z]+@[a-z]+", "a@ @b", None),
        ("x[0-9]*@", "x1x2@", Some((2, 5))),
        ("x[0-9]*@", "x12 x@", Some((4, 6))),
        ("[@a][a-z]*@b", "@@b", Some((0, 3))),
        ("[a-z]+@[a-z]+", "aa@", None),
        (
            "([a-z0-9]+)@([a-z0-9.]+)",
            "user1@host1.com and user2@x",
            Some((0, 15)),
        ),
    ];
    for &(p, s, want) in cases {
        let units: alloc::vec::Vec<u16> = s.encode_utf16().collect();
        assert_eq!(re(p, "").find_in_u16(&units, 0), want, "/{p}/ on {s:?}");
        // A later start, and a sticky one, see the same leftmost rule.
        if let Some((a, b)) = want {
            assert_eq!(
                re(p, "y").find_in_u16(&units, a),
                Some((a, b)),
                "/{p}/y on {s:?}"
            );
            if a > 0 {
                assert_eq!(
                    re(p, "y").find_in_u16(&units, a - 1),
                    None,
                    "/{p}/y on {s:?}"
                );
            }
        }
    }
}

/// The linear matcher's shortcuts — an end-anchored greedy run (`\d+$`,
/// which leaves no choice point), the skip past a failed opening run, the
/// start filter that looks past assertions (`\b[A-Z]`) and the `(?:x+)?`
/// flattening — find exactly what the backtracking VM finds, from every
/// start, sticky or not.
#[test]
fn linear_shortcuts_agree_with_the_vm() {
    for (pat, flags) in [
        (r"\d+$", ""),
        (r"\d+$", "m"),
        (r"\d{1,3}$", ""),
        (r"[a-z]*$", ""),
        (r"\s+$", ""),
        (r"\d+x", ""),
        (r"[a-z]*;", ""),
        (r"[a-z]+\d", ""),
        (r"[ab]+c$", ""),
        (r"\b[A-Z]", ""),
        (r"\b[A-Z]\w*", "i"),
        (r"\B\d", ""),
        (r"\b(ka|ta)(\w*)", ""),
        (r"^\d+", "m"),
        (r"[A-Za-z]+(?:\d+)?", ""),
        (r"(?:\d+)?\.", ""),
        (r"(?:x+)?y", ""),
        (r"(?:x+?)?y", ""),
        (r"(?:x+)??y", ""),
        (r"[^.!?]+[.!?]", ""),
        (r"\d+$", "u"),
        (r"\w+$", "iu"),
        (r"\d+$", ""),
        (r"[a-z]+$", "i"),
        (r"\s+$", ""),
        (r".+$", ""),
        (r"\d+?$", ""),
        (r"[^a-c]+$", "g"),
    ] {
        let fast = re(pat, flags);
        let slow = re(pat, flags).without_linear();
        let sticky_flags = alloc::format!("{flags}y");
        let fast_y = re(pat, &sticky_flags);
        let slow_y = re(pat, &sticky_flags).without_linear();
        for subject in [
            "",
            "12345",
            "12345x",
            "a1b22c333",
            "111x111x111",
            "ab;ab;;a",
            "aab ab abc",
            "Hello world. How are you? Fine!",
            "line1\nline2\n33\n",
            "kataan12 roma xx1",
            "xxy xy y .5 12.",
            "ka ta kaz tab",
            "\u{e9}t\u{e9} 1 \u{1F600}9",
        ] {
            let units: alloc::vec::Vec<u16> = subject.encode_utf16().collect();
            for start in 0..=units.len() {
                assert_eq!(
                    fast.captures_in_u16(&units, start),
                    slow.captures_in_u16(&units, start),
                    "/{pat}/{flags} on {subject:?} from {start}"
                );
                assert_eq!(
                    fast_y.captures_in_u16(&units, start),
                    slow_y.captures_in_u16(&units, start),
                    "/{pat}/{sticky_flags} on {subject:?} from {start}"
                );
            }
            let (mut all_fast, mut all_slow) = (alloc::vec::Vec::new(), alloc::vec::Vec::new());
            fast.global_scan_into(&units, 0, fast.flags().unicode, &mut all_fast);
            let mut li = 0;
            while li <= units.len() && slow.captures_into_u16(&units, li, &mut all_slow) {
                let stride = slow.group_count() + 1;
                let (a, b) = all_slow[all_slow.len() - stride].unwrap_or_default();
                li = if a == b { b + 1 } else { b };
            }
            if !fast.flags().unicode {
                assert_eq!(all_fast, all_slow, "global /{pat}/{flags} on {subject:?}");
            }
        }
    }
}

/// A run that fails short of the end is given up at once, not backed off a
/// unit at a time from every start inside it: on a long subject of digit
/// runs the scan stays linear (the step budget would otherwise run out and
/// report no match where there is one).
#[test]
fn end_anchored_runs_stay_linear() {
    let mut s = alloc::string::String::new();
    for _ in 0..20_000 {
        s.push_str("1234567890x");
    }
    s.push_str("42");
    let units: alloc::vec::Vec<u16> = s.encode_utf16().collect();
    let n = units.len();
    assert_eq!(re(r"\d+$", "").find_in_u16(&units, 0), Some((n - 2, n)));
    let mut sp = " ".repeat(50_000);
    sp.push('x');
    let spaces: alloc::vec::Vec<u16> = sp.encode_utf16().collect();
    assert_eq!(re(r"\s+$", "").find_in_u16(&spaces, 0), None);
    sp.push_str("   ");
    let spaces: alloc::vec::Vec<u16> = sp.encode_utf16().collect();
    let n = spaces.len();
    assert_eq!(re(r"\s+$", "").find_in_u16(&spaces, 0), Some((n - 3, n)));
}

/// `validate` (a regex literal's parse-time check) fails exactly where
/// `new` does, with the same message, though it builds no matcher.
#[test]
fn validate_agrees_with_new() {
    let long = "ab".repeat(8_000);
    for (src, flags) in [
        ("a+b*c?", ""),
        ("(a|b)\\1", ""),
        ("x{2,5}", ""),
        ("a{60000}b{60000}", ""),
        ("(?:ab){50000}", ""),
        ("[^\\q{ab}]", "v"),
        ("[\\q{ab}]", "v"),
        ("[", ""),
        ("a", "gg"),
        ("a", "uv"),
        ("\\p{Letter}", "u"),
        ("(?<n>a)\\k<m>", ""),
        (long.as_str(), "i"),
    ] {
        let new = Regex::new(src, flags)
            .map(|_| ())
            .map_err(|e| e.to_string());
        let checked = Regex::validate(src, flags).map_err(|e| e.to_string());
        assert_eq!(new, checked, "/{src}/{flags}");
    }
}

/// Lookaround bodies are compiled by sub-compilers, but they share the
/// pattern's instruction budget, and a bounded quantifier's size projection
/// counts them: `(?:(?=a{10000})){10000}` was 10^8 instructions (an abort),
/// both from `new` and from parse-time `validate`.
#[test]
fn lookaround_bodies_count_against_program_size() {
    for p in [
        "(?:(?=a{10000})){10000}",
        "(?:(?<=a{10000})){10000}",
        "(?:(?!(?=a{10000}))){10000}",
        "(?=a{60000})(?=a{60000})",
    ] {
        assert!(Regex::new(p, "").is_err(), "{p}");
        assert!(Regex::validate(p, "").is_err(), "{p}");
    }
    let r = Regex::new("(?:(?=a{100})){100}b", "").unwrap();
    assert!(r.is_match(&("a".repeat(100) + "b")) || !r.is_match("b"));
    assert!(
        Regex::new("(?=(a{3}))\\1{2}", "")
            .unwrap()
            .is_match("aaaaaa")
    );
}

/// A bounded quantifier's size check is a pure walk of the parsed tree: the
/// throwaway compile it replaced re-compiled each nested level once per
/// enclosing level, exponential in nesting depth (~1 min at depth 30).
#[test]
fn nested_bounded_quantifiers_compile_linearly() {
    let n = 40;
    let p = "(?:".repeat(n) + "a" + &")?".repeat(n);
    let r = Regex::new(&p, "").unwrap();
    assert_eq!(r.find_from("a", 0), Some((0, 1)));
    assert_eq!(r.find_from("b", 0), Some((0, 0)));
    let p = "(?:".repeat(n) + "a" + &"){1,2}".repeat(n);
    assert!(Regex::new(&p, "").is_err());
    // `{0}` still reports a static error in the copy it never emits.
    assert!(Regex::new("[^\\q{ab}]{0}", "v").is_err());
}

/// Clearing a quantified group's captures stashes them on the backtracker's
/// side stack; that stack is capped (and the clear charged per slot) like the
/// frame stack, so a group with thousands of captures iterated over a long
/// subject gives up cleanly instead of growing to gigabytes.
#[test]
fn capture_clear_side_stack_is_bounded() {
    let p = "(?:(a)".to_string() + &"|(b)".repeat(10_000) + ")*$";
    let r = Regex::new(&p, "").unwrap();
    let subject = "a".repeat(100_000);
    let _ = r.find_from(&subject, 0);
    // Ordinary quantified captures are unaffected.
    let c = re("(?:(a)|(b))*", "").captures_from("abab", 0).unwrap();
    assert_eq!(c.group(2), Some((3, 4)));
    assert_eq!(c.group(1), None);
}

/// Every way of finding matches the scans offer — one find from each start
/// (plain and sticky), a `u8` subject when it is ASCII, and a global scan —
/// over `subject`, for comparing two builds of one pattern.
fn all_finds(r: &Regex, ry: &Regex, subject: &[u16]) -> alloc::vec::Vec<alloc::string::String> {
    let mut out = alloc::vec::Vec::new();
    for start in 0..=subject.len() {
        out.push(format!("{start}: {:?}", r.captures_in_u16(subject, start)));
        out.push(format!(
            "{start}y: {:?}",
            ry.captures_in_u16(subject, start)
        ));
    }
    if let Some(bytes) = subject
        .iter()
        .map(|&u| u8::try_from(u).ok().filter(u8::is_ascii))
        .collect::<Option<alloc::vec::Vec<u8>>>()
    {
        for start in 0..=bytes.len() {
            out.push(format!("{start}b: {:?}", r.captures_in_u16(&bytes, start)));
        }
    }
    let mut all = alloc::vec::Vec::new();
    r.global_scan_into(subject, 0, r.flags().unicode, &mut all);
    out.push(format!("global: {all:?}"));
    out
}

/// The opening scan (`prefix`) finds exactly what the matcher alone finds,
/// through both the linear matcher and the VM, under `i`, `u`, `y` and `m`
/// and next to assertions and lookaround — including openings that straddle
/// the scan's sixteen-offset blocks and end the subject.
#[test]
fn prefix_scan_agrees_with_the_matcher() {
    for (pat, flags, opening) in [
        ("ab[cg]x", "", Some(4)),
        ("ab[cg]x", "i", Some(4)),
        ("ab[cg]x", "u", Some(4)),
        ("ab[cg]x", "iu", None),
        ("abc", "", Some(3)),
        ("abc", "y", Some(3)),
        ("w(or)d", "g", Some(4)),
        (r"\bfoo\d+", "", Some(4)),
        (r"foo\b", "", Some(3)),
        ("^ab[cg]", "m", Some(3)),
        ("^ab[cg]", "", Some(3)),
        ("(?<=x)ab[cg]", "", Some(3)),
        ("(?<!x)ab[cg]", "", Some(3)),
        ("(?=ab)a.[cg]", "", Some(3)),
        ("a(?!bc)b.", "", Some(3)),
        ("k[a-z]x", "i", Some(3)),
        ("s.", "i", Some(2)),
        ("x", "i", Some(1)),
        ("x", "", None),
        ("\u{e9}t\u{e9}", "", Some(3)),
        ("\u{e9}t\u{e9}", "i", Some(3)),
        ("\u{2603}[ab]", "", Some(2)),
        ("\u{2603}[ab]", "u", Some(2)),
        ("a\u{1F600}b", "", Some(4)),
        ("a\u{1F600}b", "u", None),
        ("a.b", "u", None),
        (r"a[^x]b", "u", None),
        (r"ab\s\d", "u", Some(4)),
        ("ab(c|d)+x", "", Some(4)),
        ("ab(?:c|g)x", "", Some(4)),
        ("(a)b\\1", "", Some(2)),
        ("ab*", "", None),
        ("(?i:a)b", "", None),
        ("a(?i:b)", "", None),
        ("ab|cd", "", Some(2)),
        ("[ab]c", "", Some(2)),
        ("(?:foo|bar)\\d", "", Some(4)),
        ("(?:abc|ab)x", "", Some(3)),
        ("a(?:bc|b)", "", Some(2)),
        ("(?:x+|ab)c", "", Some(2)),
        ("(?:ab)+x", "", Some(3)),
        ("(?:ab){2,3}", "", Some(4)),
        ("ab[cg]{2}", "y", Some(4)),
        ("a(?:b|\\b)c", "", Some(2)),
    ] {
        let fast = re(pat, flags);
        assert_eq!(fast.prefix_len(), opening, "/{pat}/{flags}");
        let flags_y = if flags.contains('y') {
            flags.to_string()
        } else {
            format!("{flags}y")
        };
        let fast_y = re(pat, &flags_y);
        let plain = re(pat, flags).without_prefix();
        let plain_y = re(pat, &flags_y).without_prefix();
        let vm = re(pat, flags).without_linear();
        let vm_y = re(pat, &flags_y).without_linear();
        let mut long = "zzab abc abg abgx Abgx ABCX ".repeat(3);
        long.push_str("abcx");
        for subject in [
            "",
            "abcx",
            "abc",
            "xabcx abgx",
            "ABgX aBcx",
            "wordword word",
            " foo12 foo3 xfoo4",
            "foo food foo",
            "ab\nabc\nxabg\nabg",
            "\u{e9}t\u{e9} \u{c9}T\u{c9} \u{e9}t",
            "\u{2603}a \u{2603}\u{2603}b",
            "a\u{1F600}b \u{1F600}ab a\u{E000}b",
            "\u{E000}\u{E001}ab\u{E001}c",
            "kAx \u{212A}ax KZX",
            "\u{17F}s Sa",
            "ab 1ab\t2",
            "abccx abgx abx",
            "aba bab abab",
            long.as_str(),
        ] {
            // (U+E000 and U+E001 stand for a lone lead and a lone trail.)
            let units: alloc::vec::Vec<u16> = subject
                .encode_utf16()
                .map(|u| match u {
                    0xE000 => 0xD83D,
                    0xE001 => 0xDE00,
                    u => u,
                })
                .collect();
            let want = all_finds(&plain, &plain_y, &units);
            assert_eq!(
                all_finds(&fast, &fast_y, &units),
                want,
                "/{pat}/{flags} on {subject:?}"
            );
            assert_eq!(
                all_finds(&vm, &vm_y, &units),
                want,
                "VM /{pat}/{flags} on {subject:?}"
            );
        }
    }
}

/// Random subjects over a small alphabet (ASCII letters in both cases, a
/// folding pair outside ASCII, a lone and a paired surrogate) against
/// random openings: the scan never disagrees with the matcher alone.
#[test]
fn prefix_scan_agrees_on_random_subjects() {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let alphabet: [u16; 12] = [
        0x61, 0x62, 0x63, 0x41, 0x42, 0x20, 0x6B, 0x212A, 0xD83D, 0xDE00, 0xE9, 0xC9,
    ];
    let atoms = [
        "a",
        "b",
        "c",
        "[ab]",
        "[bc]",
        ".",
        "\\w",
        "\\s",
        "k",
        "\u{e9}",
        "[^a]",
        "B",
        "(?:ab|c)",
        "(a|b)+",
        "c?",
        "(?<=a)",
        "\\b",
        "(?:ka){2}",
    ];
    for _ in 0..1000 {
        let n = 1 + (next() % 4) as usize;
        let mut pat = alloc::string::String::new();
        for _ in 0..n {
            pat.push_str(atoms[(next() % atoms.len() as u64) as usize]);
        }
        if next() % 3 == 0 {
            pat.push('+');
        }
        let flags = ["", "i", "u", "g", "iy", "m"][(next() % 6) as usize];
        let Ok(fast) = Regex::new(&pat, flags) else {
            continue;
        };
        let flags_y = if flags.contains('y') {
            flags.to_string()
        } else {
            format!("{flags}y")
        };
        let fast_y = re(&pat, &flags_y);
        let plain = re(&pat, flags).without_prefix().without_linear();
        let plain_y = re(&pat, &flags_y).without_prefix().without_linear();
        for _ in 0..4 {
            let len = (next() % 70) as usize;
            let units: alloc::vec::Vec<u16> = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            assert_eq!(
                all_finds(&fast, &fast_y, &units),
                all_finds(&plain, &plain_y, &units),
                "/{pat}/{flags} on {units:x?}"
            );
        }
    }
}

/// The opening's word-at-a-time probe test flags every lane holding a probe
/// unit, whatever its neighbours: subjects packed with units one bit away
/// from the probes (the lanes a borrow can disturb), on both subject
/// widths, find exactly what the matcher alone finds.
#[test]
fn prefix_scan_word_lanes() {
    let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let ascii: [u16; 7] = [0x60, 0x61, 0x62, 0x63, 0x41, 0x40, 0x00];
    let wide: [u16; 6] = [0x60, 0x61, 0x62, 0x160, 0x161, 0x0161 ^ 0x100];
    for (pat, flags) in [
        ("ab", ""),
        ("abc", ""),
        ("a[bc]", ""),
        ("ab", "i"),
        ("`a", ""),
        ("\u{161}a", ""),
        ("\u{161}a", "i"),
        ("a\u{160}", "g"),
    ] {
        let fast = re(pat, flags);
        let fast_y = re(pat, &format!("{flags}y"));
        let plain = re(pat, flags).without_prefix();
        let plain_y = re(pat, &format!("{flags}y")).without_prefix();
        for round in 0..300 {
            let alphabet: &[u16] = if round % 2 == 0 { &ascii } else { &wide };
            let len = (next() % 40) as usize;
            let units: alloc::vec::Vec<u16> = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            assert_eq!(
                all_finds(&fast, &fast_y, &units),
                all_finds(&plain, &plain_y, &units),
                "/{pat}/{flags} on {units:x?}"
            );
        }
    }
}

/// Under `u` a lookbehind literal that ends the subject names the end as the
/// next candidate start, a character boundary (that check indexed one past
/// the subject and panicked).
#[test]
fn lookbehind_literal_ending_the_subject_under_u() {
    let r = re("(?<=a)[^a]*", "u");
    let units: alloc::vec::Vec<u16> = "xaa".encode_utf16().collect();
    assert_eq!(r.find_in_u16(&units, 0), Some((2, 2)));
    assert_eq!(r.find_in_u16(&units, 3), Some((3, 3)));
    let units: alloc::vec::Vec<u16> = alloc::vec![0x31, 0x61, 0x61, 0xDE00, 0x67, 0x61, 0x61];
    assert_eq!(r.find_in_u16(&units, 6), Some((6, 6)));
    assert_eq!(r.find_in_u16(&units, 7), Some((7, 7)));
    assert_eq!(
        re("(?<=a)x?", "uy").find_in_u16(&units[..3], 3),
        Some((3, 3))
    );
}
