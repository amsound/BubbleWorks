//! The session setting "Audio files: Convert to WAV": converting files once, when
//! they are added, so opening the session needs no decoding or resampling.

use std::path::{Path, PathBuf};

use bubble_control::Conversion;
use bubble_engine::loader::{convert_to_wav, is_conversion_of, needs_wav_conversion};
use bubble_project::session::AUDIO_DIR;
use uuid::Uuid;

use super::Core;
use super::session::JobResult;

impl Core {
    /// Asks for a conversion check once nothing else is busy. `ask` offers the
    /// conversion first; otherwise it simply runs (audio just added).
    pub fn want_wav_check(&mut self, ask: bool) {
        self.wav_check = Some(self.wav_check.unwrap_or(false) || ask);
    }

    /// Runs a pending check when the session is idle (no job, open or collection).
    pub fn wav_check_when_idle(&mut self) {
        let Some(ask) = self.wav_check else { return };
        if self.job.is_some()
            || self.opening.is_some()
            || self.want_collect
            || self.cleanup.moving()
        {
            return;
        }
        self.wav_check = None;
        let (on, dir) = {
            let c = self.lock();
            (c.project().settings.convert_to_wav, c.project_dir())
        };
        if !on || dir.is_none() {
            return;
        }
        let files = self.wav_candidates();
        if files.is_empty() {
            return;
        }
        if ask {
            self.prompts.convert_offer = Some(files);
        } else {
            self.start_conversion(files);
        }
    }

    /// Assets whose files are not yet WAV at the engine rate.
    pub fn wav_candidates(&self) -> Vec<(Uuid, PathBuf)> {
        let rate = self.prefs.rate();
        self.asset_files()
            .into_iter()
            .filter(|(_, p)| needs_wav_conversion(p, rate))
            .collect()
    }

    pub fn start_conversion(&mut self, files: Vec<(Uuid, PathBuf)>) {
        let Some(dir) = self.lock().project_dir() else {
            return;
        };
        let rate = self.prefs.rate();
        // One file used by several assets (an imported session can point two at the
        // same file) is converted once, and they all take the WAV.
        let key = |p: &Path| p.to_string_lossy().to_lowercase();
        let mut groups: Vec<(Vec<Uuid>, PathBuf)> = Vec::new();
        for (asset, src) in files {
            match groups.iter_mut().find(|(_, p)| key(p) == key(&src)) {
                Some((ids, _)) => ids.push(asset),
                None => groups.push((vec![asset], src)),
            }
        }
        let files = groups;
        let n = files.len();
        // Files the session already uses, which an earlier conversion must not be
        // mistaken for; and names two files here would both want (two "Top.mp3" from
        // different folders): neither may take a file already there for its own.
        let used: std::collections::HashSet<String> =
            self.asset_files().iter().map(|(_, p)| key(p)).collect();
        let mut bases: std::collections::HashMap<String, usize> = Default::default();
        for (_, src) in &files {
            *bases.entry(wav_base(src, rate).to_lowercase()).or_default() += 1;
        }
        self.start_job(
            format!(
                "Converting {n} file{} to WAV…",
                if n == 1 { "" } else { "s" }
            ),
            move |ctl| {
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
                    let alone = bases.get(&wav_base(&src, rate).to_lowercase()) == Some(&1);
                    if alone
                        && !used.contains(&key(&made))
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
