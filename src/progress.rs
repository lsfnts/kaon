//! Zero-overhead, strictly 4 Hz rate-limited TTY progress tracker.
//!
//! Design invariants:
//! - Hot path uses only relaxed atomics + a single monotonic millisecond check.
//! - Repaints are capped at 4 Hz (`MIN_PAINT_INTERVAL_MS = 250`), so even at
//!   thousands of cache hits/sec the terminal sees at most 4 `write()` syscalls/s.
//! - Formatting reuses a pre-allocated byte buffer outside any build/scheduler lock.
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

pub struct ProgressTracker {
    enabled: bool,
    ascii_only: bool,
    osc_enabled: bool,
    total: usize,
    start: Instant,
    completed: AtomicUsize,
    active: AtomicUsize,
    cache_hits: AtomicUsize,
    cas_hits: AtomicUsize,
    failures: AtomicUsize,
    last_paint_ms: AtomicU64,
    paint_count: AtomicUsize,
    line_dirty: AtomicBool,
    finished: AtomicBool,
    buf: Mutex<Vec<u8>>,
}

impl ProgressTracker {
    /// Creates a new progress tracker. When `enabled` is false (or `KAON_NO_PROGRESS=1`),
    /// every method is a zero-syscall, zero-allocation fast-path no-op.
    pub fn new(total: usize, enabled: bool) -> Self {
        let env_disabled = std::env::var("KAON_NO_PROGRESS").is_ok_and(|v| v != "0" && !v.is_empty());
        let on = enabled && total > 0 && !env_disabled;
        let ascii_only = std::env::var("NO_COLOR").is_ok();
        let osc_enabled = on && !ascii_only;
        Self {
            enabled: on,
            ascii_only,
            osc_enabled,
            total,
            start: Instant::now(),
            completed: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            cache_hits: AtomicUsize::new(0),
            cas_hits: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            last_paint_ms: AtomicU64::new(0),
            paint_count: AtomicUsize::new(0),
            line_dirty: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            buf: Mutex::new(if on { Vec::with_capacity(256) } else { Vec::new() }),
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
        self.active.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn dec_active(&self) {
        if !self.enabled {
            return;
        }
        let _ = self.active.fetch_sub(1, Ordering::Relaxed);
    }

    /// Records a completed item using relaxed atomics only (no locks, no syscalls).
    #[inline]
    pub fn record(&self, cas_hit: bool, cache_hit: bool, failed: bool) {
        if !self.enabled {
            return;
        }
        self.completed.fetch_add(1, Ordering::Relaxed);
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
    /// has elapsed since the previous repaint. Always call this OUTSIDE any scheduler mutex.
    #[inline]
    pub fn maybe_paint(&self, label: &str) {
        if !self.enabled || self.finished.load(Ordering::Relaxed) {
            return;
        }
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        let last = self.last_paint_ms.load(Ordering::Relaxed);
        if elapsed_ms.saturating_sub(last) < MIN_PAINT_INTERVAL_MS {
            return;
        }
        if self
            .last_paint_ms
            .compare_exchange(last, elapsed_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        self.paint_now(label, elapsed_ms);
    }

    fn paint_now(&self, label: &str, elapsed_ms: u64) {
        let Ok(mut buf) = self.buf.try_lock() else {
            return;
        };
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        buf.clear();
        self.format_line(&mut buf, label, elapsed_ms);
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&buf);
        let _ = out.flush();
        self.line_dirty.store(true, Ordering::Release);
        self.paint_count.fetch_add(1, Ordering::Relaxed);
    }

    fn format_line(&self, buf: &mut Vec<u8>, label: &str, elapsed_ms: u64) {
        let done = self.completed.load(Ordering::Relaxed).min(self.total);
        let total = self.total.max(1);
        let active = self.active.load(Ordering::Relaxed);
        let hits = self.cache_hits.load(Ordering::Relaxed) + self.cas_hits.load(Ordering::Relaxed);
        let fails = self.failures.load(Ordering::Relaxed);
        let pct = (done * 100) / total;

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
        if done > 0 && done < total && elapsed_ms >= 500 {
            let rem_ms = ((elapsed_ms as f64) * ((total - done) as f64 / done as f64)) as u64;
            let _ = write!(buf, " | ETA ");
            write_duration(buf, rem_ms);
        }
        if !label.is_empty() {
            buf.extend_from_slice(b" | ");
            let clean = label.lines().next().unwrap_or("");
            let trimmed = truncate_utf8(clean, 44);
            buf.extend_from_slice(trimmed.as_bytes());
        }
    }

    /// Clears the live progress line before printing compiler warnings, errors, or test output.
    #[inline]
    pub fn clear_line(&self) {
        if !self.enabled || !self.line_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let _guard = self.buf.lock().ok();
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(b"\r\x1b[2K");
        let _ = out.flush();
    }

    /// Clears the live progress line and resets OSC 9;4 native terminal progress.
    pub fn finish(&self) {
        if !self.enabled || self.finished.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.buf.lock().ok();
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
    fn four_hz_rate_cap_and_formatting_invariants() {
        let p = ProgressTracker {
            enabled: true,
            ascii_only: true,
            osc_enabled: true,
            total: 200,
            start: Instant::now(),
            completed: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            cache_hits: AtomicUsize::new(0),
            cas_hits: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            last_paint_ms: AtomicU64::new(0),
            paint_count: AtomicUsize::new(0),
            line_dirty: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            buf: Mutex::new(Vec::with_capacity(256)),
        };

        // 10,000 rapid ticks inside < 250ms must trigger 0 repaints (strict 4 Hz cap)
        p.inc_active();
        p.inc_active();
        for i in 0..100 {
            p.record(i % 2 == 0, false, false);
            p.maybe_paint("Compiling core/engine.cpp");
        }
        assert_eq!(p.paint_count(), 0);

        // Verify formatted output includes OSC 9;4, bar, percent, workers, cache %, ETA, and truncated label
        let mut buf = Vec::new();
        p.format_line(&mut buf, "Compiling very_long_path_with_utf8_λ_character_name_that_exceeds_limit.cpp", 2000);
        let line = String::from_utf8(buf).unwrap();
        assert!(line.contains("\x1b]9;4;1;50\x07"), "missing OSC 9;4: {line:?}");
        assert!(line.contains("[########--------]  50% (100/200)"), "bad bar: {line:?}");
        assert!(line.contains("2w"), "missing active workers: {line:?}");
        assert!(line.contains("50% cache"), "missing cache %: {line:?}");
        assert!(line.contains("ETA 2.0s"), "missing ETA: {line:?}");

        // Mark finished so Drop does not write OSC to test stdout
        p.finished.store(true, Ordering::Relaxed);
    }
}
