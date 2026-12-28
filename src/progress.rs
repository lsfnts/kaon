//! Zero-overhead, strictly 4 Hz rate-limited TTY progress tracker.
//!
//! Design invariants:
//! - Hot path uses cache-line-padded (`#[repr(align(64))]`) relaxed atomics + an adaptive
//!   power-of-two QPC/clock stride gate (`1..=64`), avoiding `Instant::elapsed()` on 98%+ of
//!   high-throughput cache-hit bursts while staying responsive to slow compiles with zero threads.
//! - Repaints are capped at 4 Hz (`MIN_PAINT_INTERVAL_MS = 250`), so even at
//!   thousands of cache hits/sec the terminal sees at most 4 `write()` syscalls/s.
//! - Single-owner terminal serialization: `emit_block()` holds `state` across line clear,
//!   stdout/stderr emission, and immediate bottom-line bar re-anchoring inside a single
//!   `DEC 2026` synchronized frame so worker log lines never fight or interleave with the bar.
//! - Rendered progress lines strictly clamp to `terminal_cols() - 1` visible columns so the
//!   bar never wraps onto a second line or leaves ghost fragments behind `\r\x1b[2K`.
//! - ETA uses an exponentially weighted moving average (EWMA, alpha=0.30) updated at <= 4 Hz so
//!   fast cache-hit bursts don't cause wild ETA swings before slow compiles/links.
//! - Emits OSC 9;4 native terminal progress (Windows Terminal, Ghostty, WezTerm, Kitty)
//!   and clears it automatically on `finish()` or `Drop`.
//! - Compiles down to a single predicted branch when disabled (non-TTY, `--json`,
//!   `--verbose`, or `KAON_NO_PROGRESS=1`).

use std::fmt::Write as _;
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

#[cfg(windows)]
mod win_console {
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ConsoleScreenBufferInfo {
        dw_size: Coord,
        dw_cursor_position: Coord,
        w_attributes: u16,
        sr_window: SmallRect,
        dw_maximum_window_size: Coord,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut std::ffi::c_void;
        fn GetConsoleMode(h_console_handle: *mut std::ffi::c_void, lp_mode: *mut u32) -> i32;
        fn SetConsoleMode(h_console_handle: *mut std::ffi::c_void, dw_mode: u32) -> i32;
        fn GetConsoleScreenBufferInfo(
            h_console_output: *mut std::ffi::c_void,
            lp_console_screen_buffer_info: *mut ConsoleScreenBufferInfo,
        ) -> i32;
    }

    pub fn enable_vt_processing() {
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if h.is_null() || h == (-1isize) as *mut std::ffi::c_void {
                return;
            }
            let mut mode: u32 = 0;
            if GetConsoleMode(h, &mut mode) != 0 && (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING) == 0 {
                let _ = SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }

    pub fn console_cols() -> Option<usize> {
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if h.is_null() || h == (-1isize) as *mut std::ffi::c_void {
                return None;
            }
            let mut info = ConsoleScreenBufferInfo {
                dw_size: Coord { x: 0, y: 0 },
                dw_cursor_position: Coord { x: 0, y: 0 },
                w_attributes: 0,
                sr_window: SmallRect { left: 0, top: 0, right: 0, bottom: 0 },
                dw_maximum_window_size: Coord { x: 0, y: 0 },
            };
            if GetConsoleScreenBufferInfo(h, &mut info) != 0 {
                let w = (info.sr_window.right as isize) - (info.sr_window.left as isize) + 1;
                if w > 0 {
                    return Some(w as usize);
                }
            }
            None
        }
    }
}

#[cfg(unix)]
mod unix_console {
    #[repr(C)]
    struct Winsize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }

    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: usize = 0x5413;
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
    const TIOCGWINSZ: usize = 0x4008_7468;

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    unsafe extern "C" {
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }

    pub fn console_cols() -> Option<usize> {
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        unsafe {
            let mut ws = Winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
            if ioctl(1, TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
                return Some(ws.ws_col as usize);
            }
        }
        None
    }
}

/// Returns the current terminal width in columns (zero-dependency OS query, `$COLUMNS` fallback, else 80).
pub(crate) fn terminal_cols() -> usize {
    #[cfg(windows)]
    if let Some(cols) = win_console::console_cols() {
        return cols;
    }
    #[cfg(unix)]
    if let Some(cols) = unix_console::console_cols() {
        return cols;
    }
    if let Ok(val) = std::env::var("COLUMNS") {
        if let Ok(cols) = val.trim().parse::<usize>() {
            if cols > 0 {
                return cols;
            }
        }
    }
    80
}

#[repr(align(64))]
struct CachePadded<T>(T);

struct PaintState {
    buf: Vec<u8>,
    vis_buf: String,
    seg_buf: String,
    last_label: String,
    prev_done: usize,
    prev_ms: u64,
    ewma_rate_per_ms: f64,
}

impl PaintState {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            vis_buf: String::with_capacity(cap),
            seg_buf: String::with_capacity(64),
            last_label: String::new(),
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
    /// hot-path counter/paint methods are zero-syscall no-ops while `emit_block()` still
    /// serializes concurrent worker stdout/stderr output cleanly.
    pub fn new(total: usize, enabled: bool) -> Self {
        let env_disabled = std::env::var("KAON_NO_PROGRESS").is_ok_and(|v| v != "0" && !v.is_empty());
        let on = enabled && total > 0 && !env_disabled && !crate::is_agent_mode();
        let ascii_only = std::env::var("NO_COLOR").is_ok();
        let osc_enabled = on && !ascii_only;
        #[cfg(windows)]
        if on && !ascii_only {
            win_console::enable_vt_processing();
        }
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
        if !label.is_empty() {
            st.last_label.clear();
            st.last_label.push_str(label);
        }
        let cols = terminal_cols();
        self.format_line_inner(&mut st, elapsed_ms, cols, true);
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&st.buf);
        let _ = out.flush();
        self.line_dirty.store(true, Ordering::Release);
        self.paint_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Atomically clears the live progress bar, emits `stdout_block` and `stderr_block`
    /// (ensuring trailing newlines so tool output is never clobbered), and immediately
    /// re-anchors the progress bar on the fresh bottom line — all under `self.state` so
    /// concurrent workers never fight or interleave with the progress bar or each other.
    pub fn emit_block(&self, stdout_block: &str, stderr_block: &str, repaint_label: Option<&str>) {
        if stdout_block.is_empty() && stderr_block.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let cols = if self.enabled { terminal_cols() } else { 80 };
        // Lock ordering: state -> stdout -> stderr (deadlock-free everywhere).
        let mut out = std::io::stdout().lock();
        if stderr_block.is_empty() {
            self.emit_block_locked(&mut st, &mut out, None::<&mut std::io::StderrLock<'_>>, stdout_block, "", repaint_label, cols);
        } else {
            let mut err = std::io::stderr().lock();
            self.emit_block_locked(&mut st, &mut out, Some(&mut err), stdout_block, stderr_block, repaint_label, cols);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_block_locked<W1: Write, W2: Write>(
        &self,
        st: &mut PaintState,
        out: &mut W1,
        err: Option<&mut W2>,
        stdout_block: &str,
        stderr_block: &str,
        repaint_label: Option<&str>,
        max_cols: usize,
    ) {
        if let Some(lbl) = repaint_label {
            if !lbl.is_empty() {
                st.last_label.clear();
                st.last_label.push_str(lbl);
            }
        }
        let was_dirty = self.enabled && self.line_dirty.swap(false, Ordering::AcqRel);
        let repaint = self.enabled && !self.finished.load(Ordering::Acquire);

        if stderr_block.is_empty() {
            let sync = !self.ascii_only && (was_dirty || repaint);
            if sync {
                let _ = out.write_all(b"\x1b[?2026h");
            }
            if was_dirty {
                let _ = out.write_all(b"\r\x1b[2K");
            }
            if !stdout_block.is_empty() {
                let _ = out.write_all(stdout_block.as_bytes());
                if !stdout_block.ends_with('\n') {
                    let _ = out.write_all(b"\n");
                }
            }
            if repaint {
                let elapsed_ms = self.start.elapsed().as_millis() as u64;
                self.format_line_inner(st, elapsed_ms, max_cols, false);
                let _ = out.write_all(&st.buf);
                self.last_paint_ms.0.store(elapsed_ms, Ordering::Release);
                self.line_dirty.store(true, Ordering::Release);
                self.paint_count.fetch_add(1, Ordering::Relaxed);
            }
            if sync {
                let _ = out.write_all(b"\x1b[?2026l");
            }
            let _ = out.flush();
        } else {
            if was_dirty {
                let _ = out.write_all(b"\r\x1b[2K");
            }
            if !stdout_block.is_empty() {
                let _ = out.write_all(stdout_block.as_bytes());
                if !stdout_block.ends_with('\n') {
                    let _ = out.write_all(b"\n");
                }
            }
            if was_dirty || !stdout_block.is_empty() {
                let _ = out.flush();
            }
            if let Some(err_w) = err {
                let _ = err_w.write_all(stderr_block.as_bytes());
                if !stderr_block.ends_with('\n') {
                    let _ = err_w.write_all(b"\n");
                }
                let _ = err_w.flush();
            }
            if repaint {
                let elapsed_ms = self.start.elapsed().as_millis() as u64;
                self.format_line_inner(st, elapsed_ms, max_cols, true);
                let _ = out.write_all(&st.buf);
                let _ = out.flush();
                self.last_paint_ms.0.store(elapsed_ms, Ordering::Release);
                self.line_dirty.store(true, Ordering::Release);
                self.paint_count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(test)]
    fn format_line_with_width(&self, st: &mut PaintState, label: &str, elapsed_ms: u64, max_cols: usize) {
        st.last_label.clear();
        st.last_label.push_str(label);
        self.format_line_inner(st, elapsed_ms, max_cols, true);
    }

    fn format_line_inner(&self, st: &mut PaintState, elapsed_ms: u64, max_cols: usize, with_sync: bool) {
        let done = self.completed.0.load(Ordering::Relaxed).min(self.total);
        let total = self.total.max(1);
        let active = self.active.0.load(Ordering::Relaxed);
        let hits = self.cache_hits.load(Ordering::Relaxed) + self.cas_hits.load(Ordering::Relaxed);
        let fails = self.failures.load(Ordering::Relaxed);
        let pct = (done * 100) / total;
        let rem_ms = st.estimate_rem_ms(done, total, elapsed_ms);

        // Leave 1 spare column so the terminal never auto-wraps onto a second line.
        let budget = max_cols.saturating_sub(1).max(1);

        st.vis_buf.clear();
        if budget >= 36 {
            const BAR_WIDTH: usize = 16;
            let filled = (done * BAR_WIDTH) / total;
            st.vis_buf.push('[');
            for i in 0..BAR_WIDTH {
                st.vis_buf.push(if self.ascii_only {
                    if i < filled { '#' } else { '-' }
                } else if i < filled {
                    '█'
                } else {
                    '░'
                });
            }
            let _ = write!(st.vis_buf, "] {pct:>3}% ({done}/{total})");
        } else if budget >= 20 {
            const BAR_WIDTH: usize = 8;
            let filled = (done * BAR_WIDTH) / total;
            st.vis_buf.push('[');
            for i in 0..BAR_WIDTH {
                st.vis_buf.push(if self.ascii_only {
                    if i < filled { '#' } else { '-' }
                } else if i < filled {
                    '█'
                } else {
                    '░'
                });
            }
            let _ = write!(st.vis_buf, "] {pct:>3}%");
        } else {
            let _ = write!(st.vis_buf, "{pct:>3}% ({done}/{total})");
        }

        let mut used = st.vis_buf.chars().count();
        let append_if_fits = |vis: &mut String, used: &mut usize, seg: &str| {
            let seg_len = seg.chars().count();
            if *used + seg_len <= budget {
                vis.push_str(seg);
                *used += seg_len;
            }
        };

        if active > 0 {
            st.seg_buf.clear();
            let _ = write!(st.seg_buf, " {active}w");
            append_if_fits(&mut st.vis_buf, &mut used, &st.seg_buf);
        }
        if hits > 0 && done > 0 {
            let hit_pct = (hits.min(done) * 100) / done;
            st.seg_buf.clear();
            let _ = write!(st.seg_buf, " | {hit_pct}% cache");
            append_if_fits(&mut st.vis_buf, &mut used, &st.seg_buf);
        }
        if fails > 0 {
            st.seg_buf.clear();
            let _ = write!(st.seg_buf, " | {fails} fail");
            append_if_fits(&mut st.vis_buf, &mut used, &st.seg_buf);
        }
        if let Some(rem) = rem_ms {
            st.seg_buf.clear();
            st.seg_buf.push_str(" | ETA ");
            write_duration_str(&mut st.seg_buf, rem);
            append_if_fits(&mut st.vis_buf, &mut used, &st.seg_buf);
        }

        let rem_cols = budget.saturating_sub(used);
        if !st.last_label.is_empty() && rem_cols > 6 {
            st.seg_buf.clear();
            let first_line = st.last_label.lines().next().unwrap_or("");
            for ch in first_line.chars() {
                if ch == '\t' {
                    st.seg_buf.push(' ');
                } else if !ch.is_control() {
                    st.seg_buf.push(ch);
                }
            }
            if !st.seg_buf.is_empty() {
                st.vis_buf.push_str(" | ");
                let label_budget = rem_cols - 3;
                let clean_len = st.seg_buf.chars().count();
                if clean_len <= label_budget {
                    st.vis_buf.push_str(&st.seg_buf);
                } else if self.ascii_only && label_budget >= 5 {
                    st.vis_buf.push_str(truncate_utf8(&st.seg_buf, label_budget - 3));
                    st.vis_buf.push_str("...");
                } else if !self.ascii_only && label_budget >= 4 {
                    st.vis_buf.push_str(truncate_utf8(&st.seg_buf, label_budget - 1));
                    st.vis_buf.push('…');
                } else {
                    st.vis_buf.push_str(truncate_utf8(&st.seg_buf, label_budget));
                }
            }
        }

        // Absolute invariant: never exceed `budget` visible characters.
        if st.vis_buf.chars().count() > budget {
            let cut = truncate_utf8(&st.vis_buf, budget).len();
            st.vis_buf.truncate(cut);
        }

        let buf = &mut st.buf;
        buf.clear();

        // DEC 2026 synchronized output framing (zero-flicker atomic frame on modern terminals).
        if with_sync && !self.ascii_only {
            buf.extend_from_slice(b"\x1b[?2026h");
        }

        // Native terminal/taskbar progress (OSC 9;4;state;pct BEL): 1=normal, 2=error
        if self.osc_enabled {
            let state = if fails > 0 { 2 } else { 1 };
            let _ = write!(buf, "\x1b]9;4;{state};{pct}\x07");
        }

        // Clear current line and emit the width-clamped visible progress bar.
        buf.extend_from_slice(b"\r\x1b[2K");
        buf.extend_from_slice(st.vis_buf.as_bytes());

        if with_sync && !self.ascii_only {
            buf.extend_from_slice(b"\x1b[?2026l");
        }
    }

    /// Clears the live progress line (prefer `emit_block()` when printing build/test output).
    #[allow(dead_code)]
    #[inline]
    pub fn clear_line(&self) {
        if !self.enabled {
            return;
        }
        let _guard = self.state.lock().ok();
        if !self.line_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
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

fn write_duration_str(out: &mut String, ms: u64) {
    if ms < 60_000 {
        let secs = ms as f64 / 1000.0;
        let _ = write!(out, "{secs:.1}s");
    } else {
        let total_s = ms / 1000;
        let m = total_s / 60;
        let s = total_s % 60;
        let _ = write!(out, "{m}m{s:02}s");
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

    fn test_tracker(total: usize, ascii_only: bool) -> ProgressTracker {
        ProgressTracker {
            enabled: true,
            ascii_only,
            osc_enabled: !ascii_only,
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
            state: Mutex::new(PaintState::new(256)),
        }
    }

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
        let p = test_tracker(200, false);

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
        p.format_line_with_width(
            &mut st,
            "Compiling very_long_path_with_utf8_λ_character_name_that_exceeds_limit.cpp",
            2000,
            120,
        );
        let line = String::from_utf8(st.buf.clone()).unwrap();
        assert!(line.starts_with("\x1b[?2026h"), "missing DEC 2026 begin: {line:?}");
        assert!(line.ends_with("\x1b[?2026l"), "missing DEC 2026 end: {line:?}");
        assert!(line.contains("\x1b]9;4;1;50\x07"), "missing OSC 9;4: {line:?}");
        assert!(line.contains(" 50% (100/200)"), "bad progress: {line:?}");
        assert!(line.contains("2w"), "missing active workers: {line:?}");
        assert!(line.contains("50% cache"), "missing cache %: {line:?}");
        assert!(line.contains("ETA 2.0s"), "missing initial ETA: {line:?}");

        // Verify EWMA dampens a sudden slowdown (only 2 items in next 1000ms instead of 50/s)
        let rem = st.estimate_rem_ms(102, 200, 3000).unwrap();
        assert!(rem > 2500 && rem < 3000, "EWMA should smooth sudden rate drop, got {rem}ms");

        // Mark finished so Drop does not write OSC to test stdout
        p.finished.store(true, Ordering::Relaxed);
    }

    #[test]
    fn format_line_strictly_clamps_visible_width_to_prevent_wrapping() {
        let p = test_tracker(108, false);
        p.inc_active();
        for _ in 0..107 {
            p.record(true, false, false);
        }
        let long_label = "Linking target tests/godot_test_audio_spectrogram.exe";
        for cols in [15usize, 24, 40, 60, 80, 100, 120] {
            let mut st = PaintState::new(256);
            p.format_line_with_width(&mut st, long_label, 4200, cols);
            let vis_chars = st.vis_buf.chars().count();
            assert!(
                vis_chars <= cols.saturating_sub(1).max(1),
                "cols={cols}: visible line ({vis_chars} chars) would wrap: {:?}",
                st.vis_buf
            );
            assert!(!st.vis_buf.contains('\n') && !st.vis_buf.contains('\r'));
        }
        p.finished.store(true, Ordering::Relaxed);
    }

    #[test]
    fn emit_block_clears_emits_and_reanchors_bar_atomically() {
        let p = test_tracker(108, false);
        for _ in 0..107 {
            p.record(false, false, false);
        }
        p.line_dirty.store(true, Ordering::Release);

        let mut st = PaintState::new(256);
        let mut out_bytes = Vec::new();
        p.emit_block_locked(
            &mut st,
            &mut out_bytes,
            None::<&mut Vec<u8>>,
            "[107/108] Linking target tests/godot_test_audio_spectrogram.exe\n   Creating library tests\\godot_test_audio_spectrogram.lib",
            "",
            Some("Linking target tests/godot_test_audio_spectrogram.exe"),
            90,
        );
        let rendered = String::from_utf8(out_bytes).unwrap();
        assert!(rendered.starts_with("\x1b[?2026h\r\x1b[2K[107/108] Linking target"), "bad prefix: {rendered:?}");
        // Missing trailing newline on tool output must be normalized before re-anchoring the bar.
        assert!(
            rendered.contains("godot_test_audio_spectrogram.lib\n\x1b]9;4;1;99\x07\r\x1b[2K["),
            "bar not cleanly re-anchored on new line: {rendered:?}"
        );
        assert!(rendered.ends_with("\x1b[?2026l"), "missing DEC 2026 end: {rendered:?}");
        assert!(p.line_dirty.load(Ordering::Acquire), "bar should remain marked dirty after re-anchor");
        assert!(st.vis_buf.chars().count() < 90, "re-anchored bar exceeded width: {:?}", st.vis_buf);

        // Also test combined stdout + stderr emission.
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        p.emit_block_locked(
            &mut st,
            &mut out2,
            Some(&mut err2),
            "[108/108] Linking target app.exe\n",
            "warning LNK4099: PDB not found",
            Some("Linking target app.exe"),
            80,
        );
        let out2_s = String::from_utf8(out2).unwrap();
        let err2_s = String::from_utf8(err2).unwrap();
        assert!(out2_s.starts_with("\r\x1b[2K[108/108] Linking target app.exe\n\x1b[?2026h"));
        assert!(out2_s.ends_with("\x1b[?2026l"));
        assert_eq!(err2_s, "warning LNK4099: PDB not found\n");

        p.finished.store(true, Ordering::Relaxed);
    }
}
