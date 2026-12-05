//! The shared diff body-row renderer: one home for the row shape.
//! Port of the retired Python build's `diffrows.py`.
//!
//! Two surfaces render changed code — the **Watch**'s live feed and the
//! **Attributed Diff** (`standup <repo> diff`). They disagree about almost
//! everything else (one animates, one paginates; one gutters by session lane,
//! one by line number) but they must agree, exactly, about what a changed line
//! *looks like*. That agreement lives here.
//!
//! Three rules are implemented once, in [`sign_rows`]:
//!
//! - **the three channels** — the gutter says *what changed* (`+` / `−`), the
//!   code colors say *what it is* (syntax, foreground-only), and a removed
//!   row's surface says *what changed* a second time (ADR 0004 § the
//!   removed-row field). Redundant by construction, so nothing lives in color
//!   alone;
//! - **the wash's bounds** (same section) — it spans the sign column to
//!   `width`, because a block is only findable if it is a rectangle and a
//!   diff's line lengths are ragged; and it never reaches the caller's gutter,
//!   whose identity hue needs clean surface. It has no other background to
//!   yield to: the Watch's selection lives in the lane, not on the body
//!   (ADR 0004 § selection in the lane);
//! - **fold, don't clip** (ADR 0004 § fold, don't clip) — a body line is the
//!   changed code itself, so it continues onto further rows rather than
//!   vanishing off the right edge. Continuation rows carry a faint `↳` where
//!   the sign would be.
//!
//! UI-free by construction (no ratatui here), which is what lets the static
//! view use it without an app running — the boundary of ADR 0004 § the
//! stream/UI boundary, applied to rendering rather than to the event stream.
//!
//! ## What is Rust-only here
//!
//! Python leans on rich's `Text` (styled text with index spans, word wrap
//! against terminal cells) and on pygments. Neither exists in Rust, so this
//! module, as the first view module that needs them, owns:
//!
//! - [`Text`] / [`TextSpan`] — a twin of rich's `Text`, ported method by method
//!   for what the diff surfaces call (`append`, `stylize`, `split`, `divide`,
//!   `wrap` with `fold` overflow, `truncate`, tab expansion), with rich's cell
//!   measurement ([`cell_len`]) and its Unicode 17 width table;
//! - the **lexer decision**: whether a block is highlighted is pygments'
//!   decision, made from pygments' own filename-glob table (embedded below)
//!   and the same text round-trip check Python does. That decision changes
//!   *text*, not only colour — rich gives a highlighted line `justify="left"`,
//!   so its folded rows are space-padded to the fold width — which is why it
//!   must match Python exactly for `NO_COLOR` output to be byte-identical;
//! - the **token colours**, which are allowed to differ (ADR 0008 §
//!   accepted costs): `syntect` tokenises, its scopes map onto a fixed set of
//!   [`TokenRole`]s, and each role takes pygments monokai's colour for the
//!   matching token type (table on [`TokenRole`]).
//!
//! Colour downgrade (truecolor → 256 → 16, rich's `Color.downgrade`) is not
//! here: rendering to ANSI happens in `diffview` (`_to_ansi`), not in this
//! module. [`Text::segments`] hands it the styled runs to render.

use std::sync::OnceLock;

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

use crate::theme::{Color, Span, Style, Theme};

/// Per-token, foreground-only; a licensed third system.
pub const SYNTAX_THEME: &str = "monokai";
/// Rows one wrapped body line may occupy; the rest is counted.
pub const WRAP_ROWS: usize = 40;

pub const SIGN_ADDED: &str = "+";
/// U+2212, not a hyphen: it is a glyph, not a lexeme.
pub const SIGN_REMOVED: &str = "−";
pub const SIGN_FOLD: &str = "↳";

// ── rich's Text, ported ─────────────────────────────────────────────────────

/// A marked-up region of a [`Text`]: `start..end` in *characters* (Python
/// code points), never bytes. rich's `Span`; named apart from
/// [`theme::Span`](crate::theme::Span), which is a run of text, not a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextSpan {
    pub start: usize,
    pub end: usize,
    pub style: Style,
}

impl TextSpan {
    pub fn new(start: usize, end: usize, style: Style) -> TextSpan {
        TextSpan { start, end, style }
    }
}

/// rich's justify methods, as far as the diff surfaces reach them: `None` on a
/// [`Text`] is rich's unset (read as `"default"`), and `Left` is what a
/// highlighted line carries — the reason its folded rows are space-padded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Justify {
    Default,
    Left,
}

/// rich's overflow methods, less `"ignore"`, which no caller uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Overflow {
    Fold,
    Crop,
    Ellipsis,
}

/// rich's `Text`: a string, a base style, and styled character ranges.
/// Every index is a character index, as in Python.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Text {
    plain: String,
    /// The base style (rich `Text.style`); null is rich's `""`.
    pub style: Style,
    pub spans: Vec<TextSpan>,
    pub justify: Option<Justify>,
}

/// rich's `strip_control_codes`: bell, backspace, vertical tab, form feed and
/// carriage return are removed from any text a `Text` takes in.
fn strip_control_codes(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(*c as u32, 7 | 8 | 11 | 12 | 13))
        .collect()
}

/// Python `str.isspace` (Unicode White_Space plus the U+001C..U+001F
/// separators), which is also what `re`'s `\s` matches on `str`.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The byte offset of character `ci` in `s` (its length past the end).
fn byte_at(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

/// `s[start:end]` by characters, both bounds clamped as Python slicing does
/// for non-negative indices.
fn char_slice(s: &str, start: usize, end: usize) -> &str {
    if end <= start {
        return "";
    }
    let b0 = byte_at(s, start);
    let b1 = byte_at(s, end);
    &s[b0..b1.max(b0)]
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

impl Text {
    /// `Text(text, style=style)`.
    pub fn new(text: &str, style: Style) -> Text {
        Text {
            plain: strip_control_codes(text),
            style,
            spans: Vec::new(),
            justify: None,
        }
    }

    /// `Text(text)` — unstyled.
    pub fn plain_text(text: &str) -> Text {
        Text::new(text, Style::null())
    }

    pub fn plain(&self) -> &str {
        &self.plain
    }

    /// `len(text)` — characters, not bytes.
    pub fn len(&self) -> usize {
        char_len(&self.plain)
    }

    pub fn is_empty(&self) -> bool {
        self.plain.is_empty()
    }

    /// The terminal cells this text occupies (rich `cell_len`).
    pub fn cell_len(&self) -> usize {
        cell_len(&self.plain)
    }

    /// The `plain` setter: control codes stripped, and spans trimmed when the
    /// text got shorter.
    pub fn set_plain(&mut self, new_text: &str) {
        if new_text != self.plain {
            let old_length = self.len();
            self.plain = strip_control_codes(new_text);
            if old_length > self.len() {
                self.trim_spans();
            }
        }
    }

    fn trim_spans(&mut self) {
        let max_offset = self.len();
        self.spans = self
            .spans
            .iter()
            .filter(|s| s.start < max_offset)
            .map(|s| {
                if s.end < max_offset {
                    *s
                } else {
                    TextSpan::new(s.start, max_offset.min(s.end), s.style)
                }
            })
            .collect();
    }

    /// `append(text, style)`; a null style adds no span, as rich's falsy one.
    pub fn append(&mut self, text: &str, style: Style) -> &mut Text {
        if !text.is_empty() {
            let sanitized = strip_control_codes(text);
            let offset = self.len();
            let n = char_len(&sanitized);
            if !style.is_null() {
                self.spans.push(TextSpan::new(offset, offset + n, style));
            }
            self.plain.push_str(&sanitized);
        }
        self
    }

    /// `append_text(other)` — its base style becomes a span over it.
    pub fn append_text(&mut self, text: &Text) -> &mut Text {
        let offset = self.len();
        if !text.style.is_null() {
            self.spans
                .push(TextSpan::new(offset, offset + text.len(), text.style));
        }
        self.plain.push_str(&text.plain);
        self.spans.extend(
            text.spans
                .iter()
                .map(|s| TextSpan::new(s.start + offset, s.end + offset, s.style)),
        );
        self
    }

    /// `stylize(style, start, end)`, negative indices from the end as Python.
    pub fn stylize(&mut self, style: Style, start: i64, end: Option<i64>) {
        if style.is_null() {
            return;
        }
        let length = self.len() as i64;
        let start = if start < 0 { length + start } else { start };
        let mut end = end.unwrap_or(length);
        if end < 0 {
            end += length;
        }
        if start >= length || end <= start {
            return;
        }
        self.spans
            .push(TextSpan::new(start as usize, length.min(end) as usize, style));
    }

    /// `divide(offsets)` — new texts between the offsets, each keeping the
    /// base style and justify, spans cut at the boundaries.
    pub fn divide(&self, offsets: &[usize]) -> Vec<Text> {
        if offsets.is_empty() {
            return vec![self.clone()];
        }
        let text_length = self.len();
        let mut bounds = Vec::with_capacity(offsets.len() + 2);
        bounds.push(0);
        bounds.extend_from_slice(offsets);
        bounds.push(text_length);
        let ranges: Vec<(usize, usize)> = bounds.windows(2).map(|w| (w[0], w[1])).collect();
        let mut lines: Vec<Text> = ranges
            .iter()
            .map(|&(s, e)| {
                let mut t = Text::new(char_slice(&self.plain, s, e), self.style);
                t.justify = self.justify;
                t
            })
            .collect();
        // rich bisects for the first and last line a span touches; every line
        // outside that range fails the `new_end > new_start` test below anyway
        for span in &self.spans {
            for (line, &(ls, le)) in lines.iter_mut().zip(&ranges) {
                let (ss, se, ls, le) = (span.start as i64, span.end as i64, ls as i64, le as i64);
                let new_start = 0.max(ss - ls);
                let new_end = (se - ls).min(le - ls);
                if new_end > new_start {
                    line.spans
                        .push(TextSpan::new(new_start as usize, new_end as usize, span.style));
                }
            }
        }
        lines
    }

    /// `split(separator, include_separator=…, allow_blank=…)`.
    pub fn split(&self, separator: char, include_separator: bool, allow_blank: bool) -> Vec<Text> {
        if !self.plain.contains(separator) {
            return vec![self.clone()];
        }
        let hits: Vec<usize> = self
            .plain
            .chars()
            .enumerate()
            .filter(|(_, c)| *c == separator)
            .map(|(i, _)| i)
            .collect();
        let mut lines = if include_separator {
            let ends: Vec<usize> = hits.iter().map(|i| i + 1).collect();
            self.divide(&ends)
        } else {
            let flat: Vec<usize> = hits.iter().flat_map(|&i| [i, i + 1]).collect();
            let sep = separator.to_string();
            self.divide(&flat)
                .into_iter()
                .filter(|l| l.plain != sep)
                .collect()
        };
        if !allow_blank && self.plain.ends_with(separator) {
            lines.pop();
        }
        lines
    }

    /// `right_crop(amount)` — drop characters from the end. Every caller
    /// passes `amount >= 1` (rich's `plain[:-0]` would empty the text).
    pub fn right_crop(&mut self, amount: usize) {
        let max_offset = self.len().saturating_sub(amount);
        self.spans = self
            .spans
            .iter()
            .filter(|s| s.start < max_offset)
            .map(|s| {
                if s.end < max_offset {
                    *s
                } else {
                    TextSpan::new(s.start, max_offset.min(s.end), s.style)
                }
            })
            .collect();
        let keep = byte_at(&self.plain, max_offset);
        self.plain.truncate(keep);
    }

    /// `rstrip_end(size)` — trailing whitespace beyond `size` goes. rich
    /// compares a character count against a cell size here; so does this.
    pub fn rstrip_end(&mut self, size: i64) {
        let text_length = self.len() as i64;
        if text_length > size {
            let excess = text_length - size;
            let ws = self.plain.chars().rev().take_while(|c| py_isspace(*c)).count() as i64;
            if ws > 0 {
                self.right_crop(ws.min(excess) as usize);
            }
        }
    }

    /// `extend_style(spaces)` — spaces that carry the last character's spans.
    pub fn extend_style(&mut self, spaces: usize) {
        if spaces == 0 {
            return;
        }
        let pad = " ".repeat(spaces);
        if self.spans.is_empty() {
            let new_plain = format!("{}{}", self.plain, pad);
            self.set_plain(&new_plain);
            return;
        }
        let end_offset = self.len();
        for s in self.spans.iter_mut() {
            if s.end >= end_offset {
                s.end += spaces;
            }
        }
        self.plain.push_str(&pad);
    }

    /// `Text("").join(lines)`.
    fn join(lines: &[Text]) -> Text {
        let mut out = Text::default();
        for t in lines {
            out.append_text(t);
        }
        out
    }

    /// `expand_tabs(tab_size)` — tabs to spaces, to the next tab stop.
    pub fn expand_tabs(&mut self, tab_size: usize) {
        if !self.plain.contains('\t') {
            return;
        }
        let mut new_text: Vec<Text> = Vec::new();
        for line in self.split('\n', true, false) {
            if !line.plain.contains('\t') {
                new_text.push(line);
                continue;
            }
            let mut cell_position = 0usize;
            for mut part in line.split('\t', true, false) {
                if part.plain.ends_with('\t') {
                    part.plain.pop();
                    part.plain.push(' ');
                    cell_position += part.cell_len();
                    let tab_remainder = cell_position % tab_size;
                    if tab_remainder != 0 {
                        let spaces = tab_size - tab_remainder;
                        part.extend_style(spaces);
                        cell_position += spaces;
                    }
                } else {
                    cell_position += part.cell_len();
                }
                new_text.push(part);
            }
        }
        let result = Text::join(&new_text);
        self.plain = result.plain;
        self.spans = result.spans;
    }

    /// `truncate(max_width, overflow=…, pad=…)`.
    pub fn truncate(&mut self, max_width: i64, overflow: Overflow, pad: bool) {
        let length = self.cell_len() as i64;
        if length > max_width {
            let new_plain = match overflow {
                Overflow::Ellipsis => set_cell_size(&self.plain, max_width - 1) + "…",
                Overflow::Fold | Overflow::Crop => set_cell_size(&self.plain, max_width),
            };
            self.set_plain(&new_plain);
        }
        if pad && length < max_width {
            self.plain.push_str(&" ".repeat((max_width - length) as usize));
        }
    }

    /// `wrap(console, width, overflow=…)` — word-aware, folding a word only
    /// when it is longer than a row. Tabs expand at 8, rich's default here.
    /// A `Left`-justified text pads every row to `width`; one with no justify
    /// does not.
    pub fn wrap(&self, width: i64, overflow: Overflow) -> Vec<Text> {
        let mut lines = Vec::new();
        for mut line in self.split('\n', false, true) {
            if line.plain.contains('\t') {
                line.expand_tabs(8);
            }
            let offsets = divide_line(&line.plain, width, overflow == Overflow::Fold);
            let mut new_lines = line.divide(&offsets);
            for l in new_lines.iter_mut() {
                l.rstrip_end(width);
            }
            if self.justify == Some(Justify::Left) {
                for l in new_lines.iter_mut() {
                    l.truncate(width, overflow, true);
                }
            }
            for l in new_lines.iter_mut() {
                l.truncate(width, overflow, false);
            }
            lines.extend(new_lines);
        }
        lines
    }

    /// The styled runs one console line paints, in order: rich's
    /// `Text.render` after the console's join (the base style applies under
    /// every span, spans combine in the order they were added). Empty runs are
    /// skipped. No wrapping and no colour-depth downgrade happen here.
    pub fn segments(&self) -> Vec<Span> {
        let length = self.len();
        // (offset, leaving, style id); id 0 is the base style
        let mut marks: Vec<(usize, bool, usize)> = Vec::with_capacity(self.spans.len() * 2 + 2);
        marks.push((0, false, 0));
        for (i, s) in self.spans.iter().enumerate() {
            marks.push((s.start, false, i + 1));
        }
        for (i, s) in self.spans.iter().enumerate() {
            marks.push((s.end, true, i + 1));
        }
        marks.push((length, true, 0));
        marks.sort_by_key(|m| (m.0, m.1)); // stable, as Python's sort
        let style_of = |id: usize| if id == 0 { self.style } else { self.spans[id - 1].style };
        let chars: Vec<char> = self.plain.chars().collect();
        let mut stack: Vec<usize> = Vec::new();
        let mut out = Vec::new();
        for w in marks.windows(2) {
            let (offset, leaving, id) = w[0];
            let next = w[1].0;
            if leaving {
                if let Some(p) = stack.iter().position(|x| *x == id) {
                    stack.remove(p);
                }
            } else {
                stack.push(id);
            }
            if next > offset {
                let mut ids = stack.clone();
                ids.sort();
                let style = ids
                    .iter()
                    .fold(Style::null(), |acc, id| acc.combine(&style_of(*id)));
                let text: String = chars[offset..next].iter().collect();
                out.push(Span::new(text, style));
            }
        }
        out
    }
}

// ── rich's cell measurement (rich.cells, rich._wrap) ────────────────────────

/// rich's `_SINGLE_CELL_UNICODE_RANGES`: the fast path's one-cell set.
fn is_single_cell(c: char) -> bool {
    matches!(c as u32, 0x20..=0x7E | 0xA0..=0xAC | 0xAE..=0x2FF | 0x370..=0x482
        | 0x2500..=0x25FC | 0x2800..=0x28FF)
}

/// `get_character_cell_size` against the latest table (rich's `"auto"`
/// resolves to it unless `UNICODE_VERSION` is set; that variable is not read).
fn char_cell_size(c: char) -> usize {
    let cp = c as u32;
    if (cp != 0 && cp < 32) || (0x7F..0xA0).contains(&cp) {
        return 0;
    }
    let last = CELL_WIDTHS[CELL_WIDTHS.len() - 1];
    if cp > last.1 {
        return 1;
    }
    match CELL_WIDTHS.binary_search_by(|&(start, end, _)| {
        if cp < start {
            std::cmp::Ordering::Greater
        } else if cp > end {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        Ok(i) => CELL_WIDTHS[i].2 as usize,
        Err(_) => 1,
    }
}

fn narrow_to_wide(c: char) -> bool {
    NARROW_TO_WIDE.binary_search(&(c as u32)).is_ok()
}

const ZWJ: char = '\u{200d}';
const VS16: char = '\u{fe0f}';

/// rich `cell_len`: the terminal cells a string occupies — wide glyphs count
/// two, control and combining characters zero, a ZWJ sequence as its parts,
/// and VS16 widens the narrow emoji-capable glyph before it.
pub fn cell_len(text: &str) -> usize {
    if text.chars().all(is_single_cell) {
        return char_len(text);
    }
    if !text.contains(ZWJ) && !text.contains(VS16) {
        return text.chars().map(char_cell_size).sum();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut total = 0usize;
    let mut last_measured: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == ZWJ {
            index += 1; // a ZWJ swallows the character it joins
        } else if c == VS16 {
            if let Some(l) = last_measured {
                total += narrow_to_wide(l) as usize;
                last_measured = None;
            }
        } else {
            let w = char_cell_size(c);
            if w != 0 {
                last_measured = Some(c);
                total += w;
            }
        }
        index += 1;
    }
    total
}

/// rich `split_graphemes`: (start, end, cells) per grapheme, plus the total.
fn split_graphemes(chars: &[char]) -> (Vec<(usize, usize, usize)>, usize) {
    let n = chars.len();
    let mut index = 0usize;
    let mut last_measured: Option<char> = None;
    let mut total = 0usize;
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    while index < n {
        let c = chars[index];
        if c == ZWJ || c == VS16 {
            if spans.is_empty() {
                spans.push((index, index + 1, 0));
                index += 1;
                continue;
            }
            if c == ZWJ {
                index += if index < n - 1 { 2 } else { 1 };
                let last = spans.len() - 1;
                spans[last].1 = index;
            } else {
                index += 1;
                let last = spans.len() - 1;
                if let Some(l) = last_measured {
                    if narrow_to_wide(l) {
                        last_measured = None;
                        spans[last].2 += 1;
                        total += 1;
                    }
                }
                spans[last].1 = index;
            }
            continue;
        }
        let w = char_cell_size(c);
        if w != 0 {
            last_measured = Some(c);
            spans.push((index, index + 1, w));
            total += w;
        } else if let Some(last) = spans.last_mut() {
            last.1 = index + 1;
        } else {
            spans.push((index, index + 1, 0));
        }
        index += 1;
    }
    (spans, total)
}

/// rich `_split_text`: cut at a cell position; a wide glyph straddling the
/// cut becomes a space on each side.
fn split_text_cells(text: &str, cell_position: i64) -> (String, String) {
    if cell_position <= 0 {
        return (String::new(), text.to_string());
    }
    let chars: Vec<char> = text.chars().collect();
    let slice = |a: usize, b: usize| -> String { chars[a.min(chars.len())..b.min(chars.len())].iter().collect() };
    let (spans, cell_length) = split_graphemes(&chars);
    let cell_position = cell_position as usize;
    // Python: int((cell_position / cell_length) * len(spans))
    let mut offset = ((cell_position as f64 / cell_length as f64) * spans.len() as f64) as usize;
    let mut left_size: usize = spans[..offset.min(spans.len())].iter().map(|s| s.2).sum();
    loop {
        if left_size == cell_position {
            if offset >= spans.len() {
                return (text.to_string(), String::new());
            }
            let split = spans[offset].0;
            return (slice(0, split), slice(split, chars.len()));
        }
        if left_size < cell_position {
            let (start, end, size) = spans[offset];
            if left_size + size > cell_position {
                return (slice(0, start) + " ", " ".to_string() + &slice(end, chars.len()));
            }
            offset += 1;
            left_size += size;
        } else {
            let (start, end, size) = spans[offset - 1];
            if left_size - size < cell_position {
                return (slice(0, start) + " ", " ".to_string() + &slice(end, chars.len()));
            }
            offset -= 1;
            left_size -= size;
        }
    }
}

/// Python `text[:n]` for any int `n` (negative counts from the end).
fn py_prefix(text: &str, n: i64) -> String {
    let len = char_len(text) as i64;
    let stop = if n < 0 { (len + n).max(0) } else { n.min(len) };
    text.chars().take(stop as usize).collect()
}

/// rich `set_cell_size`: crop or space-pad to exactly `total` cells.
pub fn set_cell_size(text: &str, total: i64) -> String {
    if text.chars().all(is_single_cell) {
        let size = char_len(text) as i64;
        if size < total {
            return format!("{}{}", text, " ".repeat((total - size) as usize));
        }
        return py_prefix(text, total);
    }
    if total <= 0 {
        return String::new();
    }
    let cell_size = cell_len(text) as i64;
    if cell_size == total {
        return text.to_string();
    }
    if cell_size < total {
        return format!("{}{}", text, " ".repeat((total - cell_size) as usize));
    }
    split_text_cells(text, total).0
}

/// rich `chop_cells`: lines of at most `width` cells, graphemes intact.
/// `width` 0 is the `range()` error rich raises on an all-narrow string.
pub fn chop_cells(text: &str, width: i64) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.iter().all(|c| is_single_cell(*c)) {
        assert!(width != 0, "range() arg 3 must not be zero");
        if width < 0 {
            return Vec::new();
        }
        return chars.chunks(width as usize).map(|c| c.iter().collect()).collect();
    }
    let (spans, _) = split_graphemes(&chars);
    let mut line_size: i64 = 0;
    let mut lines = Vec::new();
    let mut line_offset = 0usize;
    for (start, _end, cell_size) in spans {
        if line_size + cell_size as i64 > width {
            lines.push(chars[line_offset..start].iter().collect());
            line_offset = start;
            line_size = 0;
        }
        line_size += cell_size as i64;
    }
    if line_size != 0 {
        lines.push(chars[line_offset..].iter().collect());
    }
    lines
}

/// rich `_wrap.words`: `\s*\S+\s*` matched from each word's end, as
/// (start, end, word) in characters.
fn words(chars: &[char]) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let mut i = pos;
        while i < chars.len() && py_isspace(chars[i]) {
            i += 1;
        }
        if i >= chars.len() {
            return out;
        }
        while i < chars.len() && !py_isspace(chars[i]) {
            i += 1;
        }
        while i < chars.len() && py_isspace(chars[i]) {
            i += 1;
        }
        out.push((pos, i, chars[pos..i].iter().collect()));
        pos = i;
    }
}

/// rich `divide_line`: the character offsets a line breaks at to fit `width`
/// cells; a word longer than a row is folded across rows when `fold`.
pub fn divide_line(text: &str, width: i64, fold: bool) -> Vec<usize> {
    let chars: Vec<char> = text.chars().collect();
    let mut breaks = Vec::new();
    let mut cell_offset: i64 = 0;
    for (start, _end, word) in words(&chars) {
        let word_length = cell_len(word.trim_end_matches(py_isspace)) as i64;
        let remaining_space = width - cell_offset;
        if remaining_space >= word_length {
            cell_offset += cell_len(&word) as i64;
        } else if word_length > width {
            if fold {
                let folded = chop_cells(&word, width);
                let mut start = start;
                let n = folded.len();
                for (i, line) in folded.iter().enumerate() {
                    if start != 0 {
                        breaks.push(start);
                    }
                    if i + 1 == n {
                        cell_offset = cell_len(line) as i64;
                    } else {
                        start += char_len(line);
                    }
                }
            } else {
                if start != 0 {
                    breaks.push(start);
                }
                cell_offset = cell_len(&word) as i64;
            }
        } else if cell_offset != 0 && start != 0 {
            breaks.push(start);
            cell_offset = cell_len(&word) as i64;
        }
    }
    breaks
}

// ── syntax: pygments' decision, syntect's colours ───────────────────────────

/// The fixed set of token roles syntect scopes map onto, each painted in
/// pygments monokai's colour for the matching token type (ADR 0008 § accepted costs):
///
/// | role | monokai token | colour |
/// | --- | --- | --- |
/// | `Text` | `Token`, `Name`, `Punctuation` | `#f8f8f2` |
/// | `Comment` | `Comment` | `#959077` |
/// | `Keyword` | `Keyword`, `Keyword.Constant` | `#66d9ef` |
/// | `Namespace` | `Keyword.Namespace` | `#ff4689` |
/// | `Operator` | `Operator` | `#ff4689` |
/// | `Name` | `Name.Function/Class/Decorator/Attribute` | `#a6e22e` |
/// | `Constant` | `Name.Constant` | `#66d9ef` |
/// | `Tag` | `Name.Tag` | `#ff4689` |
/// | `Literal` | `Literal` | `#ae81ff` |
/// | `Number` | `Literal.Number` | `#ae81ff` |
/// | `String` | `Literal.String` | `#e6db74` |
/// | `Escape` | `Literal.String.Escape` | `#ae81ff` |
/// | `Deleted` | `Generic.Deleted` | `#ff4689` |
/// | `Inserted` | `Generic.Inserted` | `#a6e22e` |
/// | `Emph` | `Generic.Emph` | `#f8f8f2` italic |
/// | `Strong` | `Generic.Strong` | `#f8f8f2` bold |
/// | `Error` | `Error` | `#ed007e` (its page background stripped) |
///
/// The scope rules (first hit wins, scopes read innermost-out; a scope no
/// rule names — `punctuation.*`, `meta.*` — defers to the scope around it, so
/// a string's quotes are string and a comment's `#` is comment):
///
/// | scope prefix | role |
/// | --- | --- |
/// | `comment` | `Comment` |
/// | `constant.character.escape` | `Escape` |
/// | `string` | `String` |
/// | `constant.numeric` | `Number` |
/// | `constant.language` | `Keyword` |
/// | `constant` | `Literal` |
/// | `keyword.operator` | `Operator` |
/// | `keyword.control.import`, `keyword.control.from`, `keyword.other.import` | `Namespace` |
/// | `keyword`, `storage` | `Keyword` |
/// | `entity.name.tag` | `Tag` |
/// | `entity.name`, `entity.other.inherited-class`, `entity.other.attribute-name` | `Name` |
/// | `support.constant` | `Constant` |
/// | `support`, `variable` | `Text` |
/// | `markup.deleted` / `markup.inserted` / `markup.italic` / `markup.bold` | `Deleted` / `Inserted` / `Emph` / `Strong` |
/// | `invalid` | `Error` |
/// | (nothing matched) | `Text` |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenRole {
    Text,
    Comment,
    Keyword,
    Namespace,
    Operator,
    Name,
    Constant,
    Tag,
    Literal,
    Number,
    String,
    Escape,
    Deleted,
    Inserted,
    Emph,
    Strong,
    Error,
}

/// monokai's page background, which every token style carries in rich and
/// [`token_style`] strips.
const MONOKAI_PAGE: Color = Color::Rgb(0x27, 0x28, 0x22);

impl TokenRole {
    /// (hex, bold, italic) — the monokai entry this role stands for.
    fn monokai(self) -> (&'static str, bool, bool) {
        match self {
            TokenRole::Text => ("#f8f8f2", false, false),
            TokenRole::Comment => ("#959077", false, false),
            TokenRole::Keyword | TokenRole::Constant => ("#66d9ef", false, false),
            TokenRole::Namespace
            | TokenRole::Operator
            | TokenRole::Tag
            | TokenRole::Deleted => ("#ff4689", false, false),
            TokenRole::Name | TokenRole::Inserted => ("#a6e22e", false, false),
            TokenRole::Literal | TokenRole::Number | TokenRole::Escape => {
                ("#ae81ff", false, false)
            }
            TokenRole::String => ("#e6db74", false, false),
            TokenRole::Emph => ("#f8f8f2", false, true),
            TokenRole::Strong => ("#f8f8f2", true, false),
            TokenRole::Error => ("#ed007e", false, false),
        }
    }

    /// The style rich's `PygmentsSyntaxTheme.get_style_for_token` builds for
    /// this role: colour, the page background, and explicit attributes.
    pub fn theme_style(self) -> Style {
        let (hex, bold, italic) = self.monokai();
        Style {
            color: Color::parse(hex),
            bgcolor: Some(MONOKAI_PAGE),
            bold: Some(bold),
            italic: Some(italic),
            underline: Some(false),
            ..Style::default()
        }
    }
}

const SCOPE_RULES: [(&str, TokenRole); 26] = [
    ("comment", TokenRole::Comment),
    ("constant.character.escape", TokenRole::Escape),
    ("string", TokenRole::String),
    ("constant.numeric", TokenRole::Number),
    ("constant.language", TokenRole::Keyword),
    ("constant", TokenRole::Literal),
    ("keyword.operator", TokenRole::Operator),
    ("keyword.control.import", TokenRole::Namespace),
    ("keyword.control.from", TokenRole::Namespace),
    ("keyword.other.import", TokenRole::Namespace),
    ("keyword", TokenRole::Keyword),
    ("storage", TokenRole::Keyword),
    ("entity.name.tag", TokenRole::Tag),
    ("entity.name", TokenRole::Name),
    ("entity.other.inherited-class", TokenRole::Name),
    ("entity.other.attribute-name", TokenRole::Name),
    ("support.constant", TokenRole::Constant),
    ("support", TokenRole::Text),
    ("variable", TokenRole::Text),
    ("markup.deleted", TokenRole::Deleted),
    ("markup.inserted", TokenRole::Inserted),
    ("markup.italic", TokenRole::Emph),
    ("markup.bold", TokenRole::Strong),
    ("invalid", TokenRole::Error),
    // two extra spellings some grammars use for the same tokens
    ("keyword.control.export", TokenRole::Namespace),
    ("storage.modifier.import", TokenRole::Namespace),
];

fn scope_rules() -> &'static [(Scope, TokenRole)] {
    static RULES: OnceLock<Vec<(Scope, TokenRole)>> = OnceLock::new();
    RULES.get_or_init(|| {
        // most specific first, so `storage.modifier.import` beats `storage`
        let mut rules: Vec<(&str, TokenRole)> = SCOPE_RULES.to_vec();
        rules.sort_by_key(|(s, _)| std::cmp::Reverse(s.matches('.').count()));
        rules
            .into_iter()
            .map(|(s, r)| (Scope::new(s).expect("static scope"), r))
            .collect()
    })
}

/// The role of the innermost scope a rule names; `Text` when none does.
pub fn role_for_scopes(stack: &[Scope]) -> TokenRole {
    let rules = scope_rules();
    for scope in stack.iter().rev() {
        if let Some((_, role)) = rules.iter().find(|(p, _)| p.is_prefix_of(*scope)) {
            return *role;
        }
    }
    TokenRole::Text
}

/// The bundled syntect grammars, loaded once (`OnceLock`: a lazily
/// initialised, thread-safe static).
fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// syntect's grammar for a filename — its whole name, then its extension —
/// without `find_syntax_for_file`'s first-line sniff, which opens the file.
fn syntax_for_filename(path: &str) -> Option<&'static SyntaxReference> {
    let ss = syntax_set();
    let base = basename(path);
    ss.find_syntax_by_extension(base).or_else(|| {
        let (_, ext) = base.rsplit_once('.')?;
        ss.find_syntax_by_extension(ext)
    })
}

fn bash_syntax() -> Option<&'static SyntaxReference> {
    syntax_set().find_syntax_by_token("bash")
}

/// `os.path.basename`.
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Python's `fnmatch.translate` match, case-sensitive as pygments uses it:
/// `*`, `?`, `[seq]`, `[!seq]` with ranges.
fn fnmatch(name: &[char], pat: &[char]) -> bool {
    if pat.is_empty() {
        return name.is_empty();
    }
    match pat[0] {
        '*' => (0..=name.len()).any(|i| fnmatch(&name[i..], &pat[1..])),
        '?' => !name.is_empty() && fnmatch(&name[1..], &pat[1..]),
        '[' => {
            // a class needs a closing `]` after at least one member
            let mut j = 1;
            if j < pat.len() && pat[j] == '!' {
                j += 1;
            }
            if j < pat.len() && pat[j] == ']' {
                j += 1;
            }
            while j < pat.len() && pat[j] != ']' {
                j += 1;
            }
            if j >= pat.len() {
                // no closing bracket: a literal `[`
                return !name.is_empty() && name[0] == '[' && fnmatch(&name[1..], &pat[1..]);
            }
            if name.is_empty() {
                return false;
            }
            let mut body = &pat[1..j];
            let negate = body.first() == Some(&'!');
            if negate {
                body = &body[1..];
            }
            let c = name[0];
            let mut hit = false;
            let mut k = 0;
            while k < body.len() {
                if k + 2 < body.len() && body[k + 1] == '-' {
                    if body[k] <= c && c <= body[k + 2] {
                        hit = true;
                    }
                    k += 3;
                } else {
                    if body[k] == c {
                        hit = true;
                    }
                    k += 1;
                }
            }
            hit != negate && fnmatch(&name[1..], &pat[j + 1..])
        }
        p => !name.is_empty() && name[0] == p && fnmatch(&name[1..], &pat[1..]),
    }
}

/// `get_lexer_for_filename(path)` succeeds — some pygments lexer's filename
/// glob matches the path's basename. Only existence matters: it decides
/// whether a block is highlighted at all, and with it the padding of folded
/// rows (see the module docs).
pub fn pygments_has_lexer(path: &str) -> bool {
    let name: Vec<char> = basename(path).chars().collect();
    PYGMENTS_FILENAME_GLOBS.iter().any(|g| {
        let pat: Vec<char> = g.chars().collect();
        fnmatch(&name, &pat)
    })
}

/// The lines rich's `Syntax.highlight(code)` would hand back, as text:
/// pygments drops a leading BOM, turns `\r\n` and `\r` into `\n`, strips
/// leading and trailing newlines; rich strips control codes from every token.
fn highlighted_text_lines(code: &str) -> Vec<String> {
    let s = code.strip_prefix('\u{feff}').unwrap_or(code);
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let s = strip_control_codes(s.trim_matches('\n'));
    s.split('\n').map(str::to_string).collect()
}

/// Lex `lines` (one block, state carried line to line) into styled Texts,
/// each `justify="left"` as rich's highlighted lines are. A failure inside
/// syntect paints the rest of the block in the `Text` role rather than
/// dropping it.
fn highlight_lines(lines: &[String], syntax: Option<&SyntaxReference>, no_color: bool) -> Vec<Text> {
    let ss = syntax_set();
    let mut state = syntax.map(ParseState::new);
    let mut stack = ScopeStack::new();
    let text_style = token_style(TokenRole::Text.theme_style(), no_color);
    lines
        .iter()
        .map(|line| {
            let mut t = Text::plain_text(line);
            t.justify = Some(Justify::Left);
            let runs = state
                .as_mut()
                .and_then(|st| lex_line(st, &mut stack, ss, line));
            match runs {
                Some(runs) => {
                    for (start, end, role) in runs {
                        let style = token_style(role.theme_style(), no_color);
                        t.spans.push(TextSpan::new(start, end, style));
                    }
                }
                None => {
                    state = None; // syntect gave up: the rest is plain-role
                    if !line.is_empty() {
                        t.spans.push(TextSpan::new(0, t.len(), text_style));
                    }
                }
            }
            t
        })
        .collect()
}

/// One line through syntect: (start, end, role) runs in characters.
fn lex_line(
    state: &mut ParseState,
    stack: &mut ScopeStack,
    ss: &SyntaxSet,
    line: &str,
) -> Option<Vec<(usize, usize, TokenRole)>> {
    let fed = format!("{line}\n");
    let ops = state.parse_line(&fed, ss).ok()?;
    let mut runs = Vec::new();
    let mut prev = 0usize;
    let emit = |from: usize, to: usize, stack: &ScopeStack, runs: &mut Vec<_>| {
        let to = to.min(line.len());
        if to > from {
            let start = char_len(&line[..from]);
            let end = start + char_len(&line[from..to]);
            runs.push((start, end, role_for_scopes(stack.as_slice())));
        }
    };
    for (pos, op) in ops {
        emit(prev, pos, stack, &mut runs);
        prev = prev.max(pos);
        stack.apply(&op).ok()?;
    }
    emit(prev, line.len(), stack, &mut runs);
    Some(runs)
}

// ── the module's API, as Python's ───────────────────────────────────────────

/// Token styles keep foreground only: monokai's page background is stripped
/// so the surface and the selection band show through. Under NO_COLOR the
/// attributes (bold/italic) remain — never the hues.
pub fn token_style(style: Style, no_color: bool) -> Style {
    if style.bgcolor.is_none() && !no_color {
        return style;
    }
    Style {
        color: if no_color { None } else { style.color },
        bold: style.bold,
        italic: style.italic,
        underline: style.underline,
        ..Style::default()
    }
}

/// Syntax-highlighted lines of a diff block. Change semantics live in the
/// gutter, never in these colors. Plain lines when no lexer fits the path or
/// the lex round-trip doesn't reproduce the text exactly.
pub fn styled_lines(code: &str, path: Option<&str>, no_color: bool) -> Vec<Text> {
    let raw: Vec<&str> = code.split('\n').collect();
    let plain = || raw.iter().map(|ln| Text::plain_text(ln)).collect::<Vec<_>>();
    let path = match path {
        Some(p) if !code.is_empty() && !p.is_empty() => p,
        _ => return plain(),
    };
    if !pygments_has_lexer(path) {
        return plain();
    }
    // highlight() drops trailing blank lines; session Write events end in "\n"
    let mut lines = highlighted_text_lines(code);
    let lexed = lines.len();
    while lines.len() < raw.len() && raw[lines.len()].is_empty() {
        lines.push(String::new());
    }
    if lines != raw {
        // animation slices by char count
        return plain();
    }
    let mut out = highlight_lines(&lines[..lexed], syntax_for_filename(path), no_color);
    out.extend((lexed..lines.len()).map(|_| Text::default()));
    out
}

/// One body line as the rows it folds into, styles intact.
///
/// The fold is word-aware and only breaks inside a token when the token itself
/// is longer than the row — a path or a long string then continues rather than
/// disappearing off the right edge.
pub fn wrap_lines(line: &Text, width: i64) -> Vec<Text> {
    if width <= 0 || line.cell_len() as i64 <= width {
        return vec![line.clone()];
    }
    line.wrap(width, Overflow::Fold)
}

/// One bash command, monokai-lexed like any diff body.
pub fn lexed_command(cmd: &str, no_color: bool) -> Text {
    let first = highlighted_text_lines(cmd).swap_remove(0);
    if first != cmd {
        return Text::plain_text(cmd);
    }
    highlight_lines(&[first], bash_syntax(), no_color).swap_remove(0)
}

/// dir/ muted · basename bold · .ext in the address family.
pub fn path_text(t: &Theme, path: &str) -> Text {
    let (d, base) = match path.rsplit_once('/') {
        Some((d, b)) => (d, b),
        None => ("", path),
    };
    let (stem, dot, ext) = match base.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, ".", e),
        _ => (base, "", ""),
    };
    let mut out = Text::default();
    if !d.is_empty() {
        out.append(&format!("{d}/"), t.style("muted"));
    }
    out.append(stem, t.style_with("file", true, false));
    if !dot.is_empty() {
        out.append(&format!(".{ext}"), t.style("ext"));
    }
    out
}

/// `+N −M` — the removed half only when there is one.
pub fn counts(t: &Theme, added: i64, removed: i64) -> Text {
    let mut out = Text::default();
    out.append(&format!("+{added}"), t.style("added"));
    if removed != 0 {
        out.append(&format!(" {SIGN_REMOVED}{removed}"), t.style("removed"));
    }
    out
}

/// One file's line in a file list: `path · change · +N −M`.
///
/// Both diff surfaces print it — the Watch's expanded commit at level 1, the
/// Attributed Diff's `--stat` — about the same file, from the same parser, so
/// it is one composition here rather than two that drift. Each surface still
/// owns what sits *left* of it: a session lane there, a branch tag here.
///
/// `pad` right-pads the path so the change column lines up down a list of
/// ragged paths (0 = two spaces, for a line standing alone). `note` replaces
/// the counts where there is no body to count — a binary blob, a diff that
/// could not be read — because `+0 −0` claims an empty change rather than an
/// unread one.
pub fn file_summary(
    t: &Theme,
    path: &str,
    change: &str,
    added: i64,
    removed: i64,
    pad: i64,
    note: Option<&str>,
) -> Text {
    let mut out = path_text(t, path);
    let gap = if pad != 0 {
        1.max(pad - char_len(path) as i64) as usize
    } else {
        2
    };
    out.append(&" ".repeat(gap), Style::null());
    out.append(&format!("{change}  "), t.style("muted"));
    match note {
        Some(n) => {
            out.append(n, t.style("faint"));
        }
        None => {
            out.append_text(&counts(t, added, removed));
        }
    }
    out
}

/// A body line as the rows it occupies (ADR 0004 § fold, don't clip).
///
/// Wrapping — the default — continues the line onto further rows, because a
/// body line you cannot read the end of is the one thing a diff owes you: it
/// is the changed code itself. It is bounded at `wrap_rows` with the tail
/// *counted* rather than dropped silently (a minified file is one line and
/// would otherwise fill the view). Wrap off is one row clipped at the right
/// edge — a fixed row count per line, for reading the shape of a change rather
/// than its content.
pub fn fold(t: &Theme, line: &Text, avail: i64, wrap: bool, wrap_rows: usize) -> Vec<Text> {
    if !wrap {
        return vec![line.clone()];
    }
    let mut rows = wrap_lines(line, avail);
    if rows.len() <= wrap_rows {
        return rows;
    }
    let dropped: usize = rows[wrap_rows..].iter().map(Text::len).sum();
    rows.truncate(wrap_rows);
    rows.push(Text::new(&format!("… +{dropped} chars"), t.style("faint")));
    rows
}

/// What sits around one body line: Python's keyword arguments to `sign_rows`.
/// A struct of borrows (`'a` ties it to the caller's gutters, which it reads
/// and never owns).
#[derive(Debug, Clone, Copy)]
pub struct RowLayout<'a> {
    /// Whatever the caller puts left of the sign column — a session lane, a
    /// line number. Its width sets the sign column.
    pub gutter: &'a Text,
    /// The gutter of folded rows; blanks of the gutter's width when `None`.
    pub cont_gutter: Option<&'a Text>,
    pub width: i64,
    pub wrap: bool,
    pub wrap_rows: usize,
}

impl<'a> RowLayout<'a> {
    /// Python's defaults: no continuation gutter, wrap on, `WRAP_ROWS`.
    pub fn new(gutter: &'a Text, width: i64) -> RowLayout<'a> {
        RowLayout {
            gutter,
            cont_gutter: None,
            width,
            wrap: true,
            wrap_rows: WRAP_ROWS,
        }
    }
}

/// One diff body line as the rows it occupies.
///
/// `gutter` is whatever the caller puts left of the sign column — a session
/// lane here, a line number there. Its width sets the sign column, and the
/// wash starts there, so the caller's own columns are never washed (ADR 0004 §
/// the removed-row field). `cont_gutter` is used on folded rows; it defaults
/// to blanks of the same width, which keeps the code column aligned so
/// indentation still reads down the page.
///
/// `sign` is a *diff* sign — `"+"`, `"-"`, or None for a context line — never
/// a glyph: the renderer owns the glyph, so the removed marker is U+2212 on
/// both surfaces or on neither.
///
/// `wrap=false` is one row clipped at the right edge — a fixed row count per
/// line, for reading the shape of a change rather than its content. Wrapping
/// is bounded at `wrap_rows` with the tail *counted* rather than dropped
/// silently: a minified file is one line and would otherwise fill the view.
pub fn sign_rows(t: &Theme, sign: Option<&str>, code: &Text, layout: &RowLayout) -> Vec<Text> {
    let removed = matches!(sign, Some("-") | Some(SIGN_REMOVED));
    // Python accepts `"+"` or SIGN_ADDED, which are the same string
    let (sign_text, sign_style) = if sign == Some(SIGN_ADDED) {
        (format!("{SIGN_ADDED} "), t.style_with("added", true, false))
    } else if removed {
        (format!("{SIGN_REMOVED} "), t.style_with("removed", true, false))
    } else {
        ("  ".to_string(), Style::null())
    };
    let sign_col = layout.gutter.cell_len();
    let code_col = sign_col as i64 + 2;
    let blank = Text::plain_text(&" ".repeat(sign_col));
    let chunks = fold(t, code, layout.width - code_col, layout.wrap, layout.wrap_rows);

    let mut out = Vec::with_capacity(chunks.len());
    for (i, chunk) in chunks.iter().enumerate() {
        let mut row;
        if i == 0 {
            row = layout.gutter.clone();
            row.append(&sign_text, sign_style);
        } else {
            row = layout.cont_gutter.cloned().unwrap_or_else(|| blank.clone());
            row.append(&format!("{SIGN_FOLD} "), t.style("faint"));
        }
        row.append_text(chunk);
        if removed {
            if let Some(bg) = t.background("removed_bg") {
                let fill = 0.max(layout.width - row.cell_len() as i64) as usize;
                row.append(&" ".repeat(fill), Style::null());
                row.stylize(bg, sign_col as i64, None);
            }
        }
        out.push(row);
    }
    out
}

// ── generated tables ────────────────────────────────────────────────────────
//
// Both are data from the Python build's own dependencies, regenerated with a
// one-off script against rich 15.0.0 and pygments 2.20.0 (`uv run python` over
// `rich._unicode_data.load("latest")` and `pygments.lexers._mapping.LEXERS`).
// A dependency bump on the Python side means regenerating them.

/// rich cell table (start, end, cells); every codepoint not listed is one cell. Rich, unicode 17.0.0
const CELL_WIDTHS: &[(u32, u32, u8)] = &[
    (0x0, 0x0, 0), (0x300, 0x36F, 0), (0x483, 0x489, 0), (0x591, 0x5BD, 0), (0x5BF, 0x5BF, 0),
    (0x5C1, 0x5C2, 0), (0x5C4, 0x5C5, 0), (0x5C7, 0x5C7, 0), (0x610, 0x61A, 0), (0x61C, 0x61C, 0),
    (0x64B, 0x65F, 0), (0x670, 0x670, 0), (0x6D6, 0x6DC, 0), (0x6DF, 0x6E4, 0), (0x6E7, 0x6E8, 0),
    (0x6EA, 0x6ED, 0), (0x711, 0x711, 0), (0x730, 0x74A, 0), (0x7A6, 0x7B0, 0), (0x7EB, 0x7F3, 0),
    (0x7FD, 0x7FD, 0), (0x816, 0x819, 0), (0x81B, 0x823, 0), (0x825, 0x827, 0), (0x829, 0x82D, 0),
    (0x859, 0x85B, 0), (0x897, 0x89F, 0), (0x8CA, 0x8E1, 0), (0x8E3, 0x903, 0), (0x93A, 0x93C, 0),
    (0x93E, 0x94F, 0), (0x951, 0x957, 0), (0x962, 0x963, 0), (0x981, 0x983, 0), (0x9BC, 0x9BC, 0),
    (0x9BE, 0x9C4, 0), (0x9C7, 0x9C8, 0), (0x9CB, 0x9CD, 0), (0x9D7, 0x9D7, 0), (0x9E2, 0x9E3, 0),
    (0x9FE, 0x9FE, 0), (0xA01, 0xA03, 0), (0xA3C, 0xA3C, 0), (0xA3E, 0xA42, 0), (0xA47, 0xA48, 0),
    (0xA4B, 0xA4D, 0), (0xA51, 0xA51, 0), (0xA70, 0xA71, 0), (0xA75, 0xA75, 0), (0xA81, 0xA83, 0),
    (0xABC, 0xABC, 0), (0xABE, 0xAC5, 0), (0xAC7, 0xAC9, 0), (0xACB, 0xACD, 0), (0xAE2, 0xAE3, 0),
    (0xAFA, 0xAFF, 0), (0xB01, 0xB03, 0), (0xB3C, 0xB3C, 0), (0xB3E, 0xB44, 0), (0xB47, 0xB48, 0),
    (0xB4B, 0xB4D, 0), (0xB55, 0xB57, 0), (0xB62, 0xB63, 0), (0xB82, 0xB82, 0), (0xBBE, 0xBC2, 0),
    (0xBC6, 0xBC8, 0), (0xBCA, 0xBCD, 0), (0xBD7, 0xBD7, 0), (0xC00, 0xC04, 0), (0xC3C, 0xC3C, 0),
    (0xC3E, 0xC44, 0), (0xC46, 0xC48, 0), (0xC4A, 0xC4D, 0), (0xC55, 0xC56, 0), (0xC62, 0xC63, 0),
    (0xC81, 0xC83, 0), (0xCBC, 0xCBC, 0), (0xCBE, 0xCC4, 0), (0xCC6, 0xCC8, 0), (0xCCA, 0xCCD, 0),
    (0xCD5, 0xCD6, 0), (0xCE2, 0xCE3, 0), (0xCF3, 0xCF3, 0), (0xD00, 0xD03, 0), (0xD3B, 0xD3C, 0),
    (0xD3E, 0xD44, 0), (0xD46, 0xD48, 0), (0xD4A, 0xD4D, 0), (0xD57, 0xD57, 0), (0xD62, 0xD63, 0),
    (0xD81, 0xD83, 0), (0xDCA, 0xDCA, 0), (0xDCF, 0xDD4, 0), (0xDD6, 0xDD6, 0), (0xDD8, 0xDDF, 0),
    (0xDF2, 0xDF3, 0), (0xE31, 0xE31, 0), (0xE34, 0xE3A, 0), (0xE47, 0xE4E, 0), (0xEB1, 0xEB1, 0),
    (0xEB4, 0xEBC, 0), (0xEC8, 0xECE, 0), (0xF18, 0xF19, 0), (0xF35, 0xF35, 0), (0xF37, 0xF37, 0),
    (0xF39, 0xF39, 0), (0xF3E, 0xF3F, 0), (0xF71, 0xF84, 0), (0xF86, 0xF87, 0), (0xF8D, 0xF97, 0),
    (0xF99, 0xFBC, 0), (0xFC6, 0xFC6, 0), (0x102B, 0x103E, 0), (0x1056, 0x1059, 0),
    (0x105E, 0x1060, 0), (0x1062, 0x1064, 0), (0x1067, 0x106D, 0), (0x1071, 0x1074, 0),
    (0x1082, 0x108D, 0), (0x108F, 0x108F, 0), (0x109A, 0x109D, 0), (0x1100, 0x115F, 2),
    (0x1160, 0x11FF, 0), (0x135D, 0x135F, 0), (0x1712, 0x1715, 0), (0x1732, 0x1734, 0),
    (0x1752, 0x1753, 0), (0x1772, 0x1773, 0), (0x17B4, 0x17D3, 0), (0x17DD, 0x17DD, 0),
    (0x180B, 0x180F, 0), (0x1885, 0x1886, 0), (0x18A9, 0x18A9, 0), (0x1920, 0x192B, 0),
    (0x1930, 0x193B, 0), (0x1A17, 0x1A1B, 0), (0x1A55, 0x1A5E, 0), (0x1A60, 0x1A7C, 0),
    (0x1A7F, 0x1A7F, 0), (0x1AB0, 0x1ADD, 0), (0x1AE0, 0x1AEB, 0), (0x1B00, 0x1B04, 0),
    (0x1B34, 0x1B44, 0), (0x1B6B, 0x1B73, 0), (0x1B80, 0x1B82, 0), (0x1BA1, 0x1BAD, 0),
    (0x1BE6, 0x1BF3, 0), (0x1C24, 0x1C37, 0), (0x1CD0, 0x1CD2, 0), (0x1CD4, 0x1CE8, 0),
    (0x1CED, 0x1CED, 0), (0x1CF4, 0x1CF4, 0), (0x1CF7, 0x1CF9, 0), (0x1DC0, 0x1DFF, 0),
    (0x200B, 0x200F, 0), (0x2028, 0x202E, 0), (0x2060, 0x206F, 0), (0x20D0, 0x20F0, 0),
    (0x231A, 0x231B, 2), (0x2329, 0x232A, 2), (0x23E9, 0x23EC, 2), (0x23F0, 0x23F0, 2),
    (0x23F3, 0x23F3, 2), (0x25FD, 0x25FE, 2), (0x2614, 0x2615, 2), (0x2630, 0x2637, 2),
    (0x2648, 0x2653, 2), (0x267F, 0x267F, 2), (0x268A, 0x268F, 2), (0x2693, 0x2693, 2),
    (0x26A1, 0x26A1, 2), (0x26AA, 0x26AB, 2), (0x26BD, 0x26BE, 2), (0x26C4, 0x26C5, 2),
    (0x26CE, 0x26CE, 2), (0x26D4, 0x26D4, 2), (0x26EA, 0x26EA, 2), (0x26F2, 0x26F3, 2),
    (0x26F5, 0x26F5, 2), (0x26FA, 0x26FA, 2), (0x26FD, 0x26FD, 2), (0x2705, 0x2705, 2),
    (0x270A, 0x270B, 2), (0x2728, 0x2728, 2), (0x274C, 0x274C, 2), (0x274E, 0x274E, 2),
    (0x2753, 0x2755, 2), (0x2757, 0x2757, 2), (0x2795, 0x2797, 2), (0x27B0, 0x27B0, 2),
    (0x27BF, 0x27BF, 2), (0x2B1B, 0x2B1C, 2), (0x2B50, 0x2B50, 2), (0x2B55, 0x2B55, 2),
    (0x2CEF, 0x2CF1, 0), (0x2D7F, 0x2D7F, 0), (0x2DE0, 0x2DFF, 0), (0x2E80, 0x2E99, 2),
    (0x2E9B, 0x2EF3, 2), (0x2F00, 0x2FD5, 2), (0x2FF0, 0x3029, 2), (0x302A, 0x302F, 0),
    (0x3030, 0x303E, 2), (0x3041, 0x3096, 2), (0x3099, 0x309A, 0), (0x309B, 0x30FF, 2),
    (0x3105, 0x312F, 2), (0x3131, 0x3163, 2), (0x3164, 0x3164, 0), (0x3165, 0x318E, 2),
    (0x3190, 0x31E5, 2), (0x31EF, 0x321E, 2), (0x3220, 0x3247, 2), (0x3250, 0xA48C, 2),
    (0xA490, 0xA4C6, 2), (0xA66F, 0xA672, 0), (0xA674, 0xA67D, 0), (0xA69E, 0xA69F, 0),
    (0xA6F0, 0xA6F1, 0), (0xA802, 0xA802, 0), (0xA806, 0xA806, 0), (0xA80B, 0xA80B, 0),
    (0xA823, 0xA827, 0), (0xA82C, 0xA82C, 0), (0xA880, 0xA881, 0), (0xA8B4, 0xA8C5, 0),
    (0xA8E0, 0xA8F1, 0), (0xA8FF, 0xA8FF, 0), (0xA926, 0xA92D, 0), (0xA947, 0xA953, 0),
    (0xA960, 0xA97C, 2), (0xA980, 0xA983, 0), (0xA9B3, 0xA9C0, 0), (0xA9E5, 0xA9E5, 0),
    (0xAA29, 0xAA36, 0), (0xAA43, 0xAA43, 0), (0xAA4C, 0xAA4D, 0), (0xAA7B, 0xAA7D, 0),
    (0xAAB0, 0xAAB0, 0), (0xAAB2, 0xAAB4, 0), (0xAAB7, 0xAAB8, 0), (0xAABE, 0xAABF, 0),
    (0xAAC1, 0xAAC1, 0), (0xAAEB, 0xAAEF, 0), (0xAAF5, 0xAAF6, 0), (0xABE3, 0xABEA, 0),
    (0xABEC, 0xABED, 0), (0xAC00, 0xD7A3, 2), (0xD7B0, 0xD7FF, 0), (0xF900, 0xFAFF, 2),
    (0xFB1E, 0xFB1E, 0), (0xFE00, 0xFE0F, 0), (0xFE10, 0xFE19, 2), (0xFE20, 0xFE2F, 0),
    (0xFE30, 0xFE52, 2), (0xFE54, 0xFE66, 2), (0xFE68, 0xFE6B, 2), (0xFEFF, 0xFEFF, 0),
    (0xFF01, 0xFF60, 2), (0xFFA0, 0xFFA0, 0), (0xFFE0, 0xFFE6, 2), (0xFFF0, 0xFFFB, 0),
    (0x101FD, 0x101FD, 0), (0x102E0, 0x102E0, 0), (0x10376, 0x1037A, 0), (0x10A01, 0x10A03, 0),
    (0x10A05, 0x10A06, 0), (0x10A0C, 0x10A0F, 0), (0x10A38, 0x10A3A, 0), (0x10A3F, 0x10A3F, 0),
    (0x10AE5, 0x10AE6, 0), (0x10D24, 0x10D27, 0), (0x10D69, 0x10D6D, 0), (0x10EAB, 0x10EAC, 0),
    (0x10EFA, 0x10EFF, 0), (0x10F46, 0x10F50, 0), (0x10F82, 0x10F85, 0), (0x11000, 0x11002, 0),
    (0x11038, 0x11046, 0), (0x11070, 0x11070, 0), (0x11073, 0x11074, 0), (0x1107F, 0x11082, 0),
    (0x110B0, 0x110BA, 0), (0x110C2, 0x110C2, 0), (0x11100, 0x11102, 0), (0x11127, 0x11134, 0),
    (0x11145, 0x11146, 0), (0x11173, 0x11173, 0), (0x11180, 0x11182, 0), (0x111B3, 0x111C0, 0),
    (0x111C9, 0x111CC, 0), (0x111CE, 0x111CF, 0), (0x1122C, 0x11237, 0), (0x1123E, 0x1123E, 0),
    (0x11241, 0x11241, 0), (0x112DF, 0x112EA, 0), (0x11300, 0x11303, 0), (0x1133B, 0x1133C, 0),
    (0x1133E, 0x11344, 0), (0x11347, 0x11348, 0), (0x1134B, 0x1134D, 0), (0x11357, 0x11357, 0),
    (0x11362, 0x11363, 0), (0x11366, 0x1136C, 0), (0x11370, 0x11374, 0), (0x113B8, 0x113C0, 0),
    (0x113C2, 0x113C2, 0), (0x113C5, 0x113C5, 0), (0x113C7, 0x113CA, 0), (0x113CC, 0x113D0, 0),
    (0x113D2, 0x113D2, 0), (0x113E1, 0x113E2, 0), (0x11435, 0x11446, 0), (0x1145E, 0x1145E, 0),
    (0x114B0, 0x114C3, 0), (0x115AF, 0x115B5, 0), (0x115B8, 0x115C0, 0), (0x115DC, 0x115DD, 0),
    (0x11630, 0x11640, 0), (0x116AB, 0x116B7, 0), (0x1171D, 0x1172B, 0), (0x1182C, 0x1183A, 0),
    (0x11930, 0x11935, 0), (0x11937, 0x11938, 0), (0x1193B, 0x1193E, 0), (0x11940, 0x11940, 0),
    (0x11942, 0x11943, 0), (0x119D1, 0x119D7, 0), (0x119DA, 0x119E0, 0), (0x119E4, 0x119E4, 0),
    (0x11A01, 0x11A0A, 0), (0x11A33, 0x11A39, 0), (0x11A3B, 0x11A3E, 0), (0x11A47, 0x11A47, 0),
    (0x11A51, 0x11A5B, 0), (0x11A8A, 0x11A99, 0), (0x11B60, 0x11B67, 0), (0x11C2F, 0x11C36, 0),
    (0x11C38, 0x11C3F, 0), (0x11C92, 0x11CA7, 0), (0x11CA9, 0x11CB6, 0), (0x11D31, 0x11D36, 0),
    (0x11D3A, 0x11D3A, 0), (0x11D3C, 0x11D3D, 0), (0x11D3F, 0x11D45, 0), (0x11D47, 0x11D47, 0),
    (0x11D8A, 0x11D8E, 0), (0x11D90, 0x11D91, 0), (0x11D93, 0x11D97, 0), (0x11EF3, 0x11EF6, 0),
    (0x11F00, 0x11F01, 0), (0x11F03, 0x11F03, 0), (0x11F34, 0x11F3A, 0), (0x11F3E, 0x11F42, 0),
    (0x11F5A, 0x11F5A, 0), (0x13430, 0x13440, 0), (0x13447, 0x13455, 0), (0x1611E, 0x1612F, 0),
    (0x16AF0, 0x16AF4, 0), (0x16B30, 0x16B36, 0), (0x16F4F, 0x16F4F, 0), (0x16F51, 0x16F87, 0),
    (0x16F8F, 0x16F92, 0), (0x16FE0, 0x16FE3, 2), (0x16FE4, 0x16FE4, 0), (0x16FF0, 0x16FF1, 0),
    (0x16FF2, 0x16FF6, 2), (0x17000, 0x18CD5, 2), (0x18CFF, 0x18D1E, 2), (0x18D80, 0x18DF2, 2),
    (0x1AFF0, 0x1AFF3, 2), (0x1AFF5, 0x1AFFB, 2), (0x1AFFD, 0x1AFFE, 2), (0x1B000, 0x1B122, 2),
    (0x1B132, 0x1B132, 2), (0x1B150, 0x1B152, 2), (0x1B155, 0x1B155, 2), (0x1B164, 0x1B167, 2),
    (0x1B170, 0x1B2FB, 2), (0x1BC9D, 0x1BC9E, 0), (0x1BCA0, 0x1BCA3, 0), (0x1CF00, 0x1CF2D, 0),
    (0x1CF30, 0x1CF46, 0), (0x1D165, 0x1D169, 0), (0x1D16D, 0x1D182, 0), (0x1D185, 0x1D18B, 0),
    (0x1D1AA, 0x1D1AD, 0), (0x1D242, 0x1D244, 0), (0x1D300, 0x1D356, 2), (0x1D360, 0x1D376, 2),
    (0x1DA00, 0x1DA36, 0), (0x1DA3B, 0x1DA6C, 0), (0x1DA75, 0x1DA75, 0), (0x1DA84, 0x1DA84, 0),
    (0x1DA9B, 0x1DA9F, 0), (0x1DAA1, 0x1DAAF, 0), (0x1E000, 0x1E006, 0), (0x1E008, 0x1E018, 0),
    (0x1E01B, 0x1E021, 0), (0x1E023, 0x1E024, 0), (0x1E026, 0x1E02A, 0), (0x1E08F, 0x1E08F, 0),
    (0x1E130, 0x1E136, 0), (0x1E2AE, 0x1E2AE, 0), (0x1E2EC, 0x1E2EF, 0), (0x1E4EC, 0x1E4EF, 0),
    (0x1E5EE, 0x1E5EF, 0), (0x1E6E3, 0x1E6E3, 0), (0x1E6E6, 0x1E6E6, 0), (0x1E6EE, 0x1E6EF, 0),
    (0x1E6F5, 0x1E6F5, 0), (0x1E8D0, 0x1E8D6, 0), (0x1E944, 0x1E94A, 0), (0x1F004, 0x1F004, 2),
    (0x1F0CF, 0x1F0CF, 2), (0x1F18E, 0x1F18E, 2), (0x1F191, 0x1F19A, 2), (0x1F200, 0x1F202, 2),
    (0x1F210, 0x1F23B, 2), (0x1F240, 0x1F248, 2), (0x1F250, 0x1F251, 2), (0x1F260, 0x1F265, 2),
    (0x1F300, 0x1F320, 2), (0x1F32D, 0x1F335, 2), (0x1F337, 0x1F37C, 2), (0x1F37E, 0x1F393, 2),
    (0x1F3A0, 0x1F3CA, 2), (0x1F3CF, 0x1F3D3, 2), (0x1F3E0, 0x1F3F0, 2), (0x1F3F4, 0x1F3F4, 2),
    (0x1F3F8, 0x1F3FA, 2), (0x1F3FB, 0x1F3FF, 0), (0x1F400, 0x1F43E, 2), (0x1F440, 0x1F440, 2),
    (0x1F442, 0x1F4FC, 2), (0x1F4FF, 0x1F53D, 2), (0x1F54B, 0x1F54E, 2), (0x1F550, 0x1F567, 2),
    (0x1F57A, 0x1F57A, 2), (0x1F595, 0x1F596, 2), (0x1F5A4, 0x1F5A4, 2), (0x1F5FB, 0x1F64F, 2),
    (0x1F680, 0x1F6C5, 2), (0x1F6CC, 0x1F6CC, 2), (0x1F6D0, 0x1F6D2, 2), (0x1F6D5, 0x1F6D8, 2),
    (0x1F6DC, 0x1F6DF, 2), (0x1F6EB, 0x1F6EC, 2), (0x1F6F4, 0x1F6FC, 2), (0x1F7E0, 0x1F7EB, 2),
    (0x1F7F0, 0x1F7F0, 2), (0x1F90C, 0x1F93A, 2), (0x1F93C, 0x1F945, 2), (0x1F947, 0x1F9FF, 2),
    (0x1FA70, 0x1FA7C, 2), (0x1FA80, 0x1FA8A, 2), (0x1FA8E, 0x1FAC6, 2), (0x1FAC8, 0x1FAC8, 2),
    (0x1FACD, 0x1FADC, 2), (0x1FADF, 0x1FAEA, 2), (0x1FAEF, 0x1FAF8, 2), (0x20000, 0x2FFFD, 2),
    (0x30000, 0x3FFFD, 2), (0xE0000, 0xE0FFF, 0),
];
const NARROW_TO_WIDE: &[u32] = &[
    0x23, 0x2A, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0xA9, 0xAE, 0x203C,
    0x2049, 0x2122, 0x2139, 0x2194, 0x2195, 0x2196, 0x2197, 0x2198, 0x2199, 0x21A9, 0x21AA, 0x2328,
    0x23CF, 0x23ED, 0x23EE, 0x23EF, 0x23F1, 0x23F2, 0x23F8, 0x23F9, 0x23FA, 0x24C2, 0x25AA, 0x25AB,
    0x25B6, 0x25C0, 0x25FB, 0x25FC, 0x2600, 0x2601, 0x2602, 0x2603, 0x2604, 0x260E, 0x2611, 0x2618,
    0x261D, 0x2620, 0x2622, 0x2623, 0x2626, 0x262A, 0x262E, 0x262F, 0x2638, 0x2639, 0x263A, 0x2640,
    0x2642, 0x265F, 0x2660, 0x2663, 0x2665, 0x2666, 0x2668, 0x267B, 0x267E, 0x2692, 0x2694, 0x2695,
    0x2696, 0x2697, 0x2699, 0x269B, 0x269C, 0x26A0, 0x26A7, 0x26B0, 0x26B1, 0x26C8, 0x26CF, 0x26D1,
    0x26D3, 0x26E9, 0x26F0, 0x26F1, 0x26F4, 0x26F7, 0x26F8, 0x26F9, 0x2702, 0x2708, 0x2709, 0x270C,
    0x270D, 0x270F, 0x2712, 0x2714, 0x2716, 0x271D, 0x2721, 0x2733, 0x2734, 0x2744, 0x2747, 0x2763,
    0x2764, 0x27A1, 0x2934, 0x2935, 0x2B05, 0x2B06, 0x2B07, 0x1F170, 0x1F171, 0x1F17E, 0x1F17F,
    0x1F321, 0x1F324, 0x1F325, 0x1F326, 0x1F327, 0x1F328, 0x1F329, 0x1F32A, 0x1F32B, 0x1F32C,
    0x1F336, 0x1F37D, 0x1F396, 0x1F397, 0x1F399, 0x1F39A, 0x1F39B, 0x1F39E, 0x1F39F, 0x1F3CB,
    0x1F3CC, 0x1F3CD, 0x1F3CE, 0x1F3D4, 0x1F3D5, 0x1F3D6, 0x1F3D7, 0x1F3D8, 0x1F3D9, 0x1F3DA,
    0x1F3DB, 0x1F3DC, 0x1F3DD, 0x1F3DE, 0x1F3DF, 0x1F3F3, 0x1F3F5, 0x1F3F7, 0x1F43F, 0x1F441,
    0x1F4FD, 0x1F549, 0x1F54A, 0x1F56F, 0x1F570, 0x1F573, 0x1F574, 0x1F575, 0x1F576, 0x1F577,
    0x1F578, 0x1F579, 0x1F587, 0x1F58A, 0x1F58B, 0x1F58C, 0x1F58D, 0x1F590, 0x1F5A5, 0x1F5A8,
    0x1F5B1, 0x1F5B2, 0x1F5BC, 0x1F5C2, 0x1F5C3, 0x1F5C4, 0x1F5D1, 0x1F5D2, 0x1F5D3, 0x1F5DC,
    0x1F5DD, 0x1F5DE, 0x1F5E1, 0x1F5E3, 0x1F5E8, 0x1F5EF, 0x1F5F3, 0x1F5FA, 0x1F6CB, 0x1F6CD,
    0x1F6CE, 0x1F6CF, 0x1F6E0, 0x1F6E1, 0x1F6E2, 0x1F6E3, 0x1F6E4, 0x1F6E5, 0x1F6E9, 0x1F6F0,
    0x1F6F3,
];
/// pygments filename globs (839 globs), sorted; matched against a basename.
const PYGMENTS_FILENAME_GLOBS: &[&str] = &[
    "*.1p", "*.3pm", "*.6pl", "*.6pm", "*.ABAP", "*.ASM", "*.BAS", "*.C", "*.CBL", "*.COB",
    "*.CPP", "*.CPY", "*.F", "*.F03", "*.F90", "*.G", "*.H", "*.ICON", "*.MIPS", "*.P", "*.PRG",
    "*.R", "*.Rd", "*.Rout", "*.S", "*.SAS", "*.VBS", "*.[1-9]", "*.[gs]sed", "*.abap", "*.abnf",
    "*.ada", "*.adb", "*.adl", "*.adlf", "*.adls", "*.adlx", "*.ado", "*.ads", "*.aes", "*.agda",
    "*.aheui", "*.ahk", "*.ahkl", "*.aj", "*.alg", "*.als", "*.ans", "*.apl", "*.aplc", "*.aplf",
    "*.apli", "*.apln", "*.aplo", "*.applescript", "*.arexx", "*.art", "*.arw", "*.as", "*.asax",
    "*.asc", "*.ascx", "*.ashx", "*.asm", "*.asmx", "*.asn1", "*.aspx", "*.asy", "*.at", "*.au3",
    "*.aug", "*.automount", "*.aux", "*.awk", "*.axd", "*.b", "*.bare", "*.bas", "*.bash", "*.bat",
    "*.bb", "*.bbc", "*.bc", "*.be", "*.befunge", "*.bf", "*.bib", "*.blp", "*.bmx", "*.bnf",
    "*.boa", "*.boo", "*.bpl", "*.bqn", "*.bro", "*.bst", "*.bug", "*.bzl", "*.c", "*.c++",
    "*.c++-objdump", "*.c-objdump", "*.cadl", "*.camkes", "*.capnp", "*.carbon", "*.cbl", "*.cc",
    "*.cddl", "*.cdf", "*.cdl", "*.ceylon", "*.cf", "*.cfc", "*.cfg", "*.cfm", "*.cfml", "*.chai",
    "*.chpl", "*.ci", "*.cirru", "*.cjs", "*.cl", "*.clay", "*.clj", "*.cljc", "*.cljs", "*.cls",
    "*.cmake", "*.cmd", "*.cml", "*.cob", "*.coffee", "*.comal", "*.cp", "*.cpl", "*.cpp",
    "*.cpp-objdump", "*.cppm", "*.cps", "*.cpsa", "*.cpy", "*.cr", "*.crmsh", "*.croc", "*.cry",
    "*.cs", "*.csd", "*.csh", "*.css", "*.css.in", "*.css.j2", "*.css.jinja2", "*.cssul4", "*.cu",
    "*.cuh", "*.cw", "*.cxx", "*.cxx-objdump", "*.cyp", "*.cypher", "*.d", "*.d-objdump",
    "*.darcspatch", "*.dart", "*.dasm", "*.dasm16", "*.dax", "*.dcl", "*.decls", "*.def",
    "*.desktop", "*.device", "*.dg", "*.di", "*.diff", "*.dmesg", "*.do", "*.docker", "*.dot",
    "*.dpatch", "*.dpr", "*.dtd", "*.dts", "*.dtsi", "*.duby", "*.duel", "*.dyalog", "*.dyl",
    "*.dylan", "*.dylan-console", "*.e", "*.ebnf", "*.ebuild", "*.ec", "*.ecl", "*.eclass",
    "*.edp", "*.eex", "*.eg", "*.eh", "*.el", "*.elm", "*.elpi", "*.eml", "*.eps", "*.erl",
    "*.erl-sh", "*.es", "*.escript", "*.evoque", "*.ex", "*.exec", "*.exheres-0", "*.exlib",
    "*.explain", "*.exs", "*.exw", "*.ezt", "*.f", "*.f03", "*.f90", "*.factor", "*.fan",
    "*.fancypack", "*.fc", "*.feature", "*.fhtml", "*.fif", "*.fish", "*.flo", "*.flx", "*.flxh",
    "*.fnl", "*.fnlm", "*.frag", "*.frt", "*.fs", "*.fsi", "*.fst", "*.fsti", "*.fsx", "*.fun",
    "*.func", "*.fut", "*.fy", "*.g", "*.gap", "*.gcode", "*.gd", "*.gdc", "*.gemspec", "*.geo",
    "*.gi", "*.gleam", "*.go", "*.golo", "*.googlesql", "*.googlesql.sql", "*.gradle", "*.graph",
    "*.graphql", "*.groovy", "*.gs", "*.gsp", "*.gsql", "*.gst", "*.gsx", "*.gv", "*.h", "*.h++",
    "*.ha", "*.haml", "*.handlebars", "*.hbs", "*.hcl", "*.hdp", "*.hh", "*.hlsl", "*.hlsli",
    "*.hpp", "*.hrl", "*.hs", "*.hsail", "*.htm", "*.htm.j2", "*.htm.jinja2", "*.html",
    "*.html.j2", "*.html.jinja2", "*.htmlul4", "*.hx", "*.hxml", "*.hxsl", "*.hxx", "*.hy",
    "*.hyb", "*.i", "*.i6t", "*.i7x", "*.icl", "*.icn", "*.icon", "*.idc", "*.idl", "*.idl4",
    "*.idr", "*.ijs", "*.ik", "*.inc", "*.inf", "*.ini", "*.ino", "*.instances", "*.intr", "*.io",
    "*.ipf", "*.isa", "*.ixx", "*.j", "*.jade", "*.jag", "*.janet", "*.java", "*.jbst", "*.jcl",
    "*.jdn", "*.jl", "*.jp", "*.js", "*.js.in", "*.js.j2", "*.js.jinja2", "*.jsgf", "*.jslt",
    "*.jsm", "*.json", "*.json5", "*.jsonl", "*.jsonld", "*.jsonnet", "*.jsp", "*.jsul4", "*.jsx",
    "*.juttle", "*.jy", "*.k", "*.kal", "*.kid", "*.kif", "*.kk", "*.kki", "*.kmsg", "*.kn",
    "*.kql", "*.ksh", "*.kt", "*.kts", "*.kusto", "*.lagda", "*.lasso", "*.lasso[89]", "*.lcry",
    "*.ldif", "*.lean", "*.leex", "*.less", "*.lgt", "*.lhs", "*.libsonnet", "*.lid", "*.lidr",
    "*.liquid", "*.lisp", "*.ll", "*.load", "*.logtalk", "*.lpad", "*.ls", "*.lsl", "*.lsp",
    "*.lua", "*.luau", "*.ly", "*.m", "*.m2", "*.ma", "*.mac", "*.mak", "*.man", "*.mao", "*.maql",
    "*.markdown", "*.mask", "*.max", "*.mc", "*.mcfunction", "*.mcschema", "*.md", "*.mhtml",
    "*.mi", "*.mips", "*.mir", "*.mjs", "*.mk", "*.ml", "*.mli", "*.mll", "*.mly", "*.mm", "*.mo",
    "*.mod", "*.module", "*.mojo", "*.monkey", "*.moo", "*.moon", "*.mos", "*.mount", "*.mpl",
    "*.mq4", "*.mq5", "*.mqh", "*.ms", "*.msc", "*.mt", "*.mu", "*.mxml", "*.mxx", "*.myt", "*.n",
    "*.nasm", "*.nb", "*.nbp", "*.nc", "*.ncl", "*.ndjson", "*.ng2", "*.ni", "*.nim", "*.nimrod",
    "*.nit", "*.nix", "*.nl", "*.nqp", "*.ns2", "*.nsh", "*.nsi", "*.nt", "*.numba_ir",
    "*.objdump", "*.objdump-intel", "*.odin", "*.ooc", "*.opa", "*.orc", "*.org", "*.p", "*.p6",
    "*.p6l", "*.p6m", "*.pack", "*.pan", "*.pas", "*.patch", "*.path", "*.pc", "*.pcmk", "*.pddl",
    "*.peg", "*.pem", "*.perl", "*.ph", "*.php", "*.php[345]", "*.phtml", "*.pidl", "*.pig",
    "*.pike", "*.pl", "*.pl6", "*.plot", "*.plt", "*.pm", "*.pm6", "*.pml", "*.pmod", "*.po",
    "*.pom", "*.pony", "*.portugol", "*.pot", "*.pov", "*.pp", "*.pr", "*.praat", "*.prg", "*.prm",
    "*.pro", "*.proc", "*.prolog", "*.prom", "*.promela", "*.promql", "*.properties", "*.proto",
    "*.prql", "*.ps", "*.ps1", "*.psc", "*.psi", "*.psl", "*.psm1", "*.ptls", "*.ptx", "*.pug",
    "*.pwn", "*.pxd", "*.pxi", "*.py", "*.py2tb", "*.py3tb", "*.pye", "*.pyi", "*.pypylog",
    "*.pytb", "*.pyul4", "*.pyw", "*.pyx", "*.q", "*.qbs", "*.ql", "*.qll", "*.qml", "*.qvs",
    "*.qvto", "*.qvw", "*.r", "*.r3", "*.rake", "*.raku", "*.rakudoc", "*.rakumod", "*.rakutest",
    "*.rb", "*.rbw", "*.rbx", "*.re", "*.react", "*.reb", "*.red", "*.reds", "*.reg", "*.rego",
    "*.rei", "*.rell", "*.resource", "*.rest", "*.rex", "*.rexx", "*.rhtml", "*.ride", "*.rita",
    "*.rkt", "*.rktd", "*.rktl", "*.rl", "*.rnc", "*.robot", "*.rpf", "*.rq", "*.rql", "*.rs",
    "*.rs.in", "*.rsl", "*.rss", "*.rst", "*.rts", "*.run", "*.rvt", "*.rx", "*.s", "*.sage",
    "*.sarl", "*.sas", "*.sass", "*.savi", "*.sbl", "*.sc", "*.scad", "*.scala", "*.scaml",
    "*.scd", "*.scdoc", "*.sce", "*.sci", "*.scm", "*.sco", "*.scope", "*.scss", "*.sed",
    "*.service", "*.sgf", "*.sh", "*.sh-session", "*.shell-session", "*.shen", "*.shex", "*.sieve",
    "*.sig", "*.sil", "*.siv", "*.sl", "*.sla", "*.slice", "*.slim", "*.sls", "*.smali",
    "*.smithy", "*.sml", "*.smv", "*.snbt", "*.snobol", "*.socket", "*.sol", "*.sources", "*.sp",
    "*.sparql", "*.spec", "*.spice", "*.spt", "*.sql", "*.sql.j2", "*.sql.jinja2",
    "*.sqlite3-console", "*.ss", "*.ssp", "*.st", "*.stan", "*.sv", "*.svh", "*.swap", "*.swg",
    "*.swift", "*.t", "*.tac", "*.tact", "*.tal", "*.tap", "*.target", "*.tasm", "*.tcl", "*.tcsh",
    "*.td", "*.tea", "*.teal", "*.tex", "*.tf", "*.thrift", "*.thy", "*.ti", "*.tid", "*.timer",
    "*.tlb", "*.tmpl", "*.tnt", "*.toc", "*.todotxt", "*.toml", "*.tpl", "*.tpp", "*.treetop",
    "*.ts", "*.tst", "*.tsx", "*.tt", "*.ttl", "*.twig", "*.txt", "*.typ", "*.typoscript", "*.u",
    "*.u1", "*.u2", "*.udo", "*.ul4", "*.usd", "*.usda", "*.v", "*.vala", "*.vapi", "*.vark",
    "*.vb", "*.vbs", "*.vcl", "*.vert", "*.vhd", "*.vhdl", "*.vim", "*.vipgrm", "*.vm", "*.vp",
    "*.vpr", "*.vue", "*.vy", "*.wast", "*.wat", "*.wdiff", "*.webidl", "*.weechatlog", "*.wgsl",
    "*.whiley", "*.wl", "*.wls", "*.wlua", "*.wren", "*.wsdl", "*.wsf", "*.x", "*.x10", "*.x[bp]m",
    "*.xbrl", "*.xc", "*.xhtml", "*.xhtml.j2", "*.xhtml.jinja2", "*.xi", "*.xm", "*.xmi", "*.xml",
    "*.xml.j2", "*.xml.jinja2", "*.xmlul4", "*.xpl", "*.xpp", "*.xq", "*.xql", "*.xqm", "*.xquery",
    "*.xqy", "*.xsd", "*.xsl", "*.xslt", "*.xtend", "*.xtm", "*.xul.in", "*.yaml", "*.yaml.j2",
    "*.yaml.jinja2", "*.yang", "*.yar", "*.yml", "*.yml.j2", "*.yml.jinja2", "*.zeek", "*.zep",
    "*.zig", "*.zone", "*.zsh", "*.🔥", "*Config.in*", "*Spec.hs", ".Renviron", ".Rhistory",
    ".Rprofile", ".SRCINFO", ".bash_*", ".bashrc", ".csl", ".editorconfig", ".exrc", ".gvimrc",
    ".htaccess", ".kshrc", ".ldaprc", ".vimrc", ".zshrc", "Android.bp", "BUCK", "BUILD",
    "BUILD.bazel", "CMakeLists.txt", "Dockerfile", "GNUmakefile", "Gemfile", "Kconfig*",
    "Makefile", "Makefile.*", "PKGBUILD", "Pipfile", "Pipfile.lock", "Procfile", "Rakefile",
    "SConscript", "SConstruct", "Singularity", "Vagrantfile", "WORKSPACE", "_exrc", "_gvimrc",
    "_vimrc", "apache.conf", "apache2.conf", "autodelegate", "autohandler", "bash_*", "bashrc",
    "control", "dhandler", "external.in*", "gvimrc", "id_dsa", "id_ecdsa", "id_ecdsa_sk",
    "id_ed25519", "id_ed25519_sk", "id_rsa", "kshrc", "ldap.conf", "ldaprc", "lighttpd.conf",
    "makefile", "meson.build", "meson.options", "meson_options.txt", "nginx.conf", "pacman.conf",
    "poetry.lock", "sources.list", "squid.conf", "standard-modules.in", "termcap", "termcap.src",
    "terminfo", "terminfo.src", "todo.txt", "vimrc", "xorg.conf", "zshrc",
];
