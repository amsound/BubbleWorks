// Bubble: a new file. When a native Mac menu bar's layout and titles may change, and which
// item a click on the bar as it was means now. Kept apart from `muda.rs`, with no native
// calls, so it can be tested without a window (the tests are in Bubble's `menu.rs`: the
// tests of a vendored crate are not run).

use std::time::{Duration, Instant};

/// How long after an open menu was first seen closed the bar may change.
pub const AFTER_CLOSING: Duration = Duration::from_millis(100);

/// Puts a change off while a menu is held open, and a moment after that. Emptying an open
/// menu would take the item from under the pointer, and the menu library frees an item that
/// macOS may still be about to press. The moment after lets a click already on its way
/// arrive while what the menu showed is still known.
#[derive(Default)]
pub struct Settle {
    closed_since: Option<Instant>,
}

impl Settle {
    /// Whether the change may be made now. If not, ask again a little later.
    pub fn may_change(&mut self, menu_open: bool, now: Instant) -> bool {
        if menu_open {
            self.closed_since = None;
            return false;
        }
        let since = *self.closed_since.get_or_insert(now);
        let ready = now.duration_since(since) >= AFTER_CLOSING;
        if ready {
            self.closed_since = None;
        }
        ready
    }

    /// The change is no longer wanted (the menu went back to what it was).
    pub fn cancel(&mut self) {
        self.closed_since = None;
    }
}

/// One menu entry in a flattened menu: each menu's contents follow it, one level deeper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row<'a> {
    pub title: &'a str,
    pub depth: usize,
    /// Can be chosen: enabled, and neither a separator nor a menu.
    pub active: bool,
}

/// Where the entry `old[index]` is in `now`: in the same place if every title is where it
/// was, else the one with the same title inside the same menus. None, and the click does
/// nothing rather than something else, if the entry is gone, is off now, or has another
/// title now (or a menu it is in has), or if rows have moved and two entries fit.
pub fn find_again(old: &[Row], index: usize, now: &[Row]) -> Option<usize> {
    let wanted = path(old, index)?;
    let same_place = |(a, b): (&Row, &Row)| a.title == b.title && a.depth == b.depth;
    if old.len() == now.len() && old.iter().zip(now).all(same_place) {
        return now[index].active.then_some(index);
    }
    let mut found = (0..now.len()).filter(|i| path(now, *i).as_ref() == Some(&wanted));
    let first = found.next()?;
    (found.next().is_none() && now[first].active).then_some(first)
}

/// The entry's title, then those of the menus it is in, innermost first.
fn path<'a>(rows: &[Row<'a>], index: usize) -> Option<Vec<&'a str>> {
    let row = rows.get(index)?;
    let mut out = vec![row.title];
    let mut depth = row.depth;
    for r in rows[..index].iter().rev() {
        if depth == 0 {
            break;
        }
        if r.depth < depth {
            depth = r.depth;
            out.push(r.title);
        }
    }
    Some(out)
}
