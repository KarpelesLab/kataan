//! Entry codes of the built-in methods that share one native id.
//!
//! A first-class prototype method such as `RegExp.prototype.exec` is a
//! [`Cell::BoundNative`](crate::cell::Cell::BoundNative) whose `id` names its
//! family (`N_REGEXP_PROTO_FN`) and whose `target` is the method's name
//! string. Dispatching such a call by matching that string costs a heap read
//! of the string and a comparison per candidate name on every call. The
//! cell's `entry` instead holds the method's code in its family (its index in
//! the family's table here, plus one), computed once from the name when the
//! cell is made, so a caller selects the implementation with an integer
//! match. `0` is no entry: the name is matched as before.

use super::N_REGEXP_PROTO_FN;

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

/// The names of family `id`'s methods, in entry order.
fn family(id: u16) -> Option<&'static [&'static str]> {
    match id {
        N_REGEXP_PROTO_FN => Some(&RX_ENTRIES),
        _ => None,
    }
}

/// `name`'s entry code in `table`, `0` for none.
fn table_entry(table: &[&str], name: &[u8]) -> u16 {
    table
        .iter()
        .position(|n| n.as_bytes() == name)
        .and_then(|i| u16::try_from(i + 1).ok())
        .unwrap_or(0)
}

/// The entry code of a bound native of id `id` whose target is the string
/// `name()` reads (`None` for a target that is no string): its method's code
/// in the family `id` names, `0` when `id` is no such family or `name` none
/// of its methods. `name` is read only for a family id.
#[inline]
pub(crate) fn entry_of<'a>(id: u16, name: impl FnOnce() -> Option<&'a [u8]>) -> u16 {
    match family(id) {
        Some(table) => name().map_or(0, |n| table_entry(table, n)),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
