//! The session setting "Audio files: Convert to WAV": converting files once, when
//! they are added, so opening the session needs no decoding or resampling.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use bubble_control::Conversion;
use bubble_engine::loader::{convert_to_wav, is_conversion_of, needs_wav_conversion};
use bubble_project::Project;
use bubble_project::names::loosely;
use bubble_project::session::AUDIO_DIR;
use uuid::Uuid;

use super::Core;
use super::session::JobResult;

/// A look for files to convert that takes longer is logged, once.
const LONG_LOOK: Duration = Duration::from_secs(30);

/// What files were, or are, looked over for: the session, as it was then, its folder and the
/// engine's rate.
struct LookedFor {
    session: u64,
    project: Arc<Project>,
    dir: PathBuf,
    rate: u32,
    /// The conversion is offered first.
    ask: bool,
}

/// What a look brings: the files to convert, and all the session has.
struct Found {
    files: Vec<(Uuid, PathBuf)>,
    all: Vec<PathBuf>,
}

/// Files to convert to WAV, for [`Core::start_conversion`].
pub struct ToConvert {
    of: LookedFor,
    found: Found,
}

/// The session's files being looked over for ones to convert, on a helper thread: the disk may
/// take long to answer, or never do. Not a job: nobody is told of it, and nothing that waits
/// for jobs (a save, another session, quitting) waits for it.
pub(super) struct WavLook {
    of: LookedFor,
    /// When it is logged that it takes long; None once it was.
    pub(super) tell_at: Option<Instant>,
    /// Set when it is no longer wanted: it ends at the next file.
    stop: Arc<AtomicBool>,
    rx: Receiver<Found>,
}

impl WavLook {
    /// The helper has let go of what it shares.
    pub(super) fn ended(&self) -> bool {
        Arc::strong_count(&self.stop) == 1
    }
}

impl Drop for WavLook {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

impl Core {
    /// Asks for a conversion check once nothing else is busy. `ask` offers the
    /// conversion first; otherwise it simply runs (audio just added).
    pub fn want_wav_check(&mut self, ask: bool) {
        self.wav_check = Some(self.wav_check.unwrap_or(false) || ask);
    }

    /// Undo, Paste and the like brought back what `was` did not have: a file, or the setting itself.
    /// It may never have been looked over, or was left out as it was not there.
    pub(super) fn check_what_came_back(&mut self, was: &Project, is: &Project) {
        if !is.settings.convert_to_wav {
            return;
        }
        let had: std::collections::HashMap<_, _> =
            was.assets.iter().map(|a| (a.id, &a.path)).collect();
        let switched_on = !was.settings.convert_to_wav;
        if switched_on || is.assets.iter().any(|a| had.get(&a.id) != Some(&&a.path)) {
            self.want_wav_check(switched_on);
        }
    }

    /// Runs a pending check when the session is idle (no job, open or collection, and what
    /// they brought is in it) and is not being left, and converts what it found when it is
    /// idle again. Every frame.
    pub fn wav_check_when_idle(&mut self) {
        if self.wav_look.is_none() && self.wav_check.is_none() {
            return;
        }
        let session = self.lock().session_no();
        if let Some(look) = self.wav_look.take_if(|l| l.of.session != session) {
            // Its answer may never come: the session open now does not wait for it.
            self.want_wav_check(look.of.ask);
        }
        if let Some(look) = &mut self.wav_look
            && look.tell_at.is_some_and(|at| Instant::now() >= at)
            && !look.ended()
        {
            look.tell_at = None;
            crate::log::info(&format!(
                "looking for files to convert: not finished after {} s (a slow or missing drive?)",
                LONG_LOOK.as_secs()
            ));
        }
        if self.has_jobs()
            // Audio just copied in is still played from where it was until this is applied.
            || self.has_unapplied_work()
            || self.opening.is_some()
            || self.want_collect
            || self.looking_outside()
            || self.cleanup.moving()
            || self.leaving()
        {
            return;
        }
        // One at a time: another waits, however long the disk takes.
        if self.wav_look.is_some() {
            self.wav_looked();
        } else if let Some(ask) = self.wav_check.take() {
            self.look_for_wavs(ask);
        }
    }

    /// Starts looking for files that are not yet WAV at the engine rate.
    fn look_for_wavs(&mut self, ask: bool) {
        let (session, project, dir) = {
            let c = self.lock();
            (c.session_no(), c.project_shared(), c.project_dir())
        };
        let Some(dir) = dir.filter(|_| project.settings.convert_to_wav) else {
            return;
        };
        let rate = self.prefs.rate();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (theirs, at, stopped) = (project.clone(), dir.clone(), stop.clone());
        let repaint = self.repaint.clone();
        #[cfg(test)]
        let hold = self.wav_hold.clone();
        let started = std::thread::Builder::new()
            .name("bubble-wav-check".into())
            .spawn(move || {
                #[cfg(test)]
                hold.wait();
                let mut files = bubble_control::asset_files_of(&theirs, Some(&at));
                let all = files.iter().map(|(_, p)| p.clone()).collect();
                let mut not_opened = 0;
                files.retain(|(_, p)| {
                    !stopped.load(Relaxed)
                        && needs_wav_conversion(p, rate).unwrap_or_else(|_| {
                            not_opened += 1;
                            false
                        })
                });
                if not_opened > 0 {
                    crate::log::info(&format!(
                        "looking for files to convert: {not_opened} file{} could not be opened \
                         and {} left out",
                        if not_opened == 1 { "" } else { "s" },
                        if not_opened == 1 { "was" } else { "were" }
                    ));
                }
                let _ = tx.send(Found { files, all });
                repaint();
            });
        match started {
            Ok(_) => {
                let of = LookedFor { session, project, dir, rate, ask };
                self.wav_look = Some(WavLook { of, tell_at: Some(Instant::now() + LONG_LOOK), stop, rx });
            }
            // They play as they are; they are looked over when the session is next opened.
            Err(e) => crate::log::info(&format!("could not look for files to convert: {e}")),
        }
    }

    /// Offers or converts what [`Core::look_for_wavs`] found.
    fn wav_looked(&mut self) {
        let Some(look) = &self.wav_look else { return };
        let found = match look.rx.try_recv() {
            Ok(found) => found,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                crate::log::info("looking for files to convert ended without a result");
                self.wav_look = None;
                return;
            }
        };
        let of = LookedFor {
            project: look.of.project.clone(),
            dir: look.of.dir.clone(),
            ..look.of
        };
        self.wav_look = None;
        let files = ToConvert { of, found };
        let ask = files.of.ask;
        let Some((files, _)) = self.still_to_convert(files) else { return };
        if ask {
            self.prompts.convert_offer = Some(files);
        } else {
            self.start_conversion(files);
        }
    }

    /// Those of `files` the session still has, and the session. None if there are none, or if
    /// something is no longer as it was looked over: it is looked over again. Nothing on disk
    /// is asked.
    fn still_to_convert(&mut self, mut files: ToConvert) -> Option<(ToConvert, Arc<Project>)> {
        let (session, project, dir) = {
            let c = self.lock();
            (c.session_no(), c.project_shared(), c.project_dir())
        };
        let of = &files.of;
        // Given another file since, or copied into the session.
        let changed = |id| match (of.project.asset(id), project.asset(id)) {
            (Some(was), Some(is)) => was.path != is.path || was.pasted != is.pasted,
            _ => false,
        };
        if session != of.session
            || dir.as_ref() != Some(&of.dir)
            || self.prefs.rate() != of.rate
            || files.found.files.iter().any(|(id, _)| changed(*id))
        {
            let ask = of.ask;
            self.want_wav_check(ask);
            return None;
        }
        // (Those of tiles deleted since stay as they are.)
        files.found.files.retain(|(id, _)| project.asset(*id).is_some());
        if !project.settings.convert_to_wav || files.found.files.is_empty() {
            return None;
        }
        Some((files, project))
    }

    /// Converts `files` on a helper thread, if it is all still so in the session. Nothing on
    /// disk is asked here: a drive may have dropped out since they were looked over.
    pub fn start_conversion(&mut self, files: ToConvert) {
        let Some((ToConvert { of, found }, project)) = self.still_to_convert(files) else {
            return;
        };
        let (dir, rate, files) = (of.dir, of.rate, found.files);
        // One file used by several assets (an imported session can point two at the
        // same file) is converted once, and they all take the WAV.
        let mut groups: Vec<(Vec<Uuid>, PathBuf)> = Vec::new();
        let mut group_of: std::collections::HashMap<String, usize> = Default::default();
        for (asset, src) in files {
            let at = *group_of.entry(src.to_string_lossy().to_lowercase()).or_insert(groups.len());
            match groups.get_mut(at) {
                Some((ids, _)) => ids.push(asset),
                None => groups.push((vec![asset], src)),
            }
        }
        let files = groups;
        let n = files.len();
        self.start_job(
            format!(
                "Converting {n} file{} to WAV…",
                if n == 1 { "" } else { "s" }
            ),
            move |ctl| {
                // Files the session already uses, which an earlier conversion must not be
                // mistaken for; and names two files here would both want (two "Top.mp3" from
                // different folders): neither may take a file already there for its own.
                // (As a Mac disk tells names apart: when in doubt, the WAV is made again.)
                // Those that came since they were looked over, too, by where they should be.
                let places = bubble_project::Resolver::new(Some(&dir), &project);
                let came = project.assets.iter().map(|a| places.stored_location(a));
                let used: std::collections::HashSet<String> =
                    found.all.into_iter().chain(came).map(|p| loosely(&p.to_string_lossy())).collect();
                let mut bases: std::collections::HashMap<String, usize> = Default::default();
                for (_, src) in &files {
                    *bases.entry(loosely(&wav_base(src, rate))).or_default() += 1;
                }
                let audio = dir.join(AUDIO_DIR);
                let mut done = Vec::new();
                let mut errors = Vec::new();
                if let Err(e) = std::fs::create_dir_all(&audio) {
                    return JobResult::Failed(format!(
                        "Could not create {}:\n{e}",
                        audio.display()
                    ));
                }
                ctl.set_total(files.len() as u64);
                for (assets, src) in files {
                    // Those converted so far are kept.
                    if ctl.cancelled() {
                        break;
                    }
                    ctl.step();
                    // Converted before (Bubble closed before the session was saved with
                    // it): that file is used rather than made again as "… (2)".
                    let made = first_wav_name(&audio, &src, rate);
                    let alone = bases.get(&loosely(&wav_base(&src, rate))) == Some(&1);
                    if alone
                        && !used.contains(&loosely(&made.to_string_lossy()))
                        && let Some(from_rate) = is_conversion_of(&src, &made, rate)
                    {
                        done.extend(assets.iter().map(|&asset| Conversion {
                            asset,
                            file: made.clone(),
                            from_rate,
                            to_rate: rate,
                        }));
                        continue;
                    }
                    let dst = wav_name(&audio, &src, rate);
                    match convert_to_wav(&src, &dst, rate) {
                        Ok(info) => done.extend(assets.iter().map(|&asset| Conversion {
                            asset,
                            file: dst.clone(),
                            from_rate: info.sample_rate,
                            to_rate: rate,
                        })),
                        Err(e) => errors.push(format!("{}: {e}", src.display())),
                    }
                }
                JobResult::Converted(done, errors)
            },
        );
        if let Some(j) = &mut self.job {
            j.unasked = true;
        }
    }
}

#[cfg(test)]
impl ToConvert {
    /// `files`, as if just found in the session `core` has.
    pub(super) fn found(core: &Core, files: Vec<(Uuid, PathBuf)>) -> Self {
        let (session, project, dir) = {
            let c = core.lock();
            (c.session_no(), c.project_shared(), c.project_dir().unwrap())
        };
        let all = files.iter().map(|(_, p)| p.clone()).collect();
        let of = LookedFor { session, project, dir, rate: core.prefs.rate(), ask: false };
        ToConvert { of, found: Found { files, all } }
    }
}

/// The name the WAV made from `src` gets when nothing has it yet.
fn first_wav_name(audio: &Path, src: &Path, rate: u32) -> PathBuf {
    let n = wav_base(src, rate);
    audio.join(format!("{n}.wav"))
}

fn wav_base(src: &Path, rate: u32) -> String {
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "audio".into());
    let was_wav = src
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav") || e.eq_ignore_ascii_case("wave"));
    if was_wav {
        format!("{stem} {}k", rate / 1000)
    } else {
        stem
    }
}

/// A free name in `audio` for the WAV made from `src`: "Sting.wav" for
/// "Sting.mp3", "Sting 48k.wav" for a WAV at another rate, numbered if taken.
fn wav_name(audio: &Path, src: &Path, rate: u32) -> PathBuf {
    let base = wav_base(src, rate);
    (1u32..)
        .map(|n| {
            if n == 1 {
                audio.join(format!("{base}.wav"))
            } else {
                audio.join(format!("{base} ({n}).wav"))
            }
        })
        .find(|p| !p.exists())
        .expect("a free name")
}

#[cfg(test)]
mod tests {
    use super::wav_name;

    #[test]
    fn wav_names_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("bubble-wavname-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mp3 = dir.join("Sting.mp3");
        assert_eq!(wav_name(&dir, &mp3, 48_000), dir.join("Sting.wav"));
        std::fs::write(dir.join("Sting.wav"), b"x").unwrap();
        assert_eq!(wav_name(&dir, &mp3, 48_000), dir.join("Sting (2).wav"));
        let wav = dir.join("Bed.wav");
        assert_eq!(wav_name(&dir, &wav, 48_000), dir.join("Bed 48k.wav"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
