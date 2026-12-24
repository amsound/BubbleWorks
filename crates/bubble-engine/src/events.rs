//! The last few counted dropouts of an engine, each with its own details, so the log
//! can give every one its own line rather than the latest one's details n times.
//!
//! A small ring with plain atomics and **one writer** (the audio thread, or the thread
//! the audio system's notices come on: each has a ring of its own). The writer takes a
//! sequence number, marks its slot as being written, fills it and marks it done; a
//! reader keeps the slot only if the mark is the one it expects before and after
//! reading (a seqlock per slot), so it never sees a half-written event. With two writers
//! one could wrap round onto a slot the other is still filling and mix the two, hence
//! one each. No allocation, no locks, no waiting on the writing side.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// Events kept: more in one look of the interface than this are counted, not detailed.
pub const EVENTS_KEPT: usize = 8;

/// What ran short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropoutKind {
    /// The device ran dry while playing, as the callback timing shows.
    Starved,
    /// The device stopped asking for audio for over 2 s while playing.
    Stall,
    /// CoreAudio's overload notice while playing (macOS).
    Overload,
    /// An underrun the audio system reported itself.
    Xrun,
    /// A long file's disk reader was late.
    DiskLate,
}

impl DropoutKind {
    fn to_u32(self) -> u32 {
        match self {
            DropoutKind::Starved => 1,
            DropoutKind::Stall => 2,
            DropoutKind::Overload => 3,
            DropoutKind::Xrun => 4,
            DropoutKind::DiskLate => 5,
        }
    }

    fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => DropoutKind::Starved,
            2 => DropoutKind::Stall,
            3 => DropoutKind::Overload,
            4 => DropoutKind::Xrun,
            5 => DropoutKind::DiskLate,
            _ => return None,
        })
    }
}

/// One counted dropout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DropoutEvent {
    pub kind: DropoutKind,
    /// When ([`crate::clock`] ms).
    pub at_ms: u64,
    /// Starved: time since the callback before (µs). Stall: the gap (µs). DiskLate: the
    /// frames that went silent in that block.
    pub a: u64,
    /// Starved: how far the playback timeline skipped (µs; 0 when only the frames told).
    pub b: u64,
    /// Starved: frames asked for. DiskLate: voices that ran out in that block.
    pub c: u32,
    /// Starved: the whole buffer and the usual callback (frames), as learnt.
    pub d: u32,
    pub e: u32,
}

#[derive(Default)]
struct Slot {
    /// 2n + 1 while event n is being written, 2n + 2 once it is (0: never written).
    seq: AtomicU64,
    kind: AtomicU32,
    at_ms: AtomicU64,
    a: AtomicU64,
    b: AtomicU64,
    c: AtomicU32,
    d: AtomicU32,
    e: AtomicU32,
}

/// The ring.
#[derive(Default)]
pub(crate) struct EventRing {
    /// Events ever pushed.
    next: AtomicU64,
    slots: [Slot; EVENTS_KEPT],
}

impl EventRing {
    /// Adds an event. Only ever from the ring's one writing thread. Real-time safe.
    pub(crate) fn push(&self, ev: DropoutEvent) {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let s = &self.slots[(n % EVENTS_KEPT as u64) as usize];
        s.seq.store(2 * n + 1, Ordering::Relaxed);
        fence(Ordering::Release);
        s.kind.store(ev.kind.to_u32(), Ordering::Relaxed);
        s.at_ms.store(ev.at_ms, Ordering::Relaxed);
        s.a.store(ev.a, Ordering::Relaxed);
        s.b.store(ev.b, Ordering::Relaxed);
        s.c.store(ev.c, Ordering::Relaxed);
        s.d.store(ev.d, Ordering::Relaxed);
        s.e.store(ev.e, Ordering::Relaxed);
        s.seq.store(2 * n + 2, Ordering::Release);
    }

    /// Events pushed so far.
    pub(crate) fn count(&self) -> u64 {
        self.next.load(Ordering::Acquire)
    }

    /// Event `n`: there, not written yet (or being written), or overwritten already.
    pub(crate) fn get(&self, n: u64) -> Entry {
        let s = &self.slots[(n % EVENTS_KEPT as u64) as usize];
        let want = 2 * n + 2;
        let judge = |seq: u64| {
            if seq > want {
                Entry::Gone
            } else {
                Entry::Pending
            }
        };
        let seq = s.seq.load(Ordering::Acquire);
        if seq != want {
            return judge(seq);
        }
        let kind = s.kind.load(Ordering::Relaxed);
        let ev = (
            s.at_ms.load(Ordering::Relaxed),
            s.a.load(Ordering::Relaxed),
            s.b.load(Ordering::Relaxed),
            s.c.load(Ordering::Relaxed),
            s.d.load(Ordering::Relaxed),
            s.e.load(Ordering::Relaxed),
        );
        fence(Ordering::Acquire);
        let after = s.seq.load(Ordering::Relaxed);
        if after != want {
            return judge(after);
        }
        match DropoutKind::from_u32(kind) {
            Some(kind) => Entry::Ready(DropoutEvent {
                kind,
                at_ms: ev.0,
                a: ev.1,
                b: ev.2,
                c: ev.3,
                d: ev.4,
                e: ev.5,
            }),
            None => Entry::Gone,
        }
    }
}

/// What [`EventRing::get`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    Ready(DropoutEvent),
    /// Taken by a writer that has not finished: look again later.
    Pending,
    /// Overwritten by a later event.
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: DropoutKind, at_ms: u64) -> DropoutEvent {
        DropoutEvent {
            kind,
            at_ms,
            a: at_ms * 10,
            b: 0,
            c: 1,
            d: 2,
            e: 3,
        }
    }

    #[test]
    fn each_event_keeps_its_own_details() {
        let r = EventRing::default();
        r.push(ev(DropoutKind::Starved, 100));
        r.push(ev(DropoutKind::DiskLate, 200));
        assert_eq!(r.count(), 2);
        assert_eq!(r.get(0), Entry::Ready(ev(DropoutKind::Starved, 100)));
        assert_eq!(r.get(1), Entry::Ready(ev(DropoutKind::DiskLate, 200)));
        assert_eq!(r.get(2), Entry::Pending);
    }

    #[test]
    fn overwritten_events_are_missing_not_wrong() {
        let r = EventRing::default();
        for i in 0..(EVENTS_KEPT as u64 + 3) {
            r.push(ev(DropoutKind::Overload, 1_000 + i));
        }
        // The first three were overwritten by later ones.
        assert_eq!(r.get(0), Entry::Gone);
        assert_eq!(r.get(2), Entry::Gone);
        assert!(matches!(r.get(3), Entry::Ready(e) if e.at_ms == 1_003));
        let last = EVENTS_KEPT as u64 + 2;
        assert!(matches!(r.get(last), Entry::Ready(e) if e.at_ms == 1_000 + last));
    }

    #[test]
    fn an_event_being_written_is_pending_not_missing() {
        let r = EventRing::default();
        r.push(ev(DropoutKind::Starved, 100));
        // A writer has taken number 1 but not filled it yet.
        r.next.fetch_add(1, Ordering::Relaxed);
        r.slots[1].seq.store(3, Ordering::Relaxed);
        assert_eq!(r.get(1), Entry::Pending);
        // Before it even marked the slot: still pending (the slot holds older data).
        r.slots[1].seq.store(0, Ordering::Relaxed);
        assert_eq!(r.get(1), Entry::Pending);
    }

    #[test]
    fn readers_never_see_a_torn_event() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        // Two writer threads, as Bubble has (the audio thread and the notice thread),
        // each with its ring, read while they write as fast as they can. Every field of
        // an event carries one value: a mix shows a torn read.
        let rings: Vec<Arc<EventRing>> = (0..2).map(|_| Arc::new(EventRing::default())).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = rings
            .iter()
            .cloned()
            .map(|w| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut i = 1u64;
                    while !stop.load(Ordering::Relaxed) {
                        w.push(DropoutEvent {
                            kind: DropoutKind::Starved,
                            at_ms: i,
                            a: i,
                            b: i,
                            c: i as u32,
                            d: i as u32,
                            e: i as u32,
                        });
                        i += 1;
                    }
                })
            })
            .collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut reads = [0u64; 2];
        while reads.iter().any(|r| *r < 20_000) {
            assert!(std::time::Instant::now() < deadline, "only {reads:?} reads");
            for (ring, reads) in rings.iter().zip(reads.iter_mut()) {
                let n = ring.count();
                for k in n.saturating_sub(EVENTS_KEPT as u64)..n {
                    if let Entry::Ready(e) = ring.get(k) {
                        assert_eq!(e.at_ms, k + 1, "{e:?}");
                        assert!(e.a == e.at_ms && e.b == e.at_ms, "{e:?}");
                        assert!(e.c == e.at_ms as u32 && e.d == e.c && e.e == e.c, "{e:?}");
                        *reads += 1;
                    }
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        for w in writers {
            w.join().unwrap();
        }
        for ring in &rings {
            assert!(ring.count() > EVENTS_KEPT as u64, "the writer wrapped the ring");
        }
    }
}
