//! What follows a save: leaving the session, or quitting, once the person has answered
//! "Save" to the question about unsaved changes. It happens only when that session's own
//! save is known to have worked and nothing has been edited since.

use std::path::{Path, PathBuf};
use std::time::Instant;

use super::{AfterCreate, Core, Intent, PendingAction, Prepared, Snapshot, Tile, WriteJob, session::Incoming};

/// Said when only the save was done of "Save, then leave": the files it waited for did
/// not come.
const NOT_FOLLOWED: &str =
    "The session was saved and stays open: some files did not come in";

/// What follows a save, once it has succeeded.
pub enum AfterSave {
    Perform(PendingAction),
    Quit,
    /// Bring these in from that tile on: dropped or pasted on an untitled session, which
    /// had to be saved first.
    Assign(Tile, Incoming),
}

/// A change waiting for a save.
pub(super) struct Following {
    /// The session it is for (see `Controller::session_no`).
    pub session: u64,
    /// Nothing any more if the wait for edits ended badly: it is saved all the same.
    what: Option<AfterSave>,
    since: Instant,
    /// Files that were to come in after a save when this took its place: they do first.
    first: Option<(Tile, Incoming)>,
    /// The save it waits for: the latest one sent to the writer for that session.
    save: Option<u64>,
    /// That save is still to be made: edits are on their way in.
    due: bool,
    /// How far the jobs had come when last looked at (see [`Core::waited_enough`]).
    progress: (u64, u64),
}

/// A session's file on its way to the disk.
pub(super) struct SaveSent {
    no: u64,
    session: u64,
    path: PathBuf,
}

impl Core {
    /// The question about unsaved changes. An earlier "Don't save" no longer holds.
    pub(super) fn ask_to_save(&mut self, a: PendingAction) {
        self.given_up = None;
        self.prompts.confirm_discard = Some(a);
    }

    /// "Don't save" was the answer: the session's unsaved work is given up, with the files
    /// it is kept in, once `a` has put another session in its place.
    pub fn leave_unsaved(&mut self, a: PendingAction, intents: &mut Vec<Intent>) {
        let given_up = {
            let c = self.lock();
            (c.session_no(), self.autosave_files(&c))
        };
        self.given_up = Some(given_up);
        self.perform(a, intents);
    }

    /// Removes those files. Not while Cancel would bring the session back, and not one
    /// the session open now keeps its own work in.
    pub(super) fn remove_given_up(&mut self) {
        let Some((session, _)) = &self.given_up else {
            return;
        };
        let (now, in_use) = {
            let c = self.lock();
            (c.session_no(), crate::autosave::place(&c, self.session_id))
        };
        if now == *session || self.can_come_back(*session) {
            return;
        }
        if let Some((_, mut files)) = self.given_up.take() {
            files.retain(|f| Some(f) != in_use.as_ref());
            self.writer.submit(WriteJob::Remove(files));
        }
    }

    /// What to do once the open session's next save has succeeded.
    pub fn follow_save(&mut self, what: AfterSave) {
        let session = self.lock().session_no();
        self.ask_again = None;
        self.given_up = None;
        let before = self.after_save.take().filter(|f| f.session == session);
        let first = before.and_then(|f| match f.what {
            Some(AfterSave::Assign(tile, files)) => Some((tile, files)),
            _ => f.first,
        });
        self.after_save = Some(Following {
            session,
            what: Some(what),
            first,
            since: Instant::now(),
            save: None,
            due: false,
            progress: (0, 0),
        });
    }

    /// "Save" was the answer to the question about unsaved changes: the session is saved,
    /// and then `what`. An untitled one goes to the Save panel first, and `what` waits for
    /// that too: a cancelled panel, or a failure on the way, forgets it. Edits still on
    /// their way in are waited for, so the save has them.
    pub fn save_first(&mut self, what: AfterSave, snap: &Snapshot, intents: &mut Vec<Intent>) {
        self.follow_save(what);
        if self.can_save() {
            self.save_or_save_as(snap, intents);
        } else {
            self.save_due();
        }
    }

    /// The untitled session has work in it: it is saved under the name and in the place
    /// chosen in the panel, and the files are added to it then.
    pub(super) fn save_then_assign(&mut self, name: String, files: AfterSave) {
        self.follow_save(files);
        if self.can_save() {
            self.begin_new_session(name, AfterCreate::SaveAs);
        } else {
            self.save_due();
        }
    }

    /// "Save" was answered and is not done yet, its panel included, or the question about
    /// quitting is to come back.
    pub fn saving_first(&self) -> bool {
        self.after_save.is_some() || matches!(self.ask_again, Some((_, AfterSave::Quit)))
    }

    pub(super) fn assign_follows(&self) -> bool {
        matches!(&self.after_save, Some(f) if matches!(f.what, Some(AfterSave::Assign(..))))
    }

    fn save_due(&mut self) {
        if let Some(f) = &mut self.after_save {
            crate::log::info("edits are still on their way in: saving once they are");
            f.due = true;
        }
    }

    fn can_save(&self) -> bool {
        !self.work_coming() && self.prompts.new_session.is_none()
    }

    /// Makes the save that waited for edits on their way in. Every frame.
    pub(super) fn save_when_ready(&mut self) {
        let Some(session) = self.after_save.as_ref().filter(|f| f.due).map(|f| f.session) else {
            return;
        };
        if self.can_come_back(session) {
            return;
        }
        let (now, named) = {
            let c = self.lock();
            (c.session_no(), c.path().is_some())
        };
        if now != session {
            // Another one was on its way in already when Save was answered.
            self.nothing_follows(session);
            self.after_save = None;
            self.dropped_with_session(session, "it was not saved");
        } else if self.can_save() || self.waited_enough() {
            if let Some(f) = &mut self.after_save {
                f.due = false;
            }
            if named {
                // At once, not in line behind what it waited for too long.
                self.apply_intents(vec![(Intent::Save, Prepared::Nothing)]);
            } else {
                self.begin_new_session(String::new(), AfterCreate::SaveAs);
            }
        }
    }

    /// Quitting does not wait for ever for edits on their way in, and nor does a save that
    /// nothing follows any more: what is there is saved. (Another change waits as long as
    /// a job runs: its progress shows, and it can be cancelled.)
    fn waited_enough(&mut self) -> bool {
        let limit = self.prepare_give_up * 2;
        // Files that keep coming in are waited for.
        let done = self.job.as_ref().map_or(0, |j| j.control.progress().0);
        let progress = (self.jobs_started, done);
        if let Some(f) = self.after_save.as_mut().filter(|f| f.progress != progress) {
            f.progress = progress;
            f.since = Instant::now();
        }
        let Some(f) = self.after_save.as_mut().filter(|f| f.since.elapsed() > limit) else {
            return false;
        };
        if self.prompts.new_session.is_some()
            || matches!(f.what, Some(AfterSave::Perform(_) | AfterSave::Assign(..)))
        {
            return false;
        }
        crate::log::info("edits still on their way in after a long wait: saving without them");
        f.what = None;
        true
    }

    /// The person chose something else: what was to be asked about again is forgotten.
    pub fn newer_choice(&mut self) {
        self.ask_again = None;
    }

    /// Nothing may follow a save of session number `session` that failed or is missing an
    /// edit: not a quit, not opening another session. A save of another session is not
    /// concerned. A save still to be made is made: that was asked for too.
    pub(super) fn nothing_follows(&mut self, session: u64) {
        for files in self.drop_what_follows(session) {
            crate::log::info("not brought in: the save it waited for did not work");
            self.not_brought(&files);
        }
    }

    /// The same without a word: the files that are not brought in for it.
    pub(super) fn drop_what_follows(&mut self, session: u64) -> Vec<Incoming> {
        let Some(f) = self.after_save.as_mut().filter(|f| f.session == session) else {
            return Vec::new();
        };
        let what = f.what.take();
        let files = match what {
            Some(AfterSave::Assign(_, files)) => Some(files),
            Some(AfterSave::Perform(PendingAction::Create(ns))) => match ns.then {
                AfterCreate::Assign(.., files) => Some(files),
                _ => None,
            },
            _ => None,
        };
        // Those that were to come first still do, if there is a save.
        let first = if f.due {
            None
        } else {
            self.after_save.take().and_then(|f| f.first).map(|(_, files)| files)
        };
        files.into_iter().chain(first).collect()
    }

    /// A save of session number `session` goes to the writer. What follows a save waits
    /// for the latest one: only that has every edit.
    pub(super) fn save_sent(&mut self, session: u64, path: &Path) {
        self.save_count += 1;
        let no = self.save_count;
        self.saves.push(SaveSent {
            no,
            session,
            path: path.to_path_buf(),
        });
        if let Some(f) = self.after_save.as_mut().filter(|f| f.session == session && !f.due)
        {
            f.save = Some(no);
        }
    }

    /// The writer is done with a session's file (they are written in the order sent).
    pub(super) fn save_done(&mut self, path: &Path, ok: bool) {
        let Some(i) = self.saves.iter().position(|s| s.path == path) else {
            return;
        };
        let sent = self.saves.remove(i);
        if !ok {
            self.nothing_follows(sent.session);
            return;
        }
        let Some(Following { session, what, first, .. }) =
            self.after_save.take_if(|f| f.save == Some(sent.no))
        else {
            return;
        };
        let now = self.lock().session_no();
        if let Some((tile, files)) = first {
            if now != session {
                self.not_brought(&files);
                return;
            }
            // Then saved again with them, and only then left.
            self.assign_to(tile, files);
            if let Some(what) = what {
                self.follow_save(what);
                self.save_due();
            }
            return;
        }
        let Some(what) = what else {
            self.hold_error(NOT_FOLLOWED, format!("{NOT_FOLLOWED}."));
            return;
        };
        let dirty = self.lock().is_dirty();
        if now != session {
            crate::log::info("saved, but another session is open by now: nothing follows");
            if let AfterSave::Assign(_, files) = &what {
                self.not_brought(files);
            }
        } else if let AfterSave::Assign(tile, files) = what {
            // Leaves nothing behind, so an edit made since does not matter.
            self.assign_to(tile, files);
        } else if dirty || self.work_coming() || self.setup_edited() {
            crate::log::info("edited again while it was being saved: to be asked about again");
            self.ask_again = Some((session, what));
        } else {
            match what {
                AfterSave::Perform(action) => {
                    let mut intents = Vec::new();
                    self.perform(action, &mut intents);
                    self.apply(intents);
                }
                AfterSave::Quit => self.quit_after_save = true,
                AfterSave::Assign(..) => {}
            }
        }
    }

    /// Asks again about a change whose save was overtaken by an edit, at a quiet moment.
    /// Anything chosen meanwhile takes its place, so it holds nothing up.
    pub(super) fn raise_again(&mut self, snap: &Snapshot, intents: &mut Vec<Intent>) {
        let Some((session, what)) = self.ask_again.take() else {
            return;
        };
        if self.lock().session_no() != session {
            return;
        }
        match what {
            AfterSave::Perform(action) => self.request(action, snap, intents),
            AfterSave::Quit => self.quit_again = true,
            AfterSave::Assign(..) => {}
        }
    }
}
