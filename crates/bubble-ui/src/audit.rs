//! The graphics audit, a test aid: `BUBBLE_AUDIT=<folder>` runs Bubble from a clean home
//! in that folder (its own preferences, logs and autosaves; see `bubble_core::dirs`),
//! on a test session made there, drives it through a fixed script, writes timings,
//! processor use and screenshots to the folder, and quits. `scripts/graphics-audit.sh`
//! runs it on test PCs with each renderer and `scripts/audit-report.py` compares them.
//!
//! The script itself is in `app/audit_run.rs`, which can reach the app's windows.

use std::f32::consts::TAU;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bubble_project::{
    Action, AssetRef, Binding, BindingSource, ExclusiveGroup, MidiChannel, MidiMessage, Page, Project,
};
use uuid::Uuid;

/// The audit folder, when an audit is running.
pub fn folder() -> Option<PathBuf> {
    std::env::var_os("BUBBLE_AUDIT").map(PathBuf::from)
}

/// Whether this is the overnight soak (`BUBBLE_AUDIT_SCRIPT=soak`, `app/soak.rs`).
pub fn soak() -> bool {
    folder().is_some() && std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("soak")
}

/// Before anything else in `main`: a clean home for this run, and the test session to
/// open. Returns the session file.
pub fn prepare() -> Option<PathBuf> {
    let out = folder()?;
    // Results from an earlier run must not pass for this one's, should it not finish.
    let _ = std::fs::remove_file(out.join("results.json"));
    let home = out.join("home");
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::create_dir_all(home.join("config"));
    // No system volume question to answer, and the clock not chosen yet.
    // BUBBLE_AUDIT_MONO=1: Output A is the system default's channel 1 alone (mono).
    // BUBBLE_AUDIT_51=1: Output A is 5.1 on a silent 6-channel test device, and the
    // first cart's file is 5.1 with each channel at its own level.
    let prefs = if surround() {
        // SAFETY: called first thing in `main`, before any other thread exists.
        unsafe { std::env::set_var("BUBBLE_TEST_DEVICE", "6") };
        let name = bubble_engine::device::test_device().map(|d| d.0).unwrap_or_default();
        format!(
            "{{\"skip_volume_check\": true, \"outputs\": [{{\"device\": \"{name}\", \"first_channel\": 0, \"channels\": 6}}]}}"
        )
    } else if std::env::var("BUBBLE_AUDIT_MONO").as_deref() == Ok("1") {
        "{\"skip_volume_check\": true, \"outputs\": [{\"device\": \"\", \"first_channel\": 0, \"channels\": 1}]}".into()
    } else if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("places") {
        // The main window has a place saved, to see that it opens there.
        let (x, y, w, h) = crate::app::AUDIT_PLACE;
        format!("{{\"skip_volume_check\": true, \"window\": {{\"x\": {x}, \"y\": {y}, \"w\": {w}, \"h\": {h}}}}}")
    } else {
        "{\"skip_volume_check\": true}".into()
    };
    let _ = std::fs::write(home.join("config").join("preferences.json"), prefs);
    // The soak may open a session of its own (`BUBBLE_SOAK_SESSION`, a copy: it is saved
    // into) instead of the made one.
    let own = soak()
        .then(|| std::env::var_os("BUBBLE_SOAK_SESSION").map(PathBuf::from))
        .flatten();
    let session = match own {
        Some(path) => path,
        None => make_session(&out.join("Audit Session")).ok()?,
    };
    // SAFETY: called first thing in `main`, before any other thread exists.
    unsafe {
        std::env::set_var("BUBBLE_HOME", &home);
        std::env::set_var("BUBBLE_AUDIT_SESSION", &session);
    }
    Some(session)
}

/// Labels from short to too long, as real shows have them.
const LABELS: &[&str] = &[
    "GOAL!",
    "MISS!",
    "Crowd Loop 01",
    "1 IN OUT - Arabian Nights",
    "12 TOP of SHOW - Man of Constant Sorrow - Women's Football",
    "Stadium FX",
    "4 IN OUT - Happiness",
    "STOP (Fade Music Out) Button",
    "Walk-on",
    "16 CLOSER - Wildside Gil Martin - Women's Football - EDIT",
    "Applause",
    "33 SAD - The Garden",
];
const COLOURS: &[&str] = &[
    "#1F4E79", "#7A1F5C", "#2E7D32", "#C62828", "#F9A825", "#00838F", "#4E342E", "#FF7043",
];

/// Four pages of carts on short and long tones, some looping, some in a group.
fn make_session(dir: &Path) -> std::io::Result<PathBuf> {
    let _ = std::fs::remove_dir_all(dir);
    let audio = dir.join("Audio");
    std::fs::create_dir_all(&audio)?;
    // (file, seconds, pitch): long ones keep playing through a measurement.
    // (file, seconds, pitch, leading silence): long ones keep playing through a
    // measurement; `lead.wav` starts after 0.46 s of silence, for Cart Setup's Top and
    // Tail (the In line must meet the waveform's start at every zoom).
    let tones = [
        ("long-a.wav", 180.0, 220.0, 0.0),
        ("long-b.wav", 40.0, 330.0, 0.0),
        ("long-c.wav", 40.0, 440.0, 0.0),
        ("short.wav", 3.0, 660.0, 0.0),
        ("lead.wav", 110.0, 550.0, 0.46),
    ];
    let mut project = Project::new("Audit Session");
    let mut assets = Vec::new();
    for (file, secs, hz, lead) in tones {
        // The first cart's file is music-like, so Cart Setup's waveform has real
        // detail to judge (a steady tone draws as a flat band).
        if file == "long-a.wav" && surround() {
            write_51(&audio.join(file), secs)?;
        } else if file == "long-a.wav" {
            write_music(&audio.join(file), secs)?;
        } else {
            write_tone(&audio.join(file), secs, hz, lead)?;
        }
        let id = Uuid::new_v4();
        project.assets.push(AssetRef {
            id,
            path: format!("Audio/{file}"),
            absolute_hint: None,
            fingerprint: None,
            pasted: false,
            meta: None,
            extra: Default::default(),
        });
        assets.push(id);
    }
    let group = ExclusiveGroup {
        id: Uuid::new_v4(),
        name: "G1".into(),
        color: None,
        extra: Default::default(),
    };
    project.groups.push(group.clone());
    project.pages = (0..4)
        .map(|p| {
            let mut page = Page::new(format!("Page {}", p + 1), 4, 6);
            for i in 0..22u16 {
                let k = p * 22 + i as usize;
                let cart = page.ensure_cart(i / 6, i % 6);
                cart.label = LABELS[k % LABELS.len()].to_string();
                cart.color = Some(COLOURS[k % COLOURS.len()].to_string());
                cart.asset = Some(assets[k % 4]);
                cart.looping = k % 5 == 2;
                if k % 7 == 3 {
                    cart.group = Some(group.id);
                }
                // The Settings audit: the last tile plays on Output C, not set up here,
                // so Audio shows B and C as not set up (B-085).
                if p == 3 && i == 21 && std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("settings") {
                    cart.output = "C".into();
                }
            }
            if p == 0 {
                let cart = page.ensure_cart(3, 4);
                cart.label = "Lead silence".into();
                cart.asset = Some(assets[4]);
            }
            page
        })
        .collect();
    // The chips audit (B-113): every kind of tile chip on page 1, a hotkey and a MIDI
    // note on the first carts and a speed on some, so their text can be measured.
    if std::env::var("BUBBLE_AUDIT_SCRIPT").as_deref() == Ok("chips") {
        let carts: Vec<_> = project.pages[0].cells.iter().map(|c| c.cart.id).take(12).collect();
        for (k, id) in carts.into_iter().enumerate() {
            let mut bind = |source| {
                project.bindings.push(Binding {
                    id: Uuid::new_v4(),
                    source,
                    action: Action::Play,
                    targets: vec![id],
                    policy: None,
                    scope: None,
                    velocity_to_gain: false,
                    extra: Default::default(),
                })
            };
            bind(BindingSource::Key { key: format!("F{}", k + 1), modifiers: Vec::new() });
            if k % 2 == 0 {
                bind(BindingSource::Midi {
                    device: "*".into(),
                    channel: MidiChannel(None),
                    message: MidiMessage::NoteOn,
                    number: 60 + k as u8,
                    threshold: None,
                });
            }
        }
        for (k, cell) in project.pages[0].cells.iter_mut().enumerate().take(12) {
            if k % 3 == 1 {
                cell.cart.speed = 0.75;
            }
        }
    }
    let path = dir.join("Audit Session.bubble");
    bubble_project::save(&mut project, &path).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(path)
}

/// Whether the audit plays on a 5.1 output (`BUBBLE_AUDIT_51=1`).
fn surround() -> bool {
    std::env::var("BUBBLE_AUDIT_51").as_deref() == Ok("1")
}

/// A 5.1 (L R C LFE Ls Rs) 16-bit 48 kHz 1 kHz tone, each channel at its own level
/// (−6, −9, −12, −24, −15 and −18 dBFS), so a six-bar meter shows which bar is which.
fn write_51(path: &Path, secs: f32) -> std::io::Result<()> {
    const DB: [f32; 6] = [-6.0, -9.0, -12.0, -24.0, -15.0, -18.0];
    let rate = 48_000u32;
    let n = (secs * rate as f32) as u32;
    let bytes = n * 12;
    let mut b = Vec::with_capacity(68 + bytes as usize);
    b.extend(b"RIFF");
    b.extend((60 + bytes).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(40u32.to_le_bytes());
    b.extend(0xFFFEu16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE: needed past 2 channels
    b.extend(6u16.to_le_bytes());
    b.extend(rate.to_le_bytes());
    b.extend((rate * 12).to_le_bytes());
    b.extend(12u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(22u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(0x3Fu32.to_le_bytes()); // FL FR FC LFE BL BR
    b.extend(1u32.to_le_bytes()); // KSDATAFORMAT_SUBTYPE_PCM
    b.extend([0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
    b.extend(b"data");
    b.extend(bytes.to_le_bytes());
    let gains = DB.map(|d| 10f32.powf(d / 20.0));
    let fade = rate as f32 * 0.005;
    for i in 0..n {
        let env = (i as f32 / fade).min((n - i) as f32 / fade).min(1.0);
        let s = (TAU * 1000.0 * i as f32 / rate as f32).sin() * env;
        for g in gains {
            b.extend(((s * g * 32767.0) as i16).to_le_bytes());
        }
    }
    std::fs::write(path, b)
}

/// A mono 16-bit 48 kHz sine with short fades after `lead` seconds of silence (no audio
/// library needed).
fn write_tone(path: &Path, secs: f32, hz: f32, lead: f32) -> std::io::Result<()> {
    let rate = 48_000u32;
    let n = (secs * rate as f32) as u32;
    let mut b = Vec::with_capacity(44 + n as usize * 2);
    b.extend(b"RIFF");
    b.extend((36 + n * 2).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(rate.to_le_bytes());
    b.extend((rate * 2).to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend((n * 2).to_le_bytes());
    let fade = rate as f32 * 0.005;
    let start = (lead * rate as f32) as u32;
    for i in 0..n {
        let t = i as f32 / rate as f32;
        let env = if i < start {
            0.0
        } else {
            ((i - start) as f32 / fade).min((n - i) as f32 / fade).min(1.0)
        };
        let v = (TAU * hz * t).sin() * 0.2 * env;
        b.extend(((v * i16::MAX as f32) as i16).to_le_bytes());
    }
    std::fs::write(path, b)
}

/// A mono 16-bit 48 kHz WAV header for `n` samples.
fn wav_header(n: u32) -> Vec<u8> {
    let rate = 48_000u32;
    let mut b = Vec::with_capacity(44 + n as usize * 2);
    b.extend(b"RIFF");
    b.extend((36 + n * 2).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(rate.to_le_bytes());
    b.extend((rate * 2).to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend((n * 2).to_le_bytes());
    b
}

/// Music-like test audio: a kick on every beat at 120 bpm, a hi-hat on the off-beats,
/// a bass line, a pad swelling over eight bars, a quiet bridge from 16 to 22 s and a
/// loud end: transients, dense passages and quiet ones, as a real file has.
fn write_music(path: &Path, secs: f32) -> std::io::Result<()> {
    let rate = 48_000.0f32;
    let n = (secs * rate) as u32;
    let mut b = wav_header(n);
    let mut seed = 0x1234_5678u32;
    let mut noise = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    };
    let bass = [55.0f32, 55.0, 65.4, 49.0, 55.0, 73.4, 65.4, 49.0];
    for i in 0..n {
        let t = i as f32 / rate;
        let beat = t * 2.0;
        let pb = beat.fract() / 2.0; // seconds since the beat
        let kick_f = 50.0 + 90.0 * (-pb * 30.0).exp();
        let kick = (TAU * kick_f * pb).sin() * (-pb * 9.0).exp();
        let off = ((beat + 0.5).fract()) / 2.0;
        let hat = noise() * (-off * 60.0).exp() * 0.35;
        let note = bass[(beat as usize / 2) % bass.len()];
        let bass_v = (TAU * note * t).sin() * 0.35 * (0.6 + 0.4 * (-pb * 3.0).exp());
        let swell = 0.5 - 0.5 * (TAU * t / 16.0).cos();
        let pad = ((TAU * 220.0 * t).sin() + (TAU * 277.2 * t).sin() + (TAU * 329.6 * t).sin())
            * 0.08
            * swell;
        let section = if (16.0..22.0).contains(&t) {
            0.15
        } else if t > 30.0 {
            1.0
        } else {
            0.6
        };
        let fade = (t / 0.01).min((secs - t) / 0.05).min(1.0);
        let v = ((kick * 0.6 + hat + bass_v + pad) * section * fade).clamp(-1.0, 1.0) * 0.9;
        b.extend(((v * i16::MAX as f32) as i16).to_le_bytes());
    }
    std::fs::write(path, b)
}

/// Processor time used by Bubble so far (all threads).
pub fn cpu_time() -> Duration {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let z = || FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut c, mut e, mut k, mut u) = (z(), z(), z(), z());
        // SAFETY: the current process's pseudo-handle and four local FILETIMEs.
        if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) } == 0 {
            return Duration::ZERO;
        }
        let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        Duration::from_nanos((t(k) + t(u)) * 100)
    }
    #[cfg(unix)]
    {
        // SAFETY: getrusage fills the zeroed struct for this process.
        let mut r: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut r) } != 0 {
            return Duration::ZERO;
        }
        let tv = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        tv(r.ru_utime) + tv(r.ru_stime)
    }
    #[cfg(not(any(windows, unix)))]
    {
        Duration::ZERO
    }
}

/// Saves a window as a PNG (the audit's screenshots; a BMP of a large screen is tens of
/// megabytes). Returns whether it was saved.
pub fn save_png(w: &slint::Window, path: &Path) -> bool {
    let Ok(buf) = w.take_snapshot() else {
        return false;
    };
    let Ok(file) = std::fs::File::create(path) else {
        return false;
    };
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), buf.width(), buf.height());
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut bytes = Vec::with_capacity(buf.as_slice().len() * 4);
    for p in buf.as_slice() {
        bytes.extend([p.r, p.g, p.b, p.a]);
    }
    enc.write_header()
        .and_then(|mut w| w.write_image_data(&bytes))
        .is_ok()
}

/// The computer's name, for the report.
pub fn machine_name() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: gethostname writes at most `buf.len()` bytes into the buffer.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            return String::from_utf8_lossy(&buf[..end]).into_owned();
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// Processor time used by the calling thread (the interface thread, where Bubble lays
/// out and draws; audio and loading run on their own threads).
pub fn thread_cpu_time() -> Duration {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
        let z = || FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut c, mut e, mut k, mut u) = (z(), z(), z(), z());
        // SAFETY: the current thread's pseudo-handle and four local FILETIMEs.
        if unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) } == 0 {
            return Duration::ZERO;
        }
        let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        Duration::from_nanos((t(k) + t(u)) * 100)
    }
    #[cfg(unix)]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime fills the local timespec.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
            return Duration::ZERO;
        }
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }
    #[cfg(not(any(windows, unix)))]
    {
        Duration::ZERO
    }
}
