//! Entry codes of the built-in methods that share one native id.
//!
//! A first-class prototype method such as `RegExp.prototype.exec` is a
//! [`Cell::BoundNative`](crate::cell::Cell::BoundNative) whose `id` names its
//! family (`N_REGEXP_PROTO_FN`) and whose `target` is the method's name
//! string. Dispatching such a call by that string costs a heap read of the
//! string (for most families a fresh copy of it) and a comparison per
//! candidate name on every call. The cell's `entry` instead holds the
//! method's code in its family (its index in the family's name tables here,
//! the tables its prototype was built from, plus one), computed once from the
//! name when the cell is made. A caller then selects the implementation with
//! an integer match (`RegExp.prototype`'s methods, [`RxMethod`]) or takes the
//! method's static name ([`entry_name`]). `0` is no entry: the target string
//! is read as before.

use super::{
    ARRAY_PROTO_METHODS, BIGINT_PROTO_METHODS, BOOLEAN_PROTO_METHODS, DATA_VIEW_METHODS,
    DATE_PROTO_METHODS, FUNCTION_PROTO_METHODS, ITERATOR_PROTO_METHODS, MAP_PROTO_METHODS,
    N_ARRAY_PROTO_FN, N_BIGINT_PROTO_FN, N_BOOLEAN_PROTO_FN, N_DATA_VIEW_PROTO_FN, N_DATE_PROTO_FN,
    N_ITERATOR_PROTO_FN, N_MAP_PROTO_FN, N_NUMBER_PROTO_FN, N_REGEXP_PROTO_FN, N_SET_PROTO_FN,
    N_STRING_PROTO_FN, N_WEAKMAP_PROTO_FN, N_WEAKSET_PROTO_FN, NUMBER_PROTO_METHODS,
    PROMISE_PROTO_METHODS, SET_PROTO_METHODS, STRING_PROTO_METHODS, WEAKMAP_PROTO_METHODS,
    WEAKSET_PROTO_METHODS,
};

/// `RegExp.prototype`'s methods by entry code (index + 1): its data methods,
/// then its well-known-symbol methods by the symbol's description.
const RX_ENTRIES: [&str; 9] = [
    "exec", "test", "compile", "toString", "match", "matchAll", "replace", "search", "split",
];

/// A `RegExp.prototype` method, by its entry code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u16)]
pub(crate) enum RxMethod {
    Exec = 1,
    Test = 2,
    Compile = 3,
    ToString = 4,
    Match = 5,
    MatchAll = 6,
    Replace = 7,
    Search = 8,
    Split = 9,
}

impl RxMethod {
    /// The method of entry code `entry`, if one.
    #[inline]
    pub(crate) fn of_entry(entry: u16) -> Option<Self> {
        Some(match entry {
            1 => RxMethod::Exec,
            2 => RxMethod::Test,
            3 => RxMethod::Compile,
            4 => RxMethod::ToString,
            5 => RxMethod::Match,
            6 => RxMethod::MatchAll,
            7 => RxMethod::Replace,
            8 => RxMethod::Search,
            9 => RxMethod::Split,
            _ => return None,
        })
    }
}

/// The names of family `id`'s methods, in entry order: the tables its
/// prototypes were built from, one after the other (`N_ARRAY_PROTO_FN` is
/// also `Function.prototype`'s and `Promise.prototype`'s methods' id).
/// Empty for an id that is no such family.
fn family(id: u16) -> &'static [&'static [&'static str]] {
    match id {
        N_REGEXP_PROTO_FN => &[&RX_ENTRIES],
        N_STRING_PROTO_FN => &[STRING_PROTO_METHODS],
        N_NUMBER_PROTO_FN => &[NUMBER_PROTO_METHODS],
        N_BOOLEAN_PROTO_FN => &[BOOLEAN_PROTO_METHODS],
        N_BIGINT_PROTO_FN => &[BIGINT_PROTO_METHODS],
        N_DATE_PROTO_FN => &[DATE_PROTO_METHODS],
        N_SET_PROTO_FN => &[SET_PROTO_METHODS],
        N_MAP_PROTO_FN => &[MAP_PROTO_METHODS],
        N_WEAKMAP_PROTO_FN => &[WEAKMAP_PROTO_METHODS],
        N_WEAKSET_PROTO_FN => &[WEAKSET_PROTO_METHODS],
        N_ARRAY_PROTO_FN => &[
            ARRAY_PROTO_METHODS,
            FUNCTION_PROTO_METHODS,
            PROMISE_PROTO_METHODS,
        ],
        N_ITERATOR_PROTO_FN => &[ITERATOR_PROTO_METHODS],
        N_DATA_VIEW_PROTO_FN => &[DATA_VIEW_METHODS],
        _ => &[],
    }
}

/// The entry code of a bound native of id `id` whose target is the string
/// `name()` reads (`None` for a target that is no string): its method's code
/// in the family `id` names (its first, when its tables repeat a name), `0`
/// when `id` is no such family or `name` none of its methods. `name` is read
/// only for a family id.
#[inline]
pub(crate) fn entry_of<'a>(id: u16, name: impl FnOnce() -> Option<&'a [u8]>) -> u16 {
    let tables = family(id);
    if tables.is_empty() {
        return 0;
    }
    let Some(name) = name() else {
        return 0;
    };
    let mut base = 0usize;
    for t in tables {
        if let Some(i) = t.iter().position(|n| n.as_bytes() == name) {
            return u16::try_from(base + i + 1).unwrap_or(0);
        }
        base += t.len();
    }
    0
}

/// The entry code of the first method of `table` in family `id` (its other
/// methods' codes follow in order), when `table` is one of the family's name
/// tables: what [`entry_of`] finds for each of its names without a search
/// (a name a table earlier in the family repeats has two codes, which name
/// the same method). `None` otherwise.
pub(crate) fn table_entry_base(id: u16, table: &[&str]) -> Option<u16> {
    let mut base = 0usize;
    for t in family(id) {
        if *t == table {
            return u16::try_from(base + 1).ok();
        }
        base += t.len();
    }
    None
}

/// The name of family `id`'s method of entry code `entry` (`entry_of`'s
/// inverse): the static string its cell's target holds. `None` for no entry.
#[inline]
pub(crate) fn entry_name(id: u16, entry: u16) -> Option<&'static str> {
    let mut i = usize::from(entry).checked_sub(1)?;
    for t in family(id) {
        match t.get(i) {
            Some(n) => return Some(n),
            None => i -= t.len(),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every family's every name maps to an entry that maps back to it
    /// (a repeated name to its first entry).
    #[test]
    fn entries_round_trip() {
        for id in [
            N_REGEXP_PROTO_FN,
            N_STRING_PROTO_FN,
            N_NUMBER_PROTO_FN,
            N_BOOLEAN_PROTO_FN,
            N_BIGINT_PROTO_FN,
            N_DATE_PROTO_FN,
            N_SET_PROTO_FN,
            N_MAP_PROTO_FN,
            N_WEAKMAP_PROTO_FN,
            N_WEAKSET_PROTO_FN,
            N_ARRAY_PROTO_FN,
            N_ITERATOR_PROTO_FN,
            N_DATA_VIEW_PROTO_FN,
        ] {
            for t in family(id) {
                for name in *t {
                    let e = entry_of(id, || Some(name.as_bytes()));
                    assert_ne!(e, 0, "{id} {name}");
                    assert_eq!(entry_name(id, e), Some(*name), "{id} {name}");
                }
            }
            for t in family(id) {
                let base = table_entry_base(id, t).expect("a family table");
                for (i, name) in t.iter().enumerate() {
                    let e = base + u16::try_from(i).unwrap();
                    assert_eq!(entry_name(id, e), Some(*name), "{id} {name}");
                }
            }
            assert_eq!(table_entry_base(id, &["no such method"]), None);
            assert_eq!(entry_name(id, 0), None);
            let n: usize = family(id).iter().map(|t| t.len()).sum();
            assert_eq!(entry_name(id, u16::try_from(n + 1).unwrap()), None);
        }
        assert_eq!(entry_name(1, 1), None);
    }

    #[test]
    fn regexp_entries_round_trip() {
        for (i, name) in RX_ENTRIES.iter().enumerate() {
            let e = entry_of(N_REGEXP_PROTO_FN, || Some(name.as_bytes()));
            assert_eq!(usize::from(e), i + 1);
            let m = RxMethod::of_entry(e).expect("an entry");
            assert_eq!(m as u16, e);
        }
        assert_eq!(entry_of(N_REGEXP_PROTO_FN, || Some(b"flags")), 0);
        assert_eq!(entry_of(N_REGEXP_PROTO_FN, || None), 0);
        assert_eq!(entry_of(0, || Some(b"exec")), 0);
        assert_eq!(RxMethod::of_entry(0), None);
        assert_eq!(RxMethod::of_entry(10), None);
    }
}
