//! Opt-in phase timing (`STANDUP_PROFILE=1`): a per-phase breakdown on stderr.
//!
//! A diagnostic, not a feature — it is deliberately absent from `-h`, and with
//! the variable unset every call is one cheap atomic-flag check. Output is
//! never touched: everything goes to stderr, and only when asked for.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// 0 = not yet read, 1 = off, 2 = on (an atomic, so the check is lock-free
/// and safe from the git worker threads).
static STATE: AtomicU8 = AtomicU8::new(0);

/// label -> (calls, summed nanoseconds, summed count argument)
static TOTALS: Mutex<BTreeMap<String, (u64, u128, u64)>> = Mutex::new(BTreeMap::new());

pub fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        0 => {
            let on = std::env::var_os("STANDUP_PROFILE").is_some_and(|v| !v.is_empty());
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
        s => s == 2,
    }
}

/// Time `f` under `label`; the total is added to the end-of-run report.
pub fn span<R>(label: &str, f: impl FnOnce() -> R) -> R {
    if !enabled() {
        return f();
    }
    let start = Instant::now();
    let r = f();
    add(label, start.elapsed().as_nanos(), 0);
    r
}

/// Add a pre-measured duration and a counter bump to `label`.
pub fn add(label: &str, nanos: u128, n: u64) {
    if !enabled() {
        return;
    }
    let mut t = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
    let e = t.entry(label.to_string()).or_insert((0, 0, 0));
    e.0 += 1;
    e.1 += nanos;
    e.2 += n;
}

/// [`add`] for a label that has to be built: the closure runs only when
/// profiling is on, so the disabled path allocates nothing.
pub fn add_lazy(label: impl FnOnce() -> String, nanos: u128, n: u64) {
    if enabled() {
        add(&label(), nanos, n);
    }
}

/// Print the report (call once, at exit).
pub fn report() {
    if !enabled() {
        return;
    }
    let t = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
    for (label, (calls, nanos, n)) in t.iter() {
        eprintln!("[prof] {label:<28} calls={calls:<5} total_ms={:<9.1} n={n}", *nanos as f64 / 1e6);
    }
}
