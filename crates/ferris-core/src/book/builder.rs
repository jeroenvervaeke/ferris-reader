use alloc::string::String;

use ferris_hal::{AsyncStorage, Storage, StorageError};

use crate::doc::structured::SectionOffset;
use crate::doc::ImageId;

use super::{
    coro, data_spill_path, drive, epub, fnv32, image, inflate, parse_data_href, section_file,
    target_fragment_file, write_marker, CacheFiles, CacheState, DecodeEnv, DecodeGuard, EpubError,
    RestoreTarget, SectionPath, SectionRun, StepState, TargetFragment, TargetMode, FLUSH_BYTES,
    IMAGE_JOB_SLICE_CAP,
};

/// One bounded outcome of [`Builder::step`].
#[derive(Debug, Clone, Copy)]
pub struct Step {
    /// This step wrote content bytes to a section file (a flush). The reader's
    /// background loop uses it to land the first page of *content* — an empty
    /// section (e.g. an image-only cover) does not count, so the reader never
    /// settles on a blank page.
    pub revealed: bool,
    /// The whole book is now decoded (no more work).
    pub finished: bool,
}

/// One queued image decode: where its raw bytes live, its `.fim` path, and
/// the section-local byte offset of the record referencing it (what the
/// target-page priority rotation sorts by). Just names — the front job's live
/// decoder state is a local of [`run_build`], built when the job reaches the
/// front.
struct ImageJob {
    id: ImageId,
    width: u16,
    height: u16,
    alt: String,
    source: JobSource,
    path: String,
    at: u64,
}

/// Where a queued image's raw bytes come from: a resolved archive entry, or —
/// for a `data:` image (#55) — the payload's spill file in the cache
/// directory, written while the emitter streamed it.
enum JobSource {
    Entry(epub::ImageEntry),
    Data { path: String, len: u64 },
}

/// A `data:` image payload being spilled to the cache directory, ahead of
/// knowing its content id (the id needs the full payload). One is in flight
/// at most — the emitter streams payloads serially and stops at a drain
/// point when each completes.
struct DataSpill {
    path: String,
    written: u64,
    /// A write failed: keep draining (the emitter's protocol needs the bytes
    /// consumed) but drop the image at completion.
    failed: bool,
}

/// A completed `data:` payload's source file, closed against the emitter's
/// completion signal and waiting for its pending-image entry — which can
/// arrive a few build steps later, when the paragraph holding an *inline*
/// image finally flushes its record.
struct DataFile {
    id: u32,
    len: u64,
    path: String,
}

/// One zeroed image slot waiting for its paced dimension probe.
struct PendingProbe {
    field_at: usize,
    record_at: usize,
    href: String,
    alt: String,
}

/// Most closed `data:` source files held while their pending entries are in
/// flight. A record holds at most [`MAX_INLINE_IMAGES`](crate::doc) inline
/// slots before it splits, so the genuine backlog is small; past the cap the
/// oldest is dropped (its image tombstones — pathological markup only).
const MAX_DATA_FILES: usize = 8;

/// How much of the book around a restored place decodes ahead of the far
/// tail: the reader's very next moves after landing are a page turn (or two
/// back), so the sections holding roughly this many pages on either side of
/// the place decode right after the place's own section — *before* the rest of
/// the book. Pages are estimated at [`APPROX_PAGE_BYTES`] of cache records; a
/// window only ever rounds up to whole sections (a section decodes whole).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreWindow {
    /// Pages *before* the restored place kept ready for immediate Prev.
    pub pages_before: u16,
    /// Pages *after* the restored place kept ready for immediate Next.
    pub pages_after: u16,
}

impl Default for RestoreWindow {
    fn default() -> Self {
        Self {
            pages_before: 2,
            pages_after: 5,
        }
    }
}

/// Rough cache-record bytes per rendered page (~20 lines of prose plus record
/// overhead at the default reading size) — the estimate that converts a
/// [`RestoreWindow`]'s page counts into byte budgets. Only steers decode
/// *order*, so being off by a factor costs nothing but a slightly wider or
/// narrower head start.
const APPROX_PAGE_BYTES: usize = 1024;

/// A resumable EPUB decoder: streams spine sections to per-section cache files,
/// one bounded slice ([`step`](Builder::step)) at a time, so the shell can
/// interleave it with the UI. Cheap to hold; drop it to stop decoding.
///
/// **Decode order.** Sequentially from section 0 by default. With a `target`
/// (a saved reading place past the decoded set), the target's section decodes
/// **first**; the build then covers the [`RestoreWindow`] — forward until
/// roughly `pages_after` pages past the place are durable, then *backward*
/// section by section until roughly `pages_before` pages precede it — so the
/// reader's immediate Next *and* Prev both hit decoded content. Only then does
/// it march forward to the last section and finally backfill the remaining
/// earlier ones. The out-of-order part stays one contiguous run `(start, len)`
/// in the marker (the backward step grows it downward), so an interrupted
/// build resumes without re-decoding any of it.
///
/// **Shape.** The decode itself is the [`run_build`] `async fn` — the compiler
/// generates the continuation state that a hand-rolled `step()` dispatcher
/// used to carry — driven one bounded slice per [`step`](Builder::step) by a
/// [`coro::StepMachine`]. This facade holds only what the reader observes
/// between slices: the last slice's schedule snapshot (yielded by the future
/// alongside each [`Step`]), plus what the eager open needs before the first
/// poll.
pub struct Builder {
    machine: coro::StepMachine<BuildYield, Result<BuildYield, EpubError>>,
    marker: String,
    reuse_images: bool,
    total: usize,
    /// Fully-cached contiguous prefix (sections `0..complete`), as of the last
    /// slice (state only changes inside a slice, so this is exact between
    /// steps — the same moments the old live fields were read).
    complete: usize,
    /// The out-of-order run of cached sections `(start, len)` beyond the
    /// prefix, as of the last slice.
    run: Option<SectionRun>,
    /// `(image id, slices spent)` of the in-flight image job as of the last
    /// slice — the `status` debug line's runaway-decode detector.
    image: (u32, u32),
    /// `(consumed, total)` compressed bytes of the section streaming as of
    /// the last slice — see [`section_progress`](Self::section_progress).
    section_bytes: (u64, u64),
    /// Whether the cursor section had nothing cached at construction — the
    /// eager-open signal, fixed before the first poll.
    fresh_start: bool,
    /// Reader-side view of the temporary target stream, fixed at construction.
    fragment: Option<TargetFragment>,
    /// The fast scan reached the source section's real tail, so a short saved
    /// last page is complete even though the canonical second pass is pending.
    fragment_complete: bool,
}

/// What each bounded slice of [`run_build`] yields: the slice outcome the
/// caller of [`Builder::step`] sees, plus the schedule snapshot the facade
/// serves [`progress`](Builder::progress) / [`is_decoded`](Builder::is_decoded)
/// from between slices.
struct BuildYield {
    step: Step,
    complete: usize,
    run: Option<SectionRun>,
    /// `(image id, slices spent on it)` for the in-flight image job — the
    /// `status` debug line's view into a decode that stops progressing (a
    /// runaway single-image decode stalls exactly here).
    image: (u32, u32),
    /// `(consumed, total)` compressed bytes of the section currently
    /// streaming — what moves the "Restoring your place" percentage, which
    /// section-count progress leaves at 0 for the whole single-section wait.
    section_bytes: (u64, u64),
    fragment_complete: bool,
}

/// The build schedule: which sections are durable and which one decodes next.
/// Plain synchronous bookkeeping (it is what the marker persists and resumes),
/// separate from the decode continuation the compiler generates in
/// [`run_build`].
struct Schedule {
    total: usize,
    /// Fully-cached contiguous prefix (sections `0..complete`).
    complete: usize,
    /// The out-of-order run of cached sections `(start, len)` beyond the
    /// prefix, if a targeted decode started one. Absorbed into `complete` when
    /// the backfill reaches `start`.
    run: Option<SectionRun>,
    /// The section currently being decoded.
    cursor: usize,
    /// The saved place steering this build: `(section, local offset)`. Fixed at
    /// open; only orders work (which section first, which images first), never
    /// what is decoded.
    target: Option<SectionOffset>,
    /// How many pages around the place decode ahead of the far tail.
    window: RestoreWindow,
    /// Remaining `(after, before)` byte budgets of the restore window, once the
    /// target section is durable (`None` until then, and for untargeted
    /// builds). `<= 0` means that side of the window is covered.
    window_budgets: Option<(i64, i64)>,
}

/// The decode's working state, owned by the [`run_build`] future: the schedule
/// plus everything about the in-flight section. The interleaving that used to
/// be hand-carried continuation fields (which phase the section is in, which
/// image job is live) is now [`run_build`]'s control flow.
struct Run {
    epub: epub::Epub,
    section_path: SectionPath,
    marker: String,
    sched: Schedule,
    section: Option<epub::SectionText>,
    /// Whether the current section's file has been created (truncating any
    /// leftover partial) — the first write truncates, the rest append.
    section_written: bool,
    /// Bytes already flushed to the current section's file — the section-local
    /// offset where the next flush lands, so a queued image job can record
    /// where in the section its record lives.
    section_flushed: u64,
    /// Same-format target scan/fragment, removed when the canonical second pass
    /// begins. Its `target` is also the canonical logical offset accumulated
    /// in `section_flushed` while prefix records are discarded.
    fast: Option<FastRestore>,
    /// The current section's text has fully pumped (image drain may remain).
    text_done: bool,
    /// The current section's image queue has been target-rotated (at most once).
    jobs_rotated: bool,
    records: alloc::vec::Vec<u8>,
    /// Widest stored image (the reader's content width) — see [`open_epub`].
    image_width: u32,
    /// Whether an existing decoded pixel file may satisfy this build. Forced
    /// rebuilds deliberately re-decode images too, so repeated cold benchmark
    /// runs cannot become image-warm after their first sample.
    reuse_images: bool,
    /// Complete `.fim` files persisted once per book. A valid empty manifest
    /// makes cold absence a memory lookup instead of one FAT walk per image.
    image_manifest: image::Manifest,
    /// Image decodes queued for the in-flight section, oldest first. Their
    /// records are already spliced (dimensions probed from the headers), but a
    /// queued job is just the entry/file names — its decoder state (inflate
    /// windows, row buffers) is built only when it reaches the front, so a
    /// figure-dense section queues strings, not windows, on the 256 KB heap.
    /// Each background step advances one bounded slice of the front job; the
    /// section's completion marker is not committed until the queue drains.
    image_jobs: alloc::collections::VecDeque<ImageJob>,
    /// Dims of images already resolved this session, by id. Books re-reference
    /// the same pictures across sections (decorations, repeated figures), and
    /// on the device every on-disk probe still costs a FAT walk to the bucket —
    /// this makes each unique image pay that at most once per session.
    resolved_images: alloc::vec::Vec<crate::doc::ImageRef>,
    /// Image slots awaiting a dimension probe — inline entries *and* block-level
    /// figures — with their id-field offset, record start, raw href, and alt.
    /// Each is a zeroed placeholder already written into its record;
    /// [`resolve_probe`](Run::resolve_probe) probes one per slice (a probe costs
    /// a directory scan on device, so an equation- or chart-dense chunk must not
    /// burst dozens into one slice) and patches the dimensions in place. A
    /// record with any unresolved slot is held back from flushing; a slot whose
    /// probe fails stays a zeroed tombstone the reader skips.
    pending_probes: alloc::collections::VecDeque<PendingProbe>,
    /// The in-flight image job's id and how many slices it has consumed —
    /// surfaced through [`BuildYield`] to the `status` debug line.
    job_id: u32,
    job_steps: u32,
    /// Bit `n` set = `.fim` bucket directory `n` ([`image::bucket_dir`]) was
    /// already created this session, so queueing further images for it skips
    /// the `create_dir` (a directory scan on device).
    created_buckets: u16,
    /// The `data:` image payload currently spilling to the cache directory
    /// (#55), if any — its bytes arrive from the emitter in bounded hops.
    data_spill: Option<DataSpill>,
    /// Names the next spill file (`d<counter>.src` in the cache directory).
    /// Restarts at zero each build; a resumed build overwrites the same names,
    /// so stale spills never accumulate past one build's worth.
    data_counter: u32,
    /// Completed `data:` payload files awaiting their pending-image entries
    /// (see [`DataFile`]); bounded at [`MAX_DATA_FILES`].
    data_files: alloc::vec::Vec<DataFile>,
    fragment_complete: bool,
}

/// What steers a [`Builder`]'s schedule: the decoded set to resume from, and
/// the saved place (plus its restore window) to prioritise, if any.
pub(super) struct BuildPlan {
    pub(super) resume: CacheState,
    pub(super) target: Option<RestoreTarget>,
    pub(super) window: RestoreWindow,
}

struct FastRestore {
    target: u64,
    path: String,
}

enum FastScan {
    Seeking,
    Ready,
    Invalid,
}

impl Builder {
    #[allow(clippy::too_many_arguments)] // construction wiring, one call site
    pub(super) fn new<E: DecodeEnv>(
        epub: epub::Epub,
        files: CacheFiles,
        total: usize,
        plan: BuildPlan,
        reuse_images: bool,
        image_width: u32,
        image_manifest: image::Manifest,
        storage: &mut dyn Storage,
        records: alloc::vec::Vec<u8>,
        env: E,
    ) -> Result<Self, EpubError> {
        let CacheFiles { dir, marker } = files;
        let fast_target = plan
            .target
            .is_some_and(|target| target.mode == TargetMode::FastFragment);
        let sched = Schedule::new(total, plan, &dir, storage);
        let (complete, run) = (sched.complete, sched.run);
        let fresh_start = sched.cursor_is_fresh_start();
        let fragment = fast_target
            .then_some(sched.target)
            .flatten()
            // Inside the first ordinary flush, a second file can only add FAT
            // work; the canonical stream reaches the bookmark just as soon.
            .filter(|target| {
                fresh_start && target.section == sched.cursor && target.local >= FLUSH_BYTES as u64
            })
            .map(|target| TargetFragment {
                section: target.section,
                start: target.local,
                path: target_fragment_file(&dir, target.section),
            });
        let mut section_path =
            SectionPath::from_dir(dir, total.saturating_sub(1)).ok_or(EpubError::OutOfMemory)?;
        // Never expose bytes left by an interrupted fast pass. The fragment is
        // session-only and the completion marker deliberately says nothing
        // about it.
        if let Some(fragment) = &fragment {
            storage.write_file(&fragment.path, b"")?;
        }
        // A fresh start's cursor file may hold stale bytes from an older build
        // (a force re-decode, a format-bump rebuild, a replaced run). The
        // in-flight frontier is readable as it grows, and the open decodes
        // nothing (#48) — so without this truncate the reader could page a
        // dead cache's leftovers before the build's first flush replaces them.
        if fresh_start && fragment.is_none() {
            storage.write_file(section_path.set(sched.cursor), b"")?;
        }
        let run_state = Run {
            epub,
            section_path,
            marker: marker.clone(),
            sched,
            section: None,
            section_written: false,
            section_flushed: 0,
            fast: fragment.as_ref().map(|fragment| FastRestore {
                target: fragment.start,
                path: fragment.path.clone(),
            }),
            text_done: false,
            jobs_rotated: false,
            records,
            image_width,
            reuse_images,
            image_manifest,
            image_jobs: alloc::collections::VecDeque::new(),
            resolved_images: alloc::vec::Vec::new(),
            pending_probes: alloc::collections::VecDeque::new(),
            created_buckets: 0,
            job_id: 0,
            job_steps: 0,
            data_spill: None,
            data_counter: 0,
            data_files: alloc::vec::Vec::new(),
            fragment_complete: false,
        };
        let machine =
            coro::StepMachine::new(move |io| run_build(io, env, run_state)).ok_or_else(|| {
                // The build machine's future is KBs of pipeline state; at the
                // decode-retry trough it may not fit right now. Surfaced as
                // OOM, the backoff retries when the heap breathes.
                inflate::mark(37);
                EpubError::OutOfMemory
            })?;
        Ok(Self {
            machine,
            marker,
            reuse_images,
            total,
            complete,
            run,
            image: (0, 0),
            section_bytes: (0, 1),
            fresh_start,
            fragment,
            fragment_complete: false,
        })
    }

    /// Advance the decode by one bounded slice (one inflate block). Completing a
    /// section writes its cache file and bumps the marker *after* the bytes are
    /// durable, so the marker never over-counts.
    /// [`step`](Builder::step) with a real waker: `Pending` while the slice
    /// is suspended inside a storage op (the decode task's entry).
    pub fn poll_step(
        &mut self,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Result<Step, EpubError>> {
        crate::profile_scope!("build.poll");
        let polled = match self.machine.poll_slice(cx) {
            core::task::Poll::Ready(polled) => polled,
            core::task::Poll::Pending => return core::task::Poll::Pending,
        };
        core::task::Poll::Ready(self.absorb(polled))
    }

    /// Stop this build at its next bounded-slice boundary, returning all
    /// checked-out decode buffers before reporting completion.
    pub(crate) fn poll_cancel(&mut self, cx: &mut core::task::Context<'_>) -> core::task::Poll<()> {
        self.machine.cancel();
        loop {
            match self.machine.poll_slice(cx) {
                core::task::Poll::Pending => return core::task::Poll::Pending,
                core::task::Poll::Ready(coro::Polled::Yielded(_)) => continue,
                core::task::Poll::Ready(coro::Polled::Done(_) | coro::Polled::Idle) => {
                    return core::task::Poll::Ready(())
                }
            }
        }
    }

    pub fn step(&mut self) -> Result<Step, EpubError> {
        let polled = self.machine.step();
        self.absorb(polled)
    }

    fn absorb(
        &mut self,
        polled: coro::Polled<BuildYield, Result<BuildYield, EpubError>>,
    ) -> Result<Step, EpubError> {
        let yielded = match polled {
            coro::Polled::Yielded(y) | coro::Polled::Done(Ok(y)) => y,
            // The decode died mid-book. The caller drops the builder on the
            // first error (see the reader's background loop); the machine
            // stays idle if stepped again.
            coro::Polled::Done(Err(e)) => return Err(e),
            // Stepped after completion: nothing left, same answer as before.
            coro::Polled::Idle => {
                return Ok(Step {
                    revealed: false,
                    finished: true,
                })
            }
        };
        self.complete = yielded.complete;
        self.run = yielded.run;
        self.image = yielded.image;
        self.section_bytes = yielded.section_bytes;
        self.fragment_complete = yielded.fragment_complete;
        Ok(yielded.step)
    }

    /// Whether all spine sections are decoded.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.complete >= self.total
    }

    /// Decode progress as `(sections cached, total sections)` — the reader turns
    /// it into a "Decoding N%" hint so a large book's slow first decode reads as
    /// working rather than frozen. Granular to a spine section (chapter), so it
    /// steps as each finishes. Counts the out-of-order run alongside the prefix.
    #[must_use]
    pub fn progress(&self) -> (usize, usize) {
        let run_len = self.run.map_or(0, |run| run.len);
        (self.complete + run_len, self.total)
    }

    /// `(image id, slices spent)` of the in-flight image job — the `status`
    /// debug line's runaway-decode detector.
    #[must_use]
    pub fn image_debug(&self) -> (u32, u32) {
        self.image
    }

    /// Stop the target section's temporary early flushes once the reader has
    /// laid out one complete restored page.
    pub fn target_page_complete(&self) {
        self.machine.notify();
    }

    #[must_use]
    pub fn target_fragment_complete(&self) -> bool {
        self.fragment_complete
    }

    pub(super) fn fragment(&self) -> Option<TargetFragment> {
        self.fragment.clone()
    }

    /// The streaming section's decode progress as `(consumed, total)`
    /// compressed bytes, as of the last slice. Byte-granular where
    /// [`progress`](Self::progress) is section-granular — the difference
    /// between a "Restoring your place" percentage that moves and one stuck
    /// at 0 while the single awaited section decodes.
    #[must_use]
    pub fn section_progress(&self) -> (u64, u64) {
        self.section_bytes
    }

    /// Whether the cache already holds section `section` in full.
    #[must_use]
    pub fn is_decoded(&self, section: usize) -> bool {
        section < self.complete || self.run.is_some_and(|run| run.contains(section))
    }

    /// Whether the cursor section had nothing cached yet at open — a fresh
    /// build at section 0, or a fresh out-of-order run at the target: the open
    /// should eagerly decode its first flush so the reader has a page to show.
    pub(super) fn cursor_is_fresh_start(&self) -> bool {
        self.fresh_start
    }

    /// Persist the schedule (prefix count plus any out-of-order run) to the
    /// marker. Called once at the start of a fresh run — before the first
    /// slice, so the reader's document can address the run's frontier
    /// immediately. (Section completions inside [`run_build`] commit their own
    /// marker updates.)
    pub(super) fn commit_marker(&self, storage: &mut dyn Storage) -> Result<(), StorageError> {
        drive(write_marker(
            &self.marker,
            self.complete,
            self.total,
            self.run,
            self.reuse_images,
            storage,
        ))
    }

    /// Drive [`step`](Builder::step) until the first content is readable — the
    /// first flush of the first section (several pages' worth), or the whole book
    /// if it is tiny. In production the reader reaches this state via its
    /// background slices (#48 — the open decodes nothing synchronously); tests
    /// use it to stand a book up to the same point in one call.
    #[cfg(test)]
    pub(super) fn decode_first_page(&mut self) -> Result<(), EpubError> {
        loop {
            let step = self.step()?;
            if step.revealed || step.finished {
                return Ok(());
            }
        }
    }
}

impl Schedule {
    /// Derive the starting schedule from the persisted decode state and the
    /// saved place steering this build. `dir` is the cache directory the
    /// window-budget probes read.
    fn new(total: usize, plan: BuildPlan, dir: &str, storage: &mut dyn Storage) -> Self {
        let BuildPlan {
            resume,
            target,
            window,
        } = plan;
        let complete = resume.complete.min(total);
        // Resume any recorded out-of-order run (clamped defensively — a marker
        // from a shrunk book must not seed a cursor past the end).
        let mut run = resume
            .extra
            .filter(|run| run.start > complete && run.end() <= total);
        // A saved place in a section the cache doesn't hold yet (and that the
        // schedule isn't already about to decode) starts a fresh run there,
        // replacing any stale one — its sections stay on disk and simply
        // re-decode when the backfill passes them.
        let target = target
            .map(|target| target.position)
            .filter(|target| target.section < total);
        if let Some(target) = target {
            let section = target.section;
            let already = section < complete || run.is_some_and(|run| run.contains(section));
            let resumes_here = run.is_none() && section == complete;
            if !already && !resumes_here {
                run = Some(SectionRun {
                    start: section,
                    len: 0,
                });
            }
        }
        let mut sched = Self {
            total,
            complete,
            run,
            cursor: 0,
            target,
            window,
            window_budgets: None,
        };
        // Derive where the (possibly resumed) schedule stands — including a
        // window left half-covered by an interrupted build.
        sched.cursor = drive(sched.schedule_next(dir, storage));
        sched
    }

    /// Whether all spine sections are decoded.
    fn is_finished(&self) -> bool {
        self.complete >= self.total
    }

    /// Whether the cache already holds section `section` in full.
    fn is_decoded(&self, section: usize) -> bool {
        section < self.complete || self.run.is_some_and(|run| run.contains(section))
    }

    /// Whether the cursor section has nothing cached yet — a fresh build at
    /// section 0, or a fresh out-of-order run at the target.
    fn cursor_is_fresh_start(&self) -> bool {
        !self.is_decoded(self.cursor)
            && (self.cursor == 0
                || self
                    .run
                    .is_some_and(|run| run.len == 0 && run.start == self.cursor))
    }

    /// Advance the schedule past the just-completed cursor section: record it
    /// in the run (appended at its end, or prepended below its start — the
    /// restore window's backward step) or in the prefix, charge it against the
    /// window budgets, absorb the run when the prefix meets it, and pick the
    /// next section to decode. `flushed` is how many record bytes the finished
    /// section holds — what it consumed of a window budget (tracked while
    /// flushing, so no storage probe); `dir` is the cache directory the budget
    /// probes read.
    async fn advance_cursor(
        &mut self,
        flushed: u64,
        dir: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) {
        let flushed = flushed as i64;
        match &mut self.run {
            Some(run) if self.cursor == run.end() => {
                run.len += 1;
                if let Some((after, _)) = &mut self.window_budgets {
                    if *after > 0 {
                        *after -= flushed;
                    }
                }
            }
            Some(run) if self.cursor + 1 == run.start => {
                run.start -= 1;
                run.len += 1;
                if let Some((_, before)) = &mut self.window_budgets {
                    *before -= flushed;
                }
            }
            _ => {
                self.complete += 1;
            }
        }
        if let Some(run) = self.run {
            if self.complete >= run.start {
                // The prefix met the run: everything through its end is now
                // contiguous.
                self.complete = self.complete.max(run.end());
                self.run = None;
            }
        }
        self.cursor = self.schedule_next(dir, storage).await;
    }

    /// The next section the schedule decodes, given the current decoded set:
    /// the target section itself (a fresh run), the forward window, the
    /// backward window, the forward march to the end, and finally the prefix
    /// backfill. Pure over the builder's state, so a resumed build derives the
    /// exact same order.
    async fn schedule_next(
        &mut self,
        dir: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> usize {
        let Some(run) = self.run else {
            return self.complete; // sequential decode, or pure backfill
        };
        let run_end = run.end();
        // A run from a previous session with no saved place steering *this* one
        // (the bookmark was evicted or lost, or it points into the prefix): the
        // reader is at the book start, so the prefix must decode first — the
        // run's sections are skipped when the backfill absorbs them. Marching
        // the run first here left the open synchronously decoding away from
        // page 1 before it could show.
        let target_in_run = self.target.is_some_and(|target| {
            target.section >= run.start
                && (target.section < run_end || (run.len == 0 && target.section == run.start))
        });
        if !target_in_run {
            return self.complete;
        }
        if run.len == 0 {
            return run.start; // a fresh run: the target section comes first
        }
        self.ensure_window_budgets(dir, storage).await;
        let (after, before) = self.window_budgets.unwrap_or((0, 0));
        if after > 0 && run_end < self.total {
            return run_end;
        }
        if before > 0 && run.start > self.complete {
            // The backward step: the section just below the run. When that is
            // the prefix edge the bookkeeping's absorption unifies the two.
            return run.start - 1;
        }
        if run_end < self.total {
            return run_end;
        }
        self.complete
    }

    /// Initialise the restore-window budgets once the target section is
    /// durable: `pages × APPROX_PAGE_BYTES`, less what the run already covers
    /// on each side of the saved place — so a resumed build never re-widens a
    /// window it had already covered. A handful of `len` probes, run once.
    async fn ensure_window_budgets(
        &mut self,
        dir: &str,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) {
        if self.window_budgets.is_some() {
            return;
        }
        let (Some(target), Some(run)) = (self.target, self.run) else {
            return;
        };
        if !run.contains(target.section) {
            return; // the run doesn't cover the place (e.g. a stale marker run)
        }
        let SectionOffset { section, local } = target;
        let page = APPROX_PAGE_BYTES as i64;
        let mut after = self.window.pages_after as i64 * page
            - (section_len(storage, dir, section).await - local as i64).max(0);
        for s in section + 1..run.end() {
            after -= section_len(storage, dir, s).await;
        }
        let mut before = self.window.pages_before as i64 * page - local as i64;
        for s in run.start..section {
            before -= section_len(storage, dir, s).await;
        }
        self.window_budgets = Some((after, before));
    }
}

/// A cached section file's length in signed bytes (0 when absent) — the
/// window-budget probes' unit.
async fn section_len(storage: &mut (impl AsyncStorage + ?Sized), dir: &str, s: usize) -> i64 {
    storage.len(&section_file(dir, s)).await.unwrap_or(0) as i64
}

/// The decode pipeline, as one `async fn` the compiler turns into a resumable
/// state machine. Each `io.pause(...)` is a bounded-slice boundary — exactly
/// where the hand-rolled `step()` dispatcher used to return — so the caller of
/// [`Builder::step`] sees the same slices, the same I/O per slice, and the
/// same marker/resume semantics as before.
///
/// Per slice, in priority order (matching the old dispatcher):
/// - an image's dimension probe, inline or figure (one per slice — a probe is
///   a ~150 ms storage cost, so an equation- or chart-dense chunk must not
///   burst dozens into one slice);
/// - one bounded slice of the front image pixel decode (a failure abandons
///   that image — its partial `.fim` fails the reuse probe, so a later rebuild
///   retries; an image never fails a book);
/// - otherwise a text slice: flush the resolved backlog, pump one chunk,
///   splice/queue its images, flush if no image dims are pending (an
///   unresolved slot must never reach disk).
///
/// Completing a section writes its cache file and bumps the marker *after*
/// the bytes are durable, so the marker never over-counts.
async fn run_build<E: DecodeEnv>(
    io: coro::Io<BuildYield>,
    env: E,
    mut run: Run,
) -> Result<BuildYield, EpubError> {
    let result = run_build_inner(io, &env, &mut run).await;
    if result.is_err() {
        // The build is about to be dropped by its machine: give the section's
        // checked-out DEFLATE window back to the caller-owned pool first, so
        // a retry's rebuild reuses it instead of re-carving ~43 KB from a
        // first-fit-shattered heap.
        let mut g = env.lock().await;
        let (_storage, pool) = g.parts();
        if let Some(section) = run.section.take() {
            section.reclaim(pool);
        }
        // The record buffer goes back too, so the retry's rebuild reuses it.
        // Only on failure: a *finished* build has no rebuild coming, and
        // parking ~20 KB in the pool for the rest of the session would dent
        // the reading-time image budget instead.
        let records = core::mem::take(&mut run.records);
        pool.give_records(records);
    }
    match result {
        Ok(yielded) => Ok(yielded),
        Err(BuildStop::Error(error)) => Err(error),
        Err(BuildStop::Cancelled) => Ok(run.slice(false, true)),
    }
}

enum BuildStop {
    Error(EpubError),
    Cancelled,
}

impl From<EpubError> for BuildStop {
    fn from(error: EpubError) -> Self {
        Self::Error(error)
    }
}

impl From<StorageError> for BuildStop {
    fn from(error: StorageError) -> Self {
        Self::Error(error.into())
    }
}

async fn pause_build(io: coro::Io<BuildYield>, yielded: BuildYield) -> Result<(), BuildStop> {
    io.pause(yielded).await;
    if io.cancelled() {
        Err(BuildStop::Cancelled)
    } else {
        Ok(())
    }
}

async fn run_build_inner<E: DecodeEnv>(
    io: coro::Io<BuildYield>,
    env: &E,
    run: &mut Run,
) -> Result<BuildYield, BuildStop> {
    loop {
        if io.cancelled() {
            return Err(BuildStop::Cancelled);
        }
        // Decode the cursor section until it is durable in full, one bounded
        // slice at a time.
        let revealed = loop {
            // Image dimension probes (inline entries and figures) take
            // priority: one per slice. A held record's zeroed slots keep it
            // from flushing, so a tombstone only ever reaches disk when its
            // probe actually failed — never merely unresolved.
            while !run.pending_probes.is_empty() {
                {
                    let mut g = env.lock().await;
                    run.resolve_probe(&mut g).await;
                }
                let revealed = if run.target_flush_ready(io.notified()) {
                    let mut g = env.lock().await;
                    let (storage, _pool) = g.parts();
                    run.flush_records(storage).await?
                } else {
                    false
                };
                pause_build(io, run.slice(revealed, false)).await?;
            }
            // An image pixel decode in flight takes next priority: one bounded
            // slice each, so a multi-megabyte figure costs many short slices
            // instead of one input-starving monster. In the **target section**
            // the pixel decodes are instead held until its text has fully
            // pumped (the queue carries only names, not decoder state), then
            // run saved-page-first — so the words of the page being restored
            // to never wait behind a chapter's earlier figures. A finished
            // section's unflushed tail also goes first (`records` drains
            // below before the jobs run): the section's *words* must reveal
            // before its pictures start decoding, not after.
            while !run.image_jobs.is_empty()
                && !run.defer_images(io.notified())
                && (!run.text_done || run.records.is_empty())
            {
                // In the target section the queue is only complete once its
                // text has pumped and every dim probe has resolved (the probe
                // loop above drains first) — rotate to the saved page's first
                // figure before the first pixel decode, not earlier.
                if run.text_done {
                    run.rotate_jobs_to_target();
                }
                // The front job's decoder state lives here, across pauses,
                // while it decodes; a failed init abandons the job (costing
                // the slice, like any other slice).
                let front = {
                    let mut g = env.lock().await;
                    run.init_front_image(&mut g).await
                };
                let Some(mut build) = front else {
                    {
                        let mut g = env.lock().await;
                        run.record_front_alt(&mut g);
                    }
                    run.image_jobs.pop_front();
                    pause_build(io, run.quiet()).await?;
                    continue;
                };
                run.job_id = run.image_jobs.front().map_or(0, |job| job.id.raw());
                run.job_steps = 0;
                loop {
                    let result = {
                        let mut g = env.lock().await;
                        let (storage, pool) = g.sync_parts();
                        build.step(storage, pool)
                    };
                    let more = matches!(result, Ok(StepState::More));
                    let complete = matches!(result, Ok(StepState::Done));
                    run.job_steps = run.job_steps.saturating_add(1);
                    // The hostage cap: a healthy multi-megabyte chart costs a
                    // few hundred slices; an image still "in progress" after
                    // thousands is a decoder wedged on hostile input. Abandon
                    // it (the partial `.fim` reads as not-decoded — a
                    // placeholder), keep the book.
                    let hostage = run.job_steps > IMAGE_JOB_SLICE_CAP;
                    if complete {
                        let mut g = env.lock().await;
                        run.record_front_image(&mut g).await;
                    } else if !more || hostage {
                        let mut g = env.lock().await;
                        run.record_front_alt(&mut g);
                    }
                    if !more || hostage {
                        run.image_jobs.pop_front();
                    }
                    if !more || hostage {
                        break;
                    }
                    if pause_build(io, run.quiet()).await.is_err() {
                        let mut g = env.lock().await;
                        let (_storage, pool) = g.parts();
                        build.reclaim(pool);
                        return Err(BuildStop::Cancelled);
                    }
                }
                // Done or abandoned either way: the job's windows go back to
                // the pool before yielding, so the reader cannot claim the
                // only warm window while the finished build still holds it.
                {
                    let mut g = env.lock().await;
                    let (_storage, pool) = g.parts();
                    build.reclaim(pool);
                }
                pause_build(io, run.quiet()).await?;
            }
            // The target fragment has enough canonical records for the saved
            // page plus its forward window. Restart this section from byte zero
            // now; the marker remains unadvanced until that second pass is
            // wholly durable.
            if run.fast_window_complete(io.notified()) {
                {
                    let mut g = env.lock().await;
                    let (_storage, pool) = g.parts();
                    run.restart_canonical(pool);
                }
                pause_build(io, run.quiet()).await?;
                continue;
            }
            // A text slice. `pending_probes` is empty here, so `records` holds
            // only resolved slots: flush the backlog *before* pumping more, so
            // it stays bounded even when every pump chunk queues fresh inline
            // slots (the post-pump flush below is skipped whenever this
            // slice's chunk queues any). A no-op at a fresh section.
            let mut revealed = false;
            if run.records.len() >= FLUSH_BYTES {
                let mut g = env.lock().await;
                let (storage, _pool) = g.parts();
                revealed |= run.flush_records(storage).await?;
            }
            // `text_done` guards the reopen: after the early drop above (the
            // reader released for the image drain) the finished section must
            // not be reopened and re-pumped.
            if run.section.is_none() && !run.text_done {
                let mut g = env.lock().await;
                let (storage, pool) = g.parts();
                run.open_section(storage, pool).await?;
            }
            let state = {
                let mut g = env.lock().await;
                let (storage, pool) = g.parts();
                run.pump(storage, pool).await?
            };
            // Splice a placeholder record for any figures and queue every
            // image slot (figure and inline) for its paced dimension probe —
            // before any flush, while the recorded offsets still address
            // this buffer. Also lands any drained `data:` payload bytes in
            // their spill file (#55).
            {
                let mut g = env.lock().await;
                run.embed_images(&mut g).await;
            }
            run.prune_fast_prefix_images();
            match run.discard_fast_prefix() {
                FastScan::Seeking => {
                    // No canonical prefix bytes or image work escape this slice.
                    if state == StepState::More {
                        pause_build(io, run.slice(false, false)).await?;
                        continue;
                    }
                    {
                        let mut g = env.lock().await;
                        let (_storage, pool) = g.parts();
                        run.restart_canonical(pool);
                    }
                    pause_build(io, run.quiet()).await?;
                    continue;
                }
                FastScan::Invalid => {
                    // The stamped offset is corrupt or no longer a record
                    // boundary. Fall back to the safe full-section pass.
                    {
                        let mut g = env.lock().await;
                        let (_storage, pool) = g.parts();
                        run.restart_canonical(pool);
                    }
                    pause_build(io, run.quiet()).await?;
                    continue;
                }
                FastScan::Ready => {}
            }
            if run.target_flush_ready(io.notified())
                || (run.pending_probes.is_empty() && run.records.len() >= FLUSH_BYTES)
            {
                let mut g = env.lock().await;
                let (storage, _pool) = g.parts();
                revealed |= run.flush_records(storage).await?;
            }
            if state == StepState::More {
                pause_build(io, run.slice(revealed, false)).await?;
                continue;
            }
            // Section text done: flush its tail (once inline dims are
            // resolved) and guarantee its file exists. `revealed` tracks
            // whether *content* was written, so an empty section (an
            // image-only cover, say) doesn't count as the first page — the
            // reader keeps sliding its landing until there is something to
            // read.
            run.text_done = true;
            if run.pending_probes.is_empty() {
                let mut g = env.lock().await;
                let (storage, pool) = g.parts();
                revealed |= run.flush_records(storage).await?;
                if !run.section_written {
                    storage
                        .write_file(run.section_path.set(run.sched.cursor), b"")
                        .await?;
                    run.section_written = true;
                }
                // The section's text is durable and no probe needs its base
                // any more — retire the reader NOW, before the image drain
                // below, returning its inflate window to the pool the image
                // decoders draw from. The queued jobs carry resolved archive
                // entry names, so none of them needs the section again.
                if let Some(section) = run.section.take() {
                    section.reclaim(pool);
                }
            }
            if !run.image_jobs.is_empty() || !run.pending_probes.is_empty() {
                // The section's image pixels are still decoding, or its image
                // dims are still resolving: hold the marker, so an
                // interrupted build re-decodes this section — and its
                // images — instead of trusting half-written `.fim`s or
                // unresolved records. (The pixel-decode loop above rotates the
                // queue to the saved page once every probe has resolved.)
                pause_build(io, run.slice(revealed, false)).await?;
                continue;
            }
            if run.fast.is_some() {
                // The target sits near the section tail and the fast pass
                // reached EOF before filling its nominal window. The fragment
                // is still useful; yield it, then rebuild canonically.
                run.fragment_complete = true;
                {
                    let mut g = env.lock().await;
                    let (_storage, pool) = g.parts();
                    run.restart_canonical(pool);
                }
                pause_build(io, run.slice(revealed, false)).await?;
                continue;
            }
            break revealed;
        };
        // Now the section is durable in full — commit the marker (bytes
        // before count). `text_done` resets so the next cursor section's
        // reopen (guarded above) fires.
        {
            let mut g = env.lock().await;
            let (storage, pool) = g.parts();
            if let Some(section) = run.section.take() {
                section.reclaim(pool);
            }
            run.text_done = false;
            // `data:` payload state never crosses sections: a spill truncated
            // by the section's end must not prefix the next section's first
            // payload, and unclaimed closed files are dead (their pendings
            // flushed with this section or never will).
            run.data_spill = None;
            run.data_files.clear();
            let flushed = run.section_flushed;
            run.sched
                .advance_cursor(flushed, run.section_path.dir(), storage)
                .await;
            run.commit_marker(storage).await?;
        }
        let finished = run.sched.is_finished();
        let yielded = run.slice(revealed, finished);
        if finished {
            return Ok(yielded);
        }
        pause_build(io, yielded).await?;
    }
}

impl Run {
    /// The yield for a slice that made no visible progress (an inline probe or
    /// an image slice).
    fn quiet(&self) -> BuildYield {
        self.slice(false, false)
    }

    /// The yield for a slice: the caller-visible [`Step`] plus the schedule
    /// snapshot the [`Builder`] facade serves its progress queries from.
    fn slice(&self, revealed: bool, finished: bool) -> BuildYield {
        BuildYield {
            step: Step { revealed, finished },
            complete: self.sched.complete,
            run: self.sched.run,
            image: (self.job_id, self.job_steps),
            // No reader streaming (between sections, image drain) reads as
            // complete: the text this percentage narrates is done then.
            section_bytes: self
                .section
                .as_ref()
                .and_then(|section| section.progress())
                .unwrap_or((1, 1)),
            fragment_complete: self.fragment_complete,
        }
    }

    /// Persist the schedule (prefix count plus any out-of-order run) to the
    /// marker. Called after a section's bytes are durable, so the marker never
    /// over-counts.
    async fn commit_marker(
        &self,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<(), StorageError> {
        write_marker(
            &self.marker,
            self.sched.complete,
            self.sched.total,
            self.sched.run,
            self.reuse_images,
            storage,
        )
        .await
    }

    /// Open the cursor section for decoding, resetting the per-section state.
    async fn open_section(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut inflate::InflatePool,
    ) -> Result<(), EpubError> {
        let fresh = self
            .epub
            .section_text(self.sched.cursor, storage, pool)
            .await?;
        self.section_written = false;
        self.section_flushed = 0;
        self.text_done = false;
        self.jobs_rotated = false;
        self.section = Some(fresh);
        Ok(())
    }

    /// Pump one bounded chunk of the open section's text into `records`.
    async fn pump(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
        pool: &mut inflate::InflatePool,
    ) -> Result<StepState, EpubError> {
        let Some(section) = self.section.as_mut() else {
            return Ok(StepState::Done);
        };
        section.pump(storage, pool, &mut self.records).await
    }

    /// Build the front image job's decoder state (resolving its archive entry
    /// and parsing its headers). `None` abandons the job — the record already
    /// flows without pixels, and the reader shows a placeholder.
    async fn init_front_image<G: DecodeGuard>(&mut self, g: &mut G) -> Option<image::ImageBuild> {
        // Every queued archive job already owns its verified byte locator. A
        // very large name index only competes with the pixel decoder now; later
        // sections refill requested names a batch at a time.
        self.epub.release_large_image_index();
        let job = self.image_jobs.front()?;
        let source = match &job.source {
            JobSource::Entry(entry) => self.epub.image_source(*entry)?,
            JobSource::Data { path, len } => image::Source::File {
                path: path.clone(),
                offset: 0,
                len: *len,
            },
        };
        let (storage, pool) = g.sync_parts();
        image::ImageBuild::new(source, storage, self.image_width, &job.path, pool).ok()
    }

    /// Advertise the front job only after its writer reported a complete
    /// `.fim`; failed or interrupted jobs never reach the manifest.
    async fn record_front_image<G: DecodeGuard>(&mut self, g: &mut G) {
        let Some(job) = self.image_jobs.front() else {
            return;
        };
        let (storage, _pool) = g.parts();
        if self.reuse_images {
            self.image_manifest
                .record(job.id, job.width, job.height, storage)
                .await;
        }
    }

    /// Persist the queued fallback only when pixel decoding actually fails.
    /// Successful images therefore add no sidecar write to the TTFR path.
    fn record_front_alt<G: DecodeGuard>(&mut self, g: &mut G) {
        let Some(job) = self.image_jobs.front() else {
            return;
        };
        if job.alt.is_empty() {
            return;
        }
        let path = image::alt_path(self.section_path.dir(), job.id);
        let (storage, _pool) = g.sync_parts();
        let _ = storage.write_file(&path, job.alt.as_bytes());
    }

    /// Whether image pixel decodes should wait: only while the **target
    /// section's** text is still pumping — every other section interleaves as
    /// before (its queue order already is document order).
    fn defer_images(&self, target_page_complete: bool) -> bool {
        !target_page_complete
            && !self.text_done
            && self
                .sched
                .target
                .is_some_and(|target| target.section == self.sched.cursor)
    }

    /// Drop every image operation whose containing record precedes the saved
    /// boundary. Figure placeholders are already spliced, so their fixed record
    /// lengths still contribute to the canonical offset.
    fn prune_fast_prefix_images(&mut self) {
        let Some(target) = self.fast.as_ref().map(|fast| fast.target) else {
            return;
        };
        if self.section_flushed >= target {
            return;
        }
        let base = self.section_flushed;
        self.pending_probes
            .retain(|probe| base + probe.record_at as u64 >= target);
    }

    /// Count then discard complete canonical records before the target. The
    /// exact-boundary check is the last guard behind the persisted format stamp.
    fn discard_fast_prefix(&mut self) -> FastScan {
        let Some(target) = self.fast.as_ref().map(|fast| fast.target) else {
            return FastScan::Ready;
        };
        if self.section_flushed >= target {
            return FastScan::Ready;
        }
        let end = self.section_flushed + self.records.len() as u64;
        if end <= target {
            self.section_flushed = end;
            self.records.clear();
            return if end == target {
                FastScan::Ready
            } else {
                FastScan::Seeking
            };
        }
        let cut = (target - self.section_flushed) as usize;
        if !crate::doc::structured::record_boundary(&self.records, cut) {
            return FastScan::Invalid;
        }
        self.records.drain(..cut);
        for probe in &mut self.pending_probes {
            probe.field_at -= cut;
            probe.record_at -= cut;
        }
        self.section_flushed = target;
        FastScan::Ready
    }

    fn fast_window_complete(&self, target_page_complete: bool) -> bool {
        let Some(fast) = &self.fast else {
            return false;
        };
        let after = u64::from(self.sched.window.pages_after) + 1;
        target_page_complete
            && self.section_flushed >= fast.target + after.saturating_mul(APPROX_PAGE_BYTES as u64)
            && self.records.is_empty()
            && self.pending_probes.is_empty()
            && self.image_jobs.is_empty()
    }

    fn restart_canonical(&mut self, pool: &mut inflate::InflatePool) {
        if let Some(section) = self.section.take() {
            section.reclaim(pool);
        }
        self.fast = None;
        self.section_written = false;
        self.section_flushed = 0;
        self.text_done = false;
        self.jobs_rotated = false;
        self.records.clear();
        self.pending_probes.clear();
        self.image_jobs.clear();
        self.job_id = 0;
        self.job_steps = 0;
        self.data_spill = None;
        self.data_files.clear();
    }

    /// Complete record bytes that may be exposed while the target page is
    /// still being established. A record with an unresolved image slot and
    /// everything after it stay buffered until the probe runs.
    fn target_flush_ready(&self, target_page_complete: bool) -> bool {
        let Some(target) = self.sched.target else {
            return false;
        };
        let safe = self.flush_len();
        if let Some(fast) = &self.fast {
            let after = u64::from(self.sched.window.pages_after) + 1;
            let end = fast.target + after.saturating_mul(APPROX_PAGE_BYTES as u64);
            return safe > 0
                && self.section_flushed >= fast.target
                && if target_page_complete {
                    self.section_flushed + safe as u64 >= end
                } else {
                    self.section_flushed + safe as u64 >= fast.target + APPROX_PAGE_BYTES as u64
                };
        }
        // Before the first normal flush there is no batch boundary to recover
        // from. Let that flush carry the target too, avoiding a split write and
        // a second pagination pass for short sections.
        if target_page_complete || !self.section_written || target.section != self.sched.cursor {
            return false;
        }
        safe > 0 && self.section_flushed + safe as u64 > target.local
    }

    fn flush_len(&self) -> usize {
        self.pending_probes
            .iter()
            .map(|probe| probe.record_at)
            .min()
            .unwrap_or(self.records.len())
    }

    /// Rotate the current section's image queue so the first job at or past the
    /// target's local offset — the saved page's first picture — decodes first,
    /// the rest following in document order and the pre-target jobs wrapping to
    /// the back. Runs at most once per section, and only in the target section.
    fn rotate_jobs_to_target(&mut self) {
        if self.jobs_rotated {
            return;
        }
        self.jobs_rotated = true;
        let Some(target) = self.sched.target else {
            return;
        };
        if target.section != self.sched.cursor {
            return;
        }
        let first_at_or_past = self
            .image_jobs
            .iter()
            .position(|job| job.at >= target.local);
        if let Some(index) = first_at_or_past {
            self.image_jobs.rotate_left(index);
        }
    }

    /// Place the images the in-flight section's markup referenced since the last
    /// step: splice a placeholder [`Block::Image`](crate::doc::Block) record for
    /// each **figure** at its position, and queue every slot — figure and
    /// **inline** alike — for a paced dimension probe (see
    /// [`resolve_probe`](Run::resolve_probe)): a probe costs a directory scan on
    /// device, so a chart- or equation-dense chunk must never burst them into
    /// one slice. Wholly best-effort: an image that fails to resolve stays a
    /// zeroed tombstone the reader skips, and the prose flows on without it —
    /// an image never fails a book.
    async fn embed_images<G: DecodeGuard>(&mut self, g: &mut G) {
        // A payload dropped after handing bytes over: its spill is dead.
        // Reset before anything else so no fresh bytes land in it.
        if self
            .section
            .as_mut()
            .is_some_and(epub::SectionText::take_data_abandoned)
        {
            self.data_spill = None;
        }
        // A payload completed at this drain stop: land its final bytes and
        // close its file NOW, keyed by `(id, len)`. The pending-image entry
        // that will claim it can arrive several steps later (an inline
        // image's paragraph record flushes on its own schedule), by which
        // time the next payload's bytes are already streaming — the file
        // must be sealed before they land.
        if let Some((id, len)) = self
            .section
            .as_mut()
            .and_then(epub::SectionText::take_data_completed)
        {
            self.close_data_file(id, len, g).await;
        }
        let mut pending = alloc::vec::Vec::new();
        if let Some(section) = self.section.as_mut() {
            section.swap_images(&mut pending);
        }
        // Keep the batch allocation after this call, then return its empty
        // capacity to the emitter at the next swap. Resolve and compact in
        // place: figures and inline slots stay in document order without two
        // mutually-exclusive staging allocations.
        let mut read = 0;
        while read < pending.len() {
            let Some(image) = pending.get_mut(read) else {
                break;
            };
            let raw_href = core::mem::take(&mut image.href);
            // A completed `data:` image (#55): its drained payload bytes
            // become a source file next to the cache (or nothing, for a
            // repeat of an already-decoded payload), and its synthetic href
            // gains the file's path for the probe. `None` drops it — the
            // figure splices no record, an inline slot stays a tombstone.
            let href = if raw_href.starts_with(epub::DATA_HREF_PREFIX) {
                self.place_data_image(&raw_href, g).await
            } else {
                let Some(base) = self.section.as_ref().map(epub::SectionText::base) else {
                    break;
                };
                self.epub.image_name(base, &raw_href)
            };
            if let (Some(image), Some(href)) = (pending.get_mut(read), href) {
                image.href = href;
            }
            read += 1;
        }
        pending.retain(|image| !image.href.is_empty());
        // Payload bytes with no completion this slice (a big image mid-
        // stream): spill them so the emitter's bounded buffer frees up.
        self.spill_data(g).await;
        // The names now match the ZIP exactly. If this batch fell beyond the
        // resident cap, replace unneeded index slots in one directory walk;
        // the paced probes below then do only their local-header reads.
        {
            let names = pending
                .iter()
                .map(|image| image.href.as_str())
                .filter(|name| !name.starts_with(epub::DATA_HREF_PREFIX));
            self.epub.prepare_images(names);
        }
        // Splice figures first; each insertion shifts the offsets of the inline
        // slots that follow it, so map every inline offset through the shifts.
        let shifts = self.splice_figures(&mut pending);
        for image in pending.drain(..).filter(epub::PendingImage::is_inline) {
            let at = image.at as usize;
            let record_at = image.record_at as usize;
            let shift: usize = shifts
                .iter()
                .filter(|&&(boundary, _)| boundary <= at)
                .map(|&(_, len)| len)
                .sum();
            if self.pending_probes.try_reserve(1).is_ok() {
                self.pending_probes.push_back(PendingProbe {
                    field_at: at + shift,
                    record_at: record_at + shift,
                    href: image.href,
                    alt: image.alt,
                });
            }
            // On OOM the slot stays a zeroed tombstone — the image is dropped,
            // the prose keeps flowing.
        }
        if let Some(section) = self.section.as_mut() {
            section.swap_images(&mut pending);
        }
    }

    /// Splice a zeroed placeholder image record for each figure into `records`
    /// at its recorded boundary, in ascending order, queueing each slot for the
    /// paced probe that patches its dims in place. Returns
    /// `(boundary, inserted_len)` pairs so the caller can shift the offsets of
    /// inline slots that followed a splice. A figure whose record or queue slot
    /// cannot be reserved is dropped (no record / a tombstone), matching the
    /// best-effort contract.
    fn splice_figures(
        &mut self,
        images: &mut [epub::PendingImage],
    ) -> alloc::vec::Vec<(usize, usize)> {
        let mut shifts = alloc::vec::Vec::new();
        let figures = images.iter().filter(|image| !image.is_inline()).count();
        if figures == 0 {
            return shifts;
        }
        // Fallible like every list in this pass — a hundred-figure section's
        // shift table must not become an infallible doubling at the trough.
        if shifts.try_reserve_exact(figures).is_err() {
            return shifts; // keep the text; drop the figures (no offsets shift)
        }
        // Every placeholder record is byte-identical (zeroed id/dims), so
        // render it once and splice it in place, back to front — one small
        // tail shift per figure, and `records`' standing RECORD_CAPACITY
        // headroom absorbs the growth without allocating. The previous
        // implementation rebuilt the whole buffer into a fresh allocation on
        // every figure-bearing pump; that transient copy, raced against a
        // fragmented heap, was the out-of-memory that killed every
        // deep-restore decode of an image-dense section on device
        // (alloc_site=7).
        let placeholder = crate::doc::ImageRef {
            id: ImageId::NONE,
            width: 0,
            height: 0,
        };
        let mut record = alloc::vec::Vec::new();
        if crate::doc::structured::write_image(&mut record, placeholder).is_err() {
            return shifts; // keep the text; drop the figures (no offsets shift)
        }
        inflate::mark(7);
        if self
            .records
            .try_reserve(figures.saturating_mul(record.len()))
            .is_err()
        {
            return shifts; // keep the text; drop the figures (no offsets shift)
        }
        let original_len = self.records.len();
        // Back to front: each insertion at an *original* offset leaves every
        // lower offset untouched. A figure's final position still shifts by
        // the figures inserted before it — `rank * record.len()`, since the
        // records are identical — which is what the probe offset (the
        // patchable id sits 2 bytes into the record) must address.
        let mut rank = figures;
        for image in images.iter_mut().rev().filter(|image| !image.is_inline()) {
            rank -= 1;
            let end = (image.at as usize).min(original_len);
            self.records.splice(end..end, record.iter().copied());
            shifts.push((end, record.len()));
            if self.pending_probes.try_reserve(1).is_ok() {
                // The href *moves* into the queue — its owned copy was made
                // once, bounded, at parse time (see the emitter's MAX_HREF).
                self.pending_probes.push_back(PendingProbe {
                    field_at: end + rank * record.len() + 2,
                    record_at: end + rank * record.len(),
                    href: core::mem::take(&mut image.href),
                    alt: core::mem::take(&mut image.alt),
                });
            }
            // On OOM the probe slot stays unqueued and the placeholder a
            // zeroed tombstone — the image is dropped, the prose keeps
            // flowing.
        }
        shifts
    }

    /// Resolve one queued image slot — an inline entry or a figure record:
    /// probe its dimensions and patch them into its placeholder in `records`,
    /// enqueuing the pixel decode. A failed probe leaves the slot a zeroed
    /// tombstone the reader skips. One per step, so a probe burst can't stall
    /// the loop.
    async fn resolve_probe<G: DecodeGuard>(&mut self, g: &mut G) {
        let Some(PendingProbe {
            field_at,
            href,
            alt,
            ..
        }) = self.pending_probes.pop_front()
        else {
            return;
        };
        let at = self.section_flushed + field_at as u64;
        if let Some(reference) = self.image_ref(&href, alt, at, g).await {
            crate::doc::structured::patch_inline_dims(&mut self.records, field_at, reference);
        }
    }

    /// The [`ImageRef`](crate::doc::ImageRef) for `href`: reuse the already-
    /// decoded `.fim` in the cache directory (same image referenced twice, or a
    /// resumed build), else decode and persist it now. `at` is the section-local
    /// byte offset of the referencing record (the queue's priority key).
    async fn image_ref<G: DecodeGuard>(
        &mut self,
        href: &str,
        mut alt: String,
        at: u64,
        g: &mut G,
    ) -> Option<crate::doc::ImageRef> {
        // Resolve the href to its id and byte source *without* touching
        // storage, so the session cache below can skip both on-device costs of
        // a repeated reference: the cache-dir probe and the archive's
        // central-directory scan. A `data:` image (#55) carries its
        // content-hash id and spill file in its synthetic href; a pathless one
        // (a repeated payload) can only resolve from the caches below.
        let data = parse_data_href(href);
        if alt.len() > image::MAX_ALT_BYTES {
            alt.clear();
        }
        let source_id = data.map_or_else(|| fnv32(href.as_bytes()), |(id, _, _)| id);
        let id = ImageId::from_source(source_id, !alt.is_empty());
        let data_source = data.and_then(|(_, len, spill)| {
            spill.map(|path| JobSource::Data {
                path: String::from(path),
                len,
            })
        });
        if let Some(reference) = self
            .resolved_images
            .iter()
            .find(|reference| reference.id == id)
        {
            return Some(*reference);
        }
        if self.reuse_images {
            if let Some((width, height)) = self.image_manifest.get(id) {
                return Some(crate::doc::ImageRef { id, width, height });
            }
        }
        let path = image::fim_path(self.section_path.dir(), id);
        let source = if data.is_some() {
            match data_source {
                Some(source) => source,
                None => return self.fallback_image_ref(id, &alt, g),
            }
        } else {
            let (storage, _pool) = g.parts();
            match self.epub.image_entry(href, storage).await {
                Some(entry) => JobSource::Entry(entry),
                None => return self.fallback_image_ref(id, &alt, g),
            }
        };
        // Probe the headers for the record's dimensions (no decoder state
        // built); the pixel decode runs later as bounded background slices,
        // one job's state alive at a time.
        let probe_source = match &source {
            JobSource::Entry(entry) => match self.epub.image_source(*entry) {
                Some(source) => source,
                None => return self.fallback_image_ref(id, &alt, g),
            },
            JobSource::Data { path, len } => image::Source::File {
                path: path.clone(),
                offset: 0,
                len: *len,
            },
        };
        let (storage, pool) = g.sync_parts();
        let (width, height) = match image::probe_dims(probe_source, storage, self.image_width, pool)
        {
            Ok(dims) => dims,
            Err(_) => return self.fallback_image_ref(id, &alt, g),
        };
        if self.image_jobs.try_reserve(1).is_err() {
            return self
                .store_alt(id, &alt, storage)
                .then_some(crate::doc::ImageRef { id, width, height });
        }
        // The job's decode writes into the id's bucket directory — make sure it
        // exists (once per bucket per session; `create_dir` is succeed-if-exists,
        // so a resumed build just re-confirms).
        if !self.ensure_image_bucket(id, storage) {
            return None;
        }
        // A forced rebuild may reveal this image record before its queued
        // decode runs. Invalidate the old pixels now, otherwise the reader can
        // briefly load yesterday's valid `.fim` and report an image-warm first
        // page even though this build is re-decoding it.
        if !self.reuse_images && storage.write_file(&path, b"").is_err() {
            return self
                .store_alt(id, &alt, storage)
                .then_some(crate::doc::ImageRef { id, width, height });
        }
        self.image_jobs.push_back(ImageJob {
            id,
            width,
            height,
            alt,
            source,
            path,
            at,
        });
        self.remember_image(id, width, height);
        Some(crate::doc::ImageRef { id, width, height })
    }

    fn ensure_image_bucket(&mut self, id: ImageId, storage: &mut dyn Storage) -> bool {
        let bucket = 1u16 << (id.raw() & 0xF);
        if self.created_buckets & bucket != 0 {
            return true;
        }
        if storage
            .create_dir(&image::bucket_dir(self.section_path.dir(), id))
            .is_err()
        {
            return false;
        }
        self.created_buckets |= bucket;
        true
    }

    fn store_alt(&mut self, id: ImageId, alt: &str, storage: &mut dyn Storage) -> bool {
        !alt.is_empty()
            && self.ensure_image_bucket(id, storage)
            && storage
                .write_file(
                    &image::alt_path(self.section_path.dir(), id),
                    alt.as_bytes(),
                )
                .is_ok()
    }

    fn fallback_image_ref<G: DecodeGuard>(
        &mut self,
        id: ImageId,
        alt: &str,
        g: &mut G,
    ) -> Option<crate::doc::ImageRef> {
        let max_width = self.image_width;
        let (storage, _pool) = g.sync_parts();
        let stored = self.store_alt(id, alt, storage);
        fallback_image_ref(id, alt, max_width, stored)
    }

    /// Finish a completed `data:` image (#55): move its drained payload bytes
    /// to a source file next to the cache — the final hop of an in-flight
    /// spill, or the whole file for a payload that fit one buffer — and
    /// return its probe-ready href (`data:#<id>:<len>:<file>`). A payload
    /// identical to one already decoded goes pathless instead (no file, no
    /// job — the probe resolves from the session cache or the stored `.fim`).
    /// `None` drops the image: a placeholder tombstone, like any failed one.
    async fn place_data_image<G: DecodeGuard>(&mut self, href: &str, _g: &mut G) -> Option<String> {
        let (id, len, _) = parse_data_href(href)?;
        // The payload's file was closed when its completion drained (possibly
        // several steps ago); claim it.
        if let Some(at) = self
            .data_files
            .iter()
            .position(|f| f.id == id && f.len == len)
        {
            let file = self.data_files.swap_remove(at);
            // `<href>:<path>` — the probe parses the triple back out.
            let mut placed = String::new();
            placed
                .try_reserve_exact(href.len() + 1 + file.path.len())
                .ok()?;
            placed.push_str(href);
            placed.push(':');
            placed.push_str(&file.path);
            return Some(placed);
        }
        // No file: a repeated payload whose first copy already resolved (or
        // decoded to a stored `.fim`). Pathless — the probe answers from the
        // session cache or the stored file, and tombstones otherwise.
        let known = self
            .resolved_images
            .iter()
            .any(|reference| reference.id.raw() == id)
            || (self.reuse_images && self.image_manifest.get(ImageId::from_raw(id)).is_some());
        if known {
            let mut pathless = String::new();
            pathless.try_reserve_exact(href.len()).ok()?;
            pathless.push_str(href);
            return Some(pathless);
        }
        None
    }

    /// Seal the in-flight spill as the completed payload `(id, len)`'s source
    /// file: land the final buffered bytes, verify the byte count, and queue
    /// the file for the pending entry that will claim it. A payload already
    /// decoded (repeated icon) is discarded instead — for a small one that
    /// never spilled, that skips the SD writes entirely.
    async fn close_data_file<G: DecodeGuard>(&mut self, id: u32, len: u64, g: &mut G) {
        let known = self
            .resolved_images
            .iter()
            .any(|reference| reference.id.raw() == id)
            || (self.reuse_images && self.image_manifest.get(ImageId::from_raw(id)).is_some());
        if known {
            if let Some(section) = self.section.as_mut() {
                section.clear_data();
            }
            self.data_spill = None;
            return; // the pending resolves pathless from the caches
        }
        self.spill_data(g).await;
        let Some(spill) = self.data_spill.take() else {
            return; // nothing landed (empty payload): the pending tombstones
        };
        if spill.failed || spill.written != len {
            return; // bad file: the pending finds nothing and tombstones
        }
        if self.data_files.len() >= MAX_DATA_FILES {
            self.data_files.remove(0); // oldest tombstones (pathological)
        }
        if self.data_files.try_reserve(1).is_ok() {
            self.data_files.push(DataFile {
                id,
                len,
                path: spill.path,
            });
        }
    }

    /// Append the emitter's drained `data:` payload bytes to the in-flight
    /// spill file (created on the first hop), so the emitter's bounded buffer
    /// frees up for the next hop. A failed write poisons the spill — the
    /// bytes keep draining (the stream must advance) but the image is dropped
    /// at completion.
    async fn spill_data<G: DecodeGuard>(&mut self, g: &mut G) {
        let Some(section) = self.section.as_mut() else {
            return;
        };
        let bytes = section.data_bytes();
        if bytes.is_empty() {
            return;
        }
        let spill = match &mut self.data_spill {
            Some(spill) => spill,
            None => {
                let path = data_spill_path(self.section_path.dir(), self.data_counter);
                self.data_counter = self.data_counter.wrapping_add(1);
                self.data_spill.insert(DataSpill {
                    path,
                    written: 0,
                    failed: false,
                })
            }
        };
        if !spill.failed {
            let (storage, _pool) = g.parts();
            let wrote = if spill.written == 0 {
                // The first hop truncates: a stale spill from an interrupted
                // build under the same counter must not prefix this payload.
                storage.write_file(&spill.path, bytes).await
            } else {
                storage.append_file(&spill.path, bytes).await
            };
            match wrote {
                Ok(()) => spill.written += bytes.len() as u64,
                Err(_) => spill.failed = true,
            }
        }
        section.clear_data();
    }

    /// Record a resolved image's dims for the rest of the session (fallible
    /// growth: on OOM the next reference just re-probes storage).
    fn remember_image(&mut self, id: ImageId, width: u16, height: u16) {
        if self.resolved_images.try_reserve(1).is_ok() {
            self.resolved_images
                .push(crate::doc::ImageRef { id, width, height });
        }
    }

    /// Write the buffered records to the current section's file: the first write
    /// truncates (replacing any leftover partial from an interrupted build), the
    /// rest append. An unresolved image record and its tail remain buffered.
    /// Returns whether the reader's decoded frontier grew.
    async fn flush_records(
        &mut self,
        storage: &mut (impl AsyncStorage + ?Sized),
    ) -> Result<bool, EpubError> {
        let flush_len = self.flush_len();
        if flush_len == 0 {
            return Ok(false);
        }
        let path = if let Some(fast) = &self.fast {
            fast.path.as_str()
        } else {
            self.section_path.set(self.sched.cursor)
        };
        let bytes = self.records.get(..flush_len).unwrap_or(&self.records);
        if self.section_written {
            storage.append_file(path, bytes).await?;
        } else {
            storage.write_file(path, bytes).await?;
            self.section_written = true;
        }
        let len = flush_len;
        self.section_flushed += len as u64;
        if len == self.records.len() {
            self.records.clear();
        } else {
            self.records.drain(..len);
            for probe in &mut self.pending_probes {
                probe.field_at -= len;
                probe.record_at -= len;
            }
        }
        Ok(true)
    }
}

fn fallback_image_ref(
    id: ImageId,
    alt: &str,
    max_width: u32,
    stored: bool,
) -> Option<crate::doc::ImageRef> {
    if !stored {
        return None;
    }
    let max_width = max_width.clamp(1, u32::from(u16::MAX));
    let width = (alt.chars().take(80).count() as u32)
        .saturating_mul(8)
        .saturating_add(8)
        .max(1)
        .min(max_width) as u16;
    Some(crate::doc::ImageRef {
        id,
        width,
        height: 24,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::super::tests::{
        decoded, decoded_blocks, drain, noise_png, reveal_first_page, tiny_png,
    };
    use super::super::*;
    use super::PendingProbe;
    use crate::test_support::MemStorage;

    #[test]
    fn pending_probe_costs_no_more_than_the_old_tuple() {
        assert_eq!(
            core::mem::size_of::<PendingProbe>(),
            core::mem::size_of::<(usize, usize, String, String)>()
        );
    }

    /// A four-section EPUB whose sections are labelled for order assertions.
    fn four_section_epub() -> std::vec::Vec<u8> {
        epub::tests::build_epub(&[
            ("zero", "<p>Section zero text.</p>"),
            ("one", "<p>Section one text.</p>"),
            ("two", "<p>Section two text.</p>"),
            ("three", "<p>Section three text.</p>"),
        ])
    }

    /// Which section cache files exist, by index.
    fn cached_sections(storage: &SyncEnv<MemStorage>, dir: &str) -> std::vec::Vec<usize> {
        let mut present: std::vec::Vec<usize> = (0..8)
            .filter(|&i| storage.files().contains_key(&section_file(dir, i)))
            .collect();
        present.sort_unstable();
        present
    }

    #[test]
    fn a_targeted_open_decodes_the_saved_section_first_then_forward_then_back() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &four_section_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(2, 0)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");

        // The open committed the run to the marker and truncated the fresh
        // cursor's file, but decoded nothing (#48); the first reveal decodes
        // the target section (and only it) so the reader lands there.
        let marker = storage
            .files()
            .get(&prepared.marker)
            .cloned()
            .expect("marker");
        assert_eq!(
            marker.as_slice(),
            std::format!("{CACHE_FORMAT} 0 4 2 0").as_bytes()
        );
        assert_eq!(cached_sections(&storage, &prepared.cache_dir), std::vec![2]);
        assert_eq!(
            storage
                .files()
                .get(&section_file(&prepared.cache_dir, 2))
                .map(|bytes| bytes.len()),
            Some(0),
            "the fresh cursor's file is truncated, not decoded"
        );
        reveal_first_page(&mut prepared, &mut storage);
        assert_eq!(cached_sections(&storage, &prepared.cache_dir), std::vec![2]);
        let marker = storage
            .files()
            .get(&prepared.marker)
            .cloned()
            .expect("marker");
        assert_eq!(
            marker.as_slice(),
            std::format!("{CACHE_FORMAT} 0 4 2 1").as_bytes()
        );

        // The build then continues forward (section 3) before backfilling 0–1.
        let builder = prepared.build.as_mut().expect("build in progress");
        while !storage
            .files()
            .contains_key(&section_file(&prepared.cache_dir, 3))
        {
            builder.step().expect("step");
        }
        assert_eq!(
            cached_sections(&storage, &prepared.cache_dir),
            std::vec![2, 3],
            "forward decode runs before the backfill"
        );
        drain(&mut prepared, &mut storage);
        assert_eq!(
            cached_sections(&storage, &prepared.cache_dir),
            std::vec![0, 1, 2, 3]
        );
        assert_eq!(
            storage
                .files()
                .get(&prepared.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 4 4").as_bytes(),
            "the finished backfill absorbs the run"
        );
        let full = decoded(&mut storage, &prepared);
        for text in ["zero", "one", "two", "three"] {
            assert!(full.contains(text), "{text} missing from {full:?}");
        }
    }

    /// A six-section EPUB whose sections are ~3 KB each — big enough that one
    /// section exhausts the default window's 2-page backward budget and two
    /// exhaust the 5-page forward budget.
    fn six_chunky_sections_epub() -> std::vec::Vec<u8> {
        let filler = "Chunky section filler sentence with several words. ".repeat(60);
        let bodies: std::vec::Vec<String> = (0..6)
            .map(|i| std::format!("<p>S{i}. {filler}</p>"))
            .collect();
        let sections: std::vec::Vec<(&str, &str)> =
            bodies.iter().map(|b| ("s", b.as_str())).collect();
        epub::tests::build_epub(&sections)
    }

    /// Step `prepared`'s build to completion, recording each section index the
    /// moment its cache file first appears — the decode order.
    fn decode_order(
        prepared: &mut Prepared,
        storage: &mut SyncEnv<MemStorage>,
    ) -> std::vec::Vec<usize> {
        let mut order: std::vec::Vec<usize> = cached_sections(storage, &prepared.cache_dir);
        if let Some(builder) = prepared.build.as_mut() {
            let mut guard = 0;
            while !builder.is_finished() {
                builder.step().expect("step");
                for section in cached_sections(storage, &prepared.cache_dir) {
                    if !order.contains(&section) {
                        order.push(section);
                    }
                }
                guard += 1;
                assert!(guard < 200_000, "must terminate");
            }
        }
        prepared.build = None;
        order
    }

    #[test]
    fn the_restore_window_covers_neighbours_before_the_far_tail() {
        // Default window (2 pages back, 5 forward), place at the start of
        // section 3 of six ~3 KB sections: the forward budget covers section 4,
        // the backward budget pulls section 2 in *before* the far tail — so
        // immediate Next and Prev both hit decoded content. Then the forward
        // march (5) and the backfill (0, 1).
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(3, 0)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        assert_eq!(
            decode_order(&mut prepared, &mut storage),
            std::vec![3, 4, 2, 5, 0, 1]
        );
        assert_eq!(
            storage
                .files()
                .get(&prepared.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
    }

    #[test]
    fn the_restore_window_is_configurable() {
        // A backward-only window wide enough for the whole prefix: the build
        // walks backward from the place to the book start before going forward.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(3, 0)),
                index_images: true,
                restore_window: RestoreWindow {
                    pages_before: 50,
                    pages_after: 0,
                },
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        assert_eq!(
            decode_order(&mut prepared, &mut storage),
            std::vec![3, 2, 1, 0, 4, 5]
        );
        assert_eq!(
            storage
                .files()
                .get(&prepared.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
    }

    #[test]
    fn an_interrupted_window_build_resumes_without_redoing_the_covered_part() {
        // Interrupt right after the backward step decoded section 2 (marker run
        // `2 2` = sections 2–3); the reopened build must keep both and finish
        // the rest of the schedule.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(3, 0)),
                index_images: true,
                restore_window: RestoreWindow {
                    pages_before: 2,
                    pages_after: 0,
                },
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build");
            let mut guard = 0;
            while read_marker(&prepared.marker, &mut storage)
                .and_then(|m| m.extra)
                .is_none_or(|run| run.start > 2)
            {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 200_000, "section 2 must prepend");
            }
        }
        let covered: std::vec::Vec<_> = [2usize, 3]
            .iter()
            .map(|&s| {
                storage
                    .files()
                    .get(&section_file(&prepared.cache_dir, s))
                    .cloned()
                    .expect("covered section")
            })
            .collect();
        drop(prepared);

        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(3, 0)),
                index_images: true,
                restore_window: RestoreWindow {
                    pages_before: 2,
                    pages_after: 0,
                },
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        for (i, &s) in [2usize, 3].iter().enumerate() {
            assert_eq!(
                storage.files().get(&section_file(&reopened.cache_dir, s)),
                covered.get(i),
                "resumed build must not re-decode covered section {s}"
            );
        }
        assert_eq!(
            storage
                .files()
                .get(&reopened.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
    }

    #[test]
    fn a_leftover_run_with_no_saved_place_backfills_the_start_first() {
        // Reopening a book whose marker still holds an out-of-order run when
        // the bookmark is gone (evicted / torn progress write): the reader sits
        // at page 1, so section 0 must decode first — marching the run's tail
        // first left the open synchronously decoding the rest of the book
        // before any page showed.
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &six_chunky_sections_epub());
        // First session: a targeted open revealing only its target section,
        // leaving the run unabsorbed.
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(3, 0)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        reveal_first_page(&mut prepared, &mut storage);
        let cache_dir = prepared.cache_dir.clone();
        drop(prepared); // close mid-build, marker keeps the run

        // Second session: no saved place. The first reveal after the reopen
        // must produce section 0 — not resume the leftover run.
        let stale_run_bytes = storage
            .files()
            .get(&section_file(&cache_dir, 3))
            .cloned()
            .expect("session 1 flushed its target section");
        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        reveal_first_page(&mut reopened, &mut storage);
        assert!(
            storage.files().contains_key(&section_file(&cache_dir, 0)),
            "section 0 flushes on the first reveal, so page 1 shows first"
        );
        assert_eq!(
            storage.files().get(&section_file(&cache_dir, 3)),
            Some(&stale_run_bytes),
            "the open must not march the stale run before the start"
        );
        assert!(
            !storage.files().contains_key(&section_file(&cache_dir, 5)),
            "the book's tail must not decode before the start"
        );
        drain(&mut reopened, &mut storage);
        assert_eq!(
            storage
                .files()
                .get(&reopened.marker)
                .expect("marker")
                .as_slice(),
            std::format!("{CACHE_FORMAT} 6 6").as_bytes()
        );
        let full = decoded(&mut storage, &reopened);
        assert!(full.contains("S0."), "{full:.60?}");
    }

    #[test]
    fn an_interrupted_targeted_build_resumes_without_redoing_the_run() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &four_section_epub());
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(2, 0)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build in progress");
            // Step until the run holds section 2 committed (marker extra len 1).
            let mut guard = 0;
            while read_marker(&prepared.marker, &mut storage)
                .and_then(|m| m.extra)
                .is_none_or(|run| run.len < 1)
            {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 10_000, "section 2 must commit");
            }
        }
        let section2 = section_file(&prepared.cache_dir, 2);
        let section2_bytes = storage.files().get(&section2).cloned().expect("section 2");
        drop(prepared); // close mid-build

        // Reopen with the same saved place: the run resumes at section 3 —
        // section 2 is not re-decoded.
        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(2, 0)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        assert_eq!(
            storage.files().get(&section2),
            Some(&section2_bytes),
            "the resumed run must not re-decode its committed section"
        );
        let full = decoded(&mut storage, &reopened);
        for text in ["zero", "one", "two", "three"] {
            assert!(full.contains(text), "{text} missing from {full:?}");
        }
    }

    #[test]
    fn a_target_already_decoded_starts_no_run() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed("/book.epub", &four_section_epub());
        // Decode sections 0–1 sequentially, then stop.
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build");
            let mut guard = 0;
            while read_marker(&prepared.marker, &mut storage).map_or(0, |m| m.complete) < 2 {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 10_000);
            }
        }
        drop(prepared);

        // A saved place in already-cached section 1 resumes sequentially.
        let env = storage.clone();
        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: Some(RestoreTarget::canonical(1, 0)),
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        let marker = storage
            .files()
            .get(&reopened.marker)
            .cloned()
            .expect("marker");
        assert_eq!(
            marker.as_slice(),
            std::format!("{CACHE_FORMAT} 4 4").as_bytes(),
            "no run was ever recorded"
        );
    }
    #[test]
    fn a_large_image_decodes_across_many_bounded_steps() {
        // The input-responsiveness contract: a multi-megabyte figure must cost
        // many short background steps, not one monster step (which starved
        // button input for seconds on device).
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>a</p><img src=\"big.png\"/><p>b</p>")],
                &[
                    ("dummy.png", &tiny_png()),
                    ("big.png", &noise_png(1200, 1600)),
                ],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        let builder = prepared.build.as_mut().expect("build in progress");
        let mut steps = 0u32;
        loop {
            let step = builder.step().expect("step");
            steps += 1;
            assert!(steps < 100_000, "must terminate");
            if step.finished {
                break;
            }
        }
        // The chart's raw stream is ~1.9 MB against an 8 KB-output slice bound:
        // it alone must account for hundreds of steps.
        assert!(steps > 100, "one bounded slice per step, got {steps} steps");
    }

    #[test]
    fn an_image_decode_interrupted_mid_slices_is_redone_on_resume() {
        let mut storage = SyncEnv::new(MemStorage::default());
        storage.seed(
            "/book.epub",
            &epub::tests::build_epub_with_images(
                &[("s", "<p>a</p><img src=\"big.png\"/><p>b</p>")],
                &[
                    ("dummy.png", &tiny_png()),
                    ("big.png", &noise_png(1200, 1600)),
                ],
            ),
        );
        let env = storage.clone();
        let mut prepared = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("open");
        {
            let builder = prepared.build.as_mut().expect("build in progress");
            // Step until the image's first batches hit storage, then stop —
            // a partial `.fim` with a valid header but missing rows.
            let mut guard = 0;
            while !storage.files().keys().any(|k| k.ends_with(".fim")) {
                builder.step().expect("step");
                guard += 1;
                assert!(guard < 10_000, "the image must start flushing");
            }
        }
        let fim_path = storage
            .files()
            .keys()
            .find(|k| k.ends_with(".fim"))
            .cloned()
            .expect("partial fim");
        assert_eq!(
            image::stored_dims(&fim_path, &mut storage),
            None,
            "a partial file must not pass the reuse probe"
        );
        assert_eq!(
            image::Manifest::load(&prepared.cache_dir, false, &mut storage).len(),
            0,
            "an interrupted .fim must not be advertised"
        );
        drop(prepared); // close mid-image; the marker never advanced

        let env = storage.clone();

        let mut reopened = open_epub(
            "/book.epub",
            &mut storage,
            OpenOptions {
                cache: CachePolicy::Reuse,
                image_width: 480,
                target: None,
                index_images: true,
                restore_window: RestoreWindow::default(),
            },
            &mut inflate::InflatePool::new(),
            env,
        )
        .expect("reopen");
        drain(&mut reopened, &mut storage);
        assert_eq!(
            image::stored_dims(&fim_path, &mut storage),
            Some((480, 640)),
            "the resume re-decodes the interrupted image in full"
        );
        assert_eq!(
            image::Manifest::load(&reopened.cache_dir, false, &mut storage).len(),
            1,
            "only the completed replacement reaches the manifest"
        );
        let blocks = decoded_blocks(&mut storage, &reopened);
        assert!(
            blocks.iter().any(|(k, _)| k == "image"),
            "the image pages after the resume: {blocks:?}"
        );
    }
}
