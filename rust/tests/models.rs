//! `models.py` has no test file; its only behaviour is `Session.title`,
//! `Rollup.handle`, `RepoEntry.needs_decision` / `latest_activity`, and the
//! dataclass defaults. The title chain is `test_harness.py`'s "custom > ai >
//! slug > last prompt", with the edge cases below checked against Python.

use chrono::{DateTime, TimeZone, Utc};
use standup::models::*;

fn at(h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 3, h, 0, 0).unwrap()
}

#[test]
fn defaults_mirror_the_dataclass_defaults() {
    let s = Session::new("abc", "/tmp/x.jsonl");
    assert_eq!(s.agent, "claude");
    assert!(s.cwd.is_none() && s.brief.is_none() && s.last_activity.is_none());
    assert!(s.branches.is_empty() && s.edited_files.is_empty() && s.commit_hashes.is_empty());
    assert_eq!(Attribution::new("exact", "abc", "t").agent, "claude");
    assert_eq!(Rollup::new(None, "unattributed").agent, "claude");
    assert!(RepoEntry::new("r", "/r").has_remote);
    let b = Brief::new("abc", "do it");
    assert!(!b.stale && b.body.is_empty() && b.gen_usage.is_none());
    let c = Commit::new("deadbeef", "dead", "subj", at(9));
    assert_eq!((c.author_email.as_str(), c.author_name.as_str()), ("", ""));
    assert!(Checkout::new("/r", "main", true).pending.is_empty());
    assert_eq!(PendingFile::new(" M", "a.py").attributions, vec![]);
}

#[test]
fn title_is_custom_then_ai_then_slug() {
    let mut s = Session::new("abcdefghijk", "x");
    s.slug = Some("a-slug".into());
    assert_eq!(s.title(), "a-slug");
    s.ai_title = Some("ai".into());
    assert_eq!(s.title(), "ai");
    s.custom_title = Some("What Arj called it".into());
    assert_eq!(s.title(), "What Arj called it");
    // an empty string counts as absent
    s.custom_title = Some(String::new());
    assert_eq!(s.title(), "ai");
}

#[test]
fn title_falls_back_to_the_prompt_then_the_id_prefix() {
    let mut s = Session::new("abcdefghijk", "x");
    assert_eq!(s.title(), "abcdefgh");
    s.last_prompt = Some("  fix\u{1c} the\u{a0}thing\n\n now ".into());
    assert_eq!(s.title(), "fix the thing now");
    // the first prompt wins over the last (Codex)
    s.first_prompt = Some("build the exporter".into());
    s.last_prompt = Some("y".into());
    assert_eq!(s.title(), "build the exporter");
    // empty prompts are absent
    s.first_prompt = Some(String::new());
    assert_eq!(s.title(), "y");
    s.last_prompt = Some(String::new());
    assert_eq!(s.title(), "abcdefgh");
}

#[test]
fn title_truncates_by_code_point_not_byte() {
    let mut s = Session::new("é".repeat(11), "x");
    s.first_prompt = Some("é".repeat(60));
    assert_eq!(s.title().chars().count(), 60);
    s.first_prompt = Some("é".repeat(61));
    assert_eq!(s.title(), format!("{}...", "é".repeat(57)));
    s.first_prompt = None;
    assert_eq!(s.title(), "é".repeat(8));
}

#[test]
fn rollup_handle_is_the_eight_char_prefix() {
    assert_eq!(Rollup::new(None, "t").handle(), None);
    assert_eq!(Rollup::new(Some(String::new()), "t").handle(), None);
    assert_eq!(Rollup::new(Some("héllo wörld".into()), "t").handle().as_deref(), Some("héllo wö"));
    assert_eq!(Rollup::new(Some("abc".into()), "t").handle().as_deref(), Some("abc"));
}

#[test]
fn repo_entry_needs_a_decision_when_any_checkout_has_work() {
    let mut e = RepoEntry::new("r", "/r");
    assert!(!e.needs_decision());
    e.checkouts.push(Checkout::new("/r", "main", true));
    assert!(!e.needs_decision());
    e.checkouts[0].pending.push(PendingFile::new("??", "new.py"));
    assert!(e.needs_decision());
    e.checkouts[0].pending.clear();
    e.checkouts[0].unpushed.push(Commit::new("a", "a", "s", at(1)));
    assert!(e.needs_decision());
    // Done commits alone are terminal: no decision
    let mut done_only = RepoEntry::new("r", "/r");
    done_only.done.push(Commit::new("b", "b", "s", at(2)));
    assert!(!done_only.needs_decision());
}

#[test]
fn latest_activity_is_the_max_over_unpushed_attributions_and_done() {
    let mut e = RepoEntry::new("r", "/r");
    assert_eq!(e.latest_activity(), None);

    let mut co = Checkout::new("/r", "main", true);
    co.unpushed.push(Commit::new("a", "a", "s", at(3)));
    let mut f = PendingFile::new(" M", "a.py");
    f.attributions.push(Attribution { when: Some(at(7)), ..Attribution::new("exact", "s1", "t") });
    f.attributions.push(Attribution::new("likely", "s2", "t")); // no `when`: skipped
    co.pending.push(f);
    e.checkouts.push(co);
    assert_eq!(e.latest_activity(), Some(at(7)));

    e.done.push(Commit::new("b", "b", "s", at(11)));
    assert_eq!(e.latest_activity(), Some(at(11)));
}

#[test]
fn session_maps_keep_insertion_order() {
    let mut s = Session::new("abc", "x");
    s.edited_files.insert("/z.py".into(), at(1));
    s.edited_files.insert("/a.py".into(), at(2));
    s.edited_files.insert("/z.py".into(), at(3)); // an update keeps the slot
    let order: Vec<_> = s.edited_files.keys().map(String::as_str).collect();
    assert_eq!(order, ["/z.py", "/a.py"]);
    s.branches.insert("b".into());
    s.branches.insert("a".into());
    assert_eq!(s.branches.iter().next().map(String::as_str), Some("a"));
}
