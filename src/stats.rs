use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Per-stage running counters. Threads update these atomically; the compiler
/// collects one `Arc<StageStats>` per stage and prints a summary at the end
/// of the pipeline when instrumentation is enabled.
///
/// When `enabled` is false all of the update methods early-return, so the
/// only runtime cost in the default build is a branch on a `bool` field per
/// call — a deliberate trade so that benchmarks run uninstrumented while a
/// single env-var flip gives us full per-stage visibility.
pub struct StageStats {
    pub name: String,
    pub enabled: bool,
    pub events_in: AtomicU64,
    pub events_out: AtomicU64,
    pub recv_wait_ns: AtomicU64,
    pub work_ns: AtomicU64,
    pub send_wait_ns: AtomicU64,
}

impl StageStats {
    pub fn new(name: impl Into<String>, enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            enabled,
            events_in: AtomicU64::new(0),
            events_out: AtomicU64::new(0),
            recv_wait_ns: AtomicU64::new(0),
            work_ns: AtomicU64::new(0),
            send_wait_ns: AtomicU64::new(0),
        })
    }

    #[inline]
    pub fn inc_in(&self) {
        if !self.enabled { return; }
        self.events_in.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_out(&self) {
        if !self.enabled { return; }
        self.events_out.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn add_in(&self, n: u64) {
        if !self.enabled { return; }
        self.events_in.fetch_add(n, Ordering::Relaxed);
    }

    #[inline]
    pub fn add_out(&self, n: u64) {
        if !self.enabled { return; }
        self.events_out.fetch_add(n, Ordering::Relaxed);
    }

    /// Run the given closure and, when enabled, accumulate its elapsed time
    /// into `work_ns`. When disabled this folds down to `f()` at the call
    /// site after inlining.
    #[inline]
    pub fn time_work<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        if !self.enabled {
            return f();
        }
        let t0 = Instant::now();
        let r = f();
        self.work_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        r
    }

    #[inline]
    pub fn add_recv_wait(&self, d: Duration) {
        if !self.enabled { return; }
        self.recv_wait_ns.fetch_add(d.as_nanos() as u64, Ordering::Relaxed);
    }

    #[inline]
    pub fn add_send_wait(&self, d: Duration) {
        if !self.enabled { return; }
        self.send_wait_ns.fetch_add(d.as_nanos() as u64, Ordering::Relaxed);
    }
}

pub fn enabled_from_env() -> bool {
    matches!(std::env::var("FLOW_TIMING").ok().as_deref(), Some("1") | Some("true"))
}

pub fn print_summary(stats: &[Arc<StageStats>]) {
    let fmt_ms = |ns: u64| format!("{:>9.2} ms", ns as f64 / 1_000_000.0);
    eprintln!();
    eprintln!("Per-stage timings (aggregated across worker threads):");
    eprintln!(
        "{:<18} {:>10} {:>10} {:>12} {:>12} {:>12}",
        "stage", "in", "out", "work", "recv-wait", "send-wait"
    );
    eprintln!("{}", "-".repeat(80));
    for s in stats {
        eprintln!(
            "{:<18} {:>10} {:>10} {:>12} {:>12} {:>12}",
            s.name,
            s.events_in.load(Ordering::Relaxed),
            s.events_out.load(Ordering::Relaxed),
            fmt_ms(s.work_ns.load(Ordering::Relaxed)),
            fmt_ms(s.recv_wait_ns.load(Ordering::Relaxed)),
            fmt_ms(s.send_wait_ns.load(Ordering::Relaxed)),
        );
    }
}
