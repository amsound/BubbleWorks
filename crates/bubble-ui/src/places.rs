//! Where tool windows open and how tall they are: the sums only, with no window or screen
//! touched, so they can be tested (`window.rs` asks the system and applies the answers).
//!
//! Everything is in logical units of the screen holding the main window, from the desktop's
//! own origin: a screen left of or above the main one has negative coordinates. A window's
//! size here is what shows of it, title bar included.

/// A rectangle: a screen's usable part, a window, a tile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// How much of this lies on `other`, in square units.
    pub fn covers(&self, other: &Area) -> f32 {
        let w = self.right().min(other.right()) - self.x.max(other.x);
        let h = self.bottom().min(other.bottom()) - self.y.max(other.y);
        w.max(0.0) * h.max(0.0)
    }

    /// The clear space between this and `other`.
    pub fn apart(&self, other: &Area) -> f32 {
        let across = (other.x - self.right()).max(self.x - other.right());
        let down = (other.y - self.bottom()).max(self.y - other.bottom());
        across.max(0.0).hypot(down.max(0.0))
    }

    /// Moved the least that puts it wholly inside `screen`. One too big for the screen
    /// keeps its top left corner on it, so its title bar can be reached.
    fn kept_on(self, screen: &Area) -> Area {
        Area {
            x: self.x.min(screen.right() - self.w).max(screen.x),
            y: self.y.min(screen.bottom() - self.h).max(screen.y),
            ..self
        }
    }
}

/// What the system adds round the inside of a window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Edges {
    /// Beyond what shows of the window, at the left, right and bottom: an invisible border
    /// of Windows' to size it by.
    pub hidden: f32,
    /// The line Windows draws round the inside.
    pub line: f32,
    /// The height of the title bar (Windows: with the line at the bottom).
    pub title: f32,
}

impl Edges {
    /// Windows' at scale `s`, from its own numbers in pixels: from the outer edge of a window
    /// to its inside at the left (`border`) and at the top (`top`), and the `line`. Not one
    /// size times the scale: the border is 8 at 100 %, 11 at 150 % and 13 at 200 %.
    #[cfg(any(windows, test))]
    pub fn windows(border: f32, top: f32, line: f32, s: f32) -> Edges {
        Edges { hidden: (border - line) / s, line: line / s, title: (top + line) / s }
    }

    /// `border` and `top` for `windows` at scale `s`, for when Windows will not say: a line
    /// near its sizes, not read from it. Part of each does not grow with the scale.
    #[cfg(any(windows, test))]
    pub fn nearly(s: f32) -> (f32, f32) {
        ((3.0 + 5.0 * s).round(), (4.0 + 27.0 * s).round())
    }

    /// What shows of a window with an inside this big.
    pub fn shown(&self, (w, h): (f32, f32)) -> (f32, f32) {
        (w + 2.0 * self.line, h + self.title)
    }

    /// What shows of a window whose `inside` is there on the desktop, from its title bar's
    /// `top` down.
    pub fn around(&self, inside: &Area, top: f32) -> Area {
        Area {
            x: inside.x - self.line,
            y: top,
            w: inside.w + 2.0 * self.line,
            h: inside.bottom() + self.line - top,
        }
    }

    /// The outer corner to ask for, for `at` to be what shows.
    pub fn outer(&self, at: &Area) -> (f32, f32) {
        (at.x - self.hidden, at.y)
    }
}

/// A side of a window without its title bar (`title`): as designed, or shorter only when
/// the usable `room` cannot hold it, and never under `least`.
pub fn side_that_fits(full: f32, least: f32, title: f32, room: f32) -> f32 {
    full.min((room - title).floor()).max(least)
}

/// Over the middle of the main window, moved only as far as keeps it on the screen.
pub fn over(main: &Area, screen: &Area, (w, h): (f32, f32)) -> Area {
    Area {
        x: main.x + (main.w - w) / 2.0,
        y: main.y + (main.h - h) / 2.0,
        w,
        h,
    }
    .kept_on(screen)
}

/// Quick edit's width (`width` in quickedit.slint, QuickEditPanel).
pub const QUICK_EDIT_W: f32 = 296.0;
/// Its height with everything showing (D-63); a little less without groups.
pub const QUICK_EDIT_H: f32 = 403.0;

/// Where quick edit opens across the main window (`width` wide) for a tile from `x`, `w`
/// wide: its left edge, and whether it is right of the tile. Left when there is no room.
pub fn quick_edit_x(x: f32, w: f32, width: f32) -> (f32, bool) {
    // The arrow's tip (12 px out from the panel) meets the tile's selection ring, which
    // stands 4 px outside the tile.
    let right = x + w + 16.0;
    if right + QUICK_EDIT_W <= width - 8.0 {
        (right, true)
    } else {
        (x - QUICK_EDIT_W - 16.0, false)
    }
}

/// Where quick edit is for `tile`, at its tallest. `wall` is where the tiles are: as wide as the
/// main window, without the page bar. Centred on the tile's middle and held inside the
/// wall, as main.slint places it.
pub fn quick_edit(tile: &Area, wall: &Area) -> Area {
    let (x, _) = quick_edit_x(tile.x - wall.x, tile.w, wall.w);
    let x = x.min(wall.w - QUICK_EDIT_W - 8.0).max(8.0);
    Area {
        x: wall.x + x,
        y: tile.y + (tile.h - QUICK_EDIT_H) / 2.0,
        w: QUICK_EDIT_W,
        h: QUICK_EDIT_H,
    }
    .kept_on(wall)
}

/// Clear space between a Speed bar and what it opens next to (the tile's selection ring
/// stands 4 out from it).
pub const GAP: f32 = 8.0;

/// Where a Speed bar opens: right against its tile, below it, or above when there is no
/// room below. Where that is off the screen, on another Speed bar (`others`) or on quick
/// edit while it is open (`quick`), the nearest place that is free; quick edit is covered
/// only when nowhere is clear of it. Always wholly on the screen, and not on its tile or on
/// another Speed bar while there is a place that is not.
///
/// A tile not on show has no place: then over the middle of the main window, or the
/// nearest place clear of the others.
pub fn speed_bar(
    (w, h): (f32, f32),
    screen: &Area,
    main: &Area,
    tile: Option<Area>,
    quick: Option<Area>,
    others: &[Area],
) -> Area {
    let middle = over(main, screen, (w, h));
    // The nearest free place always has each side against something: the tile, an edge of
    // the screen, another bar or quick edit. So trying those finds it.
    let mut xs = vec![screen.x, screen.right() - w];
    let mut ys = vec![screen.y, screen.bottom() - h];
    let mut around = |a: &Area, gap: f32| {
        xs.extend([a.x - gap - w, a.right() + gap]);
        ys.extend([a.y - gap - h, a.bottom() + gap]);
    };
    others.iter().chain(&quick).chain(&tile).for_each(|a| around(a, 0.0));
    if let Some(t) = &tile {
        around(t, GAP);
        xs.extend([t.x + (t.w - w) / 2.0, t.x, t.right() - w]);
        ys.push(t.y + (t.h - h) / 2.0);
    } else {
        xs.push(middle.x);
        ys.push(middle.y);
    }
    let places = ys.iter().flat_map(|&y| xs.iter().map(move |&x| Area { x, y, w, h }.kept_on(screen)));
    // Compared from the first number on, the least is the best.
    let score = |at: &Area| -> [i64; 7] {
        let on_bars = whole(others.iter().map(|o| at.covers(o)).sum());
        let on_quick = i64::from(quick.is_some_and(|q| whole(at.covers(&q)) > 0));
        let Some(t) = &tile else {
            let moved = (at.x - middle.x).abs() + (at.y - middle.y).abs();
            return [0, on_bars, on_quick, whole(moved), 0, 0, 0];
        };
        let aside = (at.x + at.w / 2.0 - t.x - t.w / 2.0).abs();
        let level = at.y + at.h / 2.0 - t.y - t.h / 2.0;
        [
            whole(at.covers(t)),
            on_bars,
            on_quick,
            whole((at.apart(t) - GAP).abs()),
            whole(aside),
            i64::from(level < 0.0),
            whole(level.abs()),
        ]
    };
    places.min_by_key(score).unwrap_or(middle)
}

/// In whole units, so a hair's overlap from rounding is none.
fn whole(v: f32) -> i64 {
    v.round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const TITLE: f32 = 32.0;
    /// A Speed bar with its title bar.
    const BAR: (f32, f32) = (360.0, 156.0);

    fn area(x: f32, y: f32, w: f32, h: f32) -> Area {
        Area { x, y, w, h }
    }

    fn inside(a: &Area, b: &Area) -> bool {
        a.x >= b.x - 0.01
            && a.y >= b.y - 0.01
            && a.right() <= b.right() + 0.01
            && a.bottom() <= b.bottom() + 0.01
    }

    /// Usable parts of screens: the usual sizes, and monitors left of and above the main one.
    fn screens() -> Vec<Area> {
        let mut all = Vec::new();
        for (w, h) in [
            (1280.0, 672.0),
            (1920.0, 1032.0),
            (1366.0, 728.0),
            (1470.0, 890.0),
            (1097.0, 569.0),
            (2560.0, 1392.0),
        ] {
            for (x, y) in [(0.0, 0.0), (0.0, 25.0), (-1920.0, 0.0), (300.0, -1080.0), (-2560.0, -700.0)] {
                all.push(area(x, y, w, h));
            }
        }
        all
    }

    /// The main window filling the screen, smaller in it, and partly off each side.
    fn mains(s: &Area) -> Vec<Area> {
        let (w, h) = (s.w * 0.7, s.h * 0.8);
        vec![
            *s,
            area(s.x + s.w * 0.15, s.y + s.h * 0.1, w, h),
            area(s.x - w * 0.4, s.y + 40.0, w, h),
            area(s.right() - w * 0.6, s.y + 40.0, w, h),
            area(s.x + 50.0, s.bottom() - h * 0.6, w, h),
        ]
    }

    /// The wall of tiles, and tile (`col`, `row`) of a page of `cols` × `rows`.
    fn tile_in(main: &Area, (cols, rows): (i32, i32), (col, row): (i32, i32)) -> (Area, Area) {
        let inner = area(main.x, main.y + 52.0, main.w, main.h - 52.0);
        let (w, h) = (
            (inner.w - 6.0 - 6.0 * cols as f32) / cols as f32,
            (inner.h - 56.0 - 6.0 - 6.0 * rows as f32) / rows as f32,
        );
        let tile = area(
            inner.x + 6.0 + (w + 6.0) * col as f32,
            inner.y + 6.0 + (h + 6.0) * row as f32,
            w,
            h,
        );
        (area(inner.x, inner.y + 6.0, inner.w, inner.h - 68.0), tile)
    }

    #[test]
    fn a_window_is_shorter_only_when_the_screen_cannot_hold_it() {
        let h = |full, least, room| side_that_fits(full, least, TITLE, room);
        // Tile setup.
        assert_eq!(h(652.0, 616.0, 1032.0), 652.0);
        assert_eq!(h(652.0, 616.0, 728.0), 652.0);
        assert_eq!(h(652.0, 616.0, 684.0), 652.0);
        assert_eq!(h(652.0, 616.0, 683.5), 651.0);
        assert_eq!(h(652.0, 616.0, 672.0), 640.0);
        assert_eq!(h(652.0, 616.0, 569.0), 616.0);
        // Settings: 620 with its title bar.
        assert_eq!(h(588.0, 420.0, 672.0), 588.0);
        assert_eq!(h(588.0, 420.0, 620.0), 588.0);
        assert_eq!(h(588.0, 420.0, 569.0), 537.0);
    }

    #[test]
    fn a_window_opens_over_the_main_one_and_on_its_screen() {
        for s in screens() {
            for m in mains(&s) {
                for (w, h) in [(920.0, 588.0), (860.0, 652.0), (940.0, 480.0)] {
                    let size = (w, side_that_fits(h, 420.0, TITLE, s.h) + TITLE);
                    let at = over(&m, &s, size);
                    assert!(inside(&at, &s), "{at:?} on {s:?}");
                }
            }
        }
        // In the middle when there is room.
        let s = area(-1920.0, -200.0, 1920.0, 1032.0);
        let m = area(-1800.0, -100.0, 1400.0, 800.0);
        assert_eq!(over(&m, &s, (940.0, 512.0)), area(-1570.0, 44.0, 940.0, 512.0));
        // Too big for the screen: its top left corner is on it.
        let s = area(0.0, 0.0, 900.0, 500.0);
        assert_eq!(over(&s, &s, (920.0, 684.0)), area(0.0, 0.0, 920.0, 684.0));
    }

    #[test]
    fn quick_edit_is_right_of_the_tile_or_left_without_room() {
        assert_eq!(quick_edit_x(6.0, 150.0, 1280.0), (172.0, true));
        assert_eq!(quick_edit_x(1100.0, 150.0, 1280.0), (788.0, false));
    }

    /// Every place on the screen in steps, for checking `speed_bar` against.
    fn all_places(s: &Area) -> Vec<Area> {
        const STEP: usize = 8;
        let steps = |room: f32| (0..=room as usize / STEP).map(|i| (i * STEP) as f32).chain([room]);
        steps(s.h - BAR.1)
            .flat_map(|y| steps(s.w - BAR.0).map(move |x| area(s.x + x, s.y + y, BAR.0, BAR.1)))
            .collect()
    }

    /// Opens a Speed bar for a tile, with quick edit open on it or not, and checks it against
    /// every other place on the screen.
    fn open_checked(s: &Area, page: (i32, i32), cell: (i32, i32), with_quick: bool, open: &[Area], all: &[Area]) -> Area {
        let (wall, t) = tile_in(s, page, cell);
        let quick = with_quick.then(|| quick_edit(&t, &wall));
        let at = speed_bar(BAR, s, s, Some(t), quick, open);
        let what = format!("{at:?}\ntile {cell:?} of {page:?}, {t:?}, {quick:?}\non {s:?}\nopen {open:?}");
        assert!(inside(&at, s), "off the screen: {what}");
        // Clear of the tile; of the other bars too; and of quick edit.
        let clear = |a: &Area| {
            let bars = a.covers(&t) < 0.5 && whole(open.iter().map(|o| a.covers(o)).sum()) == 0;
            [a.covers(&t) < 0.5, bars, bars && quick.is_none_or(|q| a.covers(&q) < 0.5)]
        };
        let (mine, off) = (clear(&at), |a: &Area| (a.apart(&t) - GAP).abs());
        for (n, thing) in ["its tile", "another bar", "quick edit"].iter().enumerate() {
            assert!(mine[n] || !all.iter().any(|a| clear(a)[n]), "on {thing} with a clear place free: {what}");
        }
        let nearest = all.iter().filter(|a| clear(a) == mine).map(off).fold(f32::MAX, f32::min);
        assert!(!mine[1] || off(&at) <= nearest + 1.0, "a nearer place was missed: {what}");
        // Right below the tile, or else right above, as near over its middle as the screen lets.
        let x = t.x + (t.w - BAR.0) / 2.0;
        let plain = [t.bottom() + GAP, t.y - GAP - BAR.1]
            .map(|y| Area { x: x.min(s.right() - BAR.0).max(s.x), y, ..at })
            .into_iter()
            .find(|a| inside(a, s) && clear(a)[2]);
        assert!(plain.is_none_or(|p| (at.x - p.x).abs() + (at.y - p.y).abs() < 1.0), "not {plain:?}: {what}");
        at
    }

    const PAGES: [(i32, i32); 8] = [(1, 1), (4, 1), (8, 1), (4, 2), (8, 2), (4, 4), (8, 5), (10, 8)];

    #[test]
    fn speed_bars_keep_the_rules_for_every_tile() {
        // One bar, then up to four for tiles in a row and in a column from each tile.
        for s in screens().iter().filter(|s| s.x == 0.0 && s.y == 0.0 || s.x < -2000.0 && s.w < 1300.0) {
            let all = all_places(s);
            for page in PAGES {
                for cell in (0..page.1).flat_map(|r| (0..page.0).map(move |c| (c, r))) {
                    for ((dc, dr), quick) in [((1, 0), false), ((0, 1), false), ((1, 0), true)] {
                        let mut open = Vec::new();
                        for n in 0..4 {
                            let next = ((cell.0 + dc * n) % page.0, (cell.1 + dr * n) % page.1);
                            open.push(open_checked(s, page, next, quick, &open, &all));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn two_speed_bars_never_overlap_on_a_small_screen() {
        for (w, h) in [(1280.0, 672.0), (1097.0, 569.0)] {
            let s = area(0.0, 0.0, w, h);
            let page = (8, 5);
            let cells: Vec<_> = (0..5).flat_map(|r| (0..8).map(move |c| (c, r))).collect();
            for &first in &cells {
                let place = |cell, open: &[Area]| speed_bar(BAR, &s, &s, Some(tile_in(&s, page, cell).1), None, open);
                let a = place(first, &[]);
                for &second in &cells {
                    let b = place(second, &[a]);
                    assert_eq!(whole(a.covers(&b)), 0, "tiles {first:?} and {second:?} on {s:?}");
                }
            }
        }
    }

    #[test]
    fn a_speed_bar_is_right_with_the_main_window_anywhere() {
        for s in screens() {
            for m in mains(&s) {
                for page in PAGES {
                    for cell in [(0, 0), (page.0 - 1, 0), (page.0 / 2, page.1 / 2), (page.0 - 1, page.1 - 1)] {
                        let (wall, t) = tile_in(&m, page, cell);
                        for quick in [None, Some(quick_edit(&t, &wall))] {
                            let at = speed_bar(BAR, &s, &m, Some(t), quick, &[]);
                            assert!(inside(&at, &s), "{at:?} on {s:?}");
                            if page.1 > 2 {
                                assert_eq!(whole(at.covers(&t)), 0, "{at:?} on tile {t:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_speed_bar_on_a_page_of_one_row_opens_beside_its_tile() {
        let s = area(0.0, 0.0, 1280.0, 672.0);
        for col in 0..8 {
            let (_, t) = tile_in(&s, (8, 1), (col, 0));
            let at = speed_bar(BAR, &s, &s, Some(t), None, &[]);
            assert_eq!(whole(at.covers(&t)), 0, "{col}: {at:?}");
            assert_eq!(whole(at.apart(&t) - GAP), 0, "{col}: {at:?}");
            // Level with its middle.
            assert_eq!(whole(at.y + at.h / 2.0 - t.y - t.h / 2.0), 0, "{col}: {at:?}");
        }
    }

    #[test]
    fn a_speed_bar_closed_and_opened_again_goes_back() {
        let s = area(-1920.0, -300.0, 1920.0, 1032.0);
        let all = all_places(&s);
        let mut open = Vec::new();
        for col in 2..6 {
            open.push(open_checked(&s, (8, 5), (col, 2), false, &open, &all));
        }
        let first = open.remove(0);
        assert_eq!(open_checked(&s, (8, 5), (2, 2), false, &open, &all), first);
    }

    #[test]
    fn a_speed_bar_without_its_tile_opens_over_the_main_window() {
        for s in screens().into_iter().filter(|s| s.w >= 1280.0) {
            let mut open: Vec<Area> = Vec::new();
            for _ in 0..4 {
                let at = speed_bar(BAR, &s, &s, None, None, &open);
                assert!(inside(&at, &s));
                assert!(open.iter().all(|o| at.covers(o) == 0.0));
                open.push(at);
            }
            assert_eq!(open[0], over(&s, &s, BAR));
        }
    }
}
