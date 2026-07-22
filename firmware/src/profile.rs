//! Fixed-memory TTFR profiler used only by `--features bench-profile` builds.
//!
//! Spans are aggregated as they close; no event history, names, or span data
//! are buffered. Stage names live in flash, and the whole mutable table is
//! bounded at compile time. Production builds compile the no-op facade below.

#[cfg(not(feature = "bench-profile"))]
use core::fmt;

#[cfg(feature = "bench-profile")]
mod enabled {
    use core::cell::RefCell;
    use core::fmt;

    use critical_section::Mutex;
    use embassy_time::Duration;

    const MAX_DEPTH: usize = 8;

    /// The only stages accepted by the collector. Keeping this list static
    /// puts all labels in flash and makes RAM usage independent of callsites.
    pub const STAGE_NAMES: [&str; 24] = [
        "app.open_book",
        "reader.open",
        "content.resolve",
        "book.open_epub",
        "progress.load",
        "pagemap.load",
        "pagemap.poll",
        "pager.open",
        "pager.resume",
        "pager.seek",
        "build.poll",
        "decode.apply",
        "xhtml.push",
        "image.init",
        "image.step",
        "image.load",
        "page_images.sync",
        "app.scene",
        "render.execute",
        "sd.read_file",
        "sd.read_at",
        "sd.write_file",
        "sd.append_file",
        "sd.metadata",
    ];

    #[derive(Clone, Copy)]
    struct Stat {
        calls: u32,
        inclusive_us: u32,
        self_us: u32,
        min_us: u32,
        max_us: u32,
    }

    impl Stat {
        const EMPTY: Self = Self {
            calls: 0,
            inclusive_us: 0,
            self_us: 0,
            min_us: u32::MAX,
            max_us: 0,
        };

        fn add(&mut self, inclusive_us: u32, self_us: u32) {
            self.calls = self.calls.saturating_add(1);
            self.inclusive_us = self.inclusive_us.saturating_add(inclusive_us);
            self.self_us = self.self_us.saturating_add(self_us);
            self.min_us = self.min_us.min(inclusive_us);
            self.max_us = self.max_us.max(inclusive_us);
        }
    }

    #[derive(Clone, Copy)]
    struct Frame {
        stage: u8,
        started_us: u32,
        child_us: u32,
    }

    impl Frame {
        const EMPTY: Self = Self {
            stage: 0,
            started_us: 0,
            child_us: 0,
        };
    }

    struct State {
        active: bool,
        epoch: u32,
        stats: [Stat; STAGE_NAMES.len()],
        stack: [Frame; MAX_DEPTH],
        depth: u8,
        skipped_depth: u8,
        callsite_overflow: u32,
        depth_overflow: u32,
        mismatched_exits: u32,
    }

    impl State {
        const NEW: Self = Self {
            active: false,
            epoch: 0,
            stats: [Stat::EMPTY; STAGE_NAMES.len()],
            stack: [Frame::EMPTY; MAX_DEPTH],
            depth: 0,
            skipped_depth: 0,
            callsite_overflow: 0,
            depth_overflow: 0,
            mismatched_exits: 0,
        };

        fn reset(&mut self) {
            self.active = true;
            self.epoch = self.epoch.wrapping_add(1).max(1);
            self.stats.fill(Stat::EMPTY);
            self.depth = 0;
            self.skipped_depth = 0;
            self.callsite_overflow = 0;
            self.depth_overflow = 0;
            self.mismatched_exits = 0;
        }
    }

    static STATE: Mutex<RefCell<State>> = Mutex::new(RefCell::new(State::NEW));

    fn stage_index(name: &str) -> Option<usize> {
        STAGE_NAMES.iter().position(|candidate| *candidate == name)
    }

    fn now_us() -> u32 {
        embassy_time::Instant::now().as_micros() as u32
    }

    fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
        critical_section::with(|cs| f(&mut STATE.borrow_ref_mut(cs)))
    }

    fn enter(name: &'static str) {
        let started_us = now_us();
        let Some(index) = stage_index(name) else {
            with_state(|state| {
                if state.active {
                    state.callsite_overflow = state.callsite_overflow.saturating_add(1);
                }
            });
            return;
        };
        with_state(|state| {
            if !state.active {
                return;
            }
            if state.skipped_depth != 0 || usize::from(state.depth) == MAX_DEPTH {
                state.skipped_depth = state.skipped_depth.saturating_add(1);
                state.depth_overflow = state.depth_overflow.saturating_add(1);
                return;
            }
            state.stack[usize::from(state.depth)] = Frame {
                stage: index as u8,
                started_us,
                child_us: 0,
            };
            state.depth += 1;
        });
    }

    fn exit(name: &'static str) {
        let finished_us = now_us();
        let Some(index) = stage_index(name) else {
            return;
        };
        with_state(|state| {
            if !state.active {
                return;
            }
            if state.skipped_depth != 0 {
                state.skipped_depth -= 1;
                return;
            }
            let Some(depth) = state.depth.checked_sub(1) else {
                state.mismatched_exits = state.mismatched_exits.saturating_add(1);
                return;
            };
            let frame = state.stack[usize::from(depth)];
            if usize::from(frame.stage) != index {
                state.mismatched_exits = state.mismatched_exits.saturating_add(1);
                return;
            }
            state.depth = depth;
            let elapsed = finished_us.wrapping_sub(frame.started_us);
            let self_us = elapsed.saturating_sub(frame.child_us);
            state.stats[index].add(elapsed, self_us);
            if depth != 0 {
                let parent = &mut state.stack[usize::from(depth - 1)];
                parent.child_us = parent.child_us.saturating_add(elapsed);
            }
        });
    }

    pub fn init() {
        ferris_core::profile::set_hooks(ferris_core::profile::Hooks { enter, exit });
    }

    pub fn start() {
        with_state(State::reset);
    }

    pub fn stop() {
        with_state(|state| state.active = false);
    }

    /// Identify the active benchmark generation at an operation's start.
    /// Completion records with an old or inactive token are ignored.
    pub fn token() -> u32 {
        with_state(|state| if state.active { state.epoch } else { 0 })
    }

    /// Add an explicitly timed hardware operation to the same aggregate table.
    /// `nested` is true for synchronous calls genuinely contained by the
    /// current span; async operations include time while their parent future
    /// was yielded and therefore must not be subtracted from that poll's self
    /// time.
    pub fn record_duration(token: u32, name: &'static str, elapsed: Duration, nested: bool) {
        if token == 0 {
            return;
        }
        let elapsed_us = u32::try_from(elapsed.as_micros()).unwrap_or(u32::MAX);
        let Some(index) = stage_index(name) else {
            with_state(|state| {
                if state.active {
                    state.callsite_overflow = state.callsite_overflow.saturating_add(1);
                }
            });
            return;
        };
        with_state(|state| {
            if !state.active || state.epoch != token {
                return;
            }
            state.stats[index].add(elapsed_us, elapsed_us);
            if nested && state.depth != 0 {
                let parent = &mut state.stack[usize::from(state.depth - 1)];
                parent.child_us = parent.child_us.saturating_add(elapsed_us);
            }
        });
    }

    pub fn write_report(out: &mut impl fmt::Write) {
        let _ = writeln!(
            out,
            "[PROF] begin version=1 ram_bytes={} capacity={} depth={}",
            core::mem::size_of::<State>(),
            STAGE_NAMES.len(),
            MAX_DEPTH
        );
        let mut emitted = 0usize;
        for (index, name) in STAGE_NAMES.iter().enumerate() {
            let stat = with_state(|state| state.stats[index]);
            if stat.calls == 0 {
                continue;
            }
            emitted += 1;
            let _ = writeln!(
                out,
                "[PROF] stage name={name} calls={} inclusive_us={} self_us={} min_us={} max_us={}",
                stat.calls, stat.inclusive_us, stat.self_us, stat.min_us, stat.max_us,
            );
        }
        let (callsite_overflow, depth_overflow, mismatched_exits) = with_state(|state| {
            (
                state.callsite_overflow,
                state.depth_overflow,
                state.mismatched_exits,
            )
        });
        let _ = writeln!(
            out,
            "[PROF] end stages={emitted} callsite_overflow={callsite_overflow} depth_overflow={depth_overflow} mismatched_exits={mismatched_exits}"
        );
    }
}

#[cfg(feature = "bench-profile")]
pub use enabled::{init, record_duration, start, stop, token, write_report};

#[cfg(not(feature = "bench-profile"))]
pub fn init() {}

#[cfg(not(feature = "bench-profile"))]
pub fn start() {}

#[cfg(not(feature = "bench-profile"))]
pub fn stop() {}

#[cfg(not(feature = "bench-profile"))]
pub fn token() -> u32 {
    0
}

#[cfg(not(feature = "bench-profile"))]
pub fn record_duration(
    _token: u32,
    _name: &'static str,
    _elapsed: embassy_time::Duration,
    _nested: bool,
) {
}

#[cfg(not(feature = "bench-profile"))]
pub fn write_report(_out: &mut impl fmt::Write) {}
