//! The `~`-claim rule has one implementation (ADR 0003 § the shared model).
//!
//! An out-of-band Artifact is a claim, and the marking exists so two views can
//! never disagree about its trustworthiness — three surfaces spelling the
//! hedge themselves is exactly how that disagreement arrives. `termout` owns
//! the `~` glyph and the hedge vocabulary; the inbox, the Transcript and the
//! `audit` view render through it. The behavioural half — all three surfaces
//! hedging the same artifact, in `termout`'s words — is `tests/artifacts.rs`.
//!
//! The other half of the Python build's `test_module_surfaces.py` (no module
//! reaching into another's privates) needs no scan here: Rust's visibility
//! rules make that reach a compile error.

use std::path::Path;

/// The claim rule's own glyph run, and the roomy hedge spelled out. `"stale"`
/// on its own is deliberately not here: it is also a payload key and a struct
/// field, and a scan that cannot tell those apart would be turned off.
const CLAIM_LAYOUT: [&str; 2] = ["── ~", "may be stale"];

/// A module's shipped code: everything before its `#[cfg(test)]` block, so a
/// unit test asserting on the hedge's words is not mistaken for a renderer.
fn shipped(text: &str) -> &str {
    text.split("#[cfg(test)]").next().unwrap_or(text)
}

#[test]
fn the_claim_mark_has_one_implementation() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|x| x != "rs") || path.file_stem().is_some_and(|s| s == "termout") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for needle in CLAIM_LAYOUT {
            if shipped(&text).contains(needle) {
                offenders.push(format!("{}: {needle:?}", path.file_name().unwrap().to_string_lossy()));
            }
        }
    }
    offenders.sort();
    assert!(offenders.is_empty(), "a surface spells the claim mark itself: {offenders:?}");
}
