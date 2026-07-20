//! Manually-polled coroutines: the decode pipeline's `async fn`s, driven one
//! bounded slice per [`StepMachine::step`] call.
//!
//! The pipeline's resumable state machines (the EPUB [`Builder`], the image
//! decode loop, the page-map [`MapBuilder`]) are written as `async fn`s — the
//! *compiler* generates the continuation state — but nothing here is an
//! executor: a `StepMachine` polls its future exactly once per `step`,
//! synchronously and deterministically, so the shells and the emulator drive
//! the pipeline exactly like the hand-rolled `step()`s before it.
//!
//! **The storage lend.** The core's contract passes `&mut dyn Storage` into
//! every call rather than owning it, and other code (the reader's pager) uses
//! the same storage *between* slices — so the future cannot borrow storage for
//! its whole life. Instead, `step` parks a pointer to the caller's storage in a
//! shared [`Slot`] for exactly the duration of one poll, and the future's
//! [`Io`] handle borrows it back inside [`Io::with`]. The caller's
//! [`InflatePool`] rides the same lend: the ~43 KB DEFLATE window must be
//! owned *outside* the coroutine (a build death frees everything the future
//! holds, and re-allocating the window from a first-fit-shattered heap is
//! exactly the OutOfMemory that exhausted the decode retry on device), so the
//! pool lives in the reader and is loaned per slice alongside storage. This is the one unsafe
//! corner of the crate; the invariants are spelled out on each `unsafe` block
//! and are all local to this module:
//!
//! - the parked pointer is set immediately before `poll` and cleared
//!   immediately after, so it never outlives the `step` call that parked it;
//! - the future only runs inside `poll`, so `Io::with` can only execute while
//!   the pointer is parked and the caller's `&mut` borrow is live;
//! - `with` *takes* the pointer for the closure's duration, so a nested lend
//!   cannot alias the exclusive borrow (it panics — a bug trap, same design as
//!   `RefCell`, and unreachable from the module's actual call graph);
//! - the slot is boxed and never replaced, so the future's pointer to it stays
//!   valid however the owning `StepMachine` moves.
//!
//! [`Builder`]: super::Builder
//! [`MapBuilder`]: super::pagemap::MapBuilder

use alloc::boxed::Box;
use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::ptr::NonNull;
use core::task::{Context, Poll, Waker};

use ferris_hal::Storage;

use crate::book::inflate::InflatePool;

/// One [`StepMachine::step`] outcome: the value the future yielded for this
/// slice, its final result, or nothing because it already finished earlier.
pub(crate) enum Polled<Y, R> {
    /// The future suspended at a [`pause`](Io::pause): one bounded slice ran.
    Yielded(Y),
    /// The future completed this slice; later `step`s return [`Polled::Idle`].
    Done(R),
    /// The future had already completed on an earlier `step`.
    Idle,
}

/// A pipeline coroutine: an `async fn` state machine plus the [`Slot`] its
/// [`Io`] handle lends storage through. Drive it with [`step`]; drop it to
/// abandon the work (dropping the future frees all its held state).
///
/// [`step`]: StepMachine::step
pub(crate) struct StepMachine<Y, R> {
    /// Boxed for address stability: the future holds a [`NonNull`] to it.
    slot: Box<Slot<Y>>,
    /// `None` once the future has completed.
    future: Option<Pin<Box<dyn Future<Output = R> + Send>>>,
}

impl<Y, R> StepMachine<Y, R> {
    /// Wrap the future built by `f` — an `async fn` taking the [`Io`] handle it
    /// will lend storage and yield slices through. `None` when the heap cannot
    /// hold the machine: the future is the *whole* pipeline's state (KBs), it
    /// is rebuilt at every decode-retry, and boxing it infallibly at the
    /// decode trough was a #53 panic — the probes (freed immediately, their
    /// holes reused by the allocations right after, the `InflatePool::take`
    /// pattern) turn that into an error the caller degrades on.
    pub fn new<F, Fut>(f: F) -> Option<Self>
    where
        F: FnOnce(Io<Y>) -> Fut,
        Fut: Future<Output = R> + Send + 'static,
    {
        let probe = |len: usize| {
            let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
            v.try_reserve_exact(len).ok()
        };
        probe(core::mem::size_of::<Slot<Y>>())?;
        let slot = Box::new(Slot {
            storage: Cell::new(None),
            pool: Cell::new(None),
            yielded: Cell::new(None),
        });
        let io = Io {
            slot: NonNull::from(slot.as_ref()),
        };
        let future = f(io);
        probe(core::mem::size_of_val(&future))?;
        Some(Self {
            slot,
            future: Some(Box::pin(future)),
        })
    }

    /// Advance one bounded slice: lend `storage` and the decode `pool` to the
    /// future for one poll.
    pub fn step(&mut self, storage: &mut dyn Storage, pool: &mut InflatePool) -> Polled<Y, R> {
        let Some(future) = self.future.as_mut() else {
            return Polled::Idle;
        };
        // Launder the caller's borrows to the slot's `'static`-bound pointer
        // types for the duration of this poll.
        //
        // SAFETY: both pointers are cleared before this function returns, so
        // they never outlive the `&mut` borrows they were made from; the
        // future (the only reader) only runs inside the `poll` below.
        let parked: NonNull<dyn Storage> =
            unsafe { core::mem::transmute::<NonNull<dyn Storage + '_>, _>(NonNull::from(storage)) };
        let parked_pool: NonNull<InflatePool> = NonNull::from(pool);
        self.slot.storage.set(Some(parked));
        self.slot.pool.set(Some(parked_pool));
        let mut cx = Context::from_waker(Waker::noop());
        let polled = future.as_mut().poll(&mut cx);
        self.slot.storage.set(None);
        self.slot.pool.set(None);
        match polled {
            Poll::Ready(result) => {
                self.future = None;
                Polled::Done(result)
            }
            Poll::Pending => match self.slot.yielded.take() {
                Some(yielded) => Polled::Yielded(yielded),
                None => {
                    // Unreachable: `Io::pause` is the only pending await in the
                    // pipeline's futures, and it always deposits its value.
                    // Degrade to "finished" rather than freeze the device.
                    debug_assert!(false, "future suspended without a pause value");
                    self.future = None;
                    Polled::Idle
                }
            },
        }
    }
}

// SAFETY: the slot's cells are only touched from `step` (under `&mut self`)
// and from the future during the poll `step` issues — the machine owns both
// ends, so they move between threads together and are never accessed from two
// threads at once. The parked storage pointer never outlives its `step` call
// (cleared before returning), so no cross-thread storage access exists either.
unsafe impl<Y: Send, R> Send for StepMachine<Y, R> {}

/// The future-side handle: borrow the lent storage with [`with`](Io::with),
/// end a bounded slice with [`pause`](Io::pause). `Copy`, so `pause` can take
/// it by value — a future then never holds a *reference* to it across an
/// await, which is what lets the futures stay `Send` without `Io` being
/// `Sync`.
pub(crate) struct Io<Y> {
    slot: NonNull<Slot<Y>>,
}

impl<Y> Clone for Io<Y> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Y> Copy for Io<Y> {}

impl<Y> Io<Y> {
    /// Run `f` with the storage the current [`StepMachine::step`] call lent.
    ///
    /// # Panics
    ///
    /// If called while the lend is already taken (a nested `with`) or outside a
    /// poll — both are pipeline bugs, impossible in its actual call graph; the
    /// panic is the bug trap that keeps the exclusive borrow sound.
    pub fn with<T>(&self, f: impl FnOnce(&mut dyn Storage, &mut InflatePool) -> T) -> T {
        // SAFETY: the slot is boxed by the owning machine and outlives the
        // future holding this handle; see the module docs.
        let slot = unsafe { self.slot.as_ref() };
        let Some(mut storage) = slot.storage.take() else {
            panic!("storage lend taken twice or outside a poll");
        };
        let Some(mut pool) = slot.pool.take() else {
            slot.storage.set(Some(storage));
            panic!("pool lend taken twice or outside a poll");
        };
        // SAFETY: both pointers were parked by the running `step` call from
        // live `&mut` borrows, and taking them out of the cells above makes
        // this the only path to them until they are put back.
        let out = f(unsafe { storage.as_mut() }, unsafe { pool.as_mut() });
        slot.storage.set(Some(storage));
        slot.pool.set(Some(pool));
        out
    }

    /// End the current bounded slice: deposit `yielded` as this slice's value
    /// and suspend until the next [`StepMachine::step`] call.
    pub async fn pause(self, yielded: Y) {
        // SAFETY: as in `with` — the slot outlives the future.
        let slot = unsafe { self.slot.as_ref() };
        slot.yielded.set(Some(yielded));
        Pause { paused: false }.await;
    }
}

// SAFETY: the handle is only ever used by the future its machine owns, during
// polls the machine issues — see the `Send` rationale on `StepMachine`.
unsafe impl<Y: Send> Send for Io<Y> {}

/// What a [`StepMachine`] and its future share: the per-poll storage lend and
/// the value the future yielded for the slice that just ran.
struct Slot<Y> {
    storage: Cell<Option<NonNull<dyn Storage>>>,
    pool: Cell<Option<NonNull<InflatePool>>>,
    yielded: Cell<Option<Y>>,
}

/// Suspends exactly once: `Pending` on the first poll, `Ready` after — the
/// slice boundary [`Io::pause`] awaits.
struct Pause {
    paused: bool,
}

impl Future for Pause {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.paused {
            Poll::Ready(())
        } else {
            self.paused = true;
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::test_support::MemStorage;

    /// A machine that writes one file per slice and yields the slice index.
    fn counting_machine(slices: u32) -> StepMachine<u32, u32> {
        StepMachine::new(move |io| async move {
            for i in 0..slices {
                io.with(|storage, _pool| {
                    let path = std::format!("/slice-{i}");
                    storage.write_file(&path, &[i as u8]).unwrap();
                });
                io.pause(i).await;
            }
            slices
        })
        .expect("test heap holds the machine")
    }

    #[test]
    fn yields_once_per_slice_then_completes_then_idles() {
        let mut storage = MemStorage::default();
        let mut pool = InflatePool::new();
        let mut machine = counting_machine(2);
        assert!(matches!(
            machine.step(&mut storage, &mut pool),
            Polled::Yielded(0)
        ));
        assert!(matches!(
            machine.step(&mut storage, &mut pool),
            Polled::Yielded(1)
        ));
        assert!(matches!(
            machine.step(&mut storage, &mut pool),
            Polled::Done(2)
        ));
        assert!(matches!(
            machine.step(&mut storage, &mut pool),
            Polled::Idle
        ));
        assert_eq!(storage.files.len(), 2, "one write per slice");
    }

    #[test]
    fn each_step_lends_the_storage_passed_to_that_step() {
        let mut first = MemStorage::default();
        let mut second = MemStorage::default();
        let mut pool = InflatePool::new();
        let mut machine = counting_machine(1);
        assert!(matches!(
            machine.step(&mut first, &mut pool),
            Polled::Yielded(0)
        ));
        assert!(matches!(
            machine.step(&mut second, &mut pool),
            Polled::Done(1)
        ));
        assert!(first.files.contains_key("/slice-0"));
        assert!(second.files.is_empty(), "second slice wrote nothing");
    }

    #[test]
    fn a_machine_is_send() {
        fn assert_send<T: Send>(_: &T) {}
        let machine = counting_machine(1);
        assert_send(&machine);
    }

    #[test]
    fn dropping_a_machine_mid_run_drops_the_future_state() {
        struct SetOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = SetOnDrop(dropped.clone());
        let mut machine: StepMachine<(), ()> = StepMachine::new(move |io| async move {
            let _held = flag;
            loop {
                io.pause(()).await;
            }
        })
        .expect("test heap holds the machine");
        let mut storage = MemStorage::default();
        let mut pool = InflatePool::new();
        assert!(matches!(
            machine.step(&mut storage, &mut pool),
            Polled::Yielded(())
        ));
        drop(machine);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }
}
