//! The Derived Cache (ADR 0001 § the Derived Cache): a pure accelerator.
//! Port of `src/standup/cache.py`.
//!
//! **The file.** Python's is `~/.standup/cache/cache.db`; until cutover this
//! build keeps its own, `cache-rs.db`, beside it (ADR 0008 § the separate cache
//! file) — two builds sharing one file would each read the other's stamp as
//! foreign and rebuild it, forever. The `cache/` subdirectory is deliberate:
//! the `~/.standup` root is durable and holds non-recomputable data (Session
//! Briefs), so only `cache/` is disposable. `rm -rf ~/.standup/cache` is
//! always safe; the root is not.
//!
//! Holds results derived deterministically from the session logs of both
//! agents (ADR 0001 § two dialects, one reading) — one row per session file
//! (the swept Session), the typed full reading beside it (ADR 0001 § the one
//! log reader), an immutable `commit_files(sha)` table, and detected Loops.
//! What hunk attribution matches against (ADR 0007 § Decision) is a projection
//! of the typed reading, so it is served by that row rather than stored a
//! second time. Keyed on (size, mtime_ns) so a stale entry is always detected
//! and reparsed; output is byte-identical whether the cache is warm, cold, or
//! deleted.
//!
//! Each of those is one **[`Derivation`]**, declared once in [`DERIVED`] —
//! kind, codec, whose version invalidates it, and how its live keys are
//! enumerated. Everything else follows from the declaration: the table, the
//! stat key, the buffered write, the prune, and the whole get/compute/put
//! dance, which callers ask for as a single `derive()` (ADR 0001 § the
//! accelerator protocol). Nothing here knows what a Session, a Loop or a
//! commit *is*; the owning module keeps its own typed round-trip and hands it
//! over as `load`/`dump`.
//!
//! *Derivation*, not *Artifact*: an *Artifact* is the durable out-of-band kind
//! (ADR 0003 § the Artifact store), which is the opposite of disposable.
//!
//! The cache is disposable, at three depths and never as an error the user
//! sees: a row whose declared version moved on, or that cannot be read, costs
//! a recompute; a DB that cannot be opened, or that a newer Standup stamped
//! with a schema this one may not know, is deleted and rebuilt cold; and if
//! `~/.standup` cannot be used at all, a [`NullCache`] keeps the CLI working
//! with zero caching.
//!
//! **Stored shape.** A value crosses the SQLite boundary as JSON
//! (`serde_json::Value`), exactly as Python's `json.dumps` rows do. The bytes
//! differ (compact separators, no `ensure_ascii`) — harmless, since this file
//! is read by the Rust build alone; it moves the 8 MiB blob cap's boundary by
//! a few bytes of compressed size, which changes no output.
//!
//! **Threads.** Single-threaded, like Python's: the only thread pools
//! (`gitstate::discover_repos`, the LLM pass fan-out) never touch the cache.
//! A [`Cache`] owns a `rusqlite::Connection`, which is `Send` but not `Sync`,
//! and every method takes `&mut self`.

use std::collections::BTreeSet;
use std::fs::{self, Metadata};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use indexmap::IndexMap;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params_from_iter, Connection, OptionalExtension};
use serde_json::Value;

use crate::logs::{self, Roots};

pub const SCHEMA_VERSION: i64 = 5;
/// bump when session parse logic changes (invalidates rows)
pub const PARSER_VERSION: i64 = 2;

/// The Rust build's cache file name until cutover (ADR 0008 § the separate
/// cache file); Python's is `cache.db`, in the same directory.
pub const CACHE_FILE: &str = "cache-rs.db";

/// `~/.standup/cache/cache-rs.db`, resolved from `$HOME` at *call* time.
/// (Python's `CACHE_PATH` is frozen at import; its tests rebind it. Here a
/// test hands [`open_cache_at`] a temp path instead.)
pub fn cache_path() -> PathBuf {
    crate::artifacts::default_root().join("cache").join(CACHE_FILE)
}

/// The ceiling on one compressed blob row (the typed reading). A session that
/// wrote a hundred large files should not be allowed to grow the DB without
/// bound, and declining the write costs a reparse and changes no output —
/// which is exactly what a pure accelerator may do.
pub const MAX_BLOB_BYTES: usize = 8 * 1024 * 1024;

// ── the stat key ────────────────────────────────────────────────────────────

/// What a stat-keyed row is keyed on: a log's size and mtime_ns, so an
/// appended turn is always detected (ADR 0001 § the Derived Cache).
///
/// `mtime` rides along, from the same `stat` — it is not part of the key, but
/// it is what the caller dates its reading by, and a second `stat` to get it
/// could disagree with the one the row was keyed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub size: i64,
    pub mtime_ns: i64,
    pub mtime: DateTime<Utc>,
}

impl Stamp {
    /// The stamp of a file, or `None` when it cannot be stat'd — a log a view
    /// asked for by path may have been deleted under it, and an uncacheable
    /// read is still a read.
    pub fn of(path: &Path) -> Option<Stamp> {
        let meta = fs::metadata(path).ok()?;
        let (mtime_ns, mtime) = mtime_of(&meta)?;
        Some(Stamp { size: meta.len() as i64, mtime_ns, mtime })
    }
}

/// A file's `st_mtime_ns`, and its mtime as Python's
/// `datetime.fromtimestamp(st_mtime, tz=timezone.utc)` sees it — `st_mtime`
/// being the float `sec + nsec * 1e-9`, its fraction rounded half-even to
/// microseconds. Mirrored so a boundary comparison lands on the same side in
/// both builds.
pub(crate) fn mtime_of(meta: &Metadata) -> Option<(i64, DateTime<Utc>)> {
    #[cfg(unix)]
    let (sec, nsec) = {
        use std::os::unix::fs::MetadataExt;
        (meta.mtime(), meta.mtime_nsec())
    };
    #[cfg(not(unix))]
    let (sec, nsec) = {
        let modified = meta.modified().ok()?;
        let nanos: i128 = match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        (nanos.div_euclid(1_000_000_000) as i64, nanos.rem_euclid(1_000_000_000) as i64)
    };
    let mtime_ns = sec.checked_mul(1_000_000_000)?.checked_add(nsec)?;
    Some((mtime_ns, py_fromtimestamp(sec as f64 + nsec as f64 * 1e-9)?))
}

/// `_PyTime_DoubleToDenominator(…, 1e6, ROUND_HALF_EVEN)`, then a UTC datetime.
fn py_fromtimestamp(t: f64) -> Option<DateTime<Utc>> {
    let mut intpart = t.trunc();
    let mut floatpart = (t - intpart) * 1e6;
    let mut rounded = floatpart.round();
    if (floatpart - rounded).abs() == 0.5 {
        rounded = 2.0 * (floatpart / 2.0).round();
    }
    floatpart = rounded;
    if floatpart >= 1e6 {
        floatpart -= 1e6;
        intpart += 1.0;
    } else if floatpart < 0.0 {
        floatpart += 1e6;
        intpart -= 1.0;
    }
    DateTime::from_timestamp(intpart as i64, (floatpart as u32) * 1000)
}

// ── codecs ──────────────────────────────────────────────────────────────────

/// How a row's value crosses the SQLite boundary. Both directions may answer
/// `None` — "cannot or should not be stored", and "unreadable, reparse" — and
/// neither is an error, because refusing a row changes no output.
///
/// An enum where Python has a dataclass of two callables: the codecs are a
/// closed set, and the blob cap is data the enum variant carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// JSON text in a TEXT column.
    TextJson,
    /// zlib-compressed JSON (level 6, as Python's) in a BLOB column, declined
    /// above `max_bytes` compressed.
    ZlibJson { max_bytes: usize },
}

pub const TEXT_JSON: Codec = Codec::TextJson;
/// zlib-compressed, for a reading that carries the literal text of every edit
/// and every prompt, which compresses several-fold as source.
pub const ZLIB_JSON: Codec = Codec::ZlibJson { max_bytes: MAX_BLOB_BYTES };

impl Codec {
    pub fn column_type(&self) -> &'static str {
        match self {
            Codec::TextJson => "TEXT",
            Codec::ZlibJson { .. } => "BLOB",
        }
    }

    /// A storable column value, or `None` when it cannot or should not be
    /// stored (see [`MAX_BLOB_BYTES`]).
    pub fn encode(&self, data: &Value) -> Option<SqlValue> {
        let text = serde_json::to_string(data).ok()?;
        match self {
            Codec::TextJson => Some(SqlValue::Text(text)),
            Codec::ZlibJson { max_bytes } => {
                let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(6));
                enc.write_all(text.as_bytes()).ok()?;
                let blob = enc.finish().ok()?;
                (blob.len() <= *max_bytes).then_some(SqlValue::Blob(blob))
            }
        }
    }

    /// A stored value back, or `None` when the row is unreadable (→ reparse).
    pub fn decode(&self, raw: ValueRef<'_>) -> Option<Value> {
        match (self, raw) {
            (Codec::TextJson, ValueRef::Text(b) | ValueRef::Blob(b)) => serde_json::from_slice(b).ok(),
            (Codec::ZlibJson { .. }, ValueRef::Blob(b)) => {
                let mut out = Vec::new();
                ZlibDecoder::new(b).read_to_end(&mut out).ok()?;
                let text = String::from_utf8(out).ok()?;
                serde_json::from_str(&text).ok()
            }
            _ => None,
        }
    }
}

// ── the declarations ────────────────────────────────────────────────────────

/// One derived artifact the cache accelerates, declared whole.
///
/// * `kind` — its name, and its table, whose DDL follows from the rest;
/// * `codec` — how its value is stored, and its right to refuse a row;
/// * `version_column`/`version` — what invalidates every row of it, read from
///   the owning module at query time (a `fn` pointer to that module's
///   constant, so the cache holds no copy). A pair: declare both or neither;
/// * `stat_keyed` — keyed on `(key, size, mtime_ns)` like a log, or on the key
///   alone for something immutable by construction (a commit's file list);
/// * `live_keys` — how its keys are *enumerated*, which is what `prune`
///   deletes against. Declared here rather than passed in, because liveness is
///   a rule about which files exist and a derivation keyed on something the
///   Session sweep never produces (a subagent transcript, ADR 0002 § subagent
///   usage) would otherwise have to be remembered somewhere else. `None`
///   means the rows are never pruned.
#[derive(Debug, Clone, Copy)]
pub struct Derivation {
    pub kind: &'static str,
    pub codec: Codec,
    pub key_column: &'static str,
    pub data_column: &'static str,
    pub version_column: Option<&'static str>,
    pub version: Option<fn() -> i64>,
    pub stat_keyed: bool,
    pub live_keys: Option<fn(&Roots) -> BTreeSet<String>>,
}

impl Derivation {
    /// A declaration with Python's field defaults: TEXT_JSON, `session_id` /
    /// `data` columns, no version, stat-keyed, never pruned.
    pub const fn new(kind: &'static str) -> Self {
        Derivation {
            kind,
            codec: TEXT_JSON,
            key_column: "session_id",
            data_column: "data",
            version_column: None,
            version: None,
            stat_keyed: true,
            live_keys: None,
        }
    }
}

fn parser_version() -> i64 {
    PARSER_VERSION
}

fn reader_version() -> i64 {
    logs::READER_VERSION
}

/// `loops.DETECTOR_VERSION`, owned by `loops`.
fn detector_version() -> i64 {
    crate::loops::DETECTOR_VERSION
}

pub const SESSIONS: Derivation = Derivation {
    version_column: Some("parser_version"),
    version: Some(parser_version),
    live_keys: Some(logs::session_log_ids),
    ..Derivation::new("sessions")
};
/// immutable by sha, so no version and no stat: a commit's file list cannot
/// change under its own hash, and a sha nobody asks for again costs one row
pub const COMMIT_FILES: Derivation =
    Derivation { key_column: "sha", data_column: "files", stat_keyed: false, ..Derivation::new("commit_files") };
pub const LOOPS: Derivation = Derivation {
    version_column: Some("detector_version"),
    version: Some(detector_version),
    live_keys: Some(logs::session_log_ids),
    ..Derivation::new("loops")
};
/// the typed full reading (ADR 0001 § the one log reader) — the one
/// derivation whose keys include logs the Session sweep never enumerates
pub const LOGS: Derivation = Derivation {
    codec: ZLIB_JSON,
    version_column: Some("reader_version"),
    version: Some(reader_version),
    live_keys: Some(logs::readable_log_ids),
    ..Derivation::new("logs")
};

pub static DERIVED: &[Derivation] = &[SESSIONS, COMMIT_FILES, LOOPS, LOGS];

// ── the cache, and its null twin ────────────────────────────────────────────

/// What a view holds: an open [`Cache`] or a [`NullCache`], behind one
/// `Box<dyn DerivedCache>` (a *trait object* — Python duck-types the two).
///
/// The trait's methods are the object-safe core, over the stored JSON shape;
/// the typed call a caller makes, [`derive`](trait.DerivedCache.html#method.derive),
/// is an inherent method on `dyn DerivedCache` because a generic method
/// cannot live in a trait used as an object.
pub trait DerivedCache {
    /// `true` for the [`NullCache`]: `derive` is then just `compute()`.
    fn is_null(&self) -> bool;
    /// A decoded row for this key and stamp — the write buffer first, then
    /// the DB — or `None` on a miss, an unreadable row, or a stored JSON null.
    fn lookup(&mut self, spec: &Derivation, key: &str, stamp: Option<&Stamp>) -> Option<Value>;
    /// Buffer one row for `flush` (JSON null, an uncacheable stamp, and a
    /// value the codec declines are silently not stored).
    fn record(&mut self, spec: &Derivation, key: &str, stamp: Option<&Stamp>, stored: Value);
    /// Drop the rows of logs that are gone, each derivation against its own
    /// enumerator over the log roots. Roots that are not there enumerate
    /// nothing, which would read as "everything is dead" — so with none
    /// present, nothing is pruned. Applied at `flush`.
    fn prune(&mut self, roots: &Roots);
    /// Apply all buffered writes and pruning in one transaction, then close.
    fn flush(&mut self);
}

impl dyn DerivedCache + '_ {
    /// The whole get/compute/put dance for one derived value.
    ///
    /// `load`/`dump` are the owning module's typed round-trip over the stored
    /// shape. Either side may bow out and cost a recompute and nothing else:
    /// `load` returning `None` means "unreadable row", `dump` returning `None`
    /// means "do not store this".
    pub fn derive<T>(
        &mut self,
        spec: &Derivation,
        key: &str,
        stamp: Option<&Stamp>,
        compute: impl FnOnce() -> T,
        load: impl FnOnce(Value) -> Option<T>,
        dump: impl FnOnce(&T) -> Option<Value>,
    ) -> T {
        if self.is_null() {
            return compute();
        }
        if let Some(value) = self.lookup(spec, key, stamp).and_then(load) {
            return value;
        }
        let value = compute();
        // nothing to key it on: the read was uncacheable, so do not dump
        if stamp.is_some() || !spec.stat_keyed {
            if let Some(stored) = dump(&value) {
                self.record(spec, key, stamp, stored);
            }
        }
        value
    }

    /// `derive` with `load`/`dump` omitted: the stored shape *is* the value.
    pub fn derive_value(
        &mut self,
        spec: &Derivation,
        key: &str,
        stamp: Option<&Stamp>,
        compute: impl FnOnce() -> Value,
    ) -> Value {
        self.derive(spec, key, stamp, compute, Some, |v| Some(v.clone()))
    }
}

/// No-op fallback when the on-disk cache is unusable.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullCache;

impl DerivedCache for NullCache {
    fn is_null(&self) -> bool {
        true
    }
    fn lookup(&mut self, _: &Derivation, _: &str, _: Option<&Stamp>) -> Option<Value> {
        None
    }
    fn record(&mut self, _: &Derivation, _: &str, _: Option<&Stamp>, _: Value) {}
    fn prune(&mut self, _: &Roots) {}
    fn flush(&mut self) {}
}

/// One kind's buffered rows: key → (stamp written under, encoded value).
type Buffered = IndexMap<String, (Option<Stamp>, SqlValue)>;

pub struct Cache {
    /// `None` once flushed (Python's closed connection: every read misses).
    conn: Option<Connection>,
    /// the declarations this DB was opened with ([`DERIVED`] outside tests)
    derived: Vec<Derivation>,
    /// kind → key → (stamp, encoded value), applied in one transaction by
    /// `flush`. Read back before the DB is, so one command derives a value
    /// once however many views ask for it.
    buffer: IndexMap<&'static str, Buffered>,
    /// The prune's live-key enumeration, started by `prune()` and collected by
    /// `flush` — see [`live_key_walk`].
    prune_walk: Option<std::thread::JoinHandle<Vec<BTreeSet<String>>>>,
}

impl Cache {
    fn new(conn: Connection, derived: Vec<Derivation>) -> Self {
        let buffer = derived.iter().map(|spec| (spec.kind, IndexMap::new())).collect();
        Cache { conn: Some(conn), derived, buffer, prune_walk: None }
    }

    fn buffered(&self, spec: &Derivation, key: &str, stamp: Option<&Stamp>) -> Option<SqlValue> {
        let (written, row) = self.buffer.get(spec.kind)?.get(key)?;
        (written.as_ref() == stamp).then(|| row.clone())
    }

    fn stored(&self, spec: &Derivation, key: &str, stamp: Option<&Stamp>) -> Option<SqlValue> {
        let conn = self.conn.as_ref()?;
        let mut clauses = vec![format!("{}=?", spec.key_column)];
        let mut params = vec![SqlValue::Text(key.to_string())];
        if spec.stat_keyed {
            let stamp = stamp?;
            clauses.push("size=?".into());
            clauses.push("mtime_ns=?".into());
            params.push(SqlValue::Integer(stamp.size));
            params.push(SqlValue::Integer(stamp.mtime_ns));
        }
        if let (Some(column), Some(version)) = (spec.version_column, spec.version) {
            clauses.push(format!("{column}=?"));
            params.push(SqlValue::Integer(version()));
        }
        let sql = format!("SELECT {} FROM {} WHERE {}", spec.data_column, spec.kind, clauses.join(" AND "));
        conn.query_row(&sql, params_from_iter(params), |r| r.get::<_, SqlValue>(0)).optional().ok().flatten()
    }

    fn columns(spec: &Derivation) -> Vec<&'static str> {
        let mut cols = vec![spec.key_column];
        if spec.stat_keyed {
            cols.extend(["size", "mtime_ns"]);
        }
        if let Some(column) = spec.version_column {
            cols.push(column);
        }
        cols.push(spec.data_column);
        cols
    }

    fn insert_sql(spec: &Derivation) -> String {
        let cols = Self::columns(spec);
        let marks = vec!["?"; cols.len()].join(",");
        format!("INSERT OR REPLACE INTO {}({}) VALUES({marks})", spec.kind, cols.join(","))
    }

    fn values(spec: &Derivation, key: &str, stamp: Option<&Stamp>, row: &SqlValue) -> Vec<SqlValue> {
        let mut values = vec![SqlValue::Text(key.to_string())];
        if spec.stat_keyed {
            // recorded only with a stamp (see `record`)
            let stamp = stamp.expect("a stat-keyed row is buffered only with its stamp");
            values.push(SqlValue::Integer(stamp.size));
            values.push(SqlValue::Integer(stamp.mtime_ns));
        }
        if let (Some(_), Some(version)) = (spec.version_column, spec.version) {
            values.push(SqlValue::Integer(version()));
        }
        values.push(row.clone());
        values
    }

    fn write(&mut self, conn: &mut Connection) -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        for spec in &self.derived {
            let Some(rows) = self.buffer.get(spec.kind).filter(|r| !r.is_empty()) else {
                continue;
            };
            let mut stmt = tx.prepare(&Self::insert_sql(spec))?;
            for (key, (stamp, row)) in rows {
                stmt.execute(params_from_iter(Self::values(spec, key, stamp.as_ref(), row)))?;
            }
        }
        self.apply_prune(&tx)?;
        tx.commit()
    }

    fn apply_prune(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        let Some(walk) = self.prune_walk.take() else {
            return Ok(());
        };
        // A walk that panicked answers nothing, and pruning nothing only
        // costs the next run a smaller cache.
        let Ok(lives) = walk.join() else {
            return Ok(());
        };
        for (spec, live) in self.derived.iter().zip(lives) {
            if spec.live_keys.is_none() {
                continue;
            }
            let mut stmt = conn.prepare(&format!("SELECT {} FROM {}", spec.key_column, spec.kind))?;
            let existing: Vec<String> =
                stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<_>>()?;
            let delete = format!("DELETE FROM {} WHERE {}=?", spec.kind, spec.key_column);
            for key in existing.iter().filter(|k| !live.contains(*k)) {
                conn.execute(&delete, [key])?;
            }
        }
        Ok(())
    }
}

/// Enumerate every derivation's live keys on a background thread, the
/// derivations side by side, and each *distinct* enumerator once (Sessions
/// and Loops share one: a walk of the whole log tree is the cost, and it is
/// the same walk).
///
/// Started when the sweep tells the cache the logs are on disk, so it runs
/// while the view does its own (git) work, and `flush` only collects it.
/// The cost of asking early rather than at flush: a log born in between is
/// not in the set, so a row written for it this run is pruned — it is parsed
/// again next time and nothing else changes, which is all a miss ever costs.
/// A log deleted in between is simply pruned one run later.
///
/// One entry per derivation, in declaration order; a derivation with no
/// enumerator gets an empty set that `apply_prune` never reads.
fn live_key_walk(derived: Vec<Derivation>, roots: Roots) -> Vec<BTreeSet<String>> {
    // fn pointers compare by address; two enumerators that merged into one
    // would be one function with one answer, so sharing a walk stays right.
    let mut distinct: Vec<fn(&Roots) -> BTreeSet<String>> = Vec::new();
    for f in derived.iter().filter_map(|d| d.live_keys) {
        if !distinct.iter().any(|g| *g as usize == f as usize) {
            distinct.push(f);
        }
    }
    let roots = &roots;
    let answers: Vec<BTreeSet<String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = distinct.iter().map(|f| scope.spawn(move || f(roots))).collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    derived
        .iter()
        .map(|d| match d.live_keys {
            Some(f) => {
                let at = distinct.iter().position(|g| *g as usize == f as usize).expect("collected above");
                answers[at].clone()
            }
            None => BTreeSet::new(),
        })
        .collect()
}

impl DerivedCache for Cache {
    fn is_null(&self) -> bool {
        false
    }

    fn lookup(&mut self, spec: &Derivation, key: &str, stamp: Option<&Stamp>) -> Option<Value> {
        let t0 = std::time::Instant::now();
        let row = self.buffered(spec, key, stamp).or_else(|| self.stored(spec, key, stamp));
        let hit = row.is_some() as u64;
        let out = row.and_then(|row| spec.codec.decode(ValueRef::from(&row)).filter(|v| !v.is_null()));
        crate::prof::add_lazy(|| format!("cache.lookup[{}]", spec.kind), t0.elapsed().as_nanos(), hit);
        out
    }

    fn record(&mut self, spec: &Derivation, key: &str, stamp: Option<&Stamp>, stored: Value) {
        if stamp.is_none() && spec.stat_keyed {
            return; // nothing to key it on: the read was uncacheable
        }
        if stored.is_null() {
            return;
        }
        let Some(encoded) = spec.codec.encode(&stored) else {
            return;
        };
        // Python raises KeyError for an undeclared kind; nothing is stored here
        if let Some(rows) = self.buffer.get_mut(spec.kind) {
            rows.insert(key.to_string(), (stamp.cloned(), encoded));
        }
    }

    fn prune(&mut self, roots: &Roots) {
        let present = roots.present();
        self.prune_walk = present
            .is_some()
            .then(|| (self.derived.clone(), present))
            .map(|(derived, present)| std::thread::spawn(move || live_key_walk(derived, present)));
    }

    fn flush(&mut self) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let _ = self.write(&mut conn); // an error rolls the transaction back
        let _ = conn.close();
    }
}

// ── opening ─────────────────────────────────────────────────────────────────

/// One declaration's table. Adding a derivation adds its table with it.
fn ddl(spec: &Derivation) -> String {
    let mut cols = vec![format!("{} TEXT PRIMARY KEY", spec.key_column)];
    if spec.stat_keyed {
        cols.push("size INTEGER NOT NULL".into());
        cols.push("mtime_ns INTEGER NOT NULL".into());
    }
    if let Some(column) = spec.version_column {
        cols.push(format!("{column} INTEGER NOT NULL"));
    }
    cols.push(format!("{} {} NOT NULL", spec.data_column, spec.codec.column_type()));
    format!("CREATE TABLE IF NOT EXISTS {} ({});", spec.kind, cols.join(", "))
}

/// The declared schema, applied to any DB. Idempotent, and run on *every*
/// open: a derivation declared since this DB was written then gains its table
/// in place rather than costing a rebuild of the rows beside it.
///
/// Write-free once the DB already matches, which is the common case — the
/// `IF [NOT] EXISTS` clauses and the version stamp all no-op.
fn init_schema(conn: &Connection, derived: &[Derivation]) -> rusqlite::Result<()> {
    let mut script: Vec<String> = derived.iter().map(ddl).collect();
    // the fragment index is a projection of `logs` now (ADR 0007 § Decision);
    // an upgraded DB drops the rows it no longer reads
    script.push("DROP TABLE IF EXISTS fragments;".into());
    conn.execute_batch(&script.join("\n"))?;
    if user_version(conn)? != SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    }
    Ok(())
}

fn user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

/// The DB file and its WAL sidecars, each removed if present.
fn delete_db(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let p = PathBuf::from(name);
        if p.exists() {
            let _ = fs::remove_file(&p);
        }
    }
}

/// One attempt at opening: `None` on any SQLite error, and on a DB written by
/// a newer Standup, whose columns this one may not know — start over rather
/// than degrade to a permanent miss.
fn try_open(path: &Path, derived: &[Derivation]) -> Option<Connection> {
    let conn = Connection::open(path).ok()?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(())).ok()?;
    if user_version(&conn).ok()? > SCHEMA_VERSION {
        return None;
    }
    init_schema(&conn, derived).ok()?;
    // sanity-check every declared table is present and readable
    for spec in derived {
        let sql = format!("SELECT 1 FROM {} LIMIT 1", spec.kind);
        conn.query_row(&sql, [], |_| Ok(())).optional().ok()?;
    }
    Some(conn)
}

/// Open (or rebuild) the cache at its default path ([`cache_path`]). Never
/// fails — falls back to a [`NullCache`].
pub fn open_cache() -> Box<dyn DerivedCache> {
    open_cache_at(&cache_path())
}

/// [`open_cache`] at an explicit path (Python's `open_cache(path)`).
pub fn open_cache_at(path: &Path) -> Box<dyn DerivedCache> {
    open_cache_with(path, DERIVED)
}

/// [`open_cache_at`] over an explicit declaration list — Python's tests
/// monkeypatch `DERIVED`; here the list is an argument.
pub fn open_cache_with(path: &Path, derived: &[Derivation]) -> Box<dyn DerivedCache> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if fs::create_dir_all(parent).is_err() {
            return Box::new(NullCache);
        }
    }
    for rebuild in [false, true] {
        if rebuild {
            delete_db(path);
        }
        if let Some(conn) = try_open(path, derived) {
            return Box::new(Cache::new(conn, derived.to_vec()));
        }
    }
    Box::new(NullCache)
}
