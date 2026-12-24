//! Asset arming: resolves project assets to files and prepares them on a
//! background thread so they are ready before any trigger. Short files are held
//! whole in memory; long ones keep a pre-roll head at each cart's In point and
//! stream the rest while playing (decision D-37).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bubble_engine::loader::{PrepareOptions, SourceInfo, engine_frame, prepare, scan_overview};
use bubble_engine::markers::{self, FileSections};
use bubble_engine::{Overview, Playable};
use bubble_project::Fingerprint;
use bubble_project::fingerprint::Match;
use bubble_project::resolve::Via;
use bubble_project::{Project, Resolution, Resolver};

/// Where each asset's file is. Looks at the disk, so made off the session's lock.
pub type Resolved = HashMap<Uuid, Resolution>;

/// Looks up every asset of a project, a copy of it, on any thread.
pub fn resolve_all(project: &Project, project_dir: Option<&Path>) -> Resolved {
    let mut resolver = Resolver::new(project_dir, project);
    project
        .assets
        .iter()
        .map(|a| (a.id, resolver.resolve(a)))
        .collect()
}
use crossbeam_channel::{Receiver, Sender, unbounded};
use uuid::Uuid;

/// Readiness of one asset.
#[derive(Clone, Debug)]
pub enum AssetState {
    Loading {
        path: PathBuf,
    },
    Ready {
        path: PathBuf,
        audio: Arc<Playable>,
        source: SourceInfo,
        /// The file differs from the fingerprint stored in the project.
        changed: bool,
        /// What the file is, if the project does not say so (it differs, or there is no
        /// fingerprint).
        is: Option<Fingerprint>,
    },
    Missing {
        tried: Vec<PathBuf>,
    },
    Error {
        path: PathBuf,
        message: String,
    },
}

impl AssetState {
    pub fn audio(&self) -> Option<&Arc<Playable>> {
        match self {
            AssetState::Ready { audio, .. } => Some(audio),
            _ => None,
        }
    }
}

/// The asset edited in Cart Setup, its whole-file copy once loaded, and where the load
/// reports.
type Editing = (
    Uuid,
    Option<Arc<Playable>>,
    std::sync::mpsc::Receiver<Option<Arc<Playable>>>,
);

/// A file still to be looked up: done by the loader thread, never under the session's
/// lock (it reads the disk, and a missing file walks the session folder).
struct Locate {
    asset: bubble_project::AssetRef,
    /// Shared by the assets armed together, so the folder walk is made once.
    resolver: Arc<Mutex<Resolver>>,
}

struct Job {
    asset: Uuid,
    /// Where the file is, or where it was stored when `locate` has yet to find it.
    path: PathBuf,
    locate: Option<Locate>,
    /// Which arming of the asset this is; only the latest one's result counts.
    seq: u64,
    rate: u32,
    /// In points of the carts playing this asset (source frames).
    starts: Vec<u64>,
    generation: u64,
    changed: bool,
    /// The project has no fingerprint of the file.
    unknown: bool,
    /// Memory the job may use beyond what is free: the asset's own current audio, which
    /// a re-prepare replaces (otherwise it had to fit on top of itself).
    room: u64,
}

struct Done {
    asset: Uuid,
    path: PathBuf,
    generation: u64,
    seq: u64,
    changed: bool,
    is: Option<Fingerprint>,
    /// The file could not be found; the places tried.
    missing: Option<Vec<PathBuf>>,
    result: Result<(Arc<Playable>, SourceInfo), String>,
    /// Sections marked in the file.
    markers: Option<FileSections>,
}

struct OverviewDone {
    asset: Uuid,
    generation: u64,
    result: Result<Overview, String>,
}

enum OverviewState {
    Pending,
    Ready(Arc<Overview>),
    Failed,
}

/// Cache of prepared assets plus the worker threads that fill it.
pub struct AssetCache {
    last_loaded: Option<PathBuf>,
    states: HashMap<Uuid, AssetState>,
    /// The latest arming of each asset (see `Job::seq`).
    seqs: HashMap<Uuid, u64>,
    seq_next: u64,
    jobs: Sender<Job>,
    done: Receiver<Done>,
    generation: u64,
    rate: u32,
    /// Bytes held by prepared assets (read by the workers to size their limit).
    used: Arc<AtomicU64>,
    /// The arming the loaders work for (`generation`), so they skip jobs left from an
    /// earlier one: their results would be thrown away, and a session opened as its
    /// outputs open was otherwise looked up and decoded twice (B-054).
    current: Arc<AtomicU64>,
    /// Bytes prepared audio may occupy in all.
    limit: u64,
    /// Assets being prepared again for new In points (still playable meanwhile).
    reheading: HashSet<Uuid>,
    overviews: HashMap<Uuid, OverviewState>,
    /// When each overview was last asked for (a running count), so the least recently
    /// used go first once they pass `OVERVIEW_BUDGET`.
    overview_used: HashMap<Uuid, u64>,
    overview_clock: u64,
    /// An In point being edited (not saved yet) per asset, which gets a head too.
    draft_starts: HashMap<Uuid, u64>,
    /// The asset Cart Setup last asked about (`edit_in_memory`); the draft In points
    /// are retired when it changes.
    draft_for: Option<Uuid>,
    /// Draft In points retired when Cart Setup closed, still wanted for a short while: an
    /// OK's saved In may reach the session a moment later, and must keep its head.
    retiring: Vec<(Uuid, u64, Instant)>,
    /// The starts each re-prepare was sent for, and those that failed (no room, file
    /// unreadable) and when: not tried again for `REHEAD_RETRY`, or until they change.
    rehead_sent: HashMap<Uuid, Vec<u64>>,
    rehead_failed: HashMap<Uuid, (Vec<u64>, Instant)>,
    overview_jobs: Sender<(Uuid, PathBuf, u64)>,
    overview_done: Receiver<OverviewDone>,
    editing: Option<Editing>,
}

const WORKERS: usize = 2;

/// How long a retired draft In point keeps its head (see `AssetCache::retiring`).
const RETIRING_FOR: Duration = Duration::from_secs(10);

/// A failed re-prepare is tried again after this long (memory freed, a drive back), so
/// a saved In point never stays without its head for the rest of a show.
const REHEAD_RETRY: Duration = Duration::from_secs(30);

/// Memory the waveform overviews may hold in all. One is about 2 MB for a 3-minute file
/// (up to 4 MB), and they were kept for every file Cart Setup had shown: an 8-hour soak
/// opening it on random carts of a 187-cart session grew by about 200 MB. One dropped is
/// scanned again, in the background, the next time it is shown.
const OVERVIEW_BUDGET: usize = 64 << 20;

/// Which overviews to drop so the rest fit `budget`: the least recently used first,
/// never the most recent one (the one on screen). `entries`: (asset, last used, bytes).
fn overviews_to_drop(mut entries: Vec<(Uuid, u64, usize)>, budget: usize) -> Vec<Uuid> {
    let mut total: usize = entries.iter().map(|e| e.2).sum();
    entries.sort_by_key(|e| e.1);
    // The most recent stays whatever its size.
    entries.pop();
    let mut drop = Vec::new();
    for (id, _, bytes) in entries {
        if total <= budget {
            break;
        }
        total -= bytes;
        drop.push(id);
    }
    drop
}

/// In points (source frames) of the carts that play each asset.
fn cart_starts(project: &Project) -> HashMap<Uuid, Vec<u64>> {
    let mut m: HashMap<Uuid, Vec<u64>> = HashMap::new();
    for (_, cell) in project.carts() {
        let c = &cell.cart;
        let Some(a) = c.asset else { continue };
        // The In point, and each section's: Main's In comes round on every loop and
        // the Outro may start at any moment.
        let sections = c.sections.into_iter().flat_map(|s| {
            [
                s.intro.map(|x| x.in_frames),
                Some(s.main.in_frames),
                s.outro.map(|x| x.in_frames),
            ]
        });
        for at in c
            .trim
            .map(|t| t.in_frames)
            .into_iter()
            .chain(sections.flatten())
        {
            let v = m.entry(a).or_default();
            if at > 0 && !v.contains(&at) {
                v.push(at);
            }
        }
    }
    m
}

impl AssetCache {
    pub fn new() -> Self {
        Self::with_budget(crate::memory::audio_budget())
    }

    /// A cache whose prepared audio may occupy at most `limit` bytes; files that
    /// would not fit are refused with an error rather than exhausting memory.
    pub fn with_budget(limit: u64) -> Self {
        let used = Arc::new(AtomicU64::new(0));
        let current = Arc::new(AtomicU64::new(0));
        let (jtx, jrx) = unbounded::<Job>();
        let (dtx, drx) = unbounded::<Done>();
        for i in 0..WORKERS {
            let jrx = jrx.clone();
            let dtx = dtx.clone();
            let used = used.clone();
            let current = current.clone();
            thread::Builder::new()
                .name(format!("bubble-loader-{i}"))
                .spawn(move || {
                    for mut job in jrx {
                        if job.generation < current.load(Ordering::Relaxed) {
                            continue;
                        }
                        if let Some(l) = job.locate.take() {
                            // A panic in the lookup (the folder walk) marks the asset
                            // missing; this thread lives on.
                            let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                l.resolver
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .resolve(&l.asset)
                            }))
                            .unwrap_or(Resolution::Missing { tried: Vec::new() });
                            match found {
                                Resolution::Found { path, matched, .. } => {
                                    job.path = path;
                                    job.changed = matched == Match::Changed;
                                }
                                Resolution::Missing { tried } => {
                                    if dtx
                                        .send(Done {
                                            asset: job.asset,
                                            path: job.path,
                                            generation: job.generation,
                                            seq: job.seq,
                                            changed: false,
                                            is: None,
                                            missing: Some(tried),
                                            result: Err(String::new()),
                                            markers: None,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                            }
                        }
                        let is = (job.changed || job.unknown)
                            .then(|| bubble_project::fingerprint::fingerprint_file(&job.path).ok())
                            .flatten();
                        let free = limit.saturating_sub(used.load(Ordering::Relaxed)) + job.room;
                        // A decoder that panics on a damaged file fails that file, and this
                        // thread lives on for the rest.
                        let result = std::panic::catch_unwind(|| {
                            prepare(
                                &job.path,
                                job.rate,
                                &job.starts,
                                PrepareOptions::default(),
                                free,
                            )
                            .map_err(|e| e.to_string())
                        })
                        .unwrap_or_else(|_| Err("the file could not be decoded".to_string()));
                        let markers = std::panic::catch_unwind(|| markers::read(&job.path))
                            .ok()
                            .flatten();
                        if dtx
                            .send(Done {
                                asset: job.asset,
                                path: job.path,
                                generation: job.generation,
                                seq: job.seq,
                                changed: job.changed,
                                is,
                                missing: None,
                                result,
                                markers,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .expect("spawn loader thread");
        }
        // Overviews read whole files, so they get their own thread and never hold up
        // arming.
        let (otx, orx) = unbounded::<(Uuid, PathBuf, u64)>();
        let (odtx, odrx) = unbounded::<OverviewDone>();
        thread::Builder::new()
            .name("bubble-overview".into())
            .spawn(move || {
                for (asset, path, generation) in orx {
                    let result = std::panic::catch_unwind(|| {
                        scan_overview(&path).map_err(|e| e.to_string())
                    })
                    .unwrap_or_else(|_| Err("the file could not be decoded".to_string()));
                    if odtx
                        .send(OverviewDone {
                            asset,
                            generation,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("spawn overview thread");
        AssetCache {
            states: HashMap::new(),
            seqs: HashMap::new(),
            seq_next: 0,
            jobs: jtx,
            done: drx,
            last_loaded: None,
            generation: 0,
            rate: 0,
            used,
            current,
            limit,
            reheading: HashSet::new(),
            overviews: HashMap::new(),
            overview_used: HashMap::new(),
            overview_clock: 0,
            draft_starts: HashMap::new(),
            draft_for: None,
            retiring: Vec::new(),
            rehead_sent: HashMap::new(),
            rehead_failed: HashMap::new(),
            overview_jobs: otx,
            overview_done: odrx,
            editing: None,
        }
    }

    /// Keeps the whole of `asset` in memory (a long file being edited in Cart Setup),
    /// loaded on a thread of its own, so its auditions and scrubbing never wait for
    /// the disk; `None` lets it go. Cheap when nothing changes; call regularly.
    pub fn edit_in_memory(&mut self, asset: Option<Uuid>) {
        // Cart Setup closed or moved to another file: the In points auditioned there are
        // retired (kept a few seconds, then `refresh_heads` lets their heads go).
        if asset != self.draft_for {
            self.draft_for = asset;
            let now = Instant::now();
            self.retiring
                .extend(self.draft_starts.drain().map(|(a, s)| (a, s, now)));
        }
        if self.editing.as_ref().map(|e| e.0) == asset {
            // Take a finished load.
            if let Some((_, slot @ None, rx)) = &mut self.editing
                && let Ok(audio) = rx.try_recv()
            {
                *slot = audio;
            }
            return;
        }
        self.editing = None;
        let Some(asset) = asset else { return };
        let Some(AssetState::Ready { path, audio, .. }) = self.states.get(&asset) else {
            return;
        };
        if !audio.is_streamed() {
            return;
        }
        let (path, rate) = (path.clone(), self.rate);
        let free = self.limit.saturating_sub(self.used.load(Ordering::Relaxed));
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = thread::Builder::new()
            .name("bubble-edit-load".into())
            .spawn(move || {
                let r = std::panic::catch_unwind(|| {
                    bubble_engine::loader::load_for_engine_limited(&path, rate, free)
                });
                let audio = match r {
                    Ok(Ok((buf, _))) => Arc::try_unwrap(buf).ok().map(Playable::resident),
                    _ => None,
                };
                let _ = tx.send(audio);
            });
        if spawned.is_ok() {
            self.editing = Some((asset, None, rx));
        }
    }

    /// The whole-file copy of the asset being edited, once loaded.
    pub fn editing_audio(&self, asset: Uuid) -> Option<Arc<Playable>> {
        match &self.editing {
            Some((a, Some(audio), _)) if *a == asset => Some(audio.clone()),
            _ => None,
        }
    }

    /// (bytes held by prepared audio, bytes allowed).
    pub fn memory(&self) -> (u64, u64) {
        (self.used.load(Ordering::Relaxed), self.limit)
    }

    /// Recomputes the bytes held by prepared assets.
    fn recount(&self) {
        let bytes: u64 = self
            .states
            .values()
            .filter_map(AssetState::audio)
            .map(|b| b.bytes())
            .sum();
        self.used.store(bytes, Ordering::Relaxed);
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The last file to finish loading, to show.
    pub fn last_loaded(&self) -> Option<&Path> {
        self.last_loaded.as_deref()
    }

    /// Where an asset's file was found when it was armed, without looking at the disk.
    pub fn found_at(&self, asset: Uuid) -> Option<&Path> {
        match self.states.get(&asset)? {
            AssetState::Ready { path, .. }
            | AssetState::Loading { path }
            | AssetState::Error { path, .. } => Some(path),
            _ => None,
        }
    }

    /// Drops all prepared data and re-arms every asset at `rate`.
    /// `known` holds files already looked up off the session's lock; any others are
    /// looked up here.
    pub fn rearm_all(
        &mut self,
        project: &Project,
        project_dir: Option<&Path>,
        rate: u32,
        known: Option<&Resolved>,
    ) {
        self.generation += 1;
        self.current.store(self.generation, Ordering::Relaxed);
        self.rate = rate;
        // The prepared audio of every file is freed on a thread of its own: tens of
        // milliseconds for a big session, and this runs under the session's lock.
        let old = (
            std::mem::take(&mut self.states),
            std::mem::take(&mut self.overviews),
        );
        if old.0.len() + old.1.len() > 0 {
            let _ = thread::Builder::new()
                .name("bubble-free-audio".into())
                .spawn(move || drop(old));
        }
        self.reheading.clear();
        self.overview_used.clear();
        self.draft_starts.clear();
        self.retiring.clear();
        self.rehead_sent.clear();
        self.rehead_failed.clear();
        let starts = self.starts(project);
        // Files not looked up beforehand are looked up by the loader threads, not here:
        // this runs under the session's lock (opening outputs at a new rate held it for
        // 336 ms on a 136-file session while every file was looked up on disk).
        let paths = Resolver::new(project_dir, project);
        let resolver = Arc::new(Mutex::new(Resolver::new(project_dir, project)));
        for a in &project.assets {
            match known.and_then(|k| k.get(&a.id)) {
                Some(found) => self.arm_resolved(a, found.clone(), rate, &starts),
                None => self.arm_deferred(&resolver, &paths, a, rate, &starts),
            }
        }
        self.recount();
    }

    /// Forgets assets that have another file by now: [`Self::sync`] arms them again.
    pub fn forget(&mut self, assets: &[Uuid]) {
        let mut old = Vec::new();
        for id in assets {
            old.push((self.states.remove(id), self.overviews.remove(id)));
            self.overview_used.remove(id);
        }
        if !old.is_empty() {
            // As in [`Self::rearm_all`].
            let _ = thread::Builder::new()
                .name("bubble-free-audio".into())
                .spawn(move || drop(old));
        }
    }

    /// Arms assets the cache does not know yet and forgets ones no longer in the
    /// project (used after undo/redo and paste). The files are looked up by the loader
    /// threads, not here: this runs under the session's lock, and a trigger must not
    /// wait for the disk.
    pub fn sync(&mut self, project: &Project, project_dir: Option<&Path>) {
        if self.rate == 0 {
            return;
        }
        let ids: HashSet<Uuid> = project.assets.iter().map(|a| a.id).collect();
        self.states.retain(|id, _| ids.contains(id));
        self.seqs.retain(|id, _| ids.contains(id));
        self.overviews.retain(|id, _| ids.contains(id));
        self.overview_used.retain(|id, _| ids.contains(id));
        let starts = self.starts(project);
        let paths = Resolver::new(project_dir, project);
        let resolver = Arc::new(Mutex::new(Resolver::new(project_dir, project)));
        for a in &project.assets {
            if !self.states.contains_key(&a.id) {
                self.arm_deferred(&resolver, &paths, a, self.rate, &starts);
            }
        }
        self.recount();
    }

    /// (Re)arms one asset. Its file is looked up on a loader thread (see [`Self::sync`]),
    /// so it shows as loading until that is done.
    pub fn arm(&mut self, project: &Project, project_dir: Option<&Path>, asset: Uuid) {
        if self.rate == 0 {
            return;
        }
        self.overviews.remove(&asset);
        self.overview_used.remove(&asset);
        let Some(a) = project.asset(asset) else {
            self.states.remove(&asset);
            self.seqs.remove(&asset);
            self.recount();
            return;
        };
        let starts = self.starts(project);
        let paths = Resolver::new(project_dir, project);
        let resolver = Arc::new(Mutex::new(Resolver::new(project_dir, project)));
        self.arm_deferred(&resolver, &paths, a, self.rate, &starts);
        self.recount();
    }

    /// (Re)arms one asset whose file is already known, as just looked at by the caller
    /// off the lock (`changed`: it differs from the fingerprint the project holds).
    pub fn arm_found(&mut self, project: &Project, asset: Uuid, path: PathBuf, changed: bool) {
        self.arm_files(project, vec![(asset, path, changed)]);
    }

    /// [`Self::arm_found`] for many at once: this runs under the session's lock, so the
    /// carts are gone through once for all of them.
    pub fn arm_files(&mut self, project: &Project, files: Vec<(Uuid, PathBuf, bool)>) {
        if self.rate == 0 || files.is_empty() {
            return;
        }
        let assets: HashMap<Uuid, _> = project.assets.iter().map(|a| (a.id, a)).collect();
        let starts = self.starts(project);
        let many = files.len() > 1;
        let mut old = Vec::new();
        for (asset, path, changed) in files {
            old.push((self.states.remove(&asset), self.overviews.remove(&asset)));
            self.overview_used.remove(&asset);
            let Some(a) = assets.get(&asset) else {
                self.seqs.remove(&asset);
                continue;
            };
            let matched = if changed { Match::Changed } else { Match::Exact };
            let found = Resolution::Found {
                path,
                matched,
                via: Via::StoredPath,
            };
            self.arm_resolved(a, found, self.rate, &starts);
        }
        if many {
            // As in [`Self::rearm_all`].
            let _ = thread::Builder::new()
                .name("bubble-free-audio".into())
                .spawn(move || drop(old));
        }
        self.recount();
    }

    /// The files of these assets have been copied to these paths: a ready one is played from
    /// there from now on, and stays ready meanwhile. Any other is armed there.
    pub fn follow(&mut self, project: &Project, files: HashMap<Uuid, PathBuf>) {
        // The carts are gone through once for all of them, as in [`Self::arm_files`].
        let mut starts = self.starts(project);
        let mut arm = Vec::new();
        for (asset, path) in files {
            if matches!(self.states.get(&asset), Some(AssetState::Ready { .. })) {
                self.follow_one(asset, path, &mut starts);
            } else {
                arm.push((asset, path, false));
            }
        }
        self.arm_files(project, arm);
    }

    fn follow_one(&mut self, asset: Uuid, path: PathBuf, starts: &mut HashMap<Uuid, Vec<u64>>) {
        let Some(AssetState::Ready {
            path: at,
            audio,
            changed,
            is,
            ..
        }) = self.states.get_mut(&asset)
        else {
            return;
        };
        at.clone_from(&path);
        *changed = false;
        *is = None;
        if !audio.is_streamed() {
            return;
        }
        // The rest of a long file is read as it plays, from where it was prepared.
        let room = audio.bytes();
        let starts = starts.remove(&asset).unwrap_or_default();
        self.reheading.insert(asset);
        self.rehead_failed.remove(&asset);
        self.rehead_sent.insert(asset, starts.clone());
        let _ = self.jobs.send(Job {
            asset,
            path,
            locate: None,
            seq: self.seqs.get(&asset).copied().unwrap_or(0),
            rate: self.rate,
            starts,
            generation: self.generation,
            changed: false,
            unknown: false,
            room,
        });
    }

    /// Arms an asset again where it was found before, without looking at the disk;
    /// one not found before is looked up as [`Self::arm`] does.
    pub fn rearm_known(&mut self, project: &Project, project_dir: Option<&Path>, asset: Uuid) {
        match self.known_at(asset) {
            Some((path, changed)) => self.arm_found(project, asset, path, changed),
            None => self.arm(project, project_dir, asset),
        }
    }

    /// Where an asset's file was found, to arm it again without looking at the disk, and
    /// whether it was another than the session knows.
    fn known_at(&self, asset: Uuid) -> Option<(PathBuf, bool)> {
        match self.states.get(&asset) {
            Some(AssetState::Ready { path, changed, .. }) => Some((path.clone(), *changed)),
            Some(AssetState::Loading { path } | AssetState::Error { path, .. }) => {
                Some((path.clone(), false))
            }
            _ => None,
        }
    }

    /// Numbers a new arming of `asset`, making any earlier one still on a loader stale.
    fn next_seq(&mut self, asset: Uuid) -> u64 {
        self.seq_next += 1;
        self.seqs.insert(asset, self.seq_next);
        self.seq_next
    }

    /// Queues an asset whose file the loader thread finds first (with `resolver`).
    /// `paths` is a resolver of this thread's own, for the place shown meanwhile: the
    /// shared one may be held by a loader building its index of a folder, and this runs
    /// under the session's lock, which must not wait for that.
    fn arm_deferred(
        &mut self,
        resolver: &Arc<Mutex<Resolver>>,
        paths: &Resolver,
        a: &bubble_project::AssetRef,
        rate: u32,
        starts: &HashMap<Uuid, Vec<u64>>,
    ) {
        if rate == 0 {
            return;
        }
        self.reheading.remove(&a.id);
        // Only path arithmetic: shown until the real place is known.
        let stored = paths.stored_location(a);
        self.states
            .insert(a.id, AssetState::Loading { path: stored.clone() });
        let seq = self.next_seq(a.id);
        let _ = self.jobs.send(Job {
            asset: a.id,
            path: stored,
            locate: Some(Locate {
                asset: a.clone(),
                resolver: resolver.clone(),
            }),
            seq,
            rate,
            starts: starts.get(&a.id).cloned().unwrap_or_default(),
            generation: self.generation,
            changed: false,
            unknown: a.fingerprint.is_none(),
            room: 0,
        });
    }

    fn arm_resolved(
        &mut self,
        a: &bubble_project::AssetRef,
        found: Resolution,
        rate: u32,
        starts: &HashMap<Uuid, Vec<u64>>,
    ) {
        if rate == 0 {
            return;
        }
        self.reheading.remove(&a.id);
        // Every arming is numbered, even one that ends Missing at once, so a lookup
        // still running for an earlier one cannot overwrite it.
        let seq = self.next_seq(a.id);
        match found {
            Resolution::Found { path, matched, .. } => {
                self.states
                    .insert(a.id, AssetState::Loading { path: path.clone() });
                let _ = self.jobs.send(Job {
                    asset: a.id,
                    path,
                    locate: None,
                    seq,
                    rate,
                    starts: starts.get(&a.id).cloned().unwrap_or_default(),
                    generation: self.generation,
                    changed: matched == Match::Changed,
                    unknown: a.fingerprint.is_none(),
                    room: 0,
                });
            }
            Resolution::Missing { tried } => {
                self.states.insert(a.id, AssetState::Missing { tried });
            }
        }
    }

    /// In points that get a head: the carts' and the one being edited.
    fn starts(&self, project: &Project) -> HashMap<Uuid, Vec<u64>> {
        let mut m = cart_starts(project);
        let retiring = self.retiring.iter().map(|(a, s, _)| (a, s));
        for (asset, s) in self.draft_starts.iter().chain(retiring) {
            let v = m.entry(*asset).or_default();
            if !v.contains(s) {
                v.push(*s);
            }
        }
        m
    }

    /// Also keeps a head at `start` (source frames) of `asset`: an In point being
    /// edited in Cart Setup, so auditioning it starts at once. Only the latest such
    /// point per asset is kept; [`Self::refresh_heads`] prepares it.
    pub fn want_head(&mut self, asset: Uuid, start: u64) {
        if start > 0 {
            self.draft_starts.insert(asset, start);
        }
    }

    /// Prepares streamed assets again where a cart's In point has no pre-roll head
    /// (after a trim edit), so every saved In starts instantly, or where a head is no
    /// longer wanted (an old In point, or one auditioned in Cart Setup since closed),
    /// whose memory would otherwise stay taken until the session is reopened. The asset
    /// stays playable meanwhile. Cheap when nothing changed; call regularly.
    pub fn refresh_heads(&mut self, project: &Project) {
        if self.rate == 0 {
            return;
        }
        self.retiring.retain(|r| r.2.elapsed() < RETIRING_FOR);
        let mut wanted = self.starts(project);
        for (&asset, state) in &self.states {
            let mut starts = wanted.remove(&asset).unwrap_or_default();
            starts.sort_unstable();
            if self.reheading.contains(&asset) {
                continue;
            }
            // Failed for these same starts lately (no room, unreadable): not again every
            // frame, only once they change or `REHEAD_RETRY` has passed.
            if self
                .rehead_failed
                .get(&asset)
                .is_some_and(|(f, at)| *f == starts && at.elapsed() < REHEAD_RETRY)
            {
                continue;
            }
            let AssetState::Ready {
                path,
                audio,
                source,
                changed,
                ..
            } = state
            else {
                continue;
            };
            if !audio.is_streamed() {
                continue;
            }
            let at: Vec<usize> = starts
                .iter()
                .map(|s| engine_frame(*s, source.sample_rate, self.rate))
                .filter(|at| *at < audio.frames())
                .collect();
            let missing = at.iter().any(|a| !audio.heads().iter().any(|h| h.start == *a));
            // The file start always has a head (see `loader::prepare`).
            let extra = audio
                .heads()
                .iter()
                .any(|h| h.start != 0 && !at.contains(&h.start));
            if missing || extra {
                self.reheading.insert(asset);
                self.rehead_failed.remove(&asset);
                self.rehead_sent.insert(asset, starts.clone());
                let _ = self.jobs.send(Job {
                    asset,
                    path: path.clone(),
                    locate: None,
                    // A ready asset was numbered when it was armed; this job is for that
                    // same arming, so its result is applied and `reheading` cleared.
                    seq: self.seqs.get(&asset).copied().unwrap_or(0),
                    rate: self.rate,
                    starts,
                    generation: self.generation,
                    changed: *changed,
                    unknown: false,
                    room: audio.bytes(),
                });
            }
        }
    }

    /// Applies finished loads. Returns ids whose state changed, with the file's
    /// details and the sections marked in it.
    pub fn poll(&mut self) -> Vec<(Uuid, Option<SourceInfo>, Option<FileSections>)> {
        let mut changed = Vec::new();
        while let Ok(d) = self.done.try_recv() {
            if d.generation != self.generation || self.seqs.get(&d.asset) != Some(&d.seq) {
                continue;
            }
            if let Some(tried) = d.missing {
                self.states.insert(d.asset, AssetState::Missing { tried });
                changed.push((d.asset, None, None));
                continue;
            }
            self.last_loaded = Some(d.path.clone());
            if self.reheading.remove(&d.asset) {
                // New heads for an asset that already plays: keep the old audio if
                // this attempt failed, and do not try those same starts again.
                let sent = self.rehead_sent.remove(&d.asset);
                match (d.result, self.states.get_mut(&d.asset)) {
                    (Ok((audio, _)), Some(AssetState::Ready { audio: cur, .. })) => {
                        *cur = audio;
                    }
                    (Err(_), _) => {
                        if let Some(starts) = sent {
                            self.rehead_failed.insert(d.asset, (starts, Instant::now()));
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let state = match d.result {
                Ok((audio, source)) => {
                    changed.push((d.asset, Some(source), d.markers));
                    AssetState::Ready {
                        path: d.path,
                        audio,
                        source,
                        changed: d.changed,
                        is: d.is,
                    }
                }
                Err(message) => {
                    changed.push((d.asset, None, None));
                    AssetState::Error {
                        path: d.path,
                        message,
                    }
                }
            };
            self.states.insert(d.asset, state);
        }
        while let Ok(d) = self.overview_done.try_recv() {
            if d.generation != self.generation
                || !matches!(self.overviews.get(&d.asset), Some(OverviewState::Pending))
            {
                continue;
            }
            let state = match d.result {
                Ok(o) => OverviewState::Ready(Arc::new(o)),
                Err(_) => OverviewState::Failed,
            };
            self.overviews.insert(d.asset, state);
            self.touch_overview(d.asset);
            self.trim_overviews();
        }
        self.recount();
        changed
    }

    fn touch_overview(&mut self, asset: Uuid) {
        self.overview_clock += 1;
        self.overview_used.insert(asset, self.overview_clock);
    }

    /// Keeps the overviews within `OVERVIEW_BUDGET` (see there).
    fn trim_overviews(&mut self) {
        let overviews = &self.overviews;
        self.overview_used.retain(|id, _| overviews.contains_key(id));
        let entries: Vec<(Uuid, u64, usize)> = self
            .overviews
            .iter()
            .filter_map(|(id, s)| match s {
                OverviewState::Ready(o) => Some((
                    *id,
                    self.overview_used.get(id).copied().unwrap_or(0),
                    o.bytes(),
                )),
                _ => None,
            })
            .collect();
        for id in overviews_to_drop(entries, OVERVIEW_BUDGET) {
            self.overviews.remove(&id);
            self.overview_used.remove(&id);
        }
    }

    /// The waveform overview of a ready asset, computed on a background thread the
    /// first time it is asked for (`None` until then, or if the file cannot be read).
    pub fn overview(&mut self, asset: Uuid) -> Option<Arc<Overview>> {
        match self.overviews.get(&asset) {
            Some(OverviewState::Ready(o)) => {
                let o = o.clone();
                self.touch_overview(asset);
                return Some(o);
            }
            Some(_) => return None,
            None => {}
        }
        let Some(AssetState::Ready { path, .. }) = self.states.get(&asset) else {
            return None;
        };
        let _ = self
            .overview_jobs
            .send((asset, path.clone(), self.generation));
        self.overviews.insert(asset, OverviewState::Pending);
        None
    }

    pub fn state(&self, asset: Uuid) -> Option<&AssetState> {
        self.states.get(&asset)
    }

    pub fn pending(&self) -> usize {
        self.states
            .values()
            .filter(|s| matches!(s, AssetState::Loading { .. }))
            .count()
    }

    pub fn missing(&self) -> Vec<Uuid> {
        self.states
            .iter()
            .filter(|(_, s)| matches!(s, AssetState::Missing { .. }))
            .map(|(id, _)| *id)
            .collect()
    }
}

impl Default for AssetCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod overview_budget_tests {
    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn within_budget_nothing_is_dropped() {
        let e = vec![(id(1), 1, 10), (id(2), 2, 10)];
        assert!(overviews_to_drop(e, 20).is_empty());
    }

    #[test]
    fn the_least_recently_used_go_first() {
        let e = vec![(id(1), 5, 10), (id(2), 1, 10), (id(3), 3, 10), (id(4), 9, 10)];
        assert_eq!(overviews_to_drop(e, 20), vec![id(2), id(3)]);
    }

    #[test]
    fn the_most_recent_is_kept_even_if_alone_over_budget() {
        let e = vec![(id(1), 1, 10), (id(2), 2, 100)];
        assert_eq!(overviews_to_drop(e, 50), vec![id(1)]);
    }
}
