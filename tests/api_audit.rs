//! The Node API-surface audit (`testdata/api_audit/audit.js`), run under
//! `kataan run` and compared with the recorded Node 22 snapshot
//! (`testdata/api_audit/node-22.txt`, made with
//! `node testdata/api_audit/audit.js > testdata/api_audit/node-22.txt`).
//!
//! The audit prints one line per reachable property of every built-in module
//! and Node global: its shape (data or accessor, flags, `typeof`, a
//! function's `length` and `name`), never its value. The lines that still
//! differ from Node are recorded in `testdata/api_audit/known-diff.txt` —
//! `-` for a Node line Kataan lacks, `+` for a Kataan line Node lacks. The
//! test fails when a new difference appears, so the gap can only shrink;
//! re-record the list with `KATAAN_BLESS=1 cargo test --test api_audit`
//! after fixing (or deliberately accepting) a difference. `#` lines in the
//! list are comments on the entry below them (why it stays); re-recording
//! keeps them with their entry.
#![cfg(feature = "cli")]

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Command;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/api_audit")
}

fn lines(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// The `#` comment lines of `known-diff.txt` by the entry they precede, so
/// re-recording keeps each comment with its entry (dropping it with it).
fn comments(text: &str) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    let mut pending = Vec::new();
    for l in text.lines().map(|l| l.trim_end_matches('\r')) {
        if l.starts_with('#') {
            pending.push(l.to_string());
        } else if !l.is_empty() && !pending.is_empty() {
            out.insert(l.to_string(), core::mem::take(&mut pending));
        }
    }
    out
}

#[test]
fn api_surface_matches_node_snapshot() {
    let dir = dir();
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .arg("run")
        .arg(dir.join("audit.js"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "the audit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ours = lines(&stdout);
    assert!(ours.len() > 1000, "the audit printed too little:\n{stdout}");
    let node = lines(&std::fs::read_to_string(dir.join("node-22.txt")).expect("node snapshot"));
    let mut diff: Vec<String> = node.difference(&ours).map(|l| format!("- {l}")).collect();
    diff.extend(ours.difference(&node).map(|l| format!("+ {l}")));
    diff.sort_by(|a, b| a[2..].cmp(&b[2..]).then(a.cmp(b)));

    let known_path = dir.join("known-diff.txt");
    if std::env::var_os("KATAAN_BLESS").is_some() {
        let notes = comments(&std::fs::read_to_string(&known_path).unwrap_or_default());
        let mut text = String::new();
        for l in &diff {
            for c in notes.get(l).into_iter().flatten() {
                text.push_str(c);
                text.push('\n');
            }
            text.push_str(l);
            text.push('\n');
        }
        std::fs::write(&known_path, text).expect("write known-diff.txt");
        return;
    }
    let known = lines(&std::fs::read_to_string(&known_path).unwrap_or_default());
    let new: Vec<&String> = diff.iter().filter(|l| !known.contains(*l)).collect();
    let fixed = known.iter().filter(|l| !diff.contains(*l)).count();
    if fixed > 0 {
        eprintln!(
            "api_audit: {fixed} recorded difference(s) no longer occur; \
             re-record with KATAAN_BLESS=1 cargo test --test api_audit"
        );
    }
    assert!(
        new.is_empty(),
        "{} new difference(s) from Node's API surface (`-` Node only, `+` Kataan only); \
         fix them, or re-record with KATAAN_BLESS=1 cargo test --test api_audit:\n{}",
        new.len(),
        new.iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}
