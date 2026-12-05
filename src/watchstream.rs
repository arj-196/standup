//! The Watch's event stream: JSONL tail (claims) + git observation (ground
//! truth). Port of the retired Python build's `watchstream.py`.
//!
//! No terminal code by design (ADR 0004 § the stream/UI boundary): this module
//! never imports the UI crates. The watch UI is just one consumer of the typed
//! Feed Events produced here.
//!
//! The split mirrors Attribution: the session log claims *who and what* (the
//! exact edit text, the shell command, the prompt); git confirms tree state and
//! alone reveals live Unattributed Changes. A Claude Code log and a Codex
//! rollout are tailed through the same `logs::LineReader` face, so a lane never
//! knows which agent it narrates (ADR 0001 § two dialects, one reading). Live
//! Session is a recency claim — a log appended within the Live window
//! ([`LIVE_THRESHOLD`] by default, widened per run by `standup watch --since`)
//! — never a process fact (CONTEXT.md).
//!
//! **Driving it.** Nothing here spawns a thread or sleeps: the UI calls
//! [`WatchStream::poll`] on its own short interval, and internal rate limiting
//! keeps git subprocesses and discovery scans on their own cadence. A test
//! drives the same loop one step at a time, expiring a cadence with
//! [`WatchStream::expire_git_timer`] / [`WatchStream::expire_discovery_timer`]
//! (Python's tests set `_last_git = float("-inf")`).
//!
//! **Time.** The wall clock is read only through the stream's [`Clock`] — by
//! default [`clock::now`] — and the cadences only through its [`Monotonic`]
//! clock — by default [`Instant::now`]. Both are injectable through
//! [`WatchOpts`], which is the Rust form of Python's tests monkeypatching
//! `watchstream._now`.
//!
//! **No modal states.** The stream never pauses and never buffers: every poll
//! hands back everything read since the last one — the view holds still, the
//! data never does (ADR 0004 § the Change Run).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use serde_json::Value;

use crate::artifacts::Store;
use crate::brief as brief_mod;
use crate::claude_logs;
use crate::clock;
use crate::fragments::realpath;
use crate::gitstate;
use crate::handles;
use crate::logs::{self, JsonObject, LineReader, Roots, ToolCall};
use crate::models::Session;
use crate::toolcalls;
use crate::unidiff;
use crate::universe::{self, Universe};

/// Live Session recency claim (CONTEXT.md).
pub const LIVE_THRESHOLD: TimeDelta = TimeDelta::minutes(30);
/// seconds between git status/HEAD polls
pub const GIT_POLL_INTERVAL: StdDuration = StdDuration::from_secs(2);
/// push check once per N git polls
pub const PUSH_POLL_EVERY: u64 = 5;
/// seconds between scans for new session logs
pub const DISCOVERY_INTERVAL: StdDuration = StdDuration::from_secs(10);
/// A subagent transcript, in Claude Code's layout: it lives under its parent
/// Session's directory (`<proj>/<parent-session-id>/subagents/agent-<id>.jsonl`),
/// one level below where top-level Session logs sit — which is why the ordinary
/// `*/*.jsonl` glob can never find one (ADR 0004 § the worktree lane).
pub const SUBAGENT_GLOB: &str = claude_logs::SUBAGENT_GLOB;
/// newest events replayed at launch, all sessions
pub const BACKFILL_CAP: usize = 400;

/// Activity State verbs (CONTEXT.md) are each dialect's own table
/// (`claude_logs::ACT_VERBS`, `codex_logs::ACT_VERBS`), read through the
/// reader; the two states no table names are shared.
pub const ACT_FALLBACK: &str = logs::ACTING;
pub const ACT_THINKING: &str = logs::THINKING;
/// Display floor for a tool verb (ADR 0004 § the Activity State). A local Read
/// returns in ~25ms, so bound to its own execution window `reading` was never
/// on screen long enough to be read by a human — measured over eight of this
/// repo's sessions, `reading` held the state for 7 seconds in total and
/// `writing` for 8, against 6740 for `thinking`. A tool verb therefore holds
/// the band for at least this long before `thinking` may replace it. It never
/// delays a *settled* session going blank, and never delays another tool verb.
pub const ACT_FLOOR: TimeDelta = TimeDelta::seconds(1);

/// dirty files beyond this aren't content-diffed
pub const MAX_SNAPSHOT_BYTES: usize = 200_000;
/// commits beyond this aren't diffed (header only)
pub const MAX_COMMIT_DIFF_BYTES: usize = 400_000;

/// The wall clock the stream reads — Python's monkeypatchable `_now()`.
///
/// A *trait object* (`dyn Fn`) behind an `Arc`: one closure shared by the
/// stream, every tailer and the git watcher, so a test that pins it pins all
/// of them at once.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
/// The monotonic clock the cadences read — Python's `time.monotonic()`.
pub type Monotonic = Arc<dyn Fn() -> Instant + Send + Sync>;

/// `standup watch` could not start: the message is printed as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchError(pub String);

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WatchError {}

/// One file's contribution to a commit: the same added/removed shape a file
/// event carries, so the Watch renders committed and uncommitted change the
/// same way. Committing must not make a change unreadable.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitFile {
    pub path: String,
    /// create | modify | delete | rename
    pub change: String,
    pub added: String,
    pub removed: String,
}

/// One entry in the Watch (CONTEXT.md → Feed Event).
#[derive(Debug, Clone, PartialEq)]
pub struct FeedEvent {
    /// file | call | call_result | prompt | commit | branch | push |
    /// unattributed | session | worktree
    pub kind: String,
    pub when: DateTime<Utc>,
    pub session_id: Option<String>,
    /// session title (display context)
    pub title: String,
    /// repo-relative, for file events
    pub path: Option<String>,
    /// create | modify | delete
    pub change: Option<String>,
    /// text written (drives the animation)
    pub added: String,
    /// text replaced
    pub removed: String,
    /// A Call (CONTEXT.md → Call): `tool` is the display name, `command` is
    /// set for `Bash` alone — the one tool whose argument is a shell command
    /// and so renders `$ …` with shell lexing — and `args` is every other
    /// tool's input digest. `command` and `args` are never both set.
    ///
    /// `tool_input` is the input **itself**, kept because a digest cannot be
    /// expanded back into what it summarised. The header still reads from
    /// `args`; the body reads from here (ADR 0004 § Calls).
    pub tool: Option<String>,
    pub command: Option<String>,
    pub args: String,
    pub tool_input: Option<JsonObject>,
    /// call_result verdict
    pub ok: Option<bool>,
    /// joins call -> call_result; on a file event, the tool call it came from,
    /// so a Change Run can count calls rather than hunks (one MultiEdit spans
    /// several events but is one call)
    pub tool_id: Option<String>,
    /// Does this file event *replace* the picture of its path, or add to it? A
    /// Session claims hunks, which accumulate; the git watcher states the
    /// whole delta of a dirty file, which supersedes what it last said
    /// (ADR 0004 § the Change Run). A property of the witness, not a UI guess.
    pub restates: bool,
    /// prompt text / commit subject / free text
    pub message: String,
    pub sha: Option<String>,
    /// commit events' diff
    pub files: Vec<CommitFile>,
    pub backfill: bool,
}

impl FeedEvent {
    /// An event of `kind` at `when`, every other field at Python's default.
    pub fn new(kind: impl Into<String>, when: DateTime<Utc>) -> Self {
        FeedEvent {
            kind: kind.into(),
            when,
            session_id: None,
            title: String::new(),
            path: None,
            change: None,
            added: String::new(),
            removed: String::new(),
            tool: None,
            command: None,
            args: String::new(),
            tool_input: None,
            ok: None,
            tool_id: None,
            restates: false,
            message: String::new(),
            sha: None,
            files: Vec::new(),
            backfill: false,
        }
    }

    /// The Session Handle: the id's first 8 characters.
    pub fn handle(&self) -> Option<String> {
        self.session_id.as_deref().filter(|s| !s.is_empty()).map(|s| s.chars().take(8).collect())
    }
}

/// A Session's Activity State (CONTEXT.md): what the agent is doing *now*.
///
/// Only ever constructed for a session mid-turn — a settled session has no
/// Activity at all, which is what lets the Watch say nothing about it. `verb`
/// is a fact read off the log for every value but `thinking`, which is
/// inferred from *silence*: the log records a tool call and its result, never
/// the pause between them, so the pause is all there is to read.
///
/// `since` is the timestamp of the line that put the session in this state, so
/// the age is right at launch too — backfill walks the whole file and leaves
/// the state at the true tail.
///
/// A tool verb is subject to a display floor ([`ACT_FLOOR`]) applied when the
/// state is read, not when it is tracked: `Read` returns in milliseconds, and a
/// verb no one can see answers nothing. [`WatchStream`]'s reading holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub verb: String,
    pub since: DateTime<Utc>,
}

/// One Session as the header (and the transcript key) needs it — the whole of
/// what a consumer may know about a lane, so nothing reads the tailers
/// (ADR 0004 § discovery is an entry point, not the constructor).
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSessionInfo {
    pub session_id: String,
    pub title: String,
    /// Session Brief claim, when one exists
    pub objective: Option<String>,
    pub last_append: DateTime<Utc>,
    /// the Session's JSONL: what `standup session` renders when the Watch
    /// hands off to a Transcript. A path, not an open reader — the Watch's own
    /// reading of this log is incremental and stateful, and a Transcript is a
    /// fresh one.
    pub log_path: String,
    /// stable lane number, assigned first-seen — never re-sorted, so `[2]`
    /// stays session 2
    pub num: usize,
    /// None once the turn is over
    pub activity: Option<Activity>,
}

impl LiveSessionInfo {
    pub fn handle(&self) -> String {
        self.session_id.chars().take(8).collect()
    }
}

/// The Watch header: repo, branch, Live Sessions, dirt count.
#[derive(Debug, Clone, PartialEq)]
pub struct Vitals {
    pub repo: String,
    pub path: String,
    pub branch: String,
    pub dirty: usize,
    pub live: Vec<LiveSessionInfo>,
    /// the most recently appended Session even when nothing is live, so the
    /// quiet header can state the absence with its last handle ("no live
    /// session · last log append 42m ago")
    pub last: Option<LiveSessionInfo>,
    /// This run's Live window when `--since` widened it, None on the default.
    /// The *fact*, not the window: a consumer that received the window alone
    /// would have to compare it against LIVE_THRESHOLD to know whether to say
    /// anything, which is this module's decision reproduced outside it
    /// (ADR 0004 § discovery is an entry point, not the constructor).
    pub widened_window: Option<TimeDelta>,
}

// ── the claim stream: one Session's log ─────────────────────────────────────

/// Incremental reader of one Session's JSONL: new complete lines -> Feed
/// Events. Python's `_Tailer`; public because its state is what the tests pin.
pub struct Tailer {
    pub session: Session,
    pub path: PathBuf,
    /// the file's own reader, fed its lines in order — stateful for a Codex
    /// rollout, whose model and cwd are named once and remembered. A *trait
    /// object* (`Box<dyn LineReader>`): the tailer never names the dialect.
    reader: Box<dyn LineReader>,
    pub offset: u64,
    /// A subagent transcript (…/<parent-session>/subagents/<agent>.jsonl) is
    /// one sidechain, tailed as its own lane — its lines are all marked
    /// `isSidechain`, and for *this* tailer they are not someone else's.
    pub subagent: bool,
    /// tool_use id -> when issued
    pub pending_calls: HashMap<String, DateTime<Utc>>,
    /// commit hashes seen in results
    pub claimed_shas: HashSet<String>,
    pub edited_paths: HashSet<String>,
    pub last_append: DateTime<Utc>,
    /// Activity State: the verb the tail leaves us in, None when settled
    pub act_verb: Option<&'static str>,
    pub act_since: DateTime<Utc>,
    /// the last tool verb announced in this turn, kept alongside the truth so
    /// the display floor has something to hold; cleared when the turn settles
    pub act_tool: Option<&'static str>,
    pub act_tool_since: DateTime<Utc>,
    backfilling: bool,
    now: Clock,
}

impl Tailer {
    /// The repo roots are *not* kept here: Python shares the stream's root
    /// list by reference and mutates it in place when a worktree appears or
    /// vanishes; the Rust stream owns the one list and lends it to every read
    /// (`roots` below), which is the same "always the current set".
    fn new(session: Session, now: Clock) -> Self {
        let path = PathBuf::from(&session.log_path);
        let reader = logs::reader(&path);
        let subagent = session.log_path.contains("/subagents/");
        let edited_paths = session.edited_files.keys().cloned().collect();
        let last_append = session.last_activity.unwrap_or_else(|| now());
        Tailer {
            session,
            path,
            reader,
            offset: 0,
            subagent,
            pending_calls: HashMap::new(),
            claimed_shas: HashSet::new(),
            edited_paths,
            last_append,
            act_verb: None,
            act_since: last_append,
            act_tool: None,
            act_tool_since: last_append,
            backfilling: false,
            now,
        }
    }

    fn seek_to_end(&mut self) {
        if let Ok(meta) = fs::metadata(&self.path) {
            self.offset = meta.len();
        }
    }

    /// Absolute path -> (checkout root, repo-relative), or None if outside.
    /// `roots` are already realpath'd (agent-written paths and git toplevels
    /// may disagree about symlinks — macOS /var vs /private/var — so this
    /// realpaths its side too) and ordered longest-first, so a file in a
    /// worktree nested under the main checkout resolves against the worktree.
    fn rel(fp: &str, roots: &[String]) -> Option<(String, String)> {
        let fp = realpath(fp);
        for top in roots {
            let root = top.trim_end_matches('/');
            let prefix = format!("{root}/");
            if let Some(rest) = fp.strip_prefix(&prefix) {
                return Some((root.to_string(), rest.to_string()));
            }
        }
        None
    }

    /// create vs modify for a Write, from git (the file itself already exists
    /// by the time the tail is parsed, so an existence check can't tell).
    fn write_change(root: &str, rel: &str) -> &'static str {
        if gitstate::is_untracked(root, rel) { "create" } else { "modify" }
    }

    /// Advance the Activity State from one log line (CONTEXT.md).
    ///
    /// The transitions are the reader's to read — which line settles a turn,
    /// which names a tool, which leaves the model composing is a fact about
    /// each dialect's schema (`claude_logs::Reader`, `codex_logs::Reader`;
    /// ADR 0004 § the Activity State). What is kept here is the state itself,
    /// and the one rule about it: a settled or interrupted turn clears the held
    /// tool verb, so the display floor never outlives the turn.
    fn track_activity(&mut self, obj: &JsonObject, ts: DateTime<Utc>) {
        let Some(step) = self.reader.activity(obj, ts) else {
            return; // the line moves the state nowhere
        };
        if step == logs::SETTLED {
            self.act_verb = None;
            self.act_since = ts;
            self.act_tool = None; // settled: nothing may be held over
        } else if step == logs::THINKING {
            self.act_verb = Some(ACT_THINKING);
            self.act_since = ts;
        } else {
            self.act_verb = Some(step);
            self.act_since = ts;
            self.act_tool = Some(step);
            self.act_tool_since = ts;
        }
    }

    fn events_from_obj(&mut self, obj: &JsonObject, roots: &[String]) -> Vec<FeedEvent> {
        let sid = self.session.session_id.clone();
        let title = self.session.title();
        let ts = self.reader.timestamp(obj).unwrap_or_else(|| (self.now)());
        let mut events = Vec::new();
        // every line advances the state, including on the backfill pass —
        // which walks the whole file, so a session mid-turn at launch is
        // already in the right state before its first live line arrives
        self.track_activity(obj, ts);

        for res in self.reader.tool_results_in(obj) {
            if self.pending_calls.remove(&res.tool_id).is_some() {
                let mut ev = FeedEvent::new("call_result", ts);
                ev.session_id = Some(sid.clone());
                ev.title = title.clone();
                ev.tool_id = Some(res.tool_id);
                ev.ok = Some(res.ok);
                events.push(ev);
            }
        }
        self.claimed_shas.extend(self.reader.commit_shas_in(obj));
        if let Some(prompt) = self.reader.prompt_in(obj, Some(ts)) {
            let mut ev = FeedEvent::new("prompt", ts);
            ev.session_id = Some(sid.clone());
            ev.title = title.clone();
            ev.message = prompt.text;
            events.push(ev);
        }

        for call in self.reader.tool_calls_in(obj, Some(ts)) {
            let name = call.name.as_str();
            if name.is_empty() || self.reader.is_silent(name) {
                continue; // a local read narrates nothing the feed can show
            }
            if !self.reader.edit_tools().contains(&name) {
                // a Call (ADR 0004 § Calls): every tool call that changes no
                // file, the shell tool included — it is the one whose argument
                // is a shell command, so it carries `command` and the rest
                // carry `args`
                self.pending_calls.insert(call.tool_id.clone(), ts);
                let cmd = self.reader.shell_command(&call);
                let mut ev = FeedEvent::new("call", ts);
                ev.session_id = Some(sid.clone());
                ev.title = title.clone();
                ev.tool_id = Some(call.tool_id.clone());
                ev.tool = Some(toolcalls::display_name(name));
                // generous: the header clips at its own width and the expanded
                // body folds, so the event carries more than one row's worth
                // rather than deciding the display's limit here
                ev.args = if cmd.as_deref().is_some_and(|c| !c.is_empty()) {
                    String::new()
                } else {
                    toolcalls::arg_digest(&Value::Object(call.input.clone()), 2000)
                };
                ev.command = cmd;
                // unclipped and unflattened — the body is the request, not a
                // summary of it
                ev.tool_input = Some(call.input.clone());
                events.push(ev);
                continue;
            }
            events.extend(self.file_events(&call, ts, roots));
        }
        events
    }

    /// One file-touching call as Feed Events — a projection of the reader's
    /// edit blocks (ADR 0001 § the one log reader), never a second reading of
    /// the `tool_use` block.
    ///
    /// One block per hunk, so a MultiEdit lands as several events; they carry
    /// the same `tool_id`, which is the only thing that remembers they were a
    /// single action by the agent.
    fn file_events(&mut self, call: &ToolCall, ts: DateTime<Utc>, roots: &[String]) -> Vec<FeedEvent> {
        let mut events = Vec::new();
        for e in self.reader.edits_of(call) {
            let Some((root, rel)) = Self::rel(&e.path, roots) else {
                continue; // the session touched a file outside this Repo Entry
            };
            self.edited_paths.insert(realpath(&e.path));
            if e.path_only {
                // the call named the file but the log did not record what it
                // wrote: the path still counts as explained (the git watcher
                // must not re-report it), and there is nothing to narrate
                continue;
            }
            let mut change = "modify";
            if e.tool == "Write" || (e.tool == "apply_patch" && e.old.is_empty()) {
                // a whole-file write, or a patch hunk that took nothing out:
                // create vs modify is git's to say. During backfill the tree
                // has long moved on — don't ask git
                change = if self.backfilling { "modify" } else { Self::write_change(&root, &rel) };
            }
            let mut ev = FeedEvent::new("file", ts);
            ev.session_id = Some(self.session.session_id.clone());
            ev.title = self.session.title();
            ev.path = Some(rel);
            ev.change = Some(change.to_string());
            ev.tool_id = (!call.tool_id.is_empty()).then(|| call.tool_id.clone());
            ev.added = e.new;
            ev.removed = e.old;
            events.push(ev);
        }
        events
    }

    /// Parse lines appended since the last call (complete lines only).
    ///
    /// A file that shrank was truncated or rotated, and is read again from the
    /// top; a trailing partial line waits for its newline; a line that is not
    /// UTF-8 JSON is skipped, as Python's `json.loads(bytes)` skips it.
    fn read_new(&mut self, roots: &[String]) -> Vec<FeedEvent> {
        let Ok(meta) = fs::metadata(&self.path) else {
            return Vec::new();
        };
        let size = meta.len();
        if size < self.offset {
            self.offset = 0; // truncated/rotated: start over from the top
        }
        if size == self.offset {
            return Vec::new();
        }
        // Python lets an `open` failure here raise; only a race reaches it,
        // and the stream reads nothing this time instead
        let Ok(chunk) = read_range(&self.path, self.offset, size - self.offset) else {
            return Vec::new();
        };
        let Some(nl) = chunk.iter().rposition(|&b| b == b'\n') else {
            return Vec::new(); // a partial line is still being written
        };
        self.offset += nl as u64 + 1;
        self.last_append = (self.now)();
        let mut events = Vec::new();
        for raw in bytes_splitlines(&chunk[..=nl]) {
            if let Some(obj) = json_line(raw) {
                events.extend(self.events_from_obj(&obj, roots));
            }
        }
        events
    }

    /// Replay from the current user prompt: scan the whole file, keeping only
    /// events since the last prompt (prompts are the narrative's chapter
    /// breaks), then tail from EOF. Marks everything as backfill.
    fn backfill(&mut self, roots: &[String]) -> Vec<FeedEvent> {
        let Ok(bytes) = fs::read(&self.path) else {
            return Vec::new();
        };
        let mut events: Vec<FeedEvent> = Vec::new();
        self.backfilling = true;
        // binary-mode iteration: lines end at `\n` alone
        for raw in bytes.split_inclusive(|&b| b == b'\n') {
            let Some(obj) = json_line(raw) else {
                continue;
            };
            for ev in self.events_from_obj(&obj, roots) {
                if ev.kind == "prompt" {
                    events = vec![ev]; // new chapter: drop everything before
                } else {
                    events.push(ev);
                }
            }
        }
        self.backfilling = false;
        self.seek_to_end();
        for ev in &mut events {
            ev.backfill = true;
        }
        events
    }
}

/// `size` bytes of `path` from `offset` (fewer if the file shrank meanwhile).
fn read_range(path: &Path, offset: u64, size: u64) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    f.take(size).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Python's `bytes.splitlines()`: `\n`, `\r` and `\r\n` end a line; no empty
/// line after a final terminator.
fn bytes_splitlines(b: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i < b.len() {
        match b[i] {
            b'\n' => {
                lines.push(&b[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&b[start..i]);
                i += if b.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < b.len() {
        lines.push(&b[start..]);
    }
    lines
}

/// `json.loads(raw)` of one raw line when it yields an object. Python decodes
/// bytes as UTF-8 (a leading BOM allowed) and skips the line on a decode error.
/// (UTF-16/32-encoded lines, which `json.loads` would also detect, are skipped
/// here; no agent writes one.)
fn json_line(raw: &[u8]) -> Option<JsonObject> {
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let text = std::str::from_utf8(raw).ok()?;
    logs::json_object(text)
}

// ── the ground truth: git ───────────────────────────────────────────────────

/// `(checkout, path)` — the key of every per-file snapshot.
type FileKey = (String, String);

/// Polls git for ground truth: content deltas of dirty files, HEAD moves,
/// branch switches, pushes. When no tailed Session explains a change, the
/// watcher itself supplies the content: it snapshots every dirty file and
/// emits a real file event with the *cumulative* line-diff against a reference
/// snapshot — so a repo with no Claude sessions at all still narrates (status
/// codes alone can't: a file that is already ` M` and changes again never
/// changes code). Binary or oversized files degrade to a one-line Unattributed
/// Change.
///
/// Cumulative, not incremental (ADR 0004 § the Change Run). Polling every
/// GIT_POLL_INTERVAL chops one burst of writing into one delta per window, and
/// a run of `+8 +4 +1 +1` says more about the poll rate than about the change.
/// Each event therefore restates the whole delta of the path, and the Watch
/// folds the run into one Change Run whose counts are the true net figure — a
/// line added and then removed inside the run cancels instead of being counted
/// twice.
pub struct GitWatcher {
    /// The watched checkouts, main first. Python shares this list by reference
    /// with the stream; here the watcher owns it and the stream reads it
    /// through [`WatchStream::checkouts`] and grows/shrinks it as worktrees
    /// appear and vanish, bracketed by adopt/forget.
    pub checkouts: Vec<String>,
    /// checkout -> path -> code
    pub status: IndexMap<String, IndexMap<String, String>>,
    pub head: IndexMap<String, String>,
    pub branch: IndexMap<String, String>,
    pub unpushed: IndexMap<String, i64>,
    polls: u64,
    /// (checkout, path) -> last-seen content / stat fingerprint of dirty
    /// files; content None = undiffable
    content: HashMap<FileKey, Option<String>>,
    fp: HashMap<FileKey, Option<(i128, u64)>>,
    /// (checkout, path) -> the snapshot a cumulative diff is measured *from*.
    /// HEAD's version for a file that dirties while the Watch runs; the
    /// adoption snapshot for dirt that predates it, because pre-watch dirt is
    /// old news and replaying it as one giant event would bury the live
    /// narrative. Costs a second copy of each dirty file's text alongside
    /// `content`, bounded by MAX_SNAPSHOT_BYTES per path.
    base: HashMap<FileKey, Option<String>>,
    now: Clock,
}

impl GitWatcher {
    fn new(checkouts: Vec<String>, now: Clock) -> Self {
        let mut g = GitWatcher {
            checkouts: checkouts.clone(),
            status: IndexMap::new(),
            head: IndexMap::new(),
            branch: IndexMap::new(),
            unpushed: IndexMap::new(),
            polls: 0,
            content: HashMap::new(),
            fp: HashMap::new(),
            base: HashMap::new(),
            now,
        };
        for co in &checkouts {
            g.adopt(co);
        }
        g
    }

    /// Start watching a checkout, seeding silently: dirt that predates the
    /// adoption is old news, no events. A worktree adopted mid-watch (ADR 0004
    /// § the worktree lane) is at most one discovery interval old, so what the
    /// seed swallows is bounded — and its Session's claims narrate it anyway.
    pub fn adopt(&mut self, co: &str) {
        let st = gitstate::status(co, true);
        self.head.insert(co.to_string(), gitstate::head_sha(co));
        self.branch.insert(co.to_string(), gitstate::branch(co));
        self.unpushed.insert(co.to_string(), gitstate::unpushed_count(co));
        for p in st.keys() {
            let key = (co.to_string(), p.clone());
            self.fp.insert(key.clone(), Self::stat(co, p));
            let content = Self::read(co, p);
            self.content.insert(key.clone(), content.clone());
            self.base.insert(key, content);
        }
        self.status.insert(co.to_string(), st);
    }

    /// Drop a checkout that no longer exists (worktrees are removed or
    /// auto-cleaned). State only — the caller owns the `checkouts` list.
    pub fn forget(&mut self, co: &str) {
        self.status.shift_remove(co);
        self.head.shift_remove(co);
        self.branch.shift_remove(co);
        self.unpushed.shift_remove(co);
        self.fp.retain(|k, _| k.0 != co);
        self.content.retain(|k, _| k.0 != co);
        self.base.retain(|k, _| k.0 != co);
    }

    /// `(st_mtime_ns, st_size)`, or None when the path is gone (deleted, or a
    /// rename's old path).
    fn stat(co: &str, p: &str) -> Option<(i128, u64)> {
        let meta = fs::metadata(Path::new(co).join(p)).ok()?;
        let ns = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128
            }
            #[cfg(not(unix))]
            {
                match meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH) {
                    Ok(d) => d.as_nanos() as i128,
                    Err(e) => -(e.duration().as_nanos() as i128),
                }
            }
        };
        Some((ns, meta.len()))
    }

    /// Current content of a dirty file; None when it can't be diffed (binary,
    /// oversized, unreadable). A deleted file reads as `""`.
    ///
    /// Read as Python's text mode reads it: UTF-8 with U+FFFD for bad bytes,
    /// and universal newlines (`\r\n` and `\r` become `\n`).
    fn read(co: &str, p: &str) -> Option<String> {
        let fp = Path::new(co).join(p);
        let Ok(meta) = fs::metadata(&fp) else {
            return Some(String::new()); // `os.path.exists` is False
        };
        if meta.len() > MAX_SNAPSHOT_BYTES as u64 {
            return None;
        }
        let text = logs::read_text(&fp).ok()?;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if text.contains('\0') { None } else { Some(text) }
    }

    /// What the file looked like before it went dirty: HEAD's version for
    /// tracked files, empty for untracked (brand-new) ones.
    fn baseline(co: &str, p: &str, code: &str) -> Option<String> {
        if code.starts_with('?') {
            return Some(String::new());
        }
        let Some(out) = gitstate::file_at_head(co, p) else {
            return Some(String::new());
        };
        if out.contains('\0') || out.chars().count() > MAX_SNAPSHOT_BYTES { None } else { Some(out) }
    }

    /// (added, removed) line blocks between two snapshots — the dirty-file
    /// counterpart of `commit_files`, and the same flat shape
    /// (ADR 0004 § the stream/UI boundary).
    ///
    /// Read off the matcher's **opcodes**, never off a formatted diff: a
    /// formatted diff's `---`/`+++` are file headers before the first hunk and
    /// ordinary rows inside one, and straining them back out of the text once
    /// made a line reading `-- x` vanish. The matcher is a hand port of
    /// Python's `difflib.SequenceMatcher` (private module `seqmatch`), so the
    /// blocks are the ones Python's Watch shows.
    pub fn line_diff(old: &str, new: &str) -> (String, String) {
        let a = py_str_splitlines(old);
        let b = py_str_splitlines(new);
        let mut added: Vec<&str> = Vec::new();
        let mut removed: Vec<&str> = Vec::new();
        for op in seqmatch::SequenceMatcher::new(&a, &b).get_opcodes() {
            if matches!(op.tag, seqmatch::Tag::Replace | seqmatch::Tag::Delete) {
                removed.extend_from_slice(&a[op.i1..op.i2]);
            }
            if matches!(op.tag, seqmatch::Tag::Replace | seqmatch::Tag::Insert) {
                added.extend_from_slice(&b[op.j1..op.j2]);
            }
        }
        (added.join("\n"), removed.join("\n"))
    }

    /// One commit's per-file added/removed blocks, **projected** from the
    /// shared unified-diff parser rather than re-read here.
    ///
    /// `-U0` is what makes the projection flat: with no context rows, every
    /// row of every hunk is an addition or a deletion, which is the same shape
    /// `line_diff` produces for dirty files — so a committed change reads
    /// exactly like an uncommitted one. Hunk boundaries and line numbers are
    /// dropped on the way through; the Attributed Diff is where those are read
    /// (ADR 0005 § two grammars).
    ///
    /// Returns `[]` when there is nothing to show rather than guessing: a merge
    /// commit (git's default `show` prints no combined diff), a diff past
    /// MAX_COMMIT_DIFF_BYTES, or an unreadable object. The Watch then renders
    /// the commit as a bare header line, which is honest — no diff was read.
    fn commit_files(co: &str, sha: &str) -> Vec<CommitFile> {
        let Some(out) = gitstate::commit_diff(co, sha, 0) else {
            return Vec::new();
        };
        if out.is_empty() || out.chars().count() > MAX_COMMIT_DIFF_BYTES {
            return Vec::new();
        }
        let mut files = Vec::new();
        for fd in unidiff::parse(&out) {
            let (added, removed) = (fd.added_lines(), fd.removed_lines());
            // A CommitFile *is* its two blocks, with no field to say why it has
            // neither — so a binary blob, a mode change and an empty new file
            // stay out of the list rather than render as a `+0` that claims an
            // empty change. A rename is the exception: the move is the change.
            if !added.is_empty() || !removed.is_empty() || fd.change == unidiff::RENAME {
                files.push(CommitFile {
                    path: fd.path.clone(),
                    change: fd.change.clone(),
                    added: added.join("\n"),
                    removed: removed.join("\n"),
                });
            }
        }
        // deliberately uncapped: MAX_COMMIT_DIFF_BYTES already bounds the work,
        // and a truncated list would make the header's "N files" a lie
        files
    }

    pub fn dirty_count(&self) -> usize {
        self.status.values().map(IndexMap::len).sum()
    }

    pub fn main_branch(&self) -> String {
        match self.checkouts.first() {
            Some(main) => self.branch.get(main).cloned().unwrap_or_else(|| "?".into()),
            None => "?".into(),
        }
    }

    /// One ground-truth pass. `explained` holds absolute paths narrated by
    /// tailed Sessions; `attribute(sha)` maps a commit to a session_id or None.
    pub fn poll(&mut self, explained: &HashSet<String>, attribute: &dyn Fn(&str) -> Option<String>)
                -> Vec<FeedEvent> {
        self.polls += 1;
        let now = (self.now)();
        let mut events = Vec::new();
        for co in self.checkouts.clone() {
            if !Path::new(&co).is_dir() {
                continue; // a just-removed worktree; the next refresh forgets it
            }
            let new_status = gitstate::status(&co, true);
            let mut plain: Vec<String> = Vec::new(); // changed but undiffable -> one-line event
            for (p, code) in &new_status {
                let key = (co.clone(), p.clone());
                let fp = Self::stat(&co, p);
                let known = self.fp.contains_key(&key);
                if known && self.fp.get(&key) == Some(&fp) {
                    continue; // dirty but untouched since last poll
                }
                self.fp.insert(key.clone(), fp);
                if !known {
                    self.base.insert(key.clone(), Self::baseline(&co, p, code));
                }
                // `Option<Option<String>>` flattened: a snapshot is None when
                // undiffable, and None == None as in Python
                let old = if known {
                    self.content.get(&key).cloned().flatten()
                } else {
                    self.base.get(&key).cloned().flatten()
                };
                let base = self.base.get(&key).cloned().flatten();
                let cur = Self::read(&co, p);
                self.content.insert(key.clone(), cur.clone());
                if explained.contains(&realpath(&format!("{co}/{p}"))) {
                    continue; // a tailed Session already narrated this
                }
                if old == cur {
                    continue; // e.g. only staged/unstaged flip, same bytes
                }
                let Some(cur) = cur else {
                    plain.push(p.clone()); // can't be read at all right now
                    continue;
                };
                let Some(base) = base else {
                    // the *reference* is undiffable (binary or oversized when
                    // it was first seen), so no cumulative delta exists to
                    // state. Say a change happened and adopt the current
                    // snapshot, so the next one is measurable rather than
                    // stranded forever.
                    self.base.insert(key, Some(cur));
                    plain.push(p.clone());
                    continue;
                };
                // the whole delta since the reference snapshot, not since the
                // last poll: the event restates the path rather than adding to it
                let (added, removed) = Self::line_diff(&base, &cur);
                if added.is_empty() && removed.is_empty() {
                    // back to the reference snapshot. Nothing is emitted, so
                    // the Change Run on screen keeps its last figures — it
                    // states the delta *as of its last update*, which is what
                    // every other entry in the feed does too
                    // (ADR 0004 § the Change Run)
                    continue;
                }
                let change = if cur.is_empty() && py_strip(code).starts_with('D') {
                    "delete"
                } else if base.is_empty() && code.starts_with('?') {
                    "create"
                } else {
                    "modify"
                };
                let mut ev = FeedEvent::new("file", now);
                ev.restates = true;
                ev.path = Some(p.clone());
                ev.change = Some(change.to_string());
                ev.added = added;
                ev.removed = removed;
                events.push(ev);
            }
            // went clean (committed/restored): drop and re-baseline from HEAD
            // if it dirties again
            let gone: Vec<FileKey> =
                self.fp.keys().filter(|k| k.0 == co && !new_status.contains_key(&k.1)).cloned().collect();
            for key in gone {
                self.fp.remove(&key);
                self.content.remove(&key);
                self.base.remove(&key);
            }
            if !plain.is_empty() {
                plain.sort();
                let shown: Vec<&str> = plain.iter().take(5).map(String::as_str).collect();
                let mut message = shown.join(", ");
                if plain.len() > 5 {
                    message.push_str(&format!(" +{} more", plain.len() - 5));
                }
                let mut ev = FeedEvent::new("unattributed", now);
                ev.message = message;
                events.push(ev);
            }
            self.status.insert(co.clone(), new_status);

            let new_branch = gitstate::branch(&co);
            let old_branch = self.branch.get(&co).cloned().unwrap_or_default();
            if new_branch != old_branch {
                let mut ev = FeedEvent::new("branch", now);
                ev.message = format!("{old_branch} → {new_branch}");
                events.push(ev);
                self.branch.insert(co.clone(), new_branch);
            }

            let new_head = gitstate::head_sha(&co);
            let old_head = self.head.get(&co).cloned().unwrap_or_default();
            if !new_head.is_empty() && new_head != old_head {
                let mut commits = if old_head.is_empty() {
                    Vec::new()
                } else {
                    gitstate::commits_between(&co, &old_head, &new_head)
                };
                if commits.is_empty() {
                    // rebase/amend/reset: old..new is empty or unwalkable, so
                    // the new HEAD is all there is to report
                    commits = gitstate::commit_meta(&co, &new_head).into_iter().collect();
                }
                for c in commits {
                    let mut ev = FeedEvent::new("commit", now);
                    ev.session_id = attribute(&c.sha);
                    ev.sha = Some(c.short.clone());
                    ev.message = c.subject.clone();
                    ev.files = Self::commit_files(&co, &c.sha);
                    events.push(ev);
                }
                self.head.insert(co.clone(), new_head.clone());
            }

            if self.polls.is_multiple_of(PUSH_POLL_EVERY) {
                let n = gitstate::unpushed_count(&co);
                let before = self.unpushed.get(&co).copied().unwrap_or(0);
                if n < before && self.head.get(&co) == Some(&new_head) {
                    let pushed = before - n;
                    // the branch, never "origin/…": the count comes from
                    // --not --remotes, which doesn't say *which* remote took it
                    let mut ev = FeedEvent::new("push", now);
                    ev.sha = Some(new_head.chars().take(7).collect());
                    ev.message = format!(
                        "{}  {pushed} commit{}",
                        self.branch.get(&co).cloned().unwrap_or_default(),
                        if pushed != 1 { "s" } else { "" }
                    );
                    events.push(ev);
                }
                self.unpushed.insert(co.clone(), n);
            }
        }
        events
    }
}

// ── resolving the target ────────────────────────────────────────────────────

/// Project Handle / name / filesystem path -> (name, checkout toplevels).
///
/// A path is resolved through git directly, so a repo with no sessions yet is
/// still watchable — the Watch is the one view that does not need the Scan
/// Universe to have heard of a repo. A bare word goes through the Universe's
/// resolver, so `pm` means here exactly what it means in the inbox — over its
/// *git* Repo Entries only: this view's ground truth is git, so a Session's
/// non-repo directory is a name it could never narrate.
fn resolve_target(repo_arg: &str, u: &Universe) -> Result<(String, Vec<String>), WatchError> {
    let main = if handles::looks_like_path(repo_arg) {
        let path = py_abspath(&py_expanduser(repo_arg));
        if !Path::new(&path).is_dir() {
            return Err(WatchError(format!("standup watch: no such directory: {repo_arg}")));
        }
        match universe::owner_of(Some(&path)) {
            Some(owner) if owner.is_repo => owner.path,
            _ => {
                return Err(WatchError(format!(
                    "standup watch: {} is not inside a git repo",
                    py_repr(repo_arg)
                )))
            }
        }
    } else {
        let targets = u.targets(true);
        match u.resolve_repo(repo_arg, Some(&targets), "standup watch") {
            Ok(t) => t.path,
            Err(e) => return Err(WatchError(e.to_string())),
        }
    };
    let checkouts: Vec<String> =
        gitstate::worktrees(&main).unwrap_or_default().into_iter().filter(|w| Path::new(w).is_dir()).collect();
    let Some(first) = checkouts.first() else {
        // a Repo Entry the Scan Universe still remembers, whose checkout is gone
        return Err(WatchError(format!(
            "standup watch: {} is not on disk any more",
            handles::shorten_home(&main)
        )));
    };
    let name = py_basename(first.trim_end_matches('/')).to_string();
    Ok((name, checkouts))
}

// ── the stream ──────────────────────────────────────────────────────────────

/// `WatchStream`'s keyword arguments (Python's `quiet=`, `live_window=`), plus
/// the seams Python reaches by monkeypatching or by repointing `$HOME`: the
/// two clocks and the Brief store.
#[derive(Clone)]
pub struct WatchOpts {
    pub quiet: bool,
    pub live_window: Option<TimeDelta>,
    /// where a lane's Session Brief is read from (`brief::STORE` by default)
    pub briefs: Store,
    pub clock: Clock,
    pub monotonic: Monotonic,
}

impl Default for WatchOpts {
    fn default() -> Self {
        WatchOpts {
            quiet: false,
            live_window: None,
            briefs: brief_mod::STORE,
            clock: Arc::new(clock::now),
            monotonic: Arc::new(Instant::now),
        }
    }
}

impl WatchOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn quiet(mut self, v: bool) -> Self {
        self.quiet = v;
        self
    }
    pub fn live_window(mut self, v: TimeDelta) -> Self {
        self.live_window = Some(v);
        self
    }
    pub fn briefs(mut self, v: Store) -> Self {
        self.briefs = v;
        self
    }
    /// Pin the wall clock (Python's tests monkeypatch `watchstream._now`).
    pub fn clock(mut self, f: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(f);
        self
    }
    pub fn monotonic(mut self, f: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.monotonic = Arc::new(f);
        self
    }
}

/// Orchestrates tailers + git watcher for one Repo Entry.
///
/// The UI drives it by calling [`poll`](Self::poll) on a short interval;
/// internal rate limiting keeps git subprocesses and discovery scans on their
/// own cadence.
///
/// Two ways in (ADR 0004 § discovery is an entry point, not the constructor):
/// [`discover`](Self::discover) for the live Watch, which reads the
/// environment through the Scan Universe; [`new`](Self::new) for everything
/// else, which is handed the answers — a name, the checkouts, the Sessions,
/// the log directory.
pub struct WatchStream {
    pub roots: Roots,
    /// the Claude Code root alone, where subagent transcripts are globbed
    pub projects_dir: Option<PathBuf>,
    pub quiet: bool,
    /// The recency claim, widenable per run (`--since`): it decides both which
    /// Sessions this Watch picks up and which ones the header still calls
    /// live. One window for both, because a lane in the feed that has no row
    /// in the header is a Session you can filter to but cannot see.
    pub live_window: TimeDelta,
    pub name: String,
    /// longest-first, so a path inside a worktree nested under the main
    /// checkout (`.claude/worktrees/…`) resolves to the worktree's root, not
    /// to a `.claude/…`-relative path under main. Lent to every tailer read and
    /// mutated in place by `refresh_checkouts`.
    repo_roots: Vec<String>,
    /// session_id -> tailer, first-seen order (an `IndexMap`: Python's dict)
    pub tailers: IndexMap<String, Tailer>,
    /// session_id -> stable lane number
    nums: IndexMap<String, usize>,
    known_logs: HashSet<String>,
    briefs: IndexMap<String, String>,
    /// parting-snapshot tallies
    counts: HashMap<String, usize>,
    files_touched: HashSet<String>,
    started: Instant,
    /// None = never: due at once (Python starts `_last_git` at 0.0)
    last_git: Option<Instant>,
    last_discovery: Option<Instant>,
    pub git: GitWatcher,
    brief_store: Store,
    now: Clock,
    monotonic: Monotonic,
}

impl WatchStream {
    /// The launch path: resolve the environment, then build the stream.
    ///
    /// Every environment question is asked here and only here — the Derived
    /// Cache and the log scan behind `u.sessions()`, the Project Handle (or
    /// path) behind `resolve_target`, and where the logs live. The Universe is
    /// read and not kept: a Watch runs for minutes and has no business holding
    /// the Derived Cache open for them.
    pub fn discover(u: &Universe, repo_arg: &str, opts: WatchOpts) -> Result<WatchStream, WatchError> {
        let (name, checkouts) = resolve_target(repo_arg, u)?;
        Ok(WatchStream::new(&name, &checkouts, u.sessions(), &u.roots, opts))
    }

    /// Resolved values only, so a stream can be built over a scratch repo and
    /// a temp log tree. `sessions` is the *whole* Scan Universe, not this
    /// repo's share of it: which of them get a lane is this object's decision
    /// (repo membership, then the Live window), and the ones that do not still
    /// have to be marked known, so discovery never replays them as new.
    /// `projects_dir` is where the logs live — `logs::Roots`, or one Claude
    /// Code root as a bare path — enumerated for the Sessions and subagent
    /// transcripts that appear mid-run.
    ///
    /// Seeding the git watcher still shells out to `git`, against the
    /// checkouts handed in: a scratch repo is the whole of the ground-truth
    /// half's environment (ADR 0004 § discovery is an entry point, not the
    /// constructor).
    pub fn new(name: &str, checkouts: &[String], sessions: &[Session], projects_dir: impl Into<Roots>,
               opts: WatchOpts) -> WatchStream {
        let roots = logs::as_roots(projects_dir);
        let projects_dir = roots.claude.clone();
        // Python's `live_window or LIVE_THRESHOLD`: a zero window is falsy
        let live_window = opts.live_window.filter(|w| !w.is_zero()).unwrap_or(LIVE_THRESHOLD);
        let mut repo_roots: Vec<String> =
            checkouts.iter().map(|c| realpath(c).trim_end_matches('/').to_string()).collect();
        sort_longest_first(&mut repo_roots);
        let started = (opts.monotonic)();
        let mut ws = WatchStream {
            roots,
            projects_dir,
            quiet: opts.quiet,
            live_window,
            name: name.to_string(),
            repo_roots,
            tailers: IndexMap::new(),
            nums: IndexMap::new(),
            known_logs: sessions.iter().map(|s| s.log_path.clone()).collect(),
            briefs: IndexMap::new(),
            counts: HashMap::new(),
            files_touched: HashSet::new(),
            started,
            last_git: None,
            last_discovery: Some(started),
            // Python seeds the git watcher after the lanes; the two are
            // independent, so seeding it first changes nothing observable
            git: GitWatcher::new(checkouts.to_vec(), opts.clock.clone()),
            brief_store: opts.briefs,
            now: opts.clock,
            monotonic: opts.monotonic,
        };

        let now = (ws.now)();
        let mut here: Vec<Session> = sessions
            .iter()
            .filter(|s| {
                s.cwd.as_deref().is_some_and(|c| !c.is_empty() && ws.in_repo(c))
                    && s.last_activity.is_some_and(|t| now - t <= ws.live_window)
            })
            .cloned()
            .collect();
        here.extend(ws.scan_subagents(now));
        // oldest first: lane numbers are first-seen and never re-sorted, so
        // the longest-running session is [1] and stays [1]
        here.sort_by_key(|s| s.last_activity);
        for s in here {
            ws.add_tailer(s);
        }
        ws
    }

    /// The watched checkouts, main first (Python's `stream.checkouts`).
    pub fn checkouts(&self) -> &[String] {
        &self.git.checkouts
    }

    /// Make the next [`poll`](Self::poll) run the git pass — the twin of a
    /// Python test setting `_last_git = float("-inf")`.
    pub fn expire_git_timer(&mut self) {
        self.last_git = None;
    }

    /// Make the next [`poll`](Self::poll) run discovery (`_last_discovery =
    /// float("-inf")`).
    pub fn expire_discovery_timer(&mut self) {
        self.last_discovery = None;
    }

    // -- setup helpers --------------------------------------------------------

    fn in_repo(&self, cwd: &str) -> bool {
        let real = realpath(cwd);
        let cwd = real.trim_end_matches('/');
        self.repo_roots.iter().any(|r| cwd == r || cwd.starts_with(&format!("{r}/")))
    }

    /// The subagent transcripts under the Claude Code root
    /// ([`SUBAGENT_GLOB`]): what `readable_logs` adds after the Session logs.
    fn subagent_logs(&self) -> Vec<PathBuf> {
        let Some(root) = &self.projects_dir else {
            return Vec::new();
        };
        let n = claude_logs::session_logs(root).len();
        claude_logs::readable_logs(root).into_iter().skip(n).collect()
    }

    /// Subagent transcripts already on disk that belong to this Repo Entry
    /// and are inside the Live window — the same recency claim top-level
    /// Sessions answer to. Every transcript found is marked known, lane or
    /// not, so discovery never replays a long-finished agent as brand new.
    fn scan_subagents(&mut self, now: DateTime<Utc>) -> Vec<Session> {
        let mut found = Vec::new();
        for log in self.subagent_logs() {
            let lp = logs::path_str(&log);
            if !self.known_logs.insert(lp) {
                continue;
            }
            let Some(mtime) = logs::log_mtime(&log) else {
                continue;
            };
            if now - mtime > self.live_window {
                continue; // long settled: not even worth peeking into
            }
            if let Some(s) = self.subagent_session(&log, Some(mtime)) {
                if s.cwd.as_deref().is_some_and(|c| self.in_repo(c)) {
                    found.push(s);
                }
            }
        }
        found
    }

    /// A subagent transcript as a Session lane (ADR 0004 § the worktree lane).
    /// Identity is the agent id — the `agent-` file prefix dropped, so the
    /// lane handle reads like any Session Handle — and the title is the spawn
    /// description from the sibling `.meta.json`, the one place the parent's
    /// intent for this agent is written down. The cwd is peeked from the log
    /// itself: a worktree agent's cwd *is* its worktree, which is all the repo
    /// membership check needs.
    fn subagent_session(&self, log: &Path, mtime: Option<DateTime<Utc>>) -> Option<Session> {
        let cwd = claude_logs::peek_cwd(log)?;
        let mtime = mtime.or_else(|| logs::log_mtime(log)).unwrap_or_else(|| (self.now)());
        let stem = log.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let sid = stem.strip_prefix("agent-").unwrap_or(&stem).to_string();
        let mut s = Session::new(sid, logs::path_str(log));
        s.cwd = Some(cwd);
        s.last_activity = Some(mtime);
        // Python would raise on a `.meta.json` holding a non-object; read as {}
        let meta = logs::read_text(&log.with_extension("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if let Some(desc) = meta.as_ref().and_then(|m| m.get("description")).and_then(Value::as_str) {
            if !desc.is_empty() {
                s.custom_title = Some(desc.to_string());
            }
        }
        Some(s)
    }

    /// Give a Session a lane: a tailer, the next lane number, and its Brief's
    /// objective when one exists. Public for the tests, which tail a Session
    /// the Live window would have left out.
    pub fn add_tailer(&mut self, session: Session) -> &mut Tailer {
        let sid = session.session_id.clone();
        let t = Tailer::new(session, self.now.clone());
        self.tailers.insert(sid.clone(), t);
        let n = self.nums.len() + 1;
        self.nums.insert(sid.clone(), n);
        if let Some(b) = brief_mod::load_one_in(&self.brief_store, &sid) {
            self.briefs.insert(sid.clone(), b.objective);
        }
        self.tailers.get_mut(&sid).expect("just inserted")
    }

    /// The session's stable lane number (1-based, first-seen order).
    pub fn session_num(&self, session_id: &str) -> usize {
        self.nums.get(session_id).copied().unwrap_or(0)
    }

    // -- the stream ------------------------------------------------------------

    /// Backfill: *every* Live Session replays its current chapter — the
    /// events since its own latest user prompt — interleaved chronologically.
    ///
    /// Per-session rather than newest-only, so filtering to `[2]` has
    /// something to show: a session that committed its work and went quiet
    /// still has a chapter, and its edits are the only place that change is
    /// legible once the tree is clean. Oldest events past BACKFILL_CAP are
    /// dropped.
    pub fn start(&mut self) -> Vec<FeedEvent> {
        let mut events = Vec::new();
        for t in self.tailers.values_mut() {
            events.extend(t.backfill(&self.repo_roots));
        }
        events.sort_by_key(|e| e.when); // stable, as Python's sort
        if events.len() > BACKFILL_CAP {
            events.drain(..events.len() - BACKFILL_CAP);
        }
        self.filtered(events)
    }

    /// One step of the live feed: every tailed log's new lines, then — each on
    /// its own cadence — discovery and the git pass. Never blocks and never
    /// holds anything back.
    pub fn poll(&mut self) -> Vec<FeedEvent> {
        let now_m = (self.monotonic)();
        let mut events = Vec::new();
        for t in self.tailers.values_mut() {
            events.extend(t.read_new(&self.repo_roots));
        }

        if due(self.last_discovery, now_m, DISCOVERY_INTERVAL) {
            self.last_discovery = Some(now_m);
            // checkouts first: a worktree that appeared alongside its agent
            // must be a root before the agent's cwd is checked against the roots
            events.extend(self.refresh_checkouts());
            events.extend(self.discover_logs());
        }

        if due(self.last_git, now_m, GIT_POLL_INTERVAL) {
            self.last_git = Some(now_m);
            let explained: HashSet<String> =
                self.tailers.values().flat_map(|t| t.edited_paths.iter().cloned()).collect();
            let tailers = &self.tailers;
            events.extend(self.git.poll(&explained, &|sha| attribute(tailers, sha)));
        }

        self.filtered(events)
    }

    /// Re-ask git for the worktree list and fold the answer into the watched
    /// set (ADR 0004 § the worktree lane). Claude Code creates its worktrees
    /// mid-run (`.claude/worktrees/…`), so a launch-time list goes stale
    /// exactly when an agent starts working. The root list is mutated in place
    /// — every live tailer resolves against the current set — and adoption
    /// seeds silently, so only what happens *after* counts.
    fn refresh_checkouts(&mut self) -> Vec<FeedEvent> {
        let Some(main) = self.git.checkouts.first().cloned() else {
            return Vec::new();
        };
        let Some(answer) = gitstate::worktrees(&main) else {
            return Vec::new(); // a transient git failure must not read as removals
        };
        let listed: HashSet<String> =
            answer.iter().map(|w| realpath(w)).filter(|w| Path::new(w).is_dir()).collect();
        let watched: HashSet<String> = self.git.checkouts.iter().map(|c| realpath(c)).collect();
        let mut new: Vec<&String> = listed.difference(&watched).collect();
        new.sort();
        let mut events = Vec::new();
        for w in new {
            self.git.checkouts.push(w.clone());
            self.repo_roots.push(w.trim_end_matches('/').to_string());
            sort_longest_first(&mut self.repo_roots); // keep deepest-first matching
            self.git.adopt(w);
            let mut ev = FeedEvent::new("worktree", (self.now)());
            ev.message = format!("{} appeared — {}", py_basename(w), gitstate::branch(w));
            events.push(ev);
        }
        for c in self.git.checkouts.clone().into_iter().skip(1) {
            // main never leaves
            if listed.contains(&realpath(&c)) {
                continue;
            }
            if let Some(i) = self.git.checkouts.iter().position(|x| *x == c) {
                self.git.checkouts.remove(i);
            }
            let r = realpath(&c).trim_end_matches('/').to_string();
            if let Some(i) = self.repo_roots.iter().position(|x| *x == r) {
                self.repo_roots.remove(i);
            }
            self.git.forget(&c);
            let mut ev = FeedEvent::new("worktree", (self.now)());
            ev.message = format!("{} removed", py_basename(&c));
            events.push(ev);
        }
        events
    }

    /// Notice brand-new session logs in this repo — top-level Sessions and
    /// subagent transcripts alike — and start tailing them. (Python's
    /// `_discover`.)
    fn discover_logs(&mut self) -> Vec<FeedEvent> {
        let mut events = Vec::new();
        let mut found = self.roots.present().session_logs();
        found.extend(self.subagent_logs());
        for log in found {
            let lp = logs::path_str(&log);
            if !self.known_logs.insert(lp.clone()) {
                continue;
            }
            let s = if lp.contains("/subagents/") {
                let now = (self.now)();
                self.subagent_session(&log, Some(now))
            } else {
                logs::peek_cwd(&log).map(|cwd| {
                    let mut s = Session::new(logs::session_id_of(&log), lp.clone());
                    s.cwd = Some(cwd);
                    s.agent = logs::dialect_of(&log).name.to_string();
                    s.last_activity = Some((self.now)());
                    s
                })
            };
            let Some(s) = s else { continue };
            if !s.cwd.as_deref().is_some_and(|c| self.in_repo(c)) {
                continue;
            }
            let mut ev = FeedEvent::new("session", (self.now)());
            ev.session_id = Some(s.session_id.clone());
            ev.title = s.title();
            ev.message = "new session".into();
            let roots = self.repo_roots.clone();
            // new log: tail from the top, it's all fresh
            let t = self.add_tailer(s);
            let fresh = t.read_new(&roots);
            events.push(ev);
            events.extend(fresh);
        }
        events
    }

    fn filtered(&mut self, mut events: Vec<FeedEvent>) -> Vec<FeedEvent> {
        if self.quiet {
            events.retain(|e| matches!(e.kind.as_str(), "file" | "commit" | "push" | "unattributed"));
        }
        for e in &events {
            *self.counts.entry(e.kind.clone()).or_insert(0) += 1;
            if e.kind == "file" {
                if let Some(p) = e.path.as_ref().filter(|p| !p.is_empty()) {
                    self.files_touched.insert(p.clone());
                }
            }
        }
        events
    }

    // -- vitals + parting snapshot ---------------------------------------------

    /// The tail's Activity State, with the tool verb's display floor applied.
    ///
    /// Resolved here rather than in the tailer because the floor is a
    /// *reading* of the state against the clock, not a transition in the log —
    /// the truth the tailer holds stays untouched, and the age shown is always
    /// the real one (a held `reading` reads `0s`, never an inflated figure).
    ///
    /// The floor yields to everything that matters: a settled or interrupted
    /// turn clears `act_tool`, so the band still goes blank the instant the
    /// agent hands control back, and a fresh tool verb overwrites immediately.
    /// It only ever holds a tool verb against `thinking` (ADR 0004 § the
    /// Activity State).
    fn activity_of(&self, t: &Tailer) -> Option<Activity> {
        let verb = t.act_verb?;
        if verb == ACT_THINKING {
            if let Some(tool) = t.act_tool {
                if (self.now)() - t.act_tool_since < ACT_FLOOR {
                    return Some(Activity { verb: tool.to_string(), since: t.act_tool_since });
                }
            }
        }
        Some(Activity { verb: verb.to_string(), since: t.act_since })
    }

    fn info(&self, sid: &str) -> LiveSessionInfo {
        let t = &self.tailers[sid];
        LiveSessionInfo {
            session_id: sid.to_string(),
            title: t.session.title(),
            objective: self.briefs.get(sid).cloned(),
            last_append: t.last_append,
            log_path: t.session.log_path.clone(),
            num: self.session_num(sid),
            activity: self.activity_of(t),
        }
    }

    /// One tailed Session's published state, live or settled — None for a
    /// Session this Watch never picked up. The `s` key asks this about
    /// whatever the selection names, which is not always a Live Session.
    pub fn session_info(&self, session_id: &str) -> Option<LiveSessionInfo> {
        self.tailers.contains_key(session_id).then(|| self.info(session_id))
    }

    pub fn vitals(&self) -> Vitals {
        let now = (self.now)();
        // stable order (first-seen lane number), never recency-sorted: the
        // header's [n] is an address the feed's lane digits reuse, and an
        // address that re-sorts under you is no address at all
        let live = self
            .tailers
            .iter()
            .filter(|(_, t)| now - t.last_append <= self.live_window)
            .map(|(sid, _)| self.info(sid))
            .collect();
        // Python's `max(..., key=…)`: the *first* of equal maxima
        let mut last_sid: Option<&String> = None;
        for (sid, t) in &self.tailers {
            if last_sid.is_none_or(|best| t.last_append > self.tailers[best].last_append) {
                last_sid = Some(sid);
            }
        }
        Vitals {
            repo: self.name.clone(),
            path: self.git.checkouts.first().cloned().unwrap_or_default(),
            branch: self.git.main_branch(),
            dirty: self.git.dirty_count(),
            live,
            last: last_sid.filter(|s| !s.is_empty()).map(|s| self.info(s)),
            widened_window: (self.live_window != LIVE_THRESHOLD).then_some(self.live_window),
        }
    }

    /// The plain-stdout lines printed after the alt-screen closes.
    pub fn parting_snapshot(&self) -> String {
        let secs = (self.monotonic)().saturating_duration_since(self.started).as_secs_f64();
        // Python's `round` is half-to-even
        let mins = ((secs / 60.0).round_ties_even() as i64).max(1);
        let c = |k: &str| self.counts.get(k).copied().unwrap_or(0);
        let mut seen = Vec::new();
        let n_sessions = self.tailers.len();
        if n_sessions > 0 {
            seen.push(format!("{n_sessions} session{}", plural(n_sessions, "s")));
        }
        if !self.files_touched.is_empty() {
            let n = self.files_touched.len();
            seen.push(format!("{n} file{} touched", plural(n, "s")));
        }
        if c("commit") > 0 {
            seen.push(format!("{} commit{}", c("commit"), plural(c("commit"), "s")));
        }
        if c("push") > 0 {
            seen.push(format!("{} push{}", c("push"), plural(c("push"), "es")));
        }
        if c("unattributed") > 0 {
            seen.push(format!("{} unattributed change{}", c("unattributed"), plural(c("unattributed"), "s")));
        }
        let v = self.vitals();
        let head = format!(
            "watched {} for {mins}m — {}",
            self.name,
            if seen.is_empty() { "no activity".to_string() } else { seen.join(", ") }
        );
        let tail = if v.dirty > 0 {
            format!("now: {} dirty on {}", v.dirty, v.branch)
        } else {
            format!("now: clean on {}", v.branch)
        };
        format!("{head}\n{tail}")
    }
}

/// Which tailed Session claimed this commit — a captured hash that is a prefix
/// of it, or that it is a prefix of. First lane wins.
fn attribute(tailers: &IndexMap<String, Tailer>, sha: &str) -> Option<String> {
    tailers
        .iter()
        .find(|(_, t)| t.claimed_shas.iter().any(|c| sha.starts_with(c.as_str()) || c.starts_with(sha)))
        .map(|(sid, _)| sid.clone())
}

/// Has `interval` passed since `last`? Never-run is always due.
fn due(last: Option<Instant>, now: Instant, interval: StdDuration) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= interval)
}

/// `list.sort(key=len, reverse=True)`: by code-point length, longest first,
/// stable among equals.
fn sort_longest_first(v: &mut [String]) {
    v.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
}

fn plural(n: usize, suffix: &'static str) -> &'static str {
    if n != 1 { suffix } else { "" }
}

// ── private twins of Python's str and path helpers ─────────────────────────

/// Python's `str.splitlines()`: every line boundary Python's `str` knows
/// (`\n`, `\r`, `\r\n`, `\v`, `\f`, `\x1c`–`\x1e`, `\x85`, U+2028, U+2029),
/// terminators dropped, no empty line after a final one.
fn py_str_splitlines(s: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let end = match c {
            '\r' => {
                if let Some(&(_, '\n')) = it.peek() {
                    it.next();
                    i + 2
                } else {
                    i + 1
                }
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                i + c.len_utf8()
            }
            _ => continue,
        };
        lines.push(&s[start..i]);
        start = end;
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

/// Python's `str.strip()` whitespace (Unicode White_Space plus U+001C..U+001F).
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `os.path.basename`: everything after the last `/`.
fn py_basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// `os.path.expanduser` for `~` and `~/…` (twin of `universe`'s private one).
fn py_expanduser(p: &str) -> String {
    if !(p == "~" || p.starts_with("~/")) {
        return p.to_string();
    }
    #[allow(deprecated)]
    let home = match std::env::var_os("HOME") {
        Some(h) => h.to_string_lossy().into_owned(),
        None => match std::env::home_dir() {
            Some(h) => h.to_string_lossy().into_owned(),
            None => return p.to_string(),
        },
    };
    let joined = format!("{}{}", home.trim_end_matches('/'), &p[1..]);
    if joined.is_empty() { "/".to_string() } else { joined }
}

/// `os.path.abspath` (twin of `universe`'s private one).
fn py_abspath(p: &str) -> String {
    let joined = if p.starts_with('/') {
        p.to_string()
    } else {
        let cwd = std::env::current_dir().map(|c| logs::path_str(&c)).unwrap_or_else(|_| "/".into());
        if cwd.ends_with('/') { format!("{cwd}{p}") } else { format!("{cwd}/{p}") }
    };
    let initial = if joined.starts_with("//") && !joined.starts_with("///") { 2 } else { 1 };
    let mut parts: Vec<&str> = Vec::new();
    for comp in joined.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("{}{}", "/".repeat(initial), parts.join("/"))
}

/// Python's `repr(str)`, for the `{repo_arg!r}` in the error text (twin of
/// `universe`'s private one).
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c == ' ' || is_printable(c) => out.push(c),
            c => {
                let n = c as u32;
                if n < 0x100 {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// Approximation of Python's `str.isprintable` per character (see `handles`).
fn is_printable(c: char) -> bool {
    if c.is_control() {
        return false;
    }
    !matches!(c as u32,
        0x00A0 | 0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x1680
        | 0x180E | 0x2000..=0x200F | 0x2028..=0x202F | 0x205F..=0x2064
        | 0x2066..=0x206F | 0x3000 | 0xFEFF | 0xFFF9..=0xFFFB | 0xE000..=0xF8FF)
}

// ── difflib.SequenceMatcher, hand-ported ────────────────────────────────────

/// A hand port of CPython 3.14's `difflib.SequenceMatcher` as the Watch uses
/// it: `SequenceMatcher(None, a, b)` over two lists of lines, read through
/// `get_opcodes()` (ADR 0008 § the dependency mapping). No crate reproduces its
/// choices — which of several equally long matches wins, and the **autojunk**
/// heuristic that stops treating an element of `b` as matchable once it is
/// popular (more than 1% + 1 of a `b` of 200 or more) — and those choices are
/// what decide the added/removed blocks a Watch row shows.
///
/// `isjunk` is always None here, so `bjunk` is empty and CPython's two
/// junk-extension loops can never run; they are left out. Popular elements
/// are *not* junk: they are only missing from `b2j`, so the non-junk
/// extension still grows a match across them, exactly as CPython does.
mod seqmatch {
    use std::collections::{HashMap, HashSet};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Match {
        pub a: usize,
        pub b: usize,
        pub size: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Tag {
        Replace,
        Delete,
        Insert,
        Equal,
    }

    impl Tag {
        #[cfg(test)]
        pub fn name(self) -> &'static str {
            match self {
                Tag::Replace => "replace",
                Tag::Delete => "delete",
                Tag::Insert => "insert",
                Tag::Equal => "equal",
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Opcode {
        pub tag: Tag,
        pub i1: usize,
        pub i2: usize,
        pub j1: usize,
        pub j2: usize,
    }

    pub struct SequenceMatcher<'s> {
        a: &'s [&'s str],
        b: &'s [&'s str],
        /// element of b -> its indices in b, ascending (popular ones purged)
        b2j: HashMap<&'s str, Vec<usize>>,
    }

    impl<'s> SequenceMatcher<'s> {
        pub fn new(a: &'s [&'s str], b: &'s [&'s str]) -> Self {
            let mut m = SequenceMatcher { a, b, b2j: HashMap::new() };
            m.chain_b();
            m
        }

        /// `__chain_b`, with `autojunk=True` and no `isjunk`.
        fn chain_b(&mut self) {
            for (i, elt) in self.b.iter().enumerate() {
                self.b2j.entry(*elt).or_default().push(i);
            }
            let n = self.b.len();
            if n >= 200 {
                let ntest = n / 100 + 1;
                let popular: HashSet<&str> =
                    self.b2j.iter().filter(|(_, idxs)| idxs.len() > ntest).map(|(e, _)| *e).collect();
                for elt in popular {
                    self.b2j.remove(elt);
                }
            }
        }

        /// The longest matching block in `a[alo..ahi]` and `b[blo..bhi]`:
        /// of all maximal blocks, the one starting earliest in `a`, and of
        /// those the one starting earliest in `b`; `(alo, blo, 0)` if none.
        pub fn find_longest_match(&self, alo: usize, ahi: usize, blo: usize, bhi: usize) -> Match {
            let (a, b) = (self.a, self.b);
            let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0usize);
            // j2len[j] = length of longest junk-free match ending with a[i-1]
            // and b[j]
            let mut j2len: HashMap<usize, usize> = HashMap::new();
            for (i, elt) in a.iter().enumerate().take(ahi).skip(alo) {
                let mut newj2len: HashMap<usize, usize> = HashMap::new();
                if let Some(js) = self.b2j.get(elt) {
                    for &j in js {
                        if j < blo {
                            continue;
                        }
                        if j >= bhi {
                            break;
                        }
                        let k = j.checked_sub(1).and_then(|p| j2len.get(&p)).copied().unwrap_or(0) + 1;
                        newj2len.insert(j, k);
                        if k > bestsize {
                            besti = i + 1 - k;
                            bestj = j + 1 - k;
                            bestsize = k;
                        }
                    }
                }
                j2len = newj2len;
            }
            // Extend the best by non-junk elements on each end (every element
            // is non-junk here, popular ones included).
            while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
                besti -= 1;
                bestj -= 1;
                bestsize += 1;
            }
            while besti + bestsize < ahi && bestj + bestsize < bhi && a[besti + bestsize] == b[bestj + bestsize] {
                bestsize += 1;
            }
            Match { a: besti, b: bestj, size: bestsize }
        }

        /// Non-overlapping matching blocks, ascending, adjacent ones
        /// collapsed, ending with the `(len(a), len(b), 0)` sentinel.
        pub fn get_matching_blocks(&self) -> Vec<Match> {
            let (la, lb) = (self.a.len(), self.b.len());
            let mut queue = vec![(0, la, 0, lb)];
            let mut blocks = Vec::new();
            while let Some((alo, ahi, blo, bhi)) = queue.pop() {
                let x = self.find_longest_match(alo, ahi, blo, bhi);
                let (i, j, k) = (x.a, x.b, x.size);
                if k > 0 {
                    blocks.push(x);
                    if alo < i && blo < j {
                        queue.push((alo, i, blo, j));
                    }
                    if i + k < ahi && j + k < bhi {
                        queue.push((i + k, ahi, j + k, bhi));
                    }
                }
            }
            blocks.sort();
            let (mut i1, mut j1, mut k1) = (0, 0, 0);
            let mut non_adjacent = Vec::new();
            for m in blocks {
                if i1 + k1 == m.a && j1 + k1 == m.b {
                    k1 += m.size;
                } else {
                    if k1 > 0 {
                        non_adjacent.push(Match { a: i1, b: j1, size: k1 });
                    }
                    (i1, j1, k1) = (m.a, m.b, m.size);
                }
            }
            if k1 > 0 {
                non_adjacent.push(Match { a: i1, b: j1, size: k1 });
            }
            non_adjacent.push(Match { a: la, b: lb, size: 0 });
            non_adjacent
        }

        /// How to turn `a` into `b`: replace / delete / insert / equal ranges.
        pub fn get_opcodes(&self) -> Vec<Opcode> {
            let (mut i, mut j) = (0, 0);
            let mut answer = Vec::new();
            for m in self.get_matching_blocks() {
                let tag = if i < m.a && j < m.b {
                    Some(Tag::Replace)
                } else if i < m.a {
                    Some(Tag::Delete)
                } else if j < m.b {
                    Some(Tag::Insert)
                } else {
                    None
                };
                if let Some(tag) = tag {
                    answer.push(Opcode { tag, i1: i, i2: m.a, j1: j, j2: m.b });
                }
                i = m.a + m.size;
                j = m.b + m.size;
                if m.size > 0 {
                    answer.push(Opcode { tag: Tag::Equal, i1: m.a, i2: i, j1: m.b, j2: j });
                }
            }
            answer
        }
    }
}

#[cfg(test)]
mod tests {
    //! The hand-ported `SequenceMatcher` against CPython's own answers: the
    //! table (`tests/watchstream/seqmatch_cases.json`) is frozen: its
    //! generator ran CPython's `difflib` and retired with the Python build
    //! (ADR 0008 § the parity bar; recover it from git history).
    use super::seqmatch::SequenceMatcher;
    use super::{py_str_splitlines, GitWatcher};
    use serde_json::Value;

    const TABLE: &str = include_str!("../tests/watchstream/seqmatch_cases.json");

    #[test]
    fn the_matcher_answers_as_cpython_does() {
        let cases: Vec<Value> = serde_json::from_str(TABLE).unwrap();
        assert!(cases.len() >= 200, "{} cases", cases.len());
        for (n, case) in cases.iter().enumerate() {
            let old = case["old"].as_str().unwrap();
            let new = case["new"].as_str().unwrap();
            let a = py_str_splitlines(old);
            let b = py_str_splitlines(new);
            assert_eq!(a.len() as u64, case["la"].as_u64().unwrap(), "case {n}: splitlines(old)");
            assert_eq!(b.len() as u64, case["lb"].as_u64().unwrap(), "case {n}: splitlines(new)");
            let m = SequenceMatcher::new(&a, &b);
            let blocks: Vec<[usize; 3]> = m.get_matching_blocks().iter().map(|x| [x.a, x.b, x.size]).collect();
            let want: Vec<[usize; 3]> = serde_json::from_value(case["blocks"].clone()).unwrap();
            assert_eq!(blocks, want, "case {n}: matching blocks");
            let ops: Vec<(String, usize, usize, usize, usize)> = m
                .get_opcodes()
                .iter()
                .map(|o| (o.tag.name().to_string(), o.i1, o.i2, o.j1, o.j2))
                .collect();
            let want: Vec<(String, usize, usize, usize, usize)> =
                serde_json::from_value(case["opcodes"].clone()).unwrap();
            assert_eq!(ops, want, "case {n}: opcodes");
            let lm = m.find_longest_match(0, a.len(), 0, b.len());
            let want: [usize; 3] = serde_json::from_value(case["longest"].clone()).unwrap();
            assert_eq!([lm.a, lm.b, lm.size], want, "case {n}: find_longest_match");
            let (added, removed) = GitWatcher::line_diff(old, new);
            assert_eq!(added, case["added"].as_str().unwrap(), "case {n}: added");
            assert_eq!(removed, case["removed"].as_str().unwrap(), "case {n}: removed");
        }
    }
}
