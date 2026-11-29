//! `Published<T>`: a value the interface replaces whole and the keyboard hook reads
//! without ever waiting (see the type). Kept in a module of its own so that its
//! algorithm can be model-checked with loom (`RUSTFLAGS="--cfg loom"`, tests at the
//! bottom) against exactly this code: the lock and atomic types come from `sync` below,
//! which is `std` normally and `loom` under `--cfg loom`.

use std::sync::Arc;

use sync::{AtomicUsize, Mutex, MutexGuard, RwLock, TryLockError};
use std::sync::atomic::Ordering::SeqCst;

#[cfg(not(loom))]
mod sync {
    pub use std::sync::atomic::AtomicUsize;
    pub use std::sync::{Mutex, MutexGuard, RwLock, TryLockError};
    pub fn spin() {
        std::hint::spin_loop()
    }
}

#[cfg(loom)]
mod sync {
    pub use loom::sync::atomic::AtomicUsize;
    pub use loom::sync::{Mutex, MutexGuard, RwLock};
    pub use std::sync::TryLockError;
    /// loom needs a yield, not a busy spin, to let the other thread run.
    pub fn spin() {
        loom::thread::yield_now()
    }
}

/// A value the interface replaces whole and the hook reads without ever waiting: two
/// copies and an index of the current one. The reader takes a complete (old or new)
/// snapshot; the writer prepares the copy that is not current, then flips the index.
/// Writers are serialised among themselves; a reader only retries if the writer got a
/// full flip ahead of it, and never blocks.
pub struct Published<T> {
    current: AtomicUsize,
    slots: [RwLock<Arc<T>>; 2],
    writers: Mutex<()>,
}

impl<T: Default> Default for Published<T> {
    fn default() -> Self {
        Published {
            current: AtomicUsize::new(0),
            slots: [RwLock::new(Arc::default()), RwLock::new(Arc::default())],
            writers: Mutex::new(()),
        }
    }
}

impl<T: Default + Clone> Published<T> {
    /// The current snapshot, without waiting. `None` only if the writer kept getting
    /// ahead for several flips in a row; callers then take the cautious course.
    ///
    /// Monotonic: a load is never older than any value this or a previous load returned
    /// to the same thread. The index read before the slot can be stale by the time the
    /// slot is locked, and then the slot may already hold the writer's *next* value while
    /// the index still names the other slot (the writer writes the non-current slot, then
    /// flips). So after locking slot `i`, the index must still be `i`; the read guard
    /// stops the writer re-writing `i` meanwhile, and the index being `i` means the value
    /// in `i` has been flipped to and is the newest published one. If it moved, drop the
    /// read and go round again with the new index.
    pub fn load(&self) -> Option<Arc<T>> {
        for _ in 0..16 {
            let i = self.current.load(SeqCst) & 1;
            let v = match self.slots[i].try_read() {
                Ok(s) => (self.current.load(SeqCst) & 1 == i).then(|| s.clone()),
                Err(TryLockError::Poisoned(p)) => {
                    let s = p.into_inner();
                    (self.current.load(SeqCst) & 1 == i).then(|| s.clone())
                }
                Err(TryLockError::WouldBlock) => {
                    sync::spin();
                    None
                }
            };
            if v.is_some() {
                return v;
            }
        }
        None
    }

    fn publish(&self, v: T) {
        let j = (self.current.load(SeqCst) & 1) ^ 1;
        *self.slots[j].write().unwrap_or_else(|p| p.into_inner()) = Arc::new(v);
        self.current.store(j, SeqCst);
    }

    /// Edits a copy of the value; it is published when the guard drops, if it changed.
    /// For the writer (the interface); never fails.
    pub fn lock(&self) -> Result<PublishGuard<'_, T>, std::convert::Infallible> {
        let w = self.writers.lock().unwrap_or_else(|p| p.into_inner());
        let i = self.current.load(SeqCst) & 1;
        let now = self.slots[i].read().unwrap_or_else(|p| p.into_inner()).clone();
        Ok(PublishGuard { owner: self, value: (*now).clone(), dirty: false, _w: w })
    }
}

/// A copy of a [`Published`] value being edited.
pub struct PublishGuard<'a, T: Default + Clone> {
    owner: &'a Published<T>,
    value: T,
    dirty: bool,
    _w: MutexGuard<'a, ()>,
}

impl<T: Default + Clone> std::ops::Deref for PublishGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Default + Clone> std::ops::DerefMut for PublishGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.dirty = true;
        &mut self.value
    }
}

impl<T: Default + Clone> Drop for PublishGuard<'_, T> {
    fn drop(&mut self) {
        if self.dirty {
            self.owner.publish(std::mem::take(&mut self.value));
        }
    }
}

// Model checking with loom. These run the real `Published` above, with loom's locks and
// atomic in place of std's, through every interleaving the model allows.
//
// Run on a Windows PC (from the repository folder, in PowerShell; `--release` because
// loom is slow in debug builds; the filter keeps the other tests, which use real threads
// and cannot run under loom, out of it):
//   $env:RUSTFLAGS = "--cfg loom"
//   cargo test --release -p bubble-ui loom_published
//   Remove-Item Env:RUSTFLAGS
// Use a separate `--target-dir` (or `$env:CARGO_TARGET_DIR`) so the flag does not
// rebuild the normal target folder. `$env:LOOM_MAX_PREEMPTIONS` (default 3 here) raises
// how many forced thread switches are tried; `$env:LOOM_LOG=1` traces a failure.
#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    /// A value whose halves must always match: a reader seeing them differ would have
    /// seen part of one write and part of another.
    type Pair = (u32, u32);

    fn model(f: impl Fn() + Sync + Send + 'static) {
        let mut b = loom::model::Builder::new();
        if b.preemption_bound.is_none() {
            b.preemption_bound = Some(3);
        }
        b.check(f);
    }

    fn set(p: &Published<Pair>, n: u32) {
        *p.lock().unwrap() = (n, n);
    }

    /// One writer publishing three times while a reader loads twice: every load is a
    /// whole value that was published (or the initial one), never `None` (it takes 16
    /// flips during one load to give up, and the writer makes three), never blocks, and
    /// the second load is not older than the first. No interleaving deadlocks.
    #[test]
    fn loom_published_one_writer_one_reader() {
        model(|| {
            let p = Arc::new(Published::<Pair>::default());
            let w = {
                let p = p.clone();
                thread::spawn(move || {
                    for n in 1..=3 {
                        set(&p, n);
                    }
                })
            };
            let a = p.load().expect("a load gave up with one writer making 3 flips");
            let b = p.load().expect("a load gave up with one writer making 3 flips");
            assert_eq!(a.0, a.1, "torn: {a:?}");
            assert_eq!(b.0, b.1, "torn: {b:?}");
            assert!(a.0 <= 3 && b.0 >= a.0, "went backwards: {a:?} then {b:?}");
            w.join().unwrap();
            assert_eq!(p.load().unwrap().0, 3, "the last write is not what is read");
        });
    }

    /// Two readers at once with a writer: both always get a whole value, and the
    /// writer's lock (a read of the current slot, then a write of the other) never
    /// waits for or deadlocks with them.
    #[test]
    fn loom_published_two_readers_one_writer() {
        model(|| {
            let p = Arc::new(Published::<Pair>::default());
            let reader = |p: Arc<Published<Pair>>| {
                thread::spawn(move || {
                    let a = p.load().expect("a load gave up");
                    assert_eq!(a.0, a.1, "torn: {a:?}");
                    a.0
                })
            };
            let r1 = reader(p.clone());
            let r2 = reader(p.clone());
            set(&p, 1);
            set(&p, 2);
            assert!(r1.join().unwrap() <= 2);
            assert!(r2.join().unwrap() <= 2);
            assert_eq!(p.load().unwrap().0, 2);
        });
    }

    /// Two writers each add one to the published value through `lock()`: writers are
    /// serialised, so neither update is lost, while a reader loads in between.
    #[test]
    fn loom_published_two_writers_lose_no_update() {
        model(|| {
            let p = Arc::new(Published::<Pair>::default());
            let writer = |p: Arc<Published<Pair>>| {
                thread::spawn(move || {
                    let mut g = p.lock().unwrap();
                    g.0 += 1;
                    g.1 += 1;
                })
            };
            let w1 = writer(p.clone());
            let w2 = writer(p.clone());
            let a = p.load().expect("a load gave up");
            assert_eq!(a.0, a.1, "torn: {a:?}");
            w1.join().unwrap();
            w2.join().unwrap();
            assert_eq!(*p.load().unwrap(), (2, 2), "an update was lost");
        });
    }
}
