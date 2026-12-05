//! Render the Triage Inbox: session-major at every altitude.
//! Port of the retired Python build's `render.py`.
//!
//! Layout rules (CONTEXT.md, "Resume"):
//! - the Session is the display unit; the overview never lists individual files;
//! - a Rollup renders as a two-line stanza — title line first so titles align
//!   for at-a-glance scanning, metadata indented below;
//! - no emitted line may exceed the terminal width: content grows vertically,
//!   never wraps.
//!
//! Colour, width, clamping, the short-hex marks and the `~`-claim renderer are
//! `termout`'s, shared with the Transcript and the `audit` view — this module is
//! the Triage Inbox's layout and nothing else.
//!
//! Every view comes in two spellings, as `transcript` does: `render_x` reads
//! the process (`termout::style()`, `termout::term_width()`), and `render_x_in`
//! takes the style and width explicitly — what the tests and the parity
//! driver call. Widths are code points, as Python's `len`.

use std::sync::OnceLock;

use chrono::{DateTime, Local, Utc};
use indexmap::IndexMap;
use regex::Regex;

use crate::cost::{Order, ProjectCost, SessionCost};
use crate::handles::{self, Target};
use crate::join;
use crate::models::{Attribution, Brief, Commit, RepoEntry, Rollup};
use crate::termout::{
    agent_tag, claim_hedges, claim_line, clamp, commit_ref, session_ref, style,
    term_width, visible_len, Style,
};

/// How many Touched Areas a stanza names before `+N more`.
pub const AREAS_SHOWN: usize = 3;

/// Python's `datetime.min` in UTC — where an entry with no dated activity
/// sorts.
const EPOCH: DateTime<Utc> = DateTime::<Utc>::MIN_UTC;

/// The Session Briefs a view may show, keyed by `sessionId` — what
/// `brief::load_for_sessions` returns.
pub type Briefs = IndexMap<String, Brief>;

/// A timestamp as the views print it, in the local timezone: `HH:MM` today,
/// `yesterday HH:MM`, a weekday within the week, else `Mon DD`. Empty for
/// `None`. (`chrono`'s `%a`/`%b` are English, as Python's under the C locale.)
pub fn humanize(dt: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(dt) = dt else {
        return String::new();
    };
    let local = dt.with_timezone(&Local);
    let nloc = now.with_timezone(&Local);
    let days = (nloc.date_naive() - local.date_naive()).num_days();
    if days <= 0 {
        return local.format("%H:%M").to_string();
    }
    if days == 1 {
        return format!("yesterday {}", local.format("%H:%M"));
    }
    if days < 7 {
        return local.format("%a %H:%M").to_string();
    }
    local.format("%b %d").to_string()
}

/// `3d` → `last 3d`; anything else (`yesterday`, an ISO date) → `since …`.
/// `\d` is Unicode in both Python's `re` and the `regex` crate.
fn window_label(raw: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^\d+[dhw]$").expect("static regex"));
    if re.is_match(raw) {
        format!("last {raw}")
    } else {
        format!("since {raw}")
    }
}

/// Touched Area of one path: its dirname capped at two segments.
fn area(path: &str) -> String {
    let segs: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    if segs.len() <= 2 {
        return segs[0].to_string();
    }
    segs[..2].join("/")
}

/// `Counter(...).most_common()` keys: count descending, ties in first-seen
/// order (Python's sort is stable, as `sort_by` is).
fn most_common<I: IntoIterator<Item = String>>(items: I) -> Vec<(String, usize)> {
    let mut counts: IndexMap<String, usize> = IndexMap::new();
    for i in items {
        *counts.entry(i).or_insert(0) += 1;
    }
    let mut ordered: Vec<(String, usize)> = counts.into_iter().collect();
    ordered.sort_by_key(|o| std::cmp::Reverse(o.1));
    ordered
}

fn areas(paths: &[&str]) -> String {
    let ordered = most_common(paths.iter().map(|p| area(p)));
    let names: Vec<&str> = ordered.iter().take(AREAS_SHOWN).map(|(a, _)| a.as_str()).collect();
    let mut label = names.join(", ");
    if ordered.len() > AREAS_SHOWN {
        label.push_str(&format!(" +{} more", ordered.len() - AREAS_SHOWN));
    }
    label
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n != 1 { "s" } else { "" })
}

fn attr_label(attrs: &[Attribution], st: &Style) -> String {
    if attrs.is_empty() {
        return st.dim("unattributed");
    }
    let parts: Vec<String> = attrs
        .iter()
        .take(2)
        .map(|a| {
            if a.tier == "exact" {
                format!("\"{}\" {}", a.title, st.green("[exact]"))
            } else {
                format!("~\"{}\"", a.title)
            }
        })
        .collect();
    let mut label = parts.join(" / ");
    if attrs.len() > 2 {
        label.push_str(&st.dim(&format!(" +{} more", attrs.len() - 2)));
    }
    label
}

fn commit_line(c: &Commit, st: &Style, indent: &str) -> String {
    format!("{indent}{} {}  {}", commit_ref(&c.short, st), c.subject, attr_label(&c.attributions, st))
}

/// One-line label for a compressed commit list: top session title + count of others.
fn dominant_sessions<'a, I: IntoIterator<Item = &'a Commit>>(commits: I, st: &Style) -> String {
    let attrs: Vec<&Attribution> = commits.into_iter().filter_map(|c| c.attributions.first()).collect();
    if attrs.is_empty() {
        return st.dim("unattributed");
    }
    // `most_common(1)` is `max` by count: the first-seen title on a tie
    let ranked = most_common(attrs.iter().map(|a| a.title.clone()));
    let dominant = &ranked[0].0;
    let mut ids: Vec<&str> = Vec::new();
    for a in &attrs {
        if !ids.contains(&a.session_id.as_str()) {
            ids.push(&a.session_id);
        }
    }
    let extra = ids.len() - 1;
    let mut label = format!("~\"{dominant}\"");
    if extra > 0 {
        label.push_str(&st.dim(&format!(" +{}", plural(extra, "session"))));
    }
    label
}

/// The Session Brief's objective, rendered as a marked *claim* line
/// (ADR 0003 § the shared model), through the one claim renderer the
/// Transcript and the `audit` view also use (`termout::claim_line`). Never
/// impersonates a derived fact; augments, never replaces, the title line
/// above it.
fn brief_line(brief: Option<&Brief>, st: &Style, width: usize, indent: &str) -> Option<String> {
    let brief = brief.filter(|b| !b.objective.is_empty())?;
    Some(claim_line(&brief.objective, st, width as i64, indent, &claim_hedges(brief, false)))
}

/// `briefs.get(r.session_id) if r.session_id else None`.
fn brief_for<'a>(r: &Rollup, briefs: Option<&'a Briefs>) -> Option<&'a Brief> {
    let sid = r.session_id.as_deref().filter(|s| !s.is_empty())?;
    briefs?.get(sid)
}

fn rollup_stanza(r: &Rollup, now: DateTime<Utc>, st: &Style, width: usize, briefs: Option<&Briefs>) -> Vec<String> {
    let w = width as i64;
    let title_line = if r.session_id.as_deref().is_some_and(|s| !s.is_empty()) {
        format!(
            "  {}  ~ \"{}\"{}",
            session_ref(&r.handle().unwrap_or_default(), st),
            r.title,
            agent_tag(&r.agent, st)
        )
    } else {
        format!("    {}", st.dim("unattributed"))
    };
    let mut lines = vec![clamp(&title_line, w)];
    if let Some(bl) = brief_line(brief_for(r, briefs), st, width, "      ") {
        lines.push(bl);
    }
    let paths: Vec<&str> = r.files.iter().map(|(_, pf)| pf.path.as_str()).collect();
    let mut meta = format!("{} · {}", plural(r.files.len(), "file"), areas(&paths));
    if r.last_activity.is_some() {
        meta.push_str(&format!(" · {}", humanize(r.last_activity, now)));
    }
    lines.push(clamp(&format!("      {}", st.dim(&meta)), w));
    lines
}

fn pending_total(e: &RepoEntry) -> usize {
    e.checkouts.iter().map(|co| co.pending.len()).sum()
}

fn unpushed_total(e: &RepoEntry) -> usize {
    e.checkouts.iter().map(|co| co.unpushed.len()).sum()
}

/// How this repo's Done work reached its terminal state. The tier is
/// neutral ("done"); the line stays precise (ADR 0006).
fn terminal_verb(e: &RepoEntry) -> &'static str {
    if e.has_remote {
        "pushed"
    } else {
        "committed · no remote"
    }
}

/// Newest activity first; ties keep their order (stable sort, as Python's
/// `sorted(..., reverse=True)`).
fn by_recency<'a>(entries: &[&'a RepoEntry]) -> Vec<&'a RepoEntry> {
    let mut out: Vec<&RepoEntry> = entries.to_vec();
    out.sort_by_key(|e| std::cmp::Reverse(e.latest_activity().unwrap_or(EPOCH)));
    out
}

/// `list(dict.fromkeys(...))`: first-seen order, duplicates dropped.
fn unique<'a, I: IntoIterator<Item = &'a str>>(items: I) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for i in items {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

/// The styled names of a view's items, each with its Project Handle
/// underlined inside it (CONTEXT.md → Project Handle). Costs no width, which
/// is what the never-wrap rule makes scarce. Computed once per view: a handle
/// is only unique relative to the whole set. Python keys by `id(item)`; here
/// by the item's index in the slice.
fn named_all<T>(items: &[T], name_of: impl Fn(&T) -> &str, path_of: impl Fn(&T) -> &str, st: &Style) -> Vec<String> {
    let universe: Vec<Target> = items.iter().map(|i| Target::new(name_of(i), path_of(i))).collect();
    // styling off (piped, NO_COLOR) → plain names
    let enabled = st.enabled;
    universe.iter().map(|t| handles::marked(t, &universe, enabled)).collect()
}

/// The index of `item` inside `items` (by address — Python's `id()`).
fn index_of<T>(items: &[T], item: &T) -> usize {
    items.iter().position(|i| std::ptr::eq(i, item)).expect("item of the slice")
}

/// The Triage Inbox, reading style and width from the process.
pub fn render_overview(
    entries: &[RepoEntry],
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    show_all: bool,
    window: &str,
    briefs: Option<&Briefs>,
) -> String {
    render_overview_in(entries, since, now, show_all, window, briefs, &style(), term_width())
}

/// [`render_overview`] with the style and terminal width passed in. `since`
/// is unused, as in Python (the window's label is `window`).
#[allow(clippy::too_many_arguments)]
pub fn render_overview_in(
    entries: &[RepoEntry],
    _since: DateTime<Utc>,
    now: DateTime<Utc>,
    show_all: bool,
    window: &str,
    briefs: Option<&Briefs>,
    st: &Style,
    width: usize,
) -> String {
    let w = width as i64;
    let mut out: Vec<String> = vec![
        st.bold(&format!("standup · {}", now.with_timezone(&Local).format("%a %b %d"))),
        String::new(),
    ];
    let names = named_all(entries, |e| &e.name, |e| &e.main_path, st);
    let named = |e: &RepoEntry| names[index_of(entries, e)].clone();

    let active: Vec<&RepoEntry> = entries.iter().filter(|e| pending_total(e) > 0).collect();
    let unpushed_only: Vec<&RepoEntry> =
        entries.iter().filter(|e| pending_total(e) == 0 && unpushed_total(e) > 0).collect();

    if !active.is_empty() {
        out.push(st.bold(&st.yellow("ACTIVE WORK")));
        for e in by_recency(&active) {
            let rolls = join::rollups(e);
            let n_sessions = rolls.iter().filter(|r| r.session_id.as_deref().is_some_and(|s| !s.is_empty())).count();
            let mut head = format!(
                "{} {} · {} uncommitted",
                st.yellow("●"),
                st.bold(&named(e)),
                plural(pending_total(e), "file")
            );
            if n_sessions > 0 {
                head.push_str(&format!(" · {}", plural(n_sessions, "session")));
            } else {
                head.push_str(" · unattributed");
            }
            if unpushed_total(e) > 0 {
                head.push_str(&format!(" · {} unpushed", plural(unpushed_total(e), "commit")));
            }
            out.push(clamp(&head, w));
            let dirty = unique(e.checkouts.iter().filter(|co| !co.pending.is_empty()).map(|co| co.branch.as_str()));
            out.push(clamp(
                &format!("  {}", st.dim(&format!("{} · {}", handles::shorten_home(&e.main_path), dirty.join(", ")))),
                w,
            ));
            for r in &rolls {
                out.extend(rollup_stanza(r, now, st, width, briefs));
            }
            out.push(String::new());
        }
    } else {
        out.push(st.green("No active work — nothing uncommitted."));
        out.push(String::new());
    }

    if !unpushed_only.is_empty() {
        out.push(st.bold("UNPUSHED ONLY"));
        for e in by_recency(&unpushed_only) {
            let commits: Vec<&Commit> = e.checkouts.iter().flat_map(|co| co.unpushed.iter()).collect();
            let branches =
                unique(e.checkouts.iter().filter(|co| !co.unpushed.is_empty()).map(|co| co.branch.as_str()));
            let line = format!(
                "○ {} · {} unpushed on {} · {}",
                st.bold(&named(e)),
                plural(commits.len(), "commit"),
                branches.join(", "),
                dominant_sessions(commits.iter().copied(), st)
            );
            out.push(clamp(&line, w));
        }
        out.push(String::new());
    }

    if show_all {
        out.push(st.bold(&st.green(&format!("DONE · {}", window_label(window)))));
        let done: Vec<&RepoEntry> = entries.iter().filter(|e| !e.done.is_empty()).collect();
        if !done.is_empty() {
            for e in by_recency(&done) {
                let line = format!(
                    "{} {} · {} {} · {}",
                    st.green("✓"),
                    st.bold(&named(e)),
                    plural(e.done.len(), "commit"),
                    terminal_verb(e),
                    dominant_sessions(&e.done, st)
                );
                out.push(clamp(&line, w));
            }
        } else {
            out.push(st.dim("  nothing done in the window"));
        }
        out.push(String::new());
    }

    out.join("\n")
}

/// The `<repo>` drill-down, reading style and width from the process.
/// `handle` is what the footer hint echoes (`cli` passes the handle that
/// currently resolves to this project); `None` falls back to the name.
pub fn render_detail(
    entry: &RepoEntry,
    now: DateTime<Utc>,
    show_all: bool,
    window: &str,
    briefs: Option<&Briefs>,
    handle: Option<&str>,
) -> String {
    render_detail_in(entry, now, show_all, window, briefs, handle, &style(), term_width())
}

/// [`render_detail`] with the style and terminal width passed in.
#[allow(clippy::too_many_arguments)]
pub fn render_detail_in(
    entry: &RepoEntry,
    now: DateTime<Utc>,
    show_all: bool,
    window: &str,
    briefs: Option<&Briefs>,
    handle: Option<&str>,
    st: &Style,
    width: usize,
) -> String {
    let w = width as i64;
    // a Remoteless Repo states it here, unconditionally: the drill-down is the
    // one view you asked for by name, and the inbox stays silent (ADR 0006)
    let mut head = format!("{}  {}", st.bold(&entry.name), st.dim(&handles::shorten_home(&entry.main_path)));
    if !entry.has_remote {
        head.push_str(&st.dim(" · no remote"));
    }
    let mut out: Vec<String> = vec![clamp(&head, w), String::new()];
    let multi = entry.checkouts.len() > 1;

    let rolls = join::rollups(entry);
    for r in &rolls {
        let head = if r.session_id.as_deref().is_some_and(|s| !s.is_empty()) {
            let mut h = format!(
                "{}  ~ \"{}\"{}",
                session_ref(&r.handle().unwrap_or_default(), st),
                r.title,
                agent_tag(&r.agent, st)
            );
            if r.last_activity.is_some() {
                h.push_str(&st.dim(&format!(" · {}", humanize(r.last_activity, now))));
            }
            h
        } else {
            st.dim("unattributed")
        };
        out.push(clamp(&head, w));
        if let Some(bl) = brief_line(brief_for(r, briefs), st, width, "  ") {
            out.push(bl);
        }
        for (branch, pf) in &r.files {
            let code = pf.code.trim_matches(py_isspace);
            let code = if code.is_empty() { "??" } else { code };
            // `f"{code:>2}"`: right-aligned in two code points
            let pad = 2usize.saturating_sub(code.chars().count());
            let mut line = format!("  {}{code} ", " ".repeat(pad));
            if multi {
                line.push_str(&st.cyan(&format!("[{branch}]")));
                line.push(' ');
            }
            line.push_str(&pf.path);
            let others: Vec<&Attribution> =
                pf.attributions.iter().filter(|a| Some(a.session_id.as_str()) != r.session_id.as_deref()).collect();
            if let Some(first) = others.first() {
                let mut also = format!("also ~\"{}\"", first.title);
                if others.len() > 1 {
                    also.push_str(&format!(" +{}", others.len() - 1));
                }
                line.push_str(&format!("   {}", st.dim(&also)));
            }
            out.push(clamp(&line, w));
        }
        out.push(String::new());
    }

    for co in &entry.checkouts {
        if co.unpushed.is_empty() {
            continue;
        }
        out.push(st.bold(&format!("unpushed · {} on {}", plural(co.unpushed.len(), "commit"), co.branch)));
        for c in &co.unpushed {
            out.push(clamp(&commit_line(c, st, "  "), w));
        }
        out.push(String::new());
    }

    if rolls.is_empty() && !entry.checkouts.iter().any(|co| !co.unpushed.is_empty()) {
        // "nothing unpushed" is vacuous for a Remoteless Repo — it has no
        // Unpushed tier to be empty; the header already carried `no remote`
        out.push(st.dim(if entry.has_remote { "clean, nothing unpushed" } else { "clean" }));
        out.push(String::new());
    }

    if show_all {
        out.push(st.bold(&st.green(&format!("done · {}", window_label(window)))));
        if !entry.done.is_empty() {
            for c in &entry.done {
                out.push(clamp(&commit_line(c, st, "  "), w));
            }
        } else {
            out.push(st.dim("  nothing done in the window"));
        }
        out.push(String::new());
    }

    // The next magnification, named where it is wanted. Standup's
    // discoverability idiom is that a view prints the address of the command
    // after it — the reason every rollup title line carries its Session
    // Handle. Printed only when there is Active Work: a hint pointing at an
    // empty view is noise, and the handle is the argument you already typed.
    if entry.checkouts.iter().any(|co| !co.pending.is_empty()) {
        let h = handle.filter(|h| !h.is_empty()).unwrap_or(&entry.name);
        out.push(st.dim(&format!("standup {h} diff  ·  read the changes")));
    }

    out.join("\n")
}

// ── Cost views (Notional Cost; see CONTEXT.md / ADR 0002) ──────────────────
const FAMILIES: [&str; 5] = ["opus", "fable", "mythos", "sonnet", "haiku"];

/// `f"${x:,.2f}"`: two decimals, comma thousands separators.
fn money(x: f64) -> String {
    let s = format!("{:.2}", x.abs());
    let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
    let digits: Vec<char> = int.chars().collect();
    let mut grouped = String::new();
    for (i, d) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(*d);
    }
    // Python keeps the sign of a negative zero that rounds to it (`-0.00`)
    let sign = if x.is_sign_negative() && !x.is_nan() { "-" } else { "" };
    format!("${sign}{grouped}.{frac}")
}

fn abbr_model(m: &str) -> String {
    let m = if m.is_empty() { "?" } else { m };
    let bare = m.replace("claude-", "");
    FAMILIES.iter().find(|f| bare.contains(**f)).map(|f| f.to_string()).unwrap_or(bare)
}

fn tok(n: i64) -> String {
    if n >= 1_000_000 {
        return format!("{:.1}M", n as f64 / 1e6);
    }
    if n >= 1_000 {
        return format!("{:.0}k", n as f64 / 1e3);
    }
    n.to_string()
}

/// Merge model ids sharing a family label (e.g. opus-4-8 + opus-5 → opus)
/// so splits never print the same label twice. First-seen family order.
fn by_family(by_model: &IndexMap<String, f64>) -> IndexMap<String, f64> {
    let mut fam: IndexMap<String, f64> = IndexMap::new();
    for (m, c) in by_model {
        let k = abbr_model(m);
        let prev = fam.get(&k).copied().unwrap_or(0.0);
        fam.insert(k, prev + c);
    }
    fam
}

/// `sorted(d.items(), key=lambda kv: -kv[1])`: descending, stable.
fn by_cost_desc(d: IndexMap<String, f64>) -> Vec<(String, f64)> {
    let mut v: Vec<(String, f64)> = d.into_iter().collect();
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    v
}

fn model_split(by_model: &IndexMap<String, f64>) -> String {
    let sum = py_sum(by_model.values().copied());
    let total = if sum == 0.0 { 1.0 } else { sum };
    let parts = by_cost_desc(by_family(by_model));
    parts.iter().take(3).map(|(f, c)| format!("{f} {:.0}%", c / total * 100.0)).collect::<Vec<_>>().join(" · ")
}

/// Per-model costs summed in first-seen order with `+=`, as Python's loops.
fn merge_models<'a, I: IntoIterator<Item = &'a IndexMap<String, f64>>>(maps: I) -> IndexMap<String, f64> {
    let mut merged: IndexMap<String, f64> = IndexMap::new();
    for bm in maps {
        for (m, c) in bm {
            let prev = merged.get(m).copied().unwrap_or(0.0);
            merged.insert(m.clone(), prev + c);
        }
    }
    merged
}

fn family_money(merged: &IndexMap<String, f64>) -> String {
    by_cost_desc(by_family(merged)).iter().map(|(f, c)| format!("{f} {}", money(*c))).collect::<Vec<_>>().join(" · ")
}

/// Shortened rather than truncated when narrow: clamping this line would eat
/// the words that make it a disclaimer, leaving a figure that reads as money.
fn cost_disclaimer(st: &Style, width: usize) -> String {
    let full = "notional API-equivalent load — not money paid (real spend: claude.ai)";
    let short = "notional load — not money paid";
    let pick = if full.chars().count() <= width { full } else { short };
    st.dim(&clamp(pick, width as i64))
}

/// `f"{s:>{w}}"`: right-aligned to `w` code points.
fn rjust(s: &str, w: usize) -> String {
    let n = s.chars().count();
    format!("{}{s}", " ".repeat(w.saturating_sub(n)))
}

/// The `cost` overview, reading style and width from the process.
pub fn render_cost_overview(projects: &[ProjectCost], window: &str, now: DateTime<Utc>, order: Order) -> String {
    render_cost_overview_in(projects, window, now, order, &style(), term_width())
}

/// [`render_cost_overview`] with the style and terminal width passed in.
pub fn render_cost_overview_in(
    projects: &[ProjectCost],
    window: &str,
    now: DateTime<Utc>,
    order: Order,
    st: &Style,
    width: usize,
) -> String {
    let wd = width as i64;
    // a re-ordered list must say so, or the money column reads as mis-sorted
    let head = format!("COST · {window}{}", if order == Order::Recent { " · by recency" } else { "" });
    let mut out = vec![clamp(&st.bold(&head), wd), cost_disclaimer(st, width), String::new()];
    if projects.is_empty() {
        out.push(clamp(&st.dim("no priced sessions in the window"), wd));
        return out.join("\n");
    }

    let total = py_sum(projects.iter().map(ProjectCost::cost));
    let w = projects.iter().map(|p| money(p.cost()).chars().count()).max().unwrap_or(0);
    let names = named_all(projects, |p| &p.name, |p| &p.path, st);
    for (p, name) in projects.iter().zip(&names) {
        let mut line = format!(
            "  {}  {}   {}   {}",
            rjust(&money(p.cost()), w),
            st.bold(name),
            plural(p.sessions.len(), "session"),
            st.dim(&model_split(&p.by_model()))
        );
        // the sort key is shown when it is what ranked the row
        if order == Order::Recent {
            if let Some(lt) = p.last_turn() {
                line.push_str(&format!("   {}", st.dim(&humanize(Some(lt), now))));
            }
        }
        out.push(clamp(&line, wd));
    }

    let by_models: Vec<IndexMap<String, f64>> = projects.iter().map(ProjectCost::by_model).collect();
    let merged = merge_models(by_models.iter());
    let tail = format!("  ·  {}", family_money(&merged));
    out.push(clamp(&format!("  {}", "─".repeat(w)), wd));
    out.push(clamp(&format!("  {}  {}{}", rjust(&money(total), w), st.bold("total"), st.dim(&tail)), wd));

    let overhead = py_sum(projects.iter().map(|p| p.brief_overhead));
    let n_briefs: i64 = projects.iter().map(|p| p.brief_count).sum();
    if n_briefs != 0 {
        out.push(clamp(
            &st.dim(&format!(
                "  {}  brief overhead  ({}) — cost of keeping Session Briefs current",
                rjust(&money(overhead), w),
                plural_i(n_briefs, "brief")
            )),
            wd,
        ));
    }
    let audit_overhead = py_sum(projects.iter().map(|p| p.audit_overhead));
    let n_audits: i64 = projects.iter().map(|p| p.audit_count).sum();
    if n_audits != 0 {
        out.push(clamp(
            &st.dim(&format!(
                "  {}  audit overhead  ({}) — cost of the Expert Panel runs",
                rjust(&money(audit_overhead), w),
                plural_i(n_audits, "audit")
            )),
            wd,
        ));
    }
    out.join("\n")
}

fn plural_i(n: i64, word: &str) -> String {
    format!("{n} {word}{}", if n != 1 { "s" } else { "" })
}

/// The per-session `cost <repo>` drill-down, reading style and width from the
/// process.
pub fn render_cost_detail(project: &ProjectCost, window: &str, now: DateTime<Utc>, order: Order) -> String {
    render_cost_detail_in(project, window, now, order, &style(), term_width())
}

/// [`render_cost_detail`] with the style and terminal width passed in.
pub fn render_cost_detail_in(
    project: &ProjectCost,
    window: &str,
    now: DateTime<Utc>,
    order: Order,
    st: &Style,
    width: usize,
) -> String {
    let wd = width as i64;
    // each session line already shows its own recency, so the header mark is
    // the only extra ink a re-ordered drill-down needs
    let order_tag = if order == Order::Recent { " · by recency" } else { "" };
    let head = st.bold(&project.name)
        + &st.dim(&format!(" — {} notional · {window}{order_tag}", money(project.cost())));
    // the overheads are appended segments, so the header grows vertically
    // rather than off the edge when they do not fit beside the total
    let mut extra: Vec<String> = Vec::new();
    if project.brief_count != 0 {
        extra.push(format!("+{} brief overhead", money(project.brief_overhead)));
    }
    if project.audit_count != 0 {
        extra.push(format!("+{} audit overhead", money(project.audit_overhead)));
    }
    let one_line = head.clone() + &extra.iter().map(|e| st.dim(&format!("  · {e}"))).collect::<String>();
    let mut out: Vec<String> = if visible_len(&one_line) <= width {
        vec![one_line]
    } else {
        let mut v = vec![clamp(&head, wd)];
        v.extend(extra.iter().map(|e| clamp(&format!("  {}", st.dim(e)), wd)));
        v
    };
    out.push(cost_disclaimer(st, width));
    out.push(String::new());
    let w = project.sessions.iter().map(|s| money(s.cost()).chars().count()).max().unwrap_or(5);
    for s in &project.sessions {
        let why = s.why();
        let why = if why.is_empty() { String::new() } else { format!("  {}", st.yellow(why)) };
        // above-floor Loops (ADR 0003 § the Audit) — a measured fact, not a saving
        let loop_tag = if s.loops.is_empty() {
            String::new()
        } else {
            let n = if s.loops.len() > 1 { format!("{} loops", s.loops.len()) } else { "loop".to_string() };
            format!("  {}", st.yellow(&format!("⟳ {n} {}", money(s.loop_cost()))))
        };
        let head = format!(
            "  {}  {}  \"{}\"{}  {}{why}{loop_tag}",
            rjust(&money(s.cost()), w),
            session_ref(&s.handle(), st),
            s.title(),
            agent_tag(&s.session.agent, st),
            st.dim(&abbr_model(s.dominant_model().unwrap_or("?")))
        );
        out.push(clamp(&head, wd));
        let indent = " ".repeat(w + 4);
        // the Session Brief's objective, in the stanza position the Triage
        // Inbox and `standup session` both use: under the title it augments,
        // above the arithmetic. Briefless sessions render exactly as before.
        if let Some(bl) = brief_line(s.session.brief.as_ref(), st, width, &indent) {
            out.push(bl);
        }
        let t = s.tokens();
        let mut meta = format!(
            "in {} · out {} · cache-w {} · cache-r {}",
            tok(t.input),
            tok(t.output),
            tok(t.cache_write),
            tok(t.cache_read)
        );
        // subagent transcripts folded into the figures above are marked, never
        // silent (ADR 0002 § subagent usage)
        if s.subagents != 0 {
            meta.push_str(&format!(" · incl {}", plural_i(s.subagents, "subagent")));
        }
        // the newest turn these figures counted, not the log's mtime: a row
        // priced over a window states the recency of the work it priced
        if s.last_turn.is_some() {
            meta.push_str(&format!(" · {}", humanize(s.last_turn, now)));
        }
        out.push(clamp(&format!("{indent}{}", st.dim(&meta)), wd));
        for l in &s.loops {
            let mut evid = format!("⟳ {}× {} — {} loop cost", l.iterations, l.label, money(l.cost));
            if l.unpriced_turns != 0 {
                evid.push_str(&format!(" (+{} unpriced turns)", l.unpriced_turns));
            }
            out.push(clamp(&format!("{indent}{}", st.dim(&evid)), wd));
        }
        out.push(clamp(&format!("{indent}{}", st.dim(&format!("standup session {}", s.handle()))), wd));
        out.push(String::new());
    }
    out.join("\n")
}

/// One dim notional-load line for the `-a` retrospective (never real money),
/// reading style and width from the process.
pub fn render_cost_footer(session_costs: &[SessionCost], window: &str) -> String {
    render_cost_footer_in(session_costs, window, &style(), term_width())
}

/// [`render_cost_footer`] with the style and terminal width passed in.
pub fn render_cost_footer_in(session_costs: &[SessionCost], window: &str, st: &Style, width: usize) -> String {
    let total = py_sum(session_costs.iter().map(SessionCost::cost));
    let merged = merge_models(session_costs.iter().map(SessionCost::by_model));
    let split = family_money(&merged);
    let head = format!("notional load · {}: {}", window_label(window), money(total));
    // the per-family split is a detail, the "not real money" is the point: drop
    // the split before clamping, so narrow terminals never lose the caveat
    let tails = [if split.is_empty() { String::new() } else { format!("  ({split})") }, String::new()];
    let mut line = String::new();
    for tail in &tails {
        line = format!("{head}{tail} — not real money");
        if line.chars().count() <= width {
            return st.dim(&line);
        }
    }
    st.dim(&clamp(&line, width as i64))
}

/// Python `str.isspace` per char: Unicode White_Space plus U+001C..U+001F.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's built-in `sum()` over floats: Neumaier-compensated since 3.12, so
/// a plain fold can differ in the last bit. (Private twin of `cost`'s.)
fn py_sum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let mut total = 0.0_f64;
    let mut comp = 0.0_f64;
    for x in xs {
        let t = total + x;
        if total.abs() >= x.abs() {
            comp += (total - t) + x;
        } else {
            comp += (x - t) + total;
        }
        total = t;
    }
    if comp != 0.0 && comp.is_finite() {
        total += comp;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_groups_thousands() {
        assert_eq!(money(0.0), "$0.00");
        assert_eq!(money(1234567.891), "$1,234,567.89");
        assert_eq!(money(999.999), "$1,000.00");
        assert_eq!(money(100.0), "$100.00");
        assert_eq!(money(1e7), "$10,000,000.00");
        // ties round half-to-even on the exact binary value, as Python's do
        assert_eq!(money(0.125), "$0.12");
        assert_eq!(money(0.375), "$0.38");
        assert_eq!(money(2.675), "$2.67");
        assert_eq!(money(-0.001), "$-0.00");
    }

    #[test]
    fn tokens_and_splits_match_python() {
        assert_eq!(tok(2500), "2k");
        assert_eq!(tok(3500), "4k");
        assert_eq!(tok(1_250_000), "1.2M");
        assert_eq!(tok(1_350_000), "1.4M");
        assert_eq!(tok(999), "999");
        let mut m = IndexMap::new();
        m.insert("claude-opus-5".to_string(), 1.0);
        m.insert("claude-sonnet-5".to_string(), 1.0);
        m.insert("x".to_string(), 0.0);
        assert_eq!(model_split(&m), "opus 50% · sonnet 50% · x 0%");
        assert_eq!(model_split(&IndexMap::new()), "");
    }

    #[test]
    fn area_caps_at_two_segments() {
        assert_eq!(area("a.py"), "a.py");
        assert_eq!(area("src/a.py"), "src");
        assert_eq!(area("src/x/y/a.py"), "src/x");
        assert_eq!(area("dir//"), "dir");
    }

    #[test]
    fn window_labels() {
        assert_eq!(window_label("7d"), "last 7d");
        assert_eq!(window_label("12h"), "last 12h");
        assert_eq!(window_label("yesterday"), "since yesterday");
        assert_eq!(window_label("7d\n"), "since 7d\n");
    }
}
