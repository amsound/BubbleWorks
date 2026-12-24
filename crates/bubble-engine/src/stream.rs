//! Disk streaming for long files (decision D-37).
//!
//! Each playing voice of a streamed [`Playable`] owns a [`VoiceStream`]: the reading
//! end of a lock-free ring (`rtrb`) that one disk-reader thread keeps several seconds
//! ahead, decoding and resampling as it goes. The voice starts from a pre-roll head in
//! memory, so a trigger never waits for the disk; the ring takes over where the head
//! ends.
//!
//! The voice asks for data from a new place (loop wrap, seek, trim change) with a
//! *request*: a position tagged with an epoch, written to an atomic. The reader
//! answers with an *ack* carrying how many samples it had written before switching,
//! so the voice skips exactly the stale samples still in the ring. Nothing on the
//! voice side blocks, allocates or frees: when data is not there yet the voice gets
//! [`Fetch::Wait`] and plays silence.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::decode::StreamDecoder;
use crate::playable::{MAX_CHANNELS, Playable};

/// How far ahead of the voice the reader decodes.
pub const RING_SECS: f64 = 4.0;
/// Least free space (frames) worth a decode pass on one stream.
const MIN_FILL: usize = 1024;
/// Most frames decoded for one stream before turning to the next.
const MAX_FILL: usize = 8192;
/// How often an idle reader looks for requests.
const POLL: Duration = Duration::from_millis(4);

const POS_BITS: u32 = 48;
const POS_MASK: u64 = (1 << POS_BITS) - 1;

fn pack(epoch: u16, value: u64) -> u64 {
    (epoch as u64) << POS_BITS | (value & POS_MASK)
}

fn unpack(v: u64) -> (u16, u64) {
    ((v >> POS_BITS) as u16, v & POS_MASK)
}

/// State shared by a voice and the reader.
struct Shared {
    /// Latest request from the voice: (epoch, engine frame).
    request: AtomicU64,
    /// The reader switched to an epoch: (epoch, samples written before the switch).
    ack: AtomicU64,
    /// The reader ran out of file for an epoch: (epoch, samples written in all).
    eof: AtomicU64,
    /// When the voice first needed the disk after its head, and how much the ring held
    /// then: [`pack_handover`]; 0 until then. One store per play, by the voice.
    handover: AtomicU64,
    /// Times the voice ran out of data (one per run of silence), and when the latest
    /// began ([`crate::clock`] ms). Written by the voice.
    underruns: AtomicU64,
    underrun_ms: AtomicU64,
}

/// Bits of the frames held at the handover (the rest is the time in ms).
const HANDOVER_FRAME_BITS: u32 = 24;

fn pack_handover(ms: u64, frames: usize) -> u64 {
    let frames = (frames as u64).min((1 << HANDOVER_FRAME_BITS) - 1);
    (ms.max(1) << HANDOVER_FRAME_BITS) | frames
}

fn unpack_handover(v: u64) -> (u64, usize) {
    (
        v >> HANDOVER_FRAME_BITS,
        (v & ((1 << HANDOVER_FRAME_BITS) - 1)) as usize,
    )
}

/// What the reader says about one play of a streamed file, for the log (B-112).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamReport {
    /// The file's name.
    pub file: String,
    pub kind: StreamEvent,
    /// From the Play (the stream being opened) to the event.
    pub since_play: Duration,
    /// Audio the ring held when the voice left its head (zero for an underrun).
    pub margin: Duration,
    /// From the Play to the reader's first data, and to a full ring (or the file's
    /// end), if it got there before the event was seen.
    pub first_data: Option<Duration>,
    pub full: Option<Duration>,
    /// When the event happened ([`crate::clock`] ms).
    pub at_ms: u64,
}

/// What a [`StreamReport`] is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    /// The voice moved from the head in memory to the disk stream.
    Handover,
    /// The voice ran out of data for the first time in this play: silence was heard.
    Underrun,
    /// A play that ran out more than once has ended: how many times in all (`at_ms` and
    /// `since_play` are the last time's).
    Ended { underruns: u64 },
}

/// Result of asking a stream for a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fetch {
    Ok,
    /// Not there yet. `starved` when the reader is behind (an underrun), as opposed to
    /// still answering a request for a new place.
    Wait {
        starved: bool,
    },
    /// The file ends before this frame.
    End,
}

/// The voice's end of a stream. Created by [`Streamer::open`] off the audio thread
/// and moved into the mixer with the Play command.
pub struct VoiceStream {
    ring: rtrb::Consumer<f32>,
    shared: Arc<Shared>,
    ch: usize,
    epoch: u16,
    /// Position of the latest request.
    req_pos: usize,
    /// Waiting for the reader to acknowledge the latest request.
    pending: bool,
    /// The latest request was made ahead of the voice (where a head ends), so having to
    /// wait for it is an underrun rather than the cost of a jump.
    ahead: bool,
    /// Answered a jump's request (not one made ahead) and nothing has come yet: the
    /// ring is empty because the reader has only just started there, which is the
    /// jump's own wait, not the reader falling behind.
    first_fill: bool,
    /// The voice starts in a head and has not yet needed the disk: the first fetch is
    /// the handover, measured once.
    handover_due: bool,
    /// Engine frame of the next frame in the ring (once synced).
    ring_pos: usize,
    /// Samples taken from the ring in all.
    read: u64,
    cap_frames: usize,
    /// The last two frames taken from the ring, for interpolation.
    last: [f32; MAX_CHANNELS],
    last_pos: usize,
    prev: [f32; MAX_CHANNELS],
    prev_pos: usize,
}

// SAFETY: the ring consumer (not `Sync`) is only touched through `&mut self`; a shared
// `&VoiceStream` reaches nothing but plain fields. This lets a command carrying a
// stream be an error type (`CommandQueueFull`).
unsafe impl Sync for VoiceStream {}

impl std::fmt::Debug for VoiceStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceStream")
            .field("channels", &self.ch)
            .field("req_pos", &self.req_pos)
            .field("pending", &self.pending)
            .field("ring_pos", &self.ring_pos)
            .finish()
    }
}

impl VoiceStream {
    /// Asks the reader for data from `pos` on, unless the ring already continues there.
    /// `voice` is where the voice is now: well before `pos` (in a head ending there),
    /// the reader has time, and waiting for it at `pos` is an underrun; any closer, it
    /// is a jump's wait.
    pub(crate) fn request(&mut self, pos: usize, voice: usize) {
        let ahead = pos > voice + self.margin();
        if self.pending && self.req_pos == pos {
            return;
        }
        if !self.pending && self.ring_pos == pos {
            return;
        }
        self.epoch = match self.epoch.wrapping_add(1) {
            0 => 1,
            e => e,
        };
        self.req_pos = pos;
        self.pending = true;
        self.ahead = ahead;
        self.shared
            .request
            .store(pack(self.epoch, pos as u64), Ordering::Release);
    }

    /// The voice ran out of data (the start of a run of silence): noted for the reader's
    /// report. Real-time safe.
    pub(crate) fn note_underrun(&self) {
        self.shared
            .underrun_ms
            .store(crate::clock::now_ms(), Ordering::Relaxed);
        self.shared.underruns.fetch_add(1, Ordering::Release);
    }

    /// The first time the voice needs the disk after its head: how much the ring holds
    /// from `pos` on. One store. Real-time safe.
    fn note_handover(&mut self, pos: usize) {
        self.handover_due = false;
        let held = if self.pending || pos < self.ring_pos {
            0
        } else {
            (self.ring.slots() / self.ch).saturating_sub(pos - self.ring_pos)
        };
        self.shared.handover.store(
            pack_handover(crate::clock::now_ms(), held),
            Ordering::Relaxed,
        );
    }

    /// Time the reader may need to start somewhere new (about 60 ms).
    fn margin(&self) -> usize {
        self.cap_frames / 64
    }

    /// Takes the reader's answer to the latest request, dropping stale samples.
    fn sync(&mut self) {
        if !self.pending {
            return;
        }
        let (epoch, written) = unpack(self.shared.ack.load(Ordering::Acquire));
        if epoch != self.epoch {
            return;
        }
        let stale = written.saturating_sub(self.read) as usize;
        let n = stale.min(self.ring.slots());
        if let Ok(chunk) = self.ring.read_chunk(n) {
            chunk.commit_all();
        }
        self.read += n as u64;
        if n < stale {
            // Cannot happen (the stale samples were pushed before the ack); try again.
            return;
        }
        self.pending = false;
        self.ring_pos = self.req_pos;
        self.first_fill = !self.ahead;
    }

    /// Takes the reader's answer to a request as soon as it comes, so the samples it
    /// read before jumping leave the ring at once: a voice playing from a head (after
    /// a loop or a section's join) does not touch the ring until the head ends, and the
    /// reader cannot fill it from the new place while they are there. Real-time safe.
    pub(crate) fn poll(&mut self) {
        self.sync();
    }

    /// Whether the reader has written all there is for the current request.
    fn eof_reached(&self) -> bool {
        let (epoch, _) = unpack(self.shared.eof.load(Ordering::Acquire));
        epoch == self.epoch
    }

    fn skip(&mut self, frames: usize) {
        let n = frames * self.ch;
        if let Ok(chunk) = self.ring.read_chunk(n) {
            chunk.commit_all();
        }
        self.read += n as u64;
        self.ring_pos += frames;
    }

    /// Copies frame `pos` into `out`. With `may_request`, a frame the ring cannot reach
    /// is asked for; without (a look-ahead for interpolation) nothing changes but the
    /// ring moving forward. Real-time safe.
    pub(crate) fn fetch(
        &mut self,
        pos: usize,
        out: &mut [f32; MAX_CHANNELS],
        may_request: bool,
    ) -> Fetch {
        let ch = self.ch;
        if pos == self.last_pos {
            out[..ch].copy_from_slice(&self.last[..ch]);
            return Fetch::Ok;
        }
        if pos == self.prev_pos {
            out[..ch].copy_from_slice(&self.prev[..ch]);
            return Fetch::Ok;
        }
        self.sync();
        if self.handover_due {
            self.note_handover(pos);
        }
        if self.pending {
            if may_request && self.req_pos > pos {
                self.request(pos, pos);
            }
            return Fetch::Wait {
                starved: self.ahead && pos >= self.req_pos,
            };
        }
        if pos < self.ring_pos || pos - self.ring_pos > self.cap_frames {
            if may_request {
                self.request(pos, pos);
            }
            return Fetch::Wait { starved: false };
        }
        // Read the end-of-file mark before the ring, so data pushed before it is seen.
        let eof = self.eof_reached();
        let skip = pos - self.ring_pos;
        let avail = self.ring.slots() / ch;
        // After a jump, play once a little is in hand (half the margin), so the
        // reader's next pass is never needed at once.
        if self.first_fill && !eof && avail < skip + self.margin() / 2 {
            return Fetch::Wait { starved: false };
        }
        if avail <= skip {
            self.skip(avail);
            return if eof {
                Fetch::End
            } else {
                Fetch::Wait {
                    starved: !self.first_fill,
                }
            };
        }
        self.first_fill = false;
        self.skip(skip);
        let Ok(chunk) = self.ring.read_chunk(ch) else {
            return Fetch::Wait { starved: true };
        };
        self.prev = self.last;
        self.prev_pos = self.last_pos;
        let (a, b) = chunk.as_slices();
        self.last[..a.len()].copy_from_slice(a);
        self.last[a.len()..ch].copy_from_slice(b);
        chunk.commit_all();
        self.read += ch as u64;
        self.last_pos = pos;
        self.ring_pos = pos + 1;
        out[..ch].copy_from_slice(&self.last[..ch]);
        Fetch::Ok
    }
}

/// The reader's end of a stream.
struct ReaderStream {
    ring: rtrb::Producer<f32>,
    shared: Arc<Shared>,
    path: PathBuf,
    rate: u32,
    ch: usize,
    /// The length of the audio: nothing is read from here on.
    frames: u64,
    decoder: Option<StreamDecoder>,
    epoch: u16,
    written: u64,
    done: bool,
    scratch: Vec<f32>,
    /// For the report: the file's name, when the stream was opened, first had data and
    /// first had a full ring ([`crate::clock`] ms, 0 for not yet), and what was reported.
    name: String,
    opened_ms: u64,
    first_data_ms: u64,
    full_ms: u64,
    handover_seen: bool,
    underruns_seen: u64,
}

impl ReaderStream {
    fn fill_level(&self) -> f64 {
        let cap = self.ring.buffer().capacity();
        1.0 - self.ring.slots() as f64 / cap as f64
    }

    fn finish(&mut self) {
        self.note_full();
        self.done = true;
        self.shared
            .eof
            .store(pack(self.epoch, self.written), Ordering::Release);
    }

    /// The ring is full (or the file ended) for the first time since data came.
    fn note_full(&mut self) {
        if self.full_ms == 0 && self.first_data_ms != 0 {
            self.full_ms = crate::clock::now_ms();
        }
    }

    /// Reports a handover or an underrun the voice has noted since last looked.
    /// The first underrun of a play is reported at once; the rest of the play's are
    /// summed up when it ends (`gone`: its voice has let the stream go), so a reader
    /// falling just behind cannot flood the log.
    fn check_reports(&mut self, stats: &ReaderStats, gone: bool) {
        let since = |ms: u64| Duration::from_millis(ms.saturating_sub(self.opened_ms));
        let upto = |ms: u64, at: u64| (ms != 0 && ms <= at).then(|| since(ms));
        let mut found = Vec::new();
        let h = self.shared.handover.load(Ordering::Relaxed);
        if !self.handover_seen && h != 0 {
            self.handover_seen = true;
            let (at, frames) = unpack_handover(h);
            found.push(StreamReport {
                file: self.name.clone(),
                kind: StreamEvent::Handover,
                since_play: since(at),
                margin: Duration::from_secs_f64(frames as f64 / self.rate.max(1) as f64),
                first_data: upto(self.first_data_ms, at),
                full: upto(self.full_ms, at),
                at_ms: at,
            });
        }
        let n = self.shared.underruns.load(Ordering::Acquire);
        if n > self.underruns_seen && self.underruns_seen == 0 {
            self.underruns_seen = 1;
            let at = self.shared.underrun_ms.load(Ordering::Relaxed);
            found.push(StreamReport {
                file: self.name.clone(),
                kind: StreamEvent::Underrun,
                since_play: since(at),
                margin: Duration::ZERO,
                first_data: upto(self.first_data_ms, at),
                full: upto(self.full_ms, at),
                at_ms: at,
            });
        }
        if gone && n > 1 {
            let at = self.shared.underrun_ms.load(Ordering::Relaxed);
            found.push(StreamReport {
                file: self.name.clone(),
                kind: StreamEvent::Ended { underruns: n },
                since_play: since(at),
                margin: Duration::ZERO,
                first_data: upto(self.first_data_ms, at),
                full: upto(self.full_ms, at),
                at_ms: at,
            });
        }
        if !found.is_empty() {
            let mut q = stats.reports.lock().unwrap_or_else(|e| e.into_inner());
            for r in found {
                if q.len() >= MAX_REPORTS {
                    q.pop_front();
                }
                q.push_back(r);
            }
        }
    }

    /// One step of work, timed. Returns whether anything was done.
    fn step(&mut self, stats: &ReaderStats) -> bool {
        let t = Instant::now();
        let jump = unpack(self.shared.request.load(Ordering::Acquire)).0 != self.epoch;
        let worked = self.work(stats);
        let took = t.elapsed();
        if worked && took > Duration::from_millis(20) {
            let mut s = stats.slowest.lock().unwrap_or_else(|e| e.into_inner());
            if s.as_ref().is_none_or(|(d, _, _)| took > *d) {
                let what = if jump {
                    "opening and seeking"
                } else {
                    "reading"
                };
                let name = self
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                *s = Some((took, what, name));
            }
        }
        worked
    }

    fn work(&mut self, stats: &ReaderStats) -> bool {
        let (epoch, pos) = unpack(self.shared.request.load(Ordering::Acquire));
        if epoch == 0 {
            return false;
        }
        if epoch != self.epoch {
            self.epoch = epoch;
            self.done = false;
            // The head held the rest of the file (a converted one's runs a little past its
            // end). A decoder refuses to go there, which is no failure to read the file.
            if pos >= self.frames {
                self.shared
                    .ack
                    .store(pack(epoch, self.written), Ordering::Release);
                self.finish();
                return true;
            }
            let ok = (|| {
                if self.decoder.is_none() {
                    self.decoder = Some(StreamDecoder::open(&self.path, self.rate)?);
                }
                let d = self.decoder.as_mut().expect("decoder");
                if d.channels() as usize != self.ch {
                    return Err(crate::loader::LoadError::Decode(
                        "file changed since it was loaded".into(),
                    ));
                }
                d.seek(pos)
            })();
            self.shared
                .ack
                .store(pack(epoch, self.written), Ordering::Release);
            if ok.is_err() {
                stats.report(&self.path);
                self.decoder = None;
                self.finish();
            }
            return true;
        }
        if self.done {
            return false;
        }
        let free = self.ring.slots() / self.ch;
        if free < MIN_FILL {
            self.note_full();
            return false;
        }
        let want = free.min(MAX_FILL);
        self.scratch.clear();
        let got = match self
            .decoder
            .as_mut()
            .map(|d| d.read(&mut self.scratch, want))
        {
            Some(Ok(n)) => n,
            Some(Err(_)) => {
                stats.report(&self.path);
                0
            }
            None => 0,
        };
        if got > 0 {
            // Fits: `want` frames were free and only this thread writes.
            let _ = self.ring.push_entire_slice(&self.scratch[..got * self.ch]);
            self.written += (got * self.ch) as u64;
            if self.first_data_ms == 0 {
                self.first_data_ms = crate::clock::now_ms();
            }
        }
        if got < want {
            self.finish();
        }
        true
    }
}

/// Counters of the reader thread, for diagnostics and tests.
#[derive(Default)]
struct ReaderStats {
    /// Passes in which there was nothing to do.
    idle_passes: AtomicU64,
    /// Streams handed to the reader, and taken up by it.
    sent: AtomicU64,
    received: AtomicU64,
    /// The reader has no streams and waits for one.
    empty: AtomicBool,
    paused: AtomicBool,
    /// A file that could not be read, for the interface to say so.
    failed: std::sync::Mutex<Option<String>>,
    /// The slowest step since last asked: how long, what ("opening and seeking",
    /// "reading") and which file. For telling why a read came late.
    slowest: std::sync::Mutex<Option<(Duration, &'static str, String)>>,
    /// Handovers and underruns not yet taken, oldest first.
    reports: std::sync::Mutex<std::collections::VecDeque<StreamReport>>,
}

/// Most reports kept untaken (the oldest go first).
const MAX_REPORTS: usize = 64;

impl ReaderStats {
    fn report(&self, path: &std::path::Path) {
        *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.display().to_string());
    }
}

/// The disk-reader thread. One serves every voice of every engine; it ends when the
/// `Streamer` is dropped.
pub struct Streamer {
    tx: Sender<ReaderStream>,
    stats: Arc<ReaderStats>,
}

impl Streamer {
    pub fn new() -> Self {
        crate::clock::origin();
        let (tx, rx) = channel::<ReaderStream>();
        let stats = Arc::new(ReaderStats::default());
        let st = stats.clone();
        thread::Builder::new()
            .name("bubble-stream".into())
            .spawn(move || reader_loop(rx, st))
            .expect("spawn stream reader");
        Streamer { tx, stats }
    }

    /// A stream for a voice of `audio` that starts at engine frame `start`; `None`
    /// when `audio` is held in memory. The reader starts filling at once, from where
    /// the head covering `start` ends.
    pub fn open(&self, audio: &Arc<Playable>, start: usize) -> Option<Box<VoiceStream>> {
        let path = audio.path()?.to_path_buf();
        let ch = audio.channels() as usize;
        if ch == 0 || ch > MAX_CHANNELS {
            return None;
        }
        let cap_frames = (RING_SECS * audio.sample_rate() as f64) as usize;
        let (producer, consumer) = rtrb::RingBuffer::new(cap_frames * ch);
        let from = audio.stream_from(start);
        let shared = Arc::new(Shared {
            request: AtomicU64::new(pack(1, from as u64)),
            ack: AtomicU64::new(0),
            eof: AtomicU64::new(0),
            handover: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            underrun_ms: AtomicU64::new(0),
        });
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let ahead = from > start + cap_frames / 64;
        let reader = ReaderStream {
            ring: producer,
            shared: shared.clone(),
            path,
            rate: audio.sample_rate(),
            ch,
            frames: audio.frames() as u64,
            decoder: None,
            epoch: 0,
            written: 0,
            done: false,
            scratch: Vec::with_capacity(MAX_FILL * ch),
            name,
            opened_ms: crate::clock::now_ms(),
            first_data_ms: 0,
            full_ms: 0,
            handover_seen: false,
            underruns_seen: 0,
        };
        self.stats.sent.fetch_add(1, Ordering::AcqRel);
        self.tx.send(reader).ok()?;
        Some(Box::new(VoiceStream {
            ring: consumer,
            shared,
            ch,
            epoch: 1,
            req_pos: from,
            pending: true,
            ahead,
            first_fill: false,
            handover_due: ahead,
            ring_pos: 0,
            read: 0,
            cap_frames,
            last: [0.0; MAX_CHANNELS],
            last_pos: usize::MAX,
            prev: [0.0; MAX_CHANNELS],
            prev_pos: usize::MAX,
        }))
    }

    /// The last long file that could not be read since the last call. A voice playing it
    /// ends where the reading stopped.
    pub fn take_read_failure(&self) -> Option<String> {
        self.stats
            .failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// The disk reader's slowest step since last asked (longer than 20 ms): how long,
    /// what it was doing, and the file.
    pub fn take_slowest(&self) -> Option<(Duration, &'static str, String)> {
        self.stats
            .slowest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Handovers and underruns of streamed plays since last asked, oldest first.
    pub fn take_reports(&self) -> Vec<StreamReport> {
        self.stats
            .reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    /// Stops (or resumes) reading, to test underruns.
    #[doc(hidden)]
    pub fn set_paused(&self, paused: bool) {
        self.stats.paused.store(paused, Ordering::Relaxed);
    }

    /// Waits until the reader has answered every request and filled every ring it
    /// can (for tests). Returns false on timeout.
    #[doc(hidden)]
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        let n = self.stats.idle_passes.load(Ordering::Acquire);
        while start.elapsed() < timeout {
            let st = &self.stats;
            if st.idle_passes.load(Ordering::Acquire) >= n + 2
                || st.empty.load(Ordering::Acquire)
                    && st.received.load(Ordering::Acquire) == st.sent.load(Ordering::Acquire)
            {
                return true;
            }
            thread::sleep(Duration::from_micros(200));
        }
        false
    }
}

impl Default for Streamer {
    fn default() -> Self {
        Self::new()
    }
}

/// The disk reader keeps every disk stream seconds ahead of the audio: it runs above the
/// interface and other work, so a busy computer cannot starve a playing stream.
fn raise_reader_priority() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        // SAFETY: the current thread's pseudo-handle.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos: u32, relative_priority: i32) -> i32;
        }
        /// QOS_CLASS_USER_INTERACTIVE (sys/qos.h).
        const USER_INTERACTIVE: u32 = 0x21;
        // SAFETY: sets this thread's own quality of service; no pointers involved.
        unsafe { pthread_set_qos_class_self_np(USER_INTERACTIVE, 0) };
    }
}

fn reader_loop(rx: Receiver<ReaderStream>, stats: Arc<ReaderStats>) {
    raise_reader_priority();
    let mut streams: Vec<ReaderStream> = Vec::new();
    let mut idle = false;
    loop {
        // New streams: wait for one when there is nothing else to do.
        let first = if streams.is_empty() {
            stats.empty.store(true, Ordering::Release);
            let s = rx.recv();
            stats.empty.store(false, Ordering::Release);
            match s {
                Ok(s) => Some(s),
                Err(_) => return,
            }
        } else if idle {
            match rx.recv_timeout(POLL) {
                Ok(s) => Some(s),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            None
        };
        let before = streams.len();
        streams.extend(first);
        streams.extend(rx.try_iter());
        stats
            .received
            .fetch_add((streams.len() - before) as u64, Ordering::AcqRel);
        // What the voices noted. A stream whose voice has ended is looked at after it is
        // known to be gone, so what its voice noted last is not lost with it.
        streams.retain_mut(|s| {
            let gone = s.ring.is_abandoned();
            s.check_reports(&stats, gone);
            !gone
        });
        if stats.paused.load(Ordering::Relaxed) {
            idle = true;
            if streams.is_empty() {
                thread::sleep(POLL);
            }
            continue;
        }
        // Emptiest ring first.
        streams.sort_by(|a, b| a.fill_level().total_cmp(&b.fill_level()));
        let mut worked = false;
        for s in &mut streams {
            // A decoder that panics on a damaged file ends that voice, not every stream.
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.step(&stats)));
            worked |= step.unwrap_or_else(|_| {
                stats.report(&s.path);
                s.decoder = None;
                s.finish();
                true
            });
        }
        idle = !worked;
        if idle {
            stats.idle_passes.fetch_add(1, Ordering::Release);
        }
    }
}
