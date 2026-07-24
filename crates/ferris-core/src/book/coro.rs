//! Manually-polled coroutines: the decode pipeline's `async fn`s, driven one
//! bounded slice per [`StepMachine::poll_slice`] call.
//!
//! The pipeline's resumable state machines (the EPUB [`Builder`], the image
//! decode loop, the page-map [`MapBuilder`]) are written as `async fn`s — the
//! *compiler* generates the continuation state. Since #41 their storage and
//! pool access goes through a [`DecodeEnv`] captured at construction: the
//! future locks it per op-scope (`env.lock().await`), holds the guard across
//! that op's awaits only, and never across a [`pause`](Io::pause) — so
//! nothing else waits on the env while a machine sits parked between slices.
//!
//! A machine polled with a real waker (the firmware's decode task) suspends
//! inside an SD transfer and resumes when the DMA completes, so the executor
//! runs the UI meanwhile. On the host the storage backend is always-ready
//! (the blanket [`ferris_hal::AsyncStorage`] impl over sync storage), so one
//! poll still completes one whole bounded slice — the emulator's
//! step-by-step harness stays deterministic ([`StepMachine::step`]).
//!
//! With the env owning both storage and pool, this module keeps no lend
//! machinery at all: the one shared cell is the slice's yielded value.
//!
//! [`Builder`]: super::Builder
//! [`MapBuilder`]: super::pagemap::MapBuilder
//! [`DecodeEnv`]: super::DecodeEnv

use alloc::boxed::Box;
use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::ptr::NonNull;
use core::task::{Context, Poll, Waker};

/// One completed [`StepMachine::poll_slice`] outcome: the value the future
/// yielded for this slice, its final result, or nothing because it already
/// finished earlier. (A poll that suspends mid-storage-op instead returns
/// `Poll::Pending` from `poll_slice` itself — only possible under a truly
/// async backend.)
pub(crate) enum Polled<Y, R> {
    /// The future suspended at a [`pause`](Io::pause): one bounded slice ran.
    Yielded(Y),
    /// The future completed this slice; later polls return [`Polled::Idle`].
    Done(R),
    /// The future had already completed on an earlier poll.
    Idle,
}

/// A pipeline coroutine: an `async fn` state machine plus the [`Slot`] its
/// [`Io`] handle yields values through. Drive it with [`poll_slice`]; drop
/// it to abandon the work (dropping the future frees all its held state —
/// pooled buffers it took go back through reclaim paths before completion,
/// and the pool itself lives in the env, outside the future, per #53).
///
/// [`poll_slice`]: StepMachine::poll_slice
pub(crate) struct StepMachine<Y, R> {
    /// Boxed for address stability: the future holds a [`NonNull`] to it.
    slot: Box<Slot<Y>>,
    /// `None` once the future has completed.
    future: Option<Pin<Box<dyn Future<Output = R>>>>,
}

impl<Y, R> StepMachine<Y, R> {
    /// Wrap the future built by `f` — an `async fn` taking the [`Io`] handle
    /// it will yield slices through (its storage/pool env is captured by the
    /// closure itself). `None` when the heap cannot hold the machine: the
    /// future is the *whole* pipeline's state (KBs), it is rebuilt at every
    /// decode-retry, and boxing it infallibly at the decode trough was a #53
    /// panic — fallible final-layout allocations turn that into an error the
    /// caller degrades on.
    pub fn new<F, Fut>(f: F) -> Option<Self>
    where
        F: FnOnce(Io<Y>) -> Fut,
        Fut: Future<Output = R> + 'static,
    {
        let slot = super::try_boxed(Slot {
            yielded: Cell::new(None),
            notified: Cell::new(false),
            cancelled: Cell::new(false),
        })?;
        let io = Io {
            slot: NonNull::from(slot.as_ref()),
        };
        Some(Self {
            slot,
            future: Some(Box::into_pin(super::try_boxed_with(|| f(io))?)),
        })
    }

    /// Advance the machine by one poll. `Poll::Ready` carries a completed
    /// slice (or completion); `Poll::Pending` means the future suspended
    /// inside a storage op — the waker in `cx` fires when it can progress.
    /// An always-ready backend (the host) never returns `Pending`.
    pub fn poll_slice(&mut self, cx: &mut Context<'_>) -> Poll<Polled<Y, R>> {
        let Some(future) = self.future.as_mut() else {
            return Poll::Ready(Polled::Idle);
        };
        match future.as_mut().poll(cx) {
            Poll::Ready(result) => {
                self.future = None;
                Poll::Ready(Polled::Done(result))
            }
            Poll::Pending => match self.slot.yielded.take() {
                Some(yielded) => Poll::Ready(Polled::Yielded(yielded)),
                // No pause value: the future is suspended inside a storage
                // op (a real await under an async backend).
                None => Poll::Pending,
            },
        }
    }

    /// One deterministic slice for always-ready backends (the host): polls
    /// with a no-op waker and treats a suspension as a bug (the blanket sync
    /// [`ferris_hal::AsyncStorage`] impl never suspends).
    pub fn step(&mut self) -> Polled<Y, R> {
        let mut cx = Context::from_waker(Waker::noop());
        match self.poll_slice(&mut cx) {
            Poll::Ready(polled) => polled,
            Poll::Pending => {
                // Unreachable with a sync-backed env. Degrade to "finished"
                // rather than freeze the caller.
                debug_assert!(false, "sync-backed machine suspended mid-op");
                self.future = None;
                Polled::Idle
            }
        }
    }

    /// Notify the future while it is parked at a slice boundary. The decode
    /// builder uses this to stop its temporary target-page flushes as soon as
    /// pagination confirms that the restored page is complete.
    pub fn notify(&self) {
        self.slot.notified.set(true);
    }

    /// Ask the future to stop at its next slice boundary. The owner keeps
    /// polling until completion so the pipeline can return checked-out buffers
    /// to its pool before the future is dropped.
    pub fn cancel(&self) {
        self.slot.cancelled.set(true);
    }
}

/// The future-side handle: end a bounded slice with [`pause`](Io::pause).
/// `Copy`, so `pause` can take it by value.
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
    /// Whether the machine owner has latched a notification for this future.
    pub fn notified(self) -> bool {
        // SAFETY: see [`pause`](Self::pause); both handles share the same slot.
        unsafe { self.slot.as_ref() }.notified.get()
    }

    /// Whether the machine owner requested a cooperative stop.
    pub fn cancelled(self) -> bool {
        // SAFETY: the owning machine keeps the shared slot alive.
        unsafe { self.slot.as_ref() }.cancelled.get()
    }

    /// End the current bounded slice: deposit `yielded` as this slice's value
    /// and suspend until the next poll.
    pub async fn pause(self, yielded: Y) {
        // SAFETY: the slot is boxed by the owning machine and outlives the
        // future holding this handle (the machine owns both and drops the
        // future first).
        let slot = unsafe { self.slot.as_ref() };
        slot.yielded.set(Some(yielded));
        Pause { paused: false }.await;
    }
}

/// What a [`StepMachine`] and its future share: the value the future yielded
/// for the slice that just ran.
struct Slot<Y> {
    yielded: Cell<Option<Y>>,
    notified: Cell<bool>,
    cancelled: Cell<bool>,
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
    use crate::book::epub::tests::with_refused_layout;
    use crate::book::{DecodeEnv, DecodeGuard, SyncEnv};
    use crate::test_support::MemStorage;
    use ferris_hal::AsyncStorage as _;

    /// A machine that writes one file per slice (through its captured env)
    /// and yields the slice index. (The `RefCell` guard across the always-
    /// ready await mirrors exactly what the pipeline does through its
    /// generic guards — safe on the host by construction.)
    #[allow(clippy::await_holding_refcell_ref)]
    fn counting_machine(env: SyncEnv<MemStorage>, slices: u32) -> StepMachine<u32, u32> {
        StepMachine::new(move |io| async move {
            for i in 0..slices {
                {
                    let mut guard = env.lock().await;
                    let (storage, _pool) = guard.parts();
                    let path = std::format!("/slice-{i}");
                    storage.write_file(&path, &[i as u8]).await.unwrap();
                }
                io.pause(i).await;
            }
            slices
        })
        .expect("test heap holds the machine")
    }

    #[test]
    fn yields_once_per_slice_then_completes_then_idles() {
        let env = SyncEnv::new(MemStorage::default());
        let mut machine = counting_machine(env.clone(), 2);
        assert!(matches!(machine.step(), Polled::Yielded(0)));
        assert!(matches!(machine.step(), Polled::Yielded(1)));
        assert!(matches!(machine.step(), Polled::Done(2)));
        assert!(matches!(machine.step(), Polled::Idle));
        assert_eq!(
            env.with_sync(|storage, _pool| storage.files.len()),
            2,
            "one write per slice"
        );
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
        assert!(matches!(machine.step(), Polled::Yielded(())));
        drop(machine);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[repr(align(64))]
    struct Aligned(u8);

    #[test]
    fn slot_allocation_failure_is_recoverable() {
        let (machine, refused) =
            with_refused_layout(core::alloc::Layout::new::<Slot<Aligned>>(), || {
                StepMachine::<Aligned, ()>::new(|_| async {})
            });

        assert!(refused, "test allocator did not see the slot layout");
        assert!(machine.is_none());
    }

    async fn aligned_future(_io: Io<()>, value: Aligned) {
        core::future::pending::<()>().await;
        let _ = value.0;
    }

    #[test]
    fn future_allocation_failure_is_recoverable() {
        let future = aligned_future(
            Io {
                slot: NonNull::dangling(),
            },
            Aligned(0),
        );
        let layout = core::alloc::Layout::for_value(&future);
        drop(future);

        let (machine, refused) = with_refused_layout(layout, || {
            StepMachine::<(), ()>::new(|io| aligned_future(io, Aligned(0)))
        });

        assert!(refused, "test allocator did not see the future layout");
        assert!(machine.is_none());
    }
}
