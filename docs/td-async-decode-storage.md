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
