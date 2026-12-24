// Bubble: measurement only. With `BUBBLE_DRAW_PROFILE=1` (read once) every frame's drawing
// time is split by kind of work, and a frame that took over 16 ms is logged as one line
// through `LOG_HOOK`. Off, each timer point costs one `OnceLock` read.
//
// Timers are exclusive: a scope entered inside another (a glyph run inside a text item, an
// item inside a layer) pauses the outer one, so the kinds add up to the frame total, and
// whatever is in no scope (property evaluation, tree walking, clip and state handling,
// layer cache lookups) shows as "other".

use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

/// Where the app's log goes (the app sets it at start-up, like the winit backend's).
pub static LOG_HOOK: OnceLock<fn(&str)> = OnceLock::new();

/// Frames over this are logged.
const SLOW: Duration = Duration::from_millis(16);

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// Text layout and shaping (inside `draw_text` / `draw_text_input`, outside the glyph fill).
    Text,
    /// femtovg's `fill_glyph_run` (includes rasterising new glyphs into the atlas).
    Glyphs,
    Rect,
    Image,
    /// Decoding / rasterising an image (SVG included) and uploading it.
    Upload,
    Path,
    Shadow,
    Layer,
    /// `flush_to_output` + `submit_commands`: where femtovg's GL commands are issued.
    Flush,
    /// `present_surface` (the swap).
    Present,
}
const KINDS: usize = 10;

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("BUBBLE_DRAW_PROFILE").is_some_and(|v| v != "0" && !v.is_empty());
        femtovg::bubble_profile::ENABLED.store(on, Relaxed);
        on
    })
}

/// Shader programs compiled since the start, by every window.
pub fn programs_compiled() -> u32 {
    femtovg::bubble_profile::PROG_COMPILED.load(Relaxed)
}

struct State {
    totals: [Duration; KINDS],
    counts: [u32; KINDS],
    stack: Vec<Kind>,
    mark: Instant,
    frame_start: Option<Instant>,
    svg_uploads: u32,
    glyphs: u32,
    glyph_nanos: u64,
    uploads: u32,
    atlases: u32,
    /// `bubble_profile` counters at the start of the frame, see `snapshot`.
    snap: [u64; SNAP],
}

/// Process-wide counters that are reported as per-frame differences.
const SNAP: usize = 22;

fn snapshot() -> [u64; SNAP] {
    use femtovg::bubble_profile as p;
    let n = |c: &std::sync::atomic::AtomicU32| c.load(Relaxed) as u64;
    let t = |c: &std::sync::atomic::AtomicU64| c.load(Relaxed);
    [
        t(&p::SWASH_NANOS),
        n(&p::GLYPH_CACHE_HITS),
        n(&p::GLYPH_CACHE_MISSES),
        n(&p::PROG_COMPILED),
        t(&p::PROG_COMPILE_NANOS),
        t(&p::PROG_FINISH_NANOS),
        n(&p::PROG_BIN_HITS),
        t(&p::PROG_BIN_HIT_NANOS),
        n(&p::PROG_BIN_FAILS),
        n(&p::PROG_BIN_STORED),
        t(&p::PROG_BIN_STORE_NANOS),
        n(&p::FIRST_USE_COUNT),
        t(&p::FIRST_USE_NANOS),
        n(&p::TEX_COUNT),
        t(&p::TEX_NANOS),
        n(&p::TEXUP_COUNT),
        t(&p::TEXUP_NANOS),
        n(&p::FBO_COUNT),
        t(&p::FBO_NANOS),
        t(&p::RENDER_NANOS),
        n(&p::PREWARM_COUNT),
        t(&p::PREWARM_NANOS),
    ]
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        totals: [Duration::ZERO; KINDS],
        counts: [0; KINDS],
        stack: Vec::new(),
        mark: Instant::now(),
        frame_start: None,
        svg_uploads: 0,
        glyphs: 0,
        glyph_nanos: 0,
        uploads: 0,
        atlases: 0,
        snap: [0; SNAP],
    });
}

/// Times a kind of work until dropped. Does nothing when profiling is off.
pub(crate) struct Scope(bool);

pub(crate) fn scope(kind: Kind) -> Scope {
    if !enabled() {
        return Scope(false);
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let now = Instant::now();
        if let Some(top) = s.stack.last().copied() {
            let spent = now - s.mark;
            s.totals[top as usize] += spent;
        }
        s.stack.push(kind);
        s.counts[kind as usize] += 1;
        s.mark = now;
    });
    Scope(true)
}

impl Drop for Scope {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            let now = Instant::now();
            if let Some(top) = s.stack.pop() {
                let spent = now - s.mark;
                s.totals[top as usize] += spent;
            }
            s.mark = now;
        });
    }
}

/// An SVG was rasterised this frame (called inside the `Upload` scope).
pub(crate) fn note_svg() {
    if enabled() {
        STATE.with(|s| s.borrow_mut().svg_uploads += 1);
    }
}

/// One frame; logs when dropped (also on an early return or error).
pub(crate) struct Frame(bool);

pub(crate) fn frame() -> Frame {
    if !enabled() {
        return Frame(false);
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.totals = [Duration::ZERO; KINDS];
        s.counts = [0; KINDS];
        s.stack.clear();
        s.svg_uploads = 0;
        // Counters are process-wide totals; remember where this frame starts.
        s.glyphs = femtovg::bubble_profile::GLYPHS_RASTERISED.load(Relaxed);
        s.glyph_nanos = femtovg::bubble_profile::GLYPH_RASTER_NANOS.load(Relaxed);
        s.uploads = femtovg::bubble_profile::ATLAS_UPLOADS.load(Relaxed);
        s.atlases = femtovg::bubble_profile::ATLASES_CREATED.load(Relaxed);
        s.snap = snapshot();
        // Lines the femtovg renderer queued (GL driver capabilities, prewarm).
        if let Some(hook) = LOG_HOOK.get() {
            let lines = femtovg::bubble_profile::LOG_LINES.lock().map(|mut l| std::mem::take(&mut *l));
            for line in lines.unwrap_or_default() {
                hook(&line);
            }
        }
        let now = Instant::now();
        s.mark = now;
        s.frame_start = Some(now);
    });
    Frame(true)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

impl Drop for Frame {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        let line = STATE.with(|s| {
            let mut s = s.borrow_mut();
            let start = s.frame_start.take()?;
            let total = start.elapsed();
            if total <= SLOW {
                return None;
            }
            let t = |k: Kind| s.totals[k as usize];
            let n = |k: Kind| s.counts[k as usize];
            let glyph_nanos =
                femtovg::bubble_profile::GLYPH_RASTER_NANOS.load(Relaxed).saturating_sub(s.glyph_nanos);
            let new_glyphs =
                femtovg::bubble_profile::GLYPHS_RASTERISED.load(Relaxed).saturating_sub(s.glyphs);
            let uploads =
                femtovg::bubble_profile::ATLAS_UPLOADS.load(Relaxed).saturating_sub(s.uploads);
            let atlases =
                femtovg::bubble_profile::ATLASES_CREATED.load(Relaxed).saturating_sub(s.atlases);
            let now = snapshot();
            let d = |i: usize| now[i].saturating_sub(s.snap[i]);
            let dms = |i: usize| d(i) as f64 / 1e6;
            // Prewarm is the process total (it happens once, outside any frame).
            let text = t(Kind::Text) + t(Kind::Glyphs);
            let images = t(Kind::Image) + t(Kind::Upload);
            let accounted = text
                + t(Kind::Rect)
                + images
                + t(Kind::Path)
                + t(Kind::Shadow)
                + t(Kind::Layer)
                + t(Kind::Flush)
                + t(Kind::Present);
            Some(format!(
                "draw profile: {:.1} ms = text {:.1} ({} items, {} runs; layout {:.1}, fill {:.1} of which \
                 raster {:.1}; {} new glyphs, {} atlas uploads, {} new atlases), rects {:.1} ({}), \
                 images {:.1} ({}; {} uploaded, {} svg, upload {:.1}), paths {:.1} ({}), \
                 shadows {:.1} ({}), layers {:.1} ({}), flush {:.1} (gl render {:.1}), present {:.1}, other {:.1}; \
                 glyph cache {} hits {} misses (swash {:.1}); \
                 programs {} compiled {:.1} (+finish {:.1}), {} from binary cache {:.1}, {} cache fails, \
                 {} stored {:.1}, first use of {} programs {:.1}; prewarm {} programs {:.1} (process total); \
                 textures {} made {:.1}, {} updates {:.1}, {} framebuffers {:.1}",
                ms(total),
                ms(text),
                n(Kind::Text),
                n(Kind::Glyphs),
                ms(t(Kind::Text)),
                ms(t(Kind::Glyphs)),
                glyph_nanos as f64 / 1e6,
                new_glyphs,
                uploads,
                atlases,
                ms(t(Kind::Rect)),
                n(Kind::Rect),
                ms(images),
                n(Kind::Image),
                n(Kind::Upload),
                s.svg_uploads,
                ms(t(Kind::Upload)),
                ms(t(Kind::Path)),
                n(Kind::Path),
                ms(t(Kind::Shadow)),
                n(Kind::Shadow),
                ms(t(Kind::Layer)),
                n(Kind::Layer),
                ms(t(Kind::Flush)),
                dms(19),
                ms(t(Kind::Present)),
                ms(total.saturating_sub(accounted)),
                d(1),
                d(2),
                dms(0),
                d(3),
                dms(4),
                dms(5),
                d(6),
                dms(7),
                d(8),
                d(9),
                dms(10),
                d(11),
                dms(12),
                now[20],
                now[21] as f64 / 1e6,
                d(13),
                dms(14),
                d(15),
                dms(16),
                d(17),
                dms(18),
            ))
        });
        if let (Some(line), Some(hook)) = (line, LOG_HOOK.get()) {
            hook(&line);
        }
    }
}
