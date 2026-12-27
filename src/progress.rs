//! Zero-overhead, strictly 4 Hz rate-limited TTY progress tracker.
//!
//! Design invariants:
//! - Hot path uses cache-line-padded (`#[repr(align(64))]`) relaxed atomics + an adaptive
//!   power-of-two QPC/clock stride gate (`1..=64`), avoiding `Instant::elapsed()` on 98%+ of
//!   high-throughput cache-hit bursts while staying responsive to slow compiles with zero threads.
//! - Repaints are capped at 4 Hz (`MIN_PAINT_INTERVAL_MS = 250`), so even at
//!   thousands of cache hits/sec the terminal sees at most 4 `write()` syscalls/s.
//! - Formatting reuses a pre-allocated byte buffer outside any build/scheduler lock, wrapped in
//!   `DEC 2026` synchronized output (`\x1b[?2026h`...`\x1b[?2026l`) for flicker-free frames.
//! - ETA uses an exponentially weighted moving average (EWMA, alpha=0.30) updated at <= 4 Hz so
//!   fast cache-hit bursts don't cause wild ETA swings before slow compiles/links.
//! - Emits OSC 9;4 native terminal progress (Windows Terminal, Ghostty, WezTerm, Kitty)
//!   and clears it automatically on `finish()` or `Drop`.
//! - Compiles down to a single predicted branch when disabled (non-TTY, `--json`,
//!   `--verbose`, or `KAON_NO_PROGRESS=1`).

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Strict 4 Hz refresh cap (250 ms between TTY repaints).
pub const MIN_PAINT_INTERVAL_MS: u64 = 250;

/// Maximum adaptive clock-check stride (power of two) during high-throughput bursts.
const MAX_CLOCK_STRIDE: usize = 64;

/// EWMA smoothing factor for completion rate (items/ms), updated at <= 4 Hz.
const ETA_EWMA_ALPHA: f64 = 0.30;

#[repr(align(64))]
struct CachePadded<T>(T);

struct PaintState {
    buf: Vec<u8>,
    prev_done: usize,
    prev_ms: u64,
    ewma_rate_per_ms: f64,
}

impl PaintState {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            prev_done: 0,
            prev_ms: 0,
            ewma_rate_per_ms: 0.0,
        }
    }

    /// Computes EWMA-smoothed remaining milliseconds (falls back to overall average on first sample).
    fn estimate_rem_ms(&mut self, done: usize, total: usize, elapsed_ms: u64) -> Option<u64> {
        if done == 0 || done >= total || elapsed_ms < 500 {
            return None;
        }
        let dt = elapsed_ms.saturating_sub(self.prev_ms);
        let dd = done.saturating_sub(self.prev_done);
        if self.ewma_rate_per_ms <= 0.0 {
            self.ewma_rate_per_ms = done as f64 / elapsed_ms as f64;
        } else if dt > 0 && dd > 0 {
            let inst_rate = dd as f64 / dt as f64;
            self.ewma_rate_per_ms = ETA_EWMA_ALPHA * inst_rate + (1.0 - ETA_EWMA_ALPHA) * self.ewma_rate_per_ms;
        }
        self.prev_done = done;
        self.prev_ms = elapsed_ms;
        if self.ewma_rate_per_ms <= 1e-12 {
            return None;
        }
        Some(((total - done) as f64 / self.ewma_rate_per_ms).round() as u64)
    }
}

pub struct ProgressTracker {
    enabled: bool,
    ascii_only: bool,
    osc_enabled: bool,
    total: usize,
    start: Instant,
    // Separate 64-byte cache lines for worker-contended counters vs clock gate vs paint mutex.
    completed: CachePadded<AtomicUsize>,
    active: CachePadded<AtomicUsize>,
    cache_hits: AtomicUsize,
    cas_hits: AtomicUsize,
    failures: AtomicUsize,
    calls_since_clock: CachePadded<AtomicUsize>,
    clock_stride: AtomicUsize,
    last_paint_ms: CachePadded<AtomicU64>,
    paint_count: AtomicUsize,
    line_dirty: AtomicBool,
    finished: AtomicBool,
    state: Mutex<PaintState>,
}

impl ProgressTracker {
    /// Creates a new progress tracker. When `enabled` is false (or `KAON_NO_PROGRESS=1`),
    /// every method is a zero-syscall, zero-allocation fast-path no-op.
    pub fn new(total: usize, enabled: bool) -> Self {
        let env_disabled = std::env::var("KAON_NO_PROGRESS").is_ok_and(|v| v != "0" && !v.is_empty());
        let on = enabled && total > 0 && !env_disabled && !crate::is_agent_mode();
        let ascii_only = std::env::var("NO_COLOR").is_ok();
        let osc_enabled = on && !ascii_only;
        Self {
            enabled: on,
            ascii_only,
            osc_enabled,
            total,
            start: Instant::now(),
            completed: CachePadded(AtomicUsize::new(0)),
            active: CachePadded(AtomicUsize::new(0)),
            cache_hits: AtomicUsize::new(0),
            cas_hits: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            calls_since_clock: CachePadded(AtomicUsize::new(0)),
            clock_stride: AtomicUsize::new(1),
            last_paint_ms: CachePadded(AtomicU64::new(0)),
            paint_count: AtomicUsize::new(0),
            line_dirty: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            state: Mutex::new(PaintState::new(if on { 256 } else { 0 })),
        }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    pub fn inc_active(&self) {
        if !self.enabled {
            return;
        }
        self.active.0.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn dec_active(&self) {
        if !self.enabled {
            return;
        }
        let _ = self.active.0.fetch_sub(1, Ordering::Relaxed);
    }

    /// Records a completed item using relaxed atomics only (no locks, no syscalls).
    #[inline]
    pub fn record(&self, cas_hit: bool, cache_hit: bool, failed: bool) {
        if !self.enabled {
            return;
        }
        self.completed.0.fetch_add(1, Ordering::Relaxed);
        if cas_hit {
            self.cas_hits.fetch_add(1, Ordering::Relaxed);
        }
        if cache_hit {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
        }
        if failed {
            self.failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Repaints the progress line if and only if at least `MIN_PAINT_INTERVAL_MS` (250 ms, 4 Hz)
    /// has elapsed since the previous repaint. Uses an adaptive power-of-two stride gate to skip
    /// `Instant::elapsed()` on 98%+ of high-throughput burst calls. Always call OUTSIDE any scheduler mutex.
    #[inline]
    pub fn maybe_paint(&self, label: &str) {
        if !self.enabled || self.finished.load(Ordering::Relaxed) {
            return;
        }
        let stride = self.clock_stride.load(Ordering::Relaxed);
        if stride > 1 {
            let tick = self.calls_since_clock.0.fetch_add(1, Ordering::Relaxed);
            if (tick & (stride - 1)) != 0 {
                return;
            }
        }
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        let last = self.last_paint_ms.0.load(Ordering::Relaxed);
        let delta = elapsed_ms.saturating_sub(last);
        if delta < MIN_PAINT_INTERVAL_MS {
            if stride < MAX_CLOCK_STRIDE {
                self.clock_stride.store((stride << 1).min(MAX_CLOCK_STRIDE), Ordering::Relaxed);
            }
            return;
        }
        if self
            .last_paint_ms
            .0
            .compare_exchange(last, elapsed_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        // Slow phase detected (>= 2x interval) -> drop stride back to 1 for instant responsiveness.
        let next_stride = if delta >= MIN_PAINT_INTERVAL_MS * 2 { 1 } else { (stride >> 1).max(1) };
        self.clock_stride.store(next_stride, Ordering::Relaxed);
        self.paint_now(label, elapsed_ms);
    }

    fn paint_now(&self, label: &str, elapsed_ms: u64) {
        let Ok(mut st) = self.state.try_lock() else {
            return;
        };
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        self.format_line(&mut st, label, elapsed_ms);
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&st.buf);
        let _ = out.flush();
        self.line_dirty.store(true, Ordering::Release);
        self.paint_count.fetch_add(1, Ordering::Relaxed);
    }

    fn format_line(&self, st: &mut PaintState, label: &str, elapsed_ms: u64) {
        let done = self.completed.0.load(Ordering::Relaxed).min(self.total);
        let total = self.total.max(1);
        let active = self.active.0.load(Ordering::Relaxed);
        let hits = self.cache_hits.load(Ordering::Relaxed) + self.cas_hits.load(Ordering::Relaxed);
        let fails = self.failures.load(Ordering::Relaxed);
        let pct = (done * 100) / total;
        let rem_ms = st.estimate_rem_ms(done, total, elapsed_ms);

        let buf = &mut st.buf;
        buf.clear();

        // DEC 2026 synchronized output framing (zero-flicker atomic frame on modern terminals).
        if !self.ascii_only {
            buf.extend_from_slice(b"\x1b[?2026h");
        }

        // Native terminal/taskbar progress (OSC 9;4;state;pct BEL): 1=normal, 2=error
        if self.osc_enabled {
            let state = if fails > 0 { 2 } else { 1 };
            let _ = write!(buf, "\x1b]9;4;{state};{pct}\x07");
        }

        // Clear current line and draw a compact 16-cell progress bar
        buf.extend_from_slice(b"\r\x1b[2K[");
        const BAR_WIDTH: usize = 16;
        let filled = (done * BAR_WIDTH) / total;
        if self.ascii_only {
            for i in 0..BAR_WIDTH {
                buf.push(if i < filled { b'#' } else { b'-' });
            }
        } else {
            for i in 0..BAR_WIDTH {
                buf.extend_from_slice(if i < filled { "█".as_bytes() } else { "░".as_bytes() });
            }
        }
        let _ = write!(buf, "] {pct:>3}% ({done}/{total})");

        if active > 0 {
            let _ = write!(buf, " {active}w");
        }
        if hits > 0 && done > 0 {
            let hit_pct = (hits.min(done) * 100) / done;
            let _ = write!(buf, " | {hit_pct}% cache");
        }
        if fails > 0 {
            let _ = write!(buf, " | {fails} fail");
        }
        if let Some(rem) = rem_ms {
            let _ = write!(buf, " | ETA ");
            write_duration(buf, rem);
        }
        if !label.is_empty() {
            buf.extend_from_slice(b" | ");
            let clean = label.lines().next().unwrap_or("");
            let trimmed = truncate_utf8(clean, 44);
            buf.extend_from_slice(trimmed.as_bytes());
        }

        if !self.ascii_only {
            buf.extend_from_slice(b"\x1b[?2026l");
        }
    }

    /// Clears the live progress line before printing compiler warnings, errors, or test output.
    #[inline]
    pub fn clear_line(&self) {
        if !self.enabled || !self.line_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let _guard = self.state.lock().ok();
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(b"\r\x1b[2K");
        let _ = out.flush();
    }

    /// Clears the live progress line and resets OSC 9;4 native terminal progress.
    pub fn finish(&self) {
        if !self.enabled || self.finished.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.state.lock().ok();
        if self.finished.swap(true, Ordering::Release) {
            return;
        }
        let dirty = self.line_dirty.swap(false, Ordering::AcqRel);
        if dirty || self.osc_enabled {
            let mut out = std::io::stdout().lock();
            if dirty {
                let _ = out.write_all(b"\r\x1b[2K");
            }
            if self.osc_enabled {
                let _ = out.write_all(b"\x1b]9;4;0\x07");
            }
            let _ = out.flush();
        }
    }

    #[cfg(test)]
    pub fn paint_count(&self) -> usize {
        self.paint_count.load(Ordering::Relaxed)
    }
}

impl Drop for ProgressTracker {
    fn drop(&mut self) {
        self.finish();
    }
}

fn write_duration(buf: &mut Vec<u8>, ms: u64) {
    if ms < 60_000 {
        let secs = ms as f64 / 1000.0;
        let _ = write!(buf, "{secs:.1}s");
    } else {
        let total_s = ms / 1000;
        let m = total_s / 60;
        let s = total_s % 60;
        let _ = write!(buf, "{m}m{s:02}s");
    }
}

fn truncate_utf8(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_tracker_is_zero_overhead_noop() {
        let p = ProgressTracker::new(100, false);
        assert!(!p.is_enabled());
        for _ in 0..10_000 {
            p.inc_active();
            p.record(true, false, false);
            p.dec_active();
            p.maybe_paint("Compiling foo.cpp");
        }
        assert_eq!(p.paint_count(), 0);
        p.finish();
    }

    #[test]
    fn four_hz_rate_cap_adaptive_stride_dec2026_and_ewma_eta() {
        let p = ProgressTracker {
            enabled: true,
            ascii_only: false,
            osc_enabled: true,
            total: 200,
            start: Instant::now(),
            completed: CachePadded(AtomicUsize::new(0)),
            active: CachePadded(AtomicUsize::new(0)),
            cache_hits: AtomicUsize::new(0),
            cas_hits: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            calls_since_clock: CachePadded(AtomicUsize::new(0)),
            clock_stride: AtomicUsize::new(1),
            last_paint_ms: CachePadded(AtomicU64::new(0)),
            paint_count: AtomicUsize::new(0),
            line_dirty: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            state: Mutex::new(PaintState::new(256)),
        };

        // 100 rapid ticks inside < 250ms must trigger 0 repaints and adapt stride up to MAX_CLOCK_STRIDE
        p.inc_active();
        p.inc_active();
        for i in 0..100 {
            p.record(i % 2 == 0, false, false);
            p.maybe_paint("Compiling core/engine.cpp");
        }
        assert_eq!(p.paint_count(), 0);
        assert_eq!(p.clock_stride.load(Ordering::Relaxed), MAX_CLOCK_STRIDE);

        // Verify formatted output includes DEC 2026 framing, OSC 9;4, bar, percent, workers, cache %, ETA
        let mut st = PaintState::new(256);
        p.format_line(&mut st, "Compiling very_long_path_with_utf8_λ_character_name_that_exceeds_limit.cpp", 2000);
        let line = String::from_utf8(st.buf.clone()).unwrap();
        assert!(line.starts_with("\x1b[?2026h"), "missing DEC 2026 begin: {line:?}");
        assert!(line.ends_with("\x1b[?2026l"), "missing DEC 2026 end: {line:?}");
        assert!(line.contains("\x1b]9;4;1;50\x07"), "missing OSC 9;4: {line:?}");
        assert!(line.contains(" 50% (100/200)"), "bad progress: {line:?}");
        assert!(line.contains("2w"), "missing active workers: {line:?}");
        assert!(line.contains("50% cache"), "missing cache %: {line:?}");
        assert!(line.contains("ETA 2.0s"), "missing initial ETA: {line:?}");

        // Verify EWMA dampens a sudden slowdown (only 2 items in next 1000ms instead of 50/s)
        // Initial rate = 0.05 items/ms; new instant rate = 0.002 items/ms
        // EWMA = 0.30 * 0.002 + 0.70 * 0.05 = 0.0356 items/ms -> 98 / 0.0356 = ~2753ms (smooth, not 49s!)
        let rem = st.estimate_rem_ms(102, 200, 3000).unwrap();
        assert!(rem > 2500 && rem < 3000, "EWMA should smooth sudden rate drop, got {rem}ms");

        // Mark finished so Drop does not write OSC to test stdout
        p.finished.store(true, Ordering::Relaxed);
    }
}
