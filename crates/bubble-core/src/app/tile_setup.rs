//! What Tile setup changed in the session while it is open, for Cancel and for a session
//! coming in to take back. The window itself is the interface's.

use bubble_control::Controller;
use bubble_project::{AssetRef, Binding, Cart};
use uuid::Uuid;

use super::{AfterSave, Core, Intent, PendingAction};

/// The cart Tile setup is open for, as it was then. Replace, Learn and ✕ change the
/// session at once; everything else waits in the window for OK.
#[derive(Clone, Debug)]
pub struct TileSetup {
    /// Which opening of it this is: files on their way to the tile from there say so.
    no: u64,
    cart: Uuid,
    was: Was,
    /// Its file was replaced from there.
    replaced: bool,
    /// How far back undo goes to take that back.
    undo_mark: u64,
    bindings: Vec<Binding>,
    /// It has edits that wait for OK, or a trigger learned or cleared there.
    edited: bool,
}

/// A cart and the file it plays; none if it is not there.
type Was = Option<(Cart, Option<AssetRef>)>;

fn state(c: &Controller, cart: Uuid) -> Was {
    let p = c.project();
    p.cart(cart).map(|k| (k.clone(), k.asset.and_then(|a| p.asset(a)).cloned()))
}

impl TileSetup {
    /// Whether its file was replaced since it opened.
    pub fn replaced(&self) -> bool {
        self.replaced
    }

    /// The cart's triggers when it opened (B-108).
    pub fn bindings(&self) -> &[Binding] {
        &self.bindings
    }

    /// The file it replaced comes back.
    pub fn take_back_file(&self, c: &mut Controller) {
        if let Some((was, asset)) = &self.was {
            c.take_back_file(self.undo_mark, was, asset.as_ref());
        }
    }
}

impl Core {
    /// Tile setup was cancelled: the file it replaced comes back. Returns what is still to
    /// be done after the edits already made, those of this frame too.
    #[must_use]
    pub fn cancel_tile_setup(&mut self, s: &TileSetup) -> Option<Intent> {
        let (was, is) = {
            let mut c = self.lock();
            let was = c.project_shared();
            s.take_back_file(&mut c);
            (was, c.project_shared())
        };
        self.check_what_came_back(&was, &is);
        // One still on its way does not come: neither if it waits, nor if it is copied now.
        self.setups_cancelled.push(s.no);
        if let Some(j) = self.job.as_ref().filter(|j| j.setup() == Some(s.no)) {
            crate::log::info(&format!("cancelled with Tile setup: {}", j.label));
            j.control.import.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // Copied, and perhaps not on the tile yet: it is taken back once it is.
        let landing = self.setup_landing == Some(Some(s.no));
        landing.then(|| Intent::TakeBackFile(Box::new(s.clone())))
    }

    /// The opening of Tile setup a file for `cart` is chosen in now.
    pub(super) fn setup_of(&self, cart: Option<Uuid>) -> Option<u64> {
        let s = self.tile_setup.as_ref()?;
        (Some(s.cart) == cart).then_some(s.no)
    }

    /// Tile setup is open for `cart`.
    pub fn tile_setup_opened(&mut self, cart: Uuid) {
        self.setups += 1;
        let no = self.setups;
        let setup = {
            let c = self.lock();
            TileSetup {
                no,
                cart,
                was: state(&c, cart),
                replaced: false,
                undo_mark: c.undo_mark(),
                bindings: c.bindings_for(cart).into_iter().cloned().collect(),
                edited: false,
            }
        };
        self.tile_setup = Some(setup);
    }

    /// Whether Tile setup has edits not kept: the interface says so, every frame.
    pub fn tile_setup_edited(&mut self, edited: bool) {
        if let Some(s) = &mut self.tile_setup {
            s.edited = edited;
        }
    }

    /// Leaving the session now would lose edits nobody was asked about: Tile setup's close
    /// question comes first ([`Prompts::confirm_setup`](super::Prompts::confirm_setup)).
    pub(super) fn setup_edited(&self) -> bool {
        self.tile_setup.as_ref().is_some_and(|s| s.edited)
    }

    /// OK in Tile setup, with edits. The next session may be on its way in already: it is
    /// asked about again.
    pub fn tile_setup_kept(&mut self) {
        self.kept_while_opening |= self.opening.is_some();
    }

    /// A change of session, if it can go on now. With edits in Tile setup they are asked about
    /// first, and it goes on after the answer.
    pub(super) fn setup_first(&mut self, a: PendingAction) -> Option<PendingAction> {
        if !self.setup_edited() {
            return Some(a);
        }
        self.ask_about_setup(AfterSave::Perform(a));
        None
    }

    /// Asks about Tile setup's edits, if it has any, before `then`. False if it has none.
    pub fn ask_about_setup(&mut self, then: AfterSave) -> bool {
        if self.setup_edited() {
            crate::log::info("Tile setup has changes not kept: asked about first");
            self.prompts.confirm_setup = Some(then);
        }
        self.setup_edited()
    }

    /// After edits: notes a file replaced from Tile setup.
    pub(super) fn note_tile_setup(&mut self) {
        let Some(s) = self.tile_setup.as_ref().filter(|s| !s.replaced) else { return };
        let now = state(&self.lock(), s.cart);
        let asset = |w: &Was| w.as_ref().map(|(k, _)| k.asset);
        if now.is_none() || asset(&now) == asset(&s.was) {
            return;
        }
        // One chosen before it opened (on the wall, or there and kept with OK) stays.
        let from_here = self.setup_landing.is_none_or(|from| from == Some(s.no));
        let mark = self.lock().undo_mark();
        if let Some(s) = &mut self.tile_setup {
            if from_here {
                s.replaced = true;
            } else {
                (s.was, s.undo_mark) = (now, mark);
            }
        }
    }

    /// Another session takes the open one's place now: what Tile setup changed is taken
    /// back first, so Cancel brings the session back without it. Straight away, as edits
    /// waiting in line are for later. The interface closes the window once it sees that
    /// this has gone.
    pub(super) fn leave_tile_setup(&mut self) {
        let Some(s) = self.tile_setup.take() else { return };
        let after = self.cancel_tile_setup(&s);
        self.lock().restore_bindings(s.cart, &s.bindings);
        // The file, and a trigger cleared there, may still wait behind a disk check.
        if self.has_unapplied_work() {
            for i in after.into_iter().chain([Intent::RestoreBindings(s.cart, s.bindings)]) {
                self.wait_in_line(i);
            }
        }
    }
}
