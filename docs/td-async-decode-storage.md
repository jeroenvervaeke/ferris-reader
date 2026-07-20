# TD: async storage boundary for the decode pipeline (#41, phases 2–3)

Goal: the UI loop never blocks on SD while a decode runs. A button press gets
serviced during an in-flight SD transfer, not after the slice.

## Constraints discovered (why the design looks like this)

- **`block_on` starves the executor.** Embassy's `block_on` spin-polls one
  future; other tasks on the executor never run. Any design where the main
  task `block_on`s a lock that a *suspended* decode future holds is a hard
  deadlock. Consequence: on firmware, the main loop must **await** the
  storage lock before running sync core code, and decode must be its own
  task so the executor can finish its in-flight op.
- **A suspended future's borrows must be owned, not lent.** The old
  per-poll `Slot` lend (coro.rs) is only sound because the future never
  suspends inside a storage op. With real awaits it can, so machine futures
  must **own** their access handles (`Copy` refs to `'static` mutexes on
  firmware; `Arc<Mutex<MemStorage>>` wrappers on the host).
- **The pool must outlive the future** (#53: a build death frees everything
  the future holds; re-carving the ~44KB window from a shattered heap is the
  OOM that killed retries). The pool therefore stays outside and is reached
  through the env handle, never moved into a future.

## Shape

`ferris-hal` gains `AsyncStorage` (RPITIT + `Send`, same contract as
`Storage` op-for-op) with a blanket always-ready impl for every sync
`Storage + Send` — that blanket impl is what keeps the emulator
deterministic: on the host nothing ever suspends mid-op, so one
`poll_slice` still completes one whole bounded slice.

`ferris-core` gains the pipeline environment handle:

```rust
pub trait DecodeEnv: Clone + Send + 'static {
    type Stor: AsyncStorage;
    type StorGuard<'a>: DerefMut<Target = Self::Stor> where Self: 'a;
    type PoolGuard<'a>: DerefMut<Target = InflatePool> where Self: 'a;
    fn storage(&self) -> impl Future<Output = Self::StorGuard<'_>> + Send; // lock per op
    fn pool(&self) -> Self::PoolGuard<'_>;                                 // sync borrow
}
```

- Pipeline futures (`run_build`, image builds, page-map) are generic over
  `E: DecodeEnv`, own an `E` by value, and do
  `let mut s = env.storage().await; s.read_at(..).await` per op —
  the guard is held across one op, never across a `pause`.
- Pool access stays sync (`env.pool()`), used only between storage awaits.
- `StepMachine::step` becomes `poll_slice(&mut self, cx) -> Poll<Polled>`:
  a real `Context` (the decode task's waker on firmware, noop on host), and
  a new `Poll::Pending` outcome for "suspended mid-op" that the host never
  sees. The `Slot` keeps only the yielded-value cell.
- `App` stays non-generic: methods that construct or step machines take
  `env: impl DecodeEnv` as a parameter; the genericity dies inside the boxed
  machine future.

## Shell impls

- **Emulator/host**: `SharedMem(Arc<std::sync::Mutex<MemStorage>>)`
  implements sync `Storage` (locking per op) for all UI paths, and its clone
  implements `DecodeEnv` (`Stor = SharedMem`, guards = `MutexGuard`).
  Single-threaded tests → uncontended → deterministic.
- **Firmware**: `static STORAGE: Mutex<NoopRawMutex, SdFs>` and
  `static POOL: BlockingMutex<RefCell<InflatePool>>`. `FwEnv` is a ZST-ish
  `Copy` handle over both. The main task does
  `let mut s = STORAGE.lock().await; app.handle_event(ev, &mut *s)` (sync
  shim: ops `block_on` *while holding the guard* — safe, the op depends on
  no other task). The decode task drives machines with a real waker;
  storage ops await inside, releasing the executor during DMA.

## Phase 3

Decode driving moves out of `run_app`'s select into `decode_task`:
signal-started, steps machines while `App` flags background work, posts a
"revealed/progress" event back over the existing event channel so the UI
repaints. Decode state stays inside `App` **but** the stepping surface is
extracted into a `DecodeDriver` object handed to the task (machines move
out of the Reader activity into it; Reader keeps command/status handles).

## Phase 4 acceptance

- Input-to-handling latency during a cold decode: measured before/after
  (target: bounded by one SD op, not one slice).
- Cold-open wall time: no regression beyond phase-1's known stack cost;
  tune `BufStream` sector batching / multi-block reads if needed.

## Phase 2 App-boundary design (settled during implementation)

- `dyn Activity` stays object-safe: no generics on trait methods. The env
  reaches machine construction through an **erased factory**:
  `book::EnvFactory` (object-safe: `open_epub`, `map_builder`, `clone_box`),
  blanket-implemented for every `DecodeEnv` — the factory never locks, it
  only clones the env into the machine futures (locking later, when polled),
  so it is safe to call while the caller already holds the env guard.
- **Pool lives only in the env.** `Reader.pool` is removed. `Ctx` gains
  `pool: &'a mut InflatePool` and `env: &'a dyn EnvFactory` next to
  `storage` — the shell derives storage+pool from ONE held env guard
  (host: `SyncEnv::with_sync`; firmware: the main task locks the env, then
  calls sync core with the guard's parts). `App::handle_event` and
  `App::run_background` gain the pool (+ App stores a `Box<dyn EnvFactory>`
  from `App::new`); `Activity::run_background(storage, pool)`.
- Reader stores `Box<dyn EnvFactory>` (cloned from Ctx at construction) for
  the decode-retry and map-build in `run_background`.
- `Builder::step()`/`MapBuilder::step()` take no storage/pool (machines own
  their env); `poll_slice(cx)` is the decode task's entry.
- Image pixel decoders stay **sync** (`&mut dyn Storage` via
  `DecodeGuard::sync_parts()`): their byte-readers touch storage hundreds of
  times per slice, and both real backends have a sync surface. Bounded
  blocking per refill, measured in Phase 4.
- Machines/App are no longer `Send` (single-executor firmware; host tests own
  their App per thread) — the old assertions were removed deliberately.
- Firmware Phase 3 sketch: `static ENV: Mutex<NoopRawMutex, (SdFs,
  InflatePool)>`; `FwEnv` Copy handle implementing `DecodeEnv` (guard =
  mutex guard; `sync_parts` = block-on shim over the held card) — the main
  task always `lock().await`s before sync core calls; the decode task owns
  the Builder (taken from the reader via a shell handoff), polls
  `poll_slice` with a real waker, and posts progress back over the event
  channel.

## Machine stepping entry (finalized)

`Activity::run_background(storage, pool)` keeps only the **non-machine**
phases (saves, retry-reopen, prefetch, backfill). Machine stepping is a new
object-safe entry `poll_machines(&mut self, cx) -> Poll<Background>`
(App forwards): machines are self-sufficient (env captured), so this takes
no storage/pool — the host harness calls it with a noop waker outside any
env borrow (no RefCell re-entry), and the firmware decode task calls it
under a short `APP` async-mutex lock (`poll_slice` is a manual poll: the
App lock is held only for the synchronous part of one poll; a suspended
machine holds only its env guard, released when its op completes).
**Lock order everywhere: APP → ENV** (main task takes APP before ENV for
event handling; the decode task holds APP while the machine internally
locks ENV) — single consistent order, no AB/BA deadlock, and machines never
need extraction from the Reader.

## Multi-block batching (#60, measured)

The write/read path issued single-block SD commands: `BufStream` bypasses
its one-sector cache only when an *entire* transfer is block-aligned, so a
misaligned head or partial tail (every cache-record append) degraded to one
CMD24/CMD17 per 512 bytes, paying the card's fixed program latency per op.
`ferris-blockstream::BatchStream` replaces it: head (cached RMW) → middle
(one CMD25/CMD18 multi-block transfer straight from/to the caller's buffer,
via sdspi's existing multi-block path) → tail (cached), with a dirty-cache
flush guard before overlapping direct reads and cache invalidation under
overlapping direct writes.

Measured (X3, cache-disabled cold opens of the 16-section reference EPUB,
same book A/B, `status` polling gated on `build=`, 2s granularity):

| metric | master (single-block) | BatchStream |
|---|---|---|
| cold open | ~22s | ~19s (two runs) |
| page turn during decode | 130-160ms tail (issue #60) | 42-80ms, `sd_w=0` in the input path |

Zero `[SD] error` lines across all runs; paging + position restore verified
from framebuffer captures.

Notes for #62 (decode read-ahead):

- No persistent CMD18 cursor across `read()` calls — each call is a complete
  multi-block transaction, so there is no open-stream state a dropped future
  could strand (`sdspi` already spans one transaction per SPI burst; a
  cross-call cursor would also pin the shared display bus contract). #62's
  double buffer can add per-file cursor state at the sdspi layer without
  fighting this: `BatchStream` keeps no cross-call read state beyond the
  one-sector cache.
- 4KB `IN_CHUNK` reads at 4KB-aligned offsets pass through as one 8-block
  CMD18 each — the shape #62 will issue back-to-back.
