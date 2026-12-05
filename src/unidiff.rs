//! Parse git's unified diff into located hunks. The one such parser. Port of
//! the retired Python build's `unidiff.py`.
//!
//! The **Attributed Diff** keeps the Watch's typography and takes git's
//! structure instead (ADR 0005 § two grammars), so it needs real hunks with
//! real line numbers.
//!
//! The **Watch** wants less (an added block and a removed block) but gets it
//! from here, flattened (`added_lines` / `removed_lines`), rather than from a
//! second reader of its own. `---` and `+++` are file headers *before* the
//! first hunk and ordinary rows inside one; one parser is one place for that
//! rule to be right.
//!
//! Every row carries the line number of the side it exists on: a context or
//! added row carries its **new**-file number, a removed row its **old**-file
//! number. One column, not two — the sign says which side you are reading.
//!
//! Nothing here reads a session log or makes a claim: this is git's own account
//! of the tree, and the only ground truth the diff view has.
//!
//! Rust notes for the reader: change kinds stay `&str` constants (not an enum)
//! because they are a shared vocabulary compared as text by the Watch
//! (`CommitFile.change`); a row's `sign` is a `char`, where Python used a
//! one-character `str`.

use std::sync::LazyLock;

use regex::Regex;

// `LazyLock` = a regex compiled once, on first use (Python's module-level `re.compile`).
static HUNK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").expect("valid regex")
});

/// Change kinds, shared with the Watch's CommitFile vocabulary.
pub const CREATE: &str = "create";
pub const MODIFY: &str = "modify";
pub const DELETE: &str = "delete";
pub const RENAME: &str = "rename";

/// One line of a hunk. `sign` is ' ' (context), '-' or '+'; `number` is the
/// line's own number on the side it exists on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub sign: char,
    pub text: String,
    pub number: i64,
}

impl Row {
    pub fn new(sign: char, text: impl Into<String>, number: i64) -> Self {
        Row { sign, text: text.into(), number }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: i64,
    pub new_start: i64,
    pub rows: Vec<Row>,
}

impl Hunk {
    pub fn new(old_start: i64, new_start: i64) -> Self {
        Hunk { old_start, new_start, rows: Vec::new() }
    }

    pub fn added(&self) -> Vec<String> {
        self.rows.iter().filter(|r| r.sign == '+').map(|r| r.text.clone()).collect()
    }

    pub fn removed(&self) -> Vec<String> {
        self.rows.iter().filter(|r| r.sign == '-').map(|r| r.text.clone()).collect()
    }

    /// The hunk's maximal consecutive same-sign blocks, as `('+'|'-', lines)`.
    ///
    /// A run is the unit attribution is decided on (ADR 0007). It has to be: an
    /// *added-only* line list is generally **not** contiguous in the text a
    /// session recorded — an Edit that inserts two lines around a kept one
    /// produces a hunk whose `+` rows are separated by context — whereas each
    /// maximal run of `+` rows *is* contiguous in the new file, and therefore
    /// contiguous inside the `new_string` that produced it.
    pub fn runs(&self) -> Vec<(char, Vec<String>)> {
        let mut out: Vec<(char, Vec<String>)> = Vec::new();
        let mut cur_sign: Option<char> = None;
        let mut cur: Vec<String> = Vec::new();
        for r in &self.rows {
            if r.sign == ' ' {
                if let Some(s) = cur_sign {
                    out.push((s, std::mem::take(&mut cur)));
                }
                cur_sign = None;
                cur.clear();
                continue;
            }
            if Some(r.sign) != cur_sign {
                if let Some(s) = cur_sign {
                    out.push((s, std::mem::take(&mut cur)));
                }
                cur_sign = Some(r.sign);
                cur.clear();
            }
            cur.push(r.text.clone());
        }
        if let Some(s) = cur_sign {
            out.push((s, cur));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub change: String,
    /// set for renames
    pub old_path: Option<String>,
    pub hunks: Vec<Hunk>,
    pub binary: bool,
}

impl FileDiff {
    /// A `modify` with no hunks, as Python's `FileDiff(path=...)` default.
    pub fn new(path: impl Into<String>) -> Self {
        FileDiff {
            path: path.into(),
            change: MODIFY.to_string(),
            old_path: None,
            hunks: Vec::new(),
            binary: false,
        }
    }

    /// Every added line of the file, in file order — the flat form the Watch
    /// projects into a `CommitFile`, hunk boundaries dropped.
    pub fn added_lines(&self) -> Vec<String> {
        self.hunks.iter().flat_map(|h| h.added()).collect()
    }

    pub fn removed_lines(&self) -> Vec<String> {
        self.hunks.iter().flat_map(|h| h.removed()).collect()
    }

    pub fn added(&self) -> usize {
        self.added_lines().len()
    }

    pub fn removed(&self) -> usize {
        self.removed_lines().len()
    }
}

// `\000`-`\377` is git's whole octal range: one byte, so never wider than 3
// digits and never above `\377`. Anything else falls to the single-char branch.
static ESCAPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\([0-3][0-7]{2}|.)").expect("valid regex"));

fn c_escape(tok: &str) -> Option<u8> {
    match tok {
        "n" => Some(b'\n'),
        "t" => Some(b'\t'),
        "r" => Some(b'\r'),
        "b" => Some(8),
        "f" => Some(12),
        "v" => Some(11),
        "a" => Some(7),
        _ => None,
    }
}

/// Python's `str.isspace` set, which is `char::is_whitespace` plus the
/// separators U+001C..U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's `str.splitlines()`: breaks at `\n`, `\r`, `\r\n` (one break),
/// `\v`, `\f`, `\x1c`-`\x1e`, `\x85`, U+2028 and U+2029, keeping no
/// terminator and no trailing empty piece. Rust's `str::lines` splits only on
/// `\n`, so a diff row holding one of the others would parse differently.
pub(crate) fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let is_break = matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        out.push(&s[start..i]);
        start = i + c.len_utf8();
        if c == '\r' {
            if let Some(&(_, '\n')) = it.peek() {
                it.next();
                start += 1;
            }
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// Undo git's C-quoting of a path holding non-ASCII or control bytes:
/// `"a/caf\303\251.txt"` -> `a/café.txt`. Not quoted, not touched.
///
/// This is the codebase's one reading of a path out of a diff header (ADR 0004
/// § the stream/UI boundary). The debris of a second reading is not cosmetic —
/// `diffview` joins the path onto the checkout to attribute the change, so a
/// quoted path matches nothing on disk.
///
/// Octal escapes are *bytes*, decoded as bytes and only then as UTF-8: a
/// two-byte character arrives as two escapes and must not be decoded one at a
/// time. (Rust: a `Vec<u8>` accumulator, then `from_utf8_lossy` = Python's
/// `decode("utf-8", "replace")`.)
fn unquote(p: &str) -> String {
    if p.chars().count() < 2 || !(p.starts_with('"') && p.ends_with('"')) {
        return p.to_string();
    }
    let body = &p[1..p.len() - 1];
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0;
    for m in ESCAPE_RE.captures_iter(body) {
        let whole = m.get(0).expect("group 0");
        out.extend_from_slice(&body.as_bytes()[pos..whole.start()]);
        let tok = m.get(1).expect("group 1").as_str();
        if tok.chars().count() == 3 {
            out.push(u8::from_str_radix(tok, 8).expect("three octal digits"));
        } else if let Some(b) = c_escape(tok) {
            out.push(b);
        } else {
            out.extend_from_slice(tok.as_bytes());
        }
        pos = whole.end();
    }
    out.extend_from_slice(&body.as_bytes()[pos..]);
    String::from_utf8_lossy(&out).into_owned()
}

/// One path *field* of a diff header — a `+++`/`---` side, or a rename line —
/// as the path it names. Three readings git makes necessary, in one place
/// (ADR 0004 § the stream/UI boundary):
///
/// - a **trailing tab** terminates the field when the name holds a space
///   (`+++ b/my file.txt\t`). It is git's delimiter, not part of the name, and
///   a name cannot hold a raw tab — git C-quotes instead — so stripping it is
///   exact rather than a guess;
/// - **C-quoting** is undone;
/// - git's `a/`/`b/` side prefix is dropped.
fn path_field(raw: &str, prefix: &str) -> String {
    let unq = unquote(raw.trim_end_matches('\t'));
    unq.strip_prefix(prefix).unwrap_or(&unq).to_string()
}

/// Byte index just past the closing quote of the C-quoted string at `s[0]`. The
/// closing quote is the first unescaped one, so a quoted name may hold `"` and
/// ` b/` without the a-side/b-side split guessing at them.
fn quoted_end(s: &str) -> usize {
    let mut it = s.char_indices();
    it.next(); // the opening quote
    while let Some((i, c)) = it.next() {
        if c == '\\' {
            it.next();
        } else if c == '"' {
            return i + 1;
        }
    }
    s.len()
}

/// `diff --git a/x b/x` -> `x`, the **a**-side: it is the only source for a
/// *deleted* file, whose `+++` is `/dev/null`. For every other change the
/// following `+++ b/x` is authoritative and overwrites it.
///
/// Provisional for one shape only — an *unquoted* path containing " b/", which
/// splits wrong here. git quotes nothing for a space, so that ambiguity is
/// git's format rather than this reading; a quoted path is exact, since its
/// closing quote ends the a-side.
fn git_header_path(line: &str) -> String {
    let rest = line["diff --git ".len()..].trim_matches(is_py_space);
    let a_side = if rest.starts_with('"') {
        unquote(&rest[..quoted_end(rest)])
    } else {
        // an unquoted a-side runs to the b-side, which is bare or quoted in turn
        let marker = [rest.find(" b/"), rest.find(" \"b/")]
            .into_iter()
            .flatten()
            .filter(|&i| i > 0)
            .min();
        match marker {
            Some(i) => rest[..i].to_string(),
            None => rest.to_string(),
        }
    };
    a_side.strip_prefix("a/").unwrap_or(&a_side).to_string()
}

/// Parse a hunk-header number. Python's `int()` is unbounded; git never emits
/// one past `i64`, so an overflow saturates rather than panics.
fn num(s: &str) -> i64 {
    s.parse().unwrap_or(i64::MAX)
}

/// Parse `git diff`/`git show` output. Unknown or malformed sections are
/// skipped rather than raised on: a diff we cannot read must degrade to "no
/// diff shown", never to a panic in front of a review.
pub fn parse(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    // `cur` is the index of the file being filled and `hunk` of its current
    // hunk: indices stand in for Python's aliased mutable references.
    let mut cur: Option<usize> = None;
    let mut hunk: Option<usize> = None;
    let (mut old_n, mut new_n) = (0i64, 0i64);

    for line in splitlines(text) {
        if line.starts_with("diff --git ") {
            files.push(FileDiff::new(git_header_path(line)));
            cur = Some(files.len() - 1);
            hunk = None;
            continue;
        }
        let Some(ci) = cur else { continue };
        let f = &mut files[ci];

        if line.starts_with("new file mode") {
            f.change = CREATE.to_string();
            continue;
        }
        if line.starts_with("deleted file mode") {
            f.change = DELETE.to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            f.change = RENAME.to_string();
            f.old_path = Some(path_field(rest, ""));
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            f.change = RENAME.to_string();
            f.path = path_field(rest, "");
            continue;
        }
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            f.binary = true;
            continue;
        }
        // `---`/`+++` are file headers only *before* the first hunk. Inside a
        // hunk body they are ordinary rows: deleting a line that reads `-- x`
        // emits `--- x`, and treating that as a header would silently swallow
        // it and rewrite the file's path from its content.
        if hunk.is_none() && line.starts_with("--- ") {
            continue;
        }
        if hunk.is_none() && line.starts_with("+++ ") {
            let p = &line[4..];
            if p != "/dev/null" {
                // authoritative path (see git_header_path)
                f.path = path_field(p, "b/");
            }
            continue;
        }

        if let Some(m) = HUNK_RE.captures(line) {
            old_n = num(&m[1]);
            new_n = num(&m[3]);
            f.hunks.push(Hunk::new(old_n, new_n));
            hunk = Some(f.hunks.len() - 1);
            continue;
        }
        let Some(hi) = hunk else { continue };
        let h = &mut f.hunks[hi];

        if line.starts_with('\\') {
            // "\ No newline at end of file"
            continue;
        }
        if line.is_empty() {
            h.rows.push(Row::new(' ', "", new_n));
            old_n += 1;
            new_n += 1;
        } else if let Some(t) = line.strip_prefix(' ') {
            h.rows.push(Row::new(' ', t, new_n));
            old_n += 1;
            new_n += 1;
        } else if let Some(t) = line.strip_prefix('-') {
            h.rows.push(Row::new('-', t, old_n));
            old_n += 1;
        } else if let Some(t) = line.strip_prefix('+') {
            h.rows.push(Row::new('+', t, new_n));
            new_n += 1;
        }
        // anything else (index lines, mode changes, --stat trailers) is not a row
    }

    files
        .into_iter()
        .filter(|f| !f.hunks.is_empty() || f.binary || f.change != MODIFY)
        .collect()
}

/// A brand-new file as a diff. `git diff HEAD` says nothing about untracked
/// files, but the inbox counts them as **Active Work**, so the view has to show
/// them: one hunk, every line added, numbered from 1.
pub fn untracked_filediff(path: &str, content: &str) -> FileDiff {
    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop(); // a trailing newline is not a last line
    }
    let mut h = Hunk::new(0, 1);
    h.rows = lines
        .iter()
        .enumerate()
        .map(|(i, ln)| Row::new('+', *ln, i as i64 + 1))
        .collect();
    let mut fd = FileDiff::new(path);
    fd.change = CREATE.to_string();
    if !h.rows.is_empty() {
        fd.hunks = vec![h];
    }
    fd
}
