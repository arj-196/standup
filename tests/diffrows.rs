//! Port of the diffrows cases in `tests/test_unidiff.py` (the file-summary
//! line) and `tests/test_watch_render.py` (the body rows), plus structure
//! cases whose expected values were captured by running the Python build on
//! the same inputs (`uv run python`, rich 15.0.0, pygments 2.20.0).
//!
//! The Watch goldens in `test_watch_render.py` render a whole feed entry
//! through `watchui.EventWidget`; only their *body rows* are `diffrows`'
//! (ADR 0004 § the stream/UI boundary), so those rows are rebuilt here from
//! `sign_rows` with the Watch's body gutter — cols 1–9 of lane, then five
//! columns of dead space — and compared `rstrip`ed as the goldens are. The
//! header rows, the collapsed-window counter and a Call's key rows are owed by
//! the `watchui` port.

use standup::diffrows::*;
use standup::theme::{Depth, Span, Theme};

fn theme(depth: Depth) -> Theme {
    Theme::new(false, Some(depth))
}

/// The Watch's body gutter for session lane 1: `       ▏ ` then 5 blanks.
fn lane_gutter() -> Text {
    Text::plain_text("       ▏      ")
}

/// The body gutter of an unattributed (git-witnessed) row: `      · ` lane.
fn unattributed_gutter() -> Text {
    Text::plain_text("      ·       ")
}

fn rows(t: &Theme, sign: Option<&str>, code: &Text, gutter: &Text, width: i64, wrap: bool) -> Vec<String> {
    let mut layout = RowLayout::new(gutter, width);
    layout.cont_gutter = Some(gutter);
    layout.wrap = wrap;
    sign_rows(t, sign, code, &layout)
        .iter()
        .map(|r| r.plain().to_string())
        .collect()
}

fn rstripped(rows: &[String]) -> Vec<String> {
    rows.iter().map(|r| r.trim_end().to_string()).collect()
}

// --- one file-summary line for both surfaces (test_unidiff.py) ------------

/// `path · change · +N −M`, in `diffrows` beside the shared row shape
/// (ADR 0004 § the stream/UI boundary).
#[test]
fn the_file_summary_line_is_composed_once() {
    let t = theme(Depth::Truecolor);

    let line = file_summary(&t, "src/a.py", "modify", 2, 1, 0, None);

    assert_eq!(line.plain(), "src/a.py  modify  +2 −1");
}

/// `pad` aligns the change column down a list of ragged paths; standing alone
/// the line takes two spaces (ADR 0004 § the stream/UI boundary).
#[test]
fn the_file_summary_pads_the_path_column_to_a_width() {
    let t = theme(Depth::Truecolor);

    let line = file_summary(&t, "a.py", "create", 3, 0, 10, None);

    assert_eq!(line.plain(), "a.py      create  +3");
}

/// A binary file, or one the Attributed Diff could not read, says so where the
/// counts would be — never `+0 −0`, which claims an empty change
/// (ADR 0004 § the stream/UI boundary).
#[test]
fn the_file_summary_carries_a_note_instead_of_counts() {
    let t = theme(Depth::Truecolor);

    let line = file_summary(&t, "blob.bin", "modify", 0, 0, 0, Some("binary"));

    assert_eq!(line.plain(), "blob.bin  modify  binary");
}

// --- the Change Run's body rows (test_watch_render.py) --------------------

/// The expanded claimed run's body: removed side first, `−` glyph, the code
/// at col 17 (ADR 0004 § the Change Run).
#[test]
fn an_expanded_run_shows_every_line_and_counts_nothing() {
    let t = theme(Depth::Truecolor);
    let g = lane_gutter();
    let mut out = Vec::new();
    for code in styled_lines("ONE\nTWO", Some("src/alpha.py"), false) {
        out.extend(rows(&t, Some("-"), &code, &g, 100, true));
    }
    for code in styled_lines("one\ntwo\nthree\nfour\nfive", Some("src/alpha.py"), false) {
        out.extend(rows(&t, Some("+"), &code, &g, 100, true));
    }
    assert_eq!(
        rstripped(&out),
        [
            "       ▏      − ONE",
            "       ▏      − TWO",
            "       ▏      + one",
            "       ▏      + two",
            "       ▏      + three",
            "       ▏      + four",
            "       ▏      + five",
        ]
    );
}

/// Git's observation, unattributed: the lane reads `·` and the rows are the
/// same shape (ADR 0004 § the Change Run).
#[test]
fn a_git_witnessed_run_restates_and_carries_no_multiplier() {
    let t = theme(Depth::Truecolor);
    let g = unattributed_gutter();
    let mut out = Vec::new();
    for code in styled_lines("c", Some("notes/todo.md"), false) {
        out.extend(rows(&t, Some("-"), &code, &g, 100, true));
    }
    for code in styled_lines("a\nb\nd\ne", Some("notes/todo.md"), false) {
        out.extend(rows(&t, Some("+"), &code, &g, 100, true));
    }
    assert_eq!(
        rstripped(&out),
        [
            "      ·       − c",
            "      ·       + a",
            "      ·       + b",
            "      ·       + d",
            "      ·       + e",
        ]
    );
}

/// The wash is a rectangle from the sign column to full content width (ADR
/// 0004 § the removed-row field): a removed row is padded out with spaces to
/// carry it; an added row is emitted ragged and carries no wash.
#[test]
fn a_removed_row_is_washed_to_full_content_width() {
    let t = theme(Depth::Truecolor);
    let g = lane_gutter();

    let removed = &rows(&t, Some("-"), &styled_lines("ONE", Some("src/alpha.py"), false)[0], &g, 100, true)[0];
    let added = &rows(&t, Some("+"), &styled_lines("one", Some("src/alpha.py"), false)[0], &g, 100, true)[0];

    assert!(removed.trim_end().ends_with("− ONE") && removed.chars().count() == 100);
    assert!(added.trim_end().ends_with("+ one") && added.chars().count() == added.trim_end().chars().count());
}

/// Bash's command lines lead an expanded Call's body, shell-lexed, as context
/// rows (no sign) with the code at col 17 (ADR 0004 § Calls).
#[test]
fn an_expanded_bash_call_leads_with_its_command_then_its_other_keys() {
    let t = theme(Depth::Truecolor);
    let g = lane_gutter();
    let mut out = Vec::new();
    for line in ["cd src", "uv run pytest -x"] {
        out.extend(rows(&t, None, &lexed_command(line, false), &g, 100, true));
    }
    assert_eq!(
        rstripped(&out),
        ["       ▏        cd src", "       ▏        uv run pytest -x"]
    );
}

/// A body line is the change itself and may not be truncated silently, so it
/// folds onto further rows carrying the `↳` and the same left columns; wrap
/// off gives back the one-row-per-line grid (ADR 0004 § fold, don't clip).
#[test]
fn a_long_body_line_folds_by_default_and_clips_with_wrap_off() {
    let t = theme(Depth::Truecolor);
    let g = lane_gutter();
    let long = format!("x = {}", "y".repeat(90));
    let code = &styled_lines(&long, Some("src/wide.py"), false)[0];

    let y40 = "y".repeat(40);
    assert_eq!(
        rstripped(&rows(&t, Some("+"), code, &g, 56, true)),
        [
            "       ▏      + x =".to_string(),
            format!("       ▏      ↳ {y40}"),
            format!("       ▏      ↳ {y40}"),
            format!("       ▏      ↳ {}", "y".repeat(10)),
        ]
    );
    assert_eq!(
        rstripped(&rows(&t, Some("+"), code, &g, 56, false)),
        [format!("       ▏      + x = {}", "y".repeat(90))]
    );
}

// --- structure, against the Python build ----------------------------------

/// Whether a block is highlighted is pygments' decision — and it shows in the
/// text: a highlighted line is `justify="left"`, a fallback line is not, and
/// a fallback line has rich's control codes stripped.
#[test]
fn styled_lines_fall_back_exactly_where_python_does() {
    let left = Some(Justify::Left);
    type Case<'a> = (&'a str, Option<&'a str>, Vec<(&'a str, Option<Justify>)>);
    let cases: Vec<Case> = vec![
        ("x = 1\ny = 2", Some("a.py"), vec![("x = 1", left), ("y = 2", left)]),
        ("a\tb", Some("a.py"), vec![("a\tb", left)]),
        ("\nfoo", Some("a.py"), vec![("", None), ("foo", None)]),
        ("a\rb", Some("a.py"), vec![("ab", None)]),
        ("\u{feff}a", Some("a.py"), vec![("\u{feff}a", None)]),
        ("a\x07b", Some("a.py"), vec![("ab", None)]),
        ("a\x00b", Some("a.py"), vec![("a\x00b", left)]),
        ("\n\n", Some("a.py"), vec![("", left), ("", None), ("", None)]),
        ("a\n\n", Some("a.py"), vec![("a", left), ("", None), ("", None)]),
        ("a\r\nb", Some("a.py"), vec![("a", None), ("b", None)]),
        ("x", Some("a.zzz"), vec![("x", None)]),
        ("x", None, vec![("x", None)]),
        ("", Some("a.py"), vec![("", None)]),
        ("x\n", Some("Makefile"), vec![("x", left), ("", None)]),
        ("x", Some("notes/README"), vec![("x", None)]),
        ("a\n\nb\n", Some("src/m.rs"), vec![("a", left), ("", left), ("b", left), ("", None)]),
        ("x", Some("a.toml"), vec![("x", left)]),
    ];
    for (code, path, want) in cases {
        let got: Vec<(String, Option<Justify>)> = styled_lines(code, path, true)
            .iter()
            .map(|l| (l.plain().to_string(), l.justify))
            .collect();
        let want: Vec<(String, Option<Justify>)> =
            want.into_iter().map(|(s, j)| (s.to_string(), j)).collect();
        assert_eq!(got, want, "styled_lines({code:?}, {path:?})");
    }
}

#[test]
fn lexed_command_falls_back_exactly_where_python_does() {
    let left = Some(Justify::Left);
    for (cmd, plain, justify) in [
        ("ls -la", "ls -la", left),
        ("a\nb", "a\nb", None),
        ("a\rb", "ab", None),
        ("", "", left),
        ("echo 'hi'  ", "echo 'hi'  ", left),
        ("\u{feff}ls", "\u{feff}ls", None),
    ] {
        let t = lexed_command(cmd, true);
        assert_eq!((t.plain(), t.justify), (plain, justify), "lexed_command({cmd:?})");
    }
}

#[test]
fn a_lexer_exists_for_the_same_filenames_as_in_pygments() {
    for (name, want) in [
        ("a.py", true),
        ("Makefile", true),
        ("Makefile.am", true),
        ("x.toml", true),
        ("foo.zzz", false),
        ("README", false),
        ("a.PY", false),
        ("Dockerfile", true),
        ("x.1", true),
        ("CMakeLists.txt", true),
        (".bashrc", true),
        ("src/", false),
        ("dir/x.php5", true),
        ("a.xpm", true),
        ("a.xqm", true),
        ("foo.lasso9", true),
        ("y.gsed", true),
        ("Kconfig.debug", true),
        ("x.json", true),
        ("x.md", true),
        ("x.ts", true),
        ("x.tsx", true),
        ("x.yaml", true),
        ("weird[1].c", true),
        (".bash_profile", true),
    ] {
        assert_eq!(pygments_has_lexer(name), want, "{name}");
    }
}

#[test]
fn cells_are_measured_as_rich_measures_them() {
    for (s, want) in [
        ("abc", 3),
        ("日本語", 6),
        ("a\u{301}b", 2),
        ("👍", 2),
        ("👨\u{200d}👩\u{200d}👧", 2),
        ("#\u{fe0f}", 2),
        ("a\tb", 2),
        ("\x00x", 1),
        ("\x1bx", 1),
        ("e\u{301}\u{301}", 1),
        ("\u{200d}ab", 1),
        ("ab\u{200d}", 2),
        ("☺\u{fe0f}x", 3),
        ("\u{3000}", 2),
        ("한국어 text", 11),
    ] {
        assert_eq!(cell_len(s), want, "cell_len({s:?})");
    }
    let family = "👨\u{200d}👩\u{200d}👧";
    for (s, w, want) in [
        ("日本語テキスト", 3, vec!["日", "本", "語", "テ", "キ", "ス", "ト"]),
        ("abcdefg", 3, vec!["abc", "def", "g"]),
        ("a日b本c", 2, vec!["a", "日", "b", "本", "c"]),
    ] {
        assert_eq!(chop_cells(s, w), want, "chop_cells({s:?}, {w})");
    }
    assert_eq!(chop_cells(&format!("{family}xy"), 2), vec![family, "xy"]);
    for (s, w, want) in [
        ("日本語", 3, "日 "),
        ("日本語", 4, "日本"),
        ("abc", 5, "abc  "),
        ("abc", -1, "ab"),
        ("日本", 0, ""),
        ("ab日本", 3, "ab "),
    ] {
        assert_eq!(set_cell_size(s, w), want, "set_cell_size({s:?}, {w})");
    }
}

/// `sign_rows` plain text, *not* rstripped: a highlighted line's folded rows
/// are padded to the fold width, a plain line's are not, the removed wash pads
/// only where backgrounds are painted (truecolor/256), CJK folds by cells, tabs
/// expand inside a fold, and the bounded tail is counted.
#[test]
fn sign_rows_match_python_to_the_trailing_space() {
    let prose = "value = compute(alpha, beta, gamma, delta, epsilon)";
    let x50 = "x".repeat(50);
    let y50 = "y".repeat(50);
    #[allow(clippy::type_complexity)]
    let cases: Vec<(Depth, Option<&str>, &str, &str, i64, bool, usize, &str, Option<&str>, Vec<String>)> = vec![
        (Depth::None, Some("+"), prose, "a.py", 30, true, 40, "  12 ", None,
         vec!["  12 + value = compute(alpha, ".into(), "     ↳ beta, gamma, delta,    ".into(), "     ↳ epsilon)               ".into()]),
        (Depth::None, Some("+"), prose, "a.zzz", 30, true, 40, "  12 ", None,
         vec!["  12 + value = compute(alpha, ".into(), "     ↳ beta, gamma, delta, ".into(), "     ↳ epsilon)".into()]),
        (Depth::None, Some("-"), prose, "a.py", 30, true, 40, "  12 ", None,
         vec!["  12 − value = compute(alpha, ".into(), "     ↳ beta, gamma, delta,    ".into(), "     ↳ epsilon)               ".into()]),
        (Depth::Truecolor, Some("-"), prose, "a.py", 30, true, 40, "  12 ", None,
         vec!["  12 − value = compute(alpha, ".into(), "     ↳ beta, gamma, delta,    ".into(), "     ↳ epsilon)               ".into()]),
        (Depth::Truecolor, Some("-"), "short", "a.zzz", 30, true, 40, "  12 ", None,
         vec!["  12 − short                  ".into()]),
        (Depth::Ansi256, Some("-"), "short", "a.zzz", 30, true, 40, "  12 ", None,
         vec!["  12 − short                  ".into()]),
        (Depth::Ansi16, Some("-"), "short", "a.zzz", 30, true, 40, "  12 ", None,
         vec!["  12 − short".into()]),
        (Depth::None, None, "context line here that is long enough to fold over", "a.py", 24, true, 40, "", None,
         vec!["  context line here that".into(), "↳ is long enough to fold".into(), "↳ over                  ".into()]),
        (Depth::None, Some("+"), "日本語のテキストがここにあります、とても長い行です", "a.py", 20, true, 40, "  12 ", Some("  .. "),
         vec!["  12 + 日本語のテキ ".into(), "  .. ↳ ストがここに ".into(), "  .. ↳ あります、と ".into(), "  .. ↳ ても長い行で ".into(), "  .. ↳ す           ".into()]),
        (Depth::None, Some("+"), "\tindented\twith\ttabs and more words to fold here", "a.zzz", 24, true, 40, "  12 ", None,
         vec!["  12 +         indented ".into(), "     ↳ with    tabs and ".into(), "     ↳ more words to ".into(), "     ↳ fold here".into()]),
        (Depth::None, Some("+"), &x50, "a.py", 20, true, 2, "  12 ", None,
         vec!["  12 + xxxxxxxxxxxxx".into(), "     ↳ xxxxxxxxxxxxx".into(), "     ↳ … +26 chars".into()]),
        (Depth::None, Some("+"), &x50, "a.py", 20, false, 40, "  12 ", None,
         vec![format!("  12 + {x50}")]),
        (Depth::Truecolor, Some("-"), &y50, "a.py", 20, false, 40, "  12 ", None,
         vec![format!("  12 − {y50}")]),
        (Depth::None, Some("−"), "removed glyph sign", "a.py", 40, true, 40, "  12 ", None,
         vec!["  12 − removed glyph sign".into()]),
        (Depth::None, Some("+"), "spaces    between     words      wide   ", "a.py", 20, true, 40, "", None,
         vec!["+ spaces    between ".into(), "↳ words      wide   ".into()]),
        (Depth::None, Some("+"), "ab", "a.py", 3, true, 40, "  12 ", None,
         vec!["  12 + ab".into()]),
    ];
    for (depth, sign, code, path, width, wrap, wrap_rows, gutter, cont, want) in cases {
        let t = theme(depth);
        let code_text = &styled_lines(code, Some(path), depth == Depth::None)[0];
        let g = Text::plain_text(gutter);
        let cg = cont.map(Text::plain_text);
        let layout = RowLayout {
            gutter: &g,
            cont_gutter: cg.as_ref(),
            width,
            wrap,
            wrap_rows,
        };
        let got: Vec<String> = sign_rows(&t, sign, code_text, &layout)
            .iter()
            .map(|r| r.plain().to_string())
            .collect();
        assert_eq!(got, want, "sign_rows({depth:?}, {sign:?}, {code:?}, {path}, {width})");
    }
}

#[test]
fn fold_counts_the_tail_past_wrap_rows() {
    let t = theme(Depth::None);
    let rows: Vec<String> = fold(&t, &Text::plain_text(&"a".repeat(25)), 10, true, 2)
        .iter()
        .map(|r| r.plain().to_string())
        .collect();
    assert_eq!(rows, ["aaaaaaaaaa", "aaaaaaaaaa", "… +5 chars"]);
}

/// The styled runs, rendered at truecolor, are byte-for-byte what rich's
/// console prints for the same Texts — including the row's base style (the
/// gutter's) running under every span, and the wash merging the code and its
/// padding into one run.
#[test]
fn segments_render_as_rich_prints_them() {
    let t = theme(Depth::Truecolor);
    let ansi = |text: &Text| -> String { text.segments().iter().map(Span::render).collect() };

    assert_eq!(
        ansi(&file_summary(&t, "src/a.py", "modify", 2, 1, 0, None)),
        "\x1b[38;2;138;147;162msrc/\x1b[0m\x1b[1;38;2;220;227;236ma\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+2\x1b[0m\x1b[38;2;240;113;120m −1\x1b[0m"
    );
    assert_eq!(
        ansi(&file_summary(&t, "blob.bin", "modify", 0, 0, 0, Some("binary"))),
        "\x1b[1;38;2;220;227;236mblob\x1b[0m\x1b[38;2;111;168;184m.bin\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;99;109;124mbinary\x1b[0m"
    );
    let g = Text::new("  7 ", t.style("muted"));
    let row = &sign_rows(&t, Some("-"), &Text::plain_text("gone"), &RowLayout::new(&g, 14))[0];
    assert_eq!(
        ansi(row),
        "\x1b[38;2;138;147;162m  7 \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;138;147;162;48;2;41;26;30mgone    \x1b[0m"
    );
}

/// D3: token colours may differ from pygments, but every token is
/// foreground-only (the monokai page is stripped) and NO_COLOR keeps only the
/// attributes.
#[test]
fn token_styles_are_foreground_only_and_hueless_under_no_color() {
    let lit = &styled_lines("def f(x):  # hi\n    return 'a' + 1", Some("a.py"), false);
    let spans: Vec<_> = lit.iter().flat_map(|l| l.spans.iter()).collect();
    assert!(!spans.is_empty());
    assert!(spans.iter().all(|s| s.style.bgcolor.is_none() && s.style.color.is_some()));
    let comment_start = "def f(x):  ".chars().count();
    let comment = lit[0].spans.iter().find(|s| s.start == comment_start).expect("a span at the comment");
    assert_eq!(comment.style.color, TokenRole::Comment.theme_style().color);

    let bare = &styled_lines("def f(x):  # hi", Some("a.py"), true)[0];
    assert!(!bare.spans.is_empty());
    assert!(bare.spans.iter().all(|s| s.style.color.is_none() && s.style.bgcolor.is_none()
        && s.style.bold == Some(false) && s.style.italic == Some(false)));
    assert_eq!(bare.plain(), "def f(x):  # hi");
}
