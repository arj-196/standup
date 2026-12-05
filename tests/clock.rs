//! The clock seam: one wall-clock read, freezable with STANDUP_NOW
//! (ADR 0008 § the parity bar). Port of `tests/test_clock.py`, plus the
//! `datetime.fromisoformat` shapes the seam (and the Artifact store) accept,
//! each checked against CPython 3.14.

use std::sync::{Mutex, MutexGuard};

use chrono::{TimeDelta, TimeZone, Utc};
use standup::clock::{self, fromisoformat, Timestamp};

/// Tests run on threads of one process and the environment is process-wide:
/// every test here sets or clears STANDUP_NOW while holding this lock — the
/// Rust stand-in for pytest's `monkeypatch`, which is per-test by construction.
static ENV: Mutex<()> = Mutex::new(());

/// Holds [`ENV`]; clears STANDUP_NOW when dropped.
struct FrozenEnv {
    _guard: MutexGuard<'static, ()>,
}

impl Drop for FrozenEnv {
    fn drop(&mut self) {
        // SAFETY: every env mutation in this test binary happens under ENV.
        unsafe { std::env::remove_var(clock::ENV_VAR) };
    }
}

/// Set (`Some`) or unset (`None`) STANDUP_NOW for the life of the guard.
fn standup_now(value: Option<&str>) -> FrozenEnv {
    // A test that panicked while holding the lock (should_panic) poisons it;
    // the env it guards is reset on every acquisition anyway.
    let guard = ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // SAFETY: serialised by ENV; nothing else in this binary touches the env.
    unsafe {
        match value {
            Some(v) => std::env::set_var(clock::ENV_VAR, v),
            None => std::env::remove_var(clock::ENV_VAR),
        }
    }
    FrozenEnv { _guard: guard }
}

#[test]
fn test_unset_is_real_utc_now() {
    let _env = standup_now(None);
    let got = clock::now();
    // `got.utcoffset() == 0` is the type: a DateTime<Utc> has no other offset.
    assert!((Utc::now() - got).abs() < TimeDelta::seconds(5));
}

#[test]
fn test_empty_is_treated_as_unset() {
    let _env = standup_now(Some(""));
    assert!((Utc::now() - clock::now()).abs() < TimeDelta::seconds(5));
}

#[test]
fn test_z_suffix() {
    let _env = standup_now(Some("2026-01-15T12:00:00Z"));
    assert_eq!(clock::now(), Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap());
}

#[test]
fn test_offset_is_converted_to_utc() {
    let _env = standup_now(Some("2026-01-15T14:30:00+02:00"));
    assert_eq!(clock::now(), Utc.with_ymd_and_hms(2026, 1, 15, 12, 30, 0).unwrap());
}

#[test]
fn test_naive_is_taken_as_utc() {
    let _env = standup_now(Some("2026-01-15T12:00:00"));
    assert_eq!(clock::now(), Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap());
}

#[test]
fn test_garbage_raises_naming_the_variable() {
    let _env = standup_now(Some("not-a-time"));
    let err = clock::try_now().unwrap_err();
    assert!(err.contains("STANDUP_NOW"), "{err}");
}

// ── beyond the Python file: exact text and edge cases, checked against Python ──

#[test]
fn garbage_error_text_is_pythons() {
    // `str(ValueError)` from `STANDUP_NOW=… uv run python -c 'clock.now()'`
    for (raw, want) in [
        ("not-a-time", "STANDUP_NOW='not-a-time' is not an ISO-8601 instant (try 2026-01-15T12:00:00Z)"),
        ("it's  ", "STANDUP_NOW=\"it's  \" is not an ISO-8601 instant (try 2026-01-15T12:00:00Z)"),
        // the trailing z becomes +00:00 after the offset already there
        (
            "  2026-01-15T14:30:00+0230z ",
            "STANDUP_NOW='  2026-01-15T14:30:00+0230z ' is not an ISO-8601 instant (try 2026-01-15T12:00:00Z)",
        ),
    ] {
        let _env = standup_now(Some(raw));
        assert_eq!(clock::try_now().unwrap_err(), want, "{raw:?}");
    }
}

#[test]
#[should_panic(expected = "STANDUP_NOW='not-a-time' is not an ISO-8601 instant")]
fn now_panics_where_python_raises() {
    let _env = standup_now(Some("not-a-time"));
    clock::now();
}

#[test]
fn accepted_shapes_match_python() {
    // right-hand sides are Python's `clock.now().isoformat()`
    for (raw, want) in [
        ("2026-01-15", "2026-01-15T00:00:00+00:00"),
        ("2026-01-15 12:00:00.5", "2026-01-15T12:00:00.500000+00:00"),
        ("2026-W03-4T12", "2026-01-15T12:00:00+00:00"),
        ("2026-01-15T24:00Z", "2026-01-16T00:00:00+00:00"),
        ("  2026-01-15T14:30:00+0230 ", "2026-01-15T12:00:00+00:00"),
        ("2026-01-15T12:00:00z", "2026-01-15T12:00:00+00:00"),
    ] {
        let _env = standup_now(Some(raw));
        let got = clock::try_now().unwrap();
        assert_eq!(Timestamp::from(got).isoformat(), want, "{raw:?}");
    }
    // whitespace only reads the real clock, as empty does
    let _env = standup_now(Some(" \t\n\x1c"));
    assert!((Utc::now() - clock::try_now().unwrap()).abs() < TimeDelta::seconds(5));
}

/// Input → Python's `datetime.fromisoformat(input).isoformat()`, or `None`
/// where Python raises. Generated with `uv run python` on CPython 3.14;
/// covers date-only, space and arbitrary separators, week dates, compact
/// forms, fraction lengths 1–13 and `,`, `Z`, `+HH`, `+HHMM`, `+HH:MM`,
/// `+HH:MM:SS`, hour 24, and non-ASCII (one char as the separator, bytes
/// anywhere else). A differential fuzz of ~96k generated strings agreed on
/// every input except the sub-second offsets below.
const FROMISOFORMAT: &[(&str, Option<&str>)] = &[
    ("2026-01-15", Some("2026-01-15T00:00:00")),
    ("2026-01-15T12", Some("2026-01-15T12:00:00")),
    ("2026-01-15T12:00", Some("2026-01-15T12:00:00")),
    ("2026-01-15T12:00:00", Some("2026-01-15T12:00:00")),
    ("2026-01-15 12:00:00", Some("2026-01-15T12:00:00")),
    ("2026-01-15T12:00:00.1", Some("2026-01-15T12:00:00.100000")),
    ("2026-01-15T12:00:00.12", Some("2026-01-15T12:00:00.120000")),
    ("2026-01-15T12:00:00.123", Some("2026-01-15T12:00:00.123000")),
    ("2026-01-15T12:00:00.1234", Some("2026-01-15T12:00:00.123400")),
    ("2026-01-15T12:00:00.123456", Some("2026-01-15T12:00:00.123456")),
    ("2026-01-15T12:00:00.1234567", Some("2026-01-15T12:00:00.123456")),
    ("2026-01-15T12:00:00.123456789", Some("2026-01-15T12:00:00.123456")),
    ("2026-01-15T12:00:00,5", Some("2026-01-15T12:00:00.500000")),
    ("2026-01-15T12:00:00Z", Some("2026-01-15T12:00:00+00:00")),
    ("2026-01-15T12:00:00z", None),
    ("2026-01-15T12:00:00+02:00", Some("2026-01-15T12:00:00+02:00")),
    ("2026-01-15T12:00:00+0200", Some("2026-01-15T12:00:00+02:00")),
    ("2026-01-15T12:00:00+02", Some("2026-01-15T12:00:00+02:00")),
    ("2026-01-15T12:00:00-05:30", Some("2026-01-15T12:00:00-05:30")),
    ("2026-01-15T12:00:00+02:00:30", Some("2026-01-15T12:00:00+02:00:30")),
    ("2026-01-15T12:00:00+24:00", None),
    ("20260115", Some("2026-01-15T00:00:00")),
    ("20260115T120000", Some("2026-01-15T12:00:00")),
    ("2026-W03", Some("2026-01-12T00:00:00")),
    ("2026-W03-4", Some("2026-01-15T00:00:00")),
    ("2026W034", Some("2026-01-15T00:00:00")),
    ("2026-01-15x12:00:00", Some("2026-01-15T12:00:00")),
    ("2026-01-15T1200", Some("2026-01-15T12:00:00")),
    ("2026-01-15T120000", Some("2026-01-15T12:00:00")),
    ("2026-01-15T12:00:00.", None),
    ("2026-01-15T24:00:00", Some("2026-01-16T00:00:00")),
    ("2026-02-30", None),
    ("2026-1-5", None),
    ("not-a-time", None),
    ("", None),
    ("2026-01-15T12:00:00 ", None),
    ("2026-01-15T12:00:00+00:00", Some("2026-01-15T12:00:00+00:00")),
    ("2026-01-15T12:00:00.123456+02:00", Some("2026-01-15T12:00:00.123456+02:00")),
    ("2026-01-15T12:00:60", None),
    ("0001-01-01T00:00:00", Some("0001-01-01T00:00:00")),
    ("9999-12-31T23:59:59.999999", Some("9999-12-31T23:59:59.999999")),
    ("2026-01-15T12:00:00Z+01:00", None),
    ("2026-01-15T12Z", Some("2026-01-15T12:00:00+00:00")),
    ("2026-01-15T12:30Z", Some("2026-01-15T12:30:00+00:00")),
    ("2026-01-15T1230", Some("2026-01-15T12:30:00")),
    ("2026-01-15T12:00:00.5Z", Some("2026-01-15T12:00:00.500000+00:00")),
    ("2026-01-15T12:00:00-00:00", Some("2026-01-15T12:00:00+00:00")),
    ("2026-01-15T12:00:00+2:00", None),
    ("2026-01-15T12:0", None),
    ("2026-01-15T١٢:00:00", None),
    ("2026-01-15T12:00:00+02:3", None),
    ("2026-01-15T12:00:00+0230", Some("2026-01-15T12:00:00+02:30")),
    ("2026-01-15T12:00:00+023045", Some("2026-01-15T12:00:00+02:30:45")),
    ("2026-01-15T12:00:00.123456789+01:00", Some("2026-01-15T12:00:00.123456+01:00")),
    ("2026-01-15T25:00", None),
    ("2026-01-15T12:00:00 +01:00", Some("2026-01-15T12:00:00+01:00")),
    ("2026-01-15T", None),
    ("2026-01-15 ", None),
    ("2026-01-15T12:00:00.1234567891234", Some("2026-01-15T12:00:00.123456")),
    ("2026-01-15T12:00:00.9999999", Some("2026-01-15T12:00:00.999999")),
    ("2026-01-15T23:59:59.9999995", Some("2026-01-15T23:59:59.999999")),
    ("2026-01-15T12:00:00+02:00Z", None),
    ("2026-01-15T12:00:00.123Z", Some("2026-01-15T12:00:00.123000+00:00")),
    ("2026-01-15T12:00:00+00:00:00.000001", Some("2026-01-15T12:00:00+00:00")),
    ("2026-01-15T12:00:00+24:00:00", None),
    ("2026-01-15T12:00:00+0230:45", None),
    ("2026-01-15T12:00:00.12+0230", Some("2026-01-15T12:00:00.120000+02:30")),
    ("2026-01-15é12:00:00", Some("2026-01-15T12:00:00")),
    ("2026-01-15T12:00:00 Z", Some("2026-01-15T12:00:00+00:00")),
    ("2026-01-15T12:00Z", Some("2026-01-15T12:00:00+00:00")),
    ("2026-01-15T12+01:00", Some("2026-01-15T12:00:00+01:00")),
    ("2026-01-15T12:00:00.0", Some("2026-01-15T12:00:00")),
    ("2026-01-15T120000.5", Some("2026-01-15T12:00:00.500000")),
    ("2026-01-15T12:00:00+", None),
    ("0000-01-01", None),
    ("2026-01-15T12:00:00.123,4", None),
    ("2026-01-15T12:00:00,123456", Some("2026-01-15T12:00:00.123456")),
    ("2026-01-15é12:00", Some("2026-01-15T12:00:00")),
    ("20260115é1200", Some("2026-01-15T12:00:00")),
    ("2026W03é12", Some("2026-01-12T12:00:00")),
    ("2026-01-15T12é00", None),
    ("2026-01-15T12:00:00é+01:00", None),
    ("2026-01-15T12:00:00x+01:00", Some("2026-01-15T12:00:00+01:00")),
    ("2026-01-15😀12:00", Some("2026-01-15T12:00:00")),
    ("2026-01-15T1200é-05:30", None),
    ("2026-01-15T12:00:00.+01:00", Some("2026-01-15T12:00:00+01:00")),
    ("2026-01-15T1200005", None),
    ("2026-01-15T12:00:00+02:75", Some("2026-01-15T12:00:00+03:15")),
    ("2026-01-15T12:00:00.1234567x+01:00", Some("2026-01-15T12:00:00.123456+01:00")),
    ("9999-12-31T24:00", None),
    ("2026-02-28T24:00", Some("2026-03-01T00:00:00")),
    ("2026-02-30T24:00", None),
    ("2026-W53", Some("2026-12-28T00:00:00")),
    ("2020-W53-7", Some("2021-01-03T00:00:00")),
    ("0001-W01-1", Some("0001-01-01T00:00:00")),
];

#[test]
fn fromisoformat_matches_python() {
    for (raw, want) in FROMISOFORMAT {
        let got = fromisoformat(raw).map(|t| t.isoformat());
        assert_eq!(got.as_deref(), *want, "{raw:?}");
    }
}

/// The one shape Python accepts and Rust cannot hold: a UTC offset with a
/// non-zero sub-second part (chrono's `FixedOffset` is whole seconds).
/// Python's results are in the comments; Rust answers `None`.
#[test]
fn sub_second_offsets_are_unsupported() {
    for raw in [
        "2026-01-15T12:00:00+02:00:30.5",      // Python: 2026-01-15T12:00:00+02:00:30.500000
        "2026-01-15T12:00:00-23:59:59.999999", // Python: 2026-01-15T12:00:00-23:59:59.999999
    ] {
        assert_eq!(fromisoformat(raw), None, "{raw:?}");
    }
}

#[test]
fn equality_is_pythons() {
    let utc = fromisoformat("2026-01-15T12:00:00Z").unwrap();
    let plus2 = fromisoformat("2026-01-15T14:00:00+02:00").unwrap();
    let naive = fromisoformat("2026-01-15T12:00:00").unwrap();
    assert_eq!(utc, plus2); // same instant
    assert_ne!(utc, naive); // naive never equals aware
    assert_eq!(naive.to_utc(), utc.to_utc());
    assert_eq!(plus2.isoformat(), "2026-01-15T14:00:00+02:00"); // offset kept
}
