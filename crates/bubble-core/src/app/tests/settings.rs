//! Edits of the session's settings and groups that wait behind other work.

use std::sync::mpsc::channel;

use super::leaving::*;
use super::*;

#[test]
fn settings_and_groups_edited_while_a_file_is_looked_at_are_all_kept() {
    let (mut core, _dir) = core();
    let shown = now(&core);
    let ids: Vec<_> = shown.groups.iter().map(|g| g.id).collect();
    let (go, wait) = channel();
    core.prepare_gate = Some((wait, channel().0));
    core.apply(vec![Intent::Retarget(Vec::new(), shown.clone())]);
    core.apply(vec![Intent::Setting(SettingEdit::DefaultFadeOut(777))]);
    core.apply(vec![Intent::Setting(SettingEdit::StepFrom(4))]);
    core.apply(vec![Intent::Setting(SettingEdit::StepOn(true))]);
    core.apply(vec![Intent::RenameGroup(ids[0], "Beds".into())]);
    core.apply(vec![Intent::RemoveGroup(ids[1])]);
    core.apply(vec![Intent::RenameGroup(ids[2], "Stings".into())]);
    assert_eq!(*now(&core), *shown, "nothing waited");
    go.send(()).unwrap();
    frames(&mut core, true, "the edits", |c| !c.has_unapplied_work());
    let p = now(&core);
    let step = &p.settings.step_to_next;
    assert_eq!((p.settings.default_fade_out_ms, step.from, step.enabled), (777, 4, true));
    let names: Vec<_> = p.groups[..2].iter().map(|g| (g.id, g.name.as_str())).collect();
    assert_eq!(names, [(ids[0], "Beds"), (ids[2], "Stings")]);

    // A setting set to what it is, or a group no longer there, is nothing to undo.
    let steps = core.lock().undo_len();
    core.apply(vec![Intent::Setting(SettingEdit::DefaultFadeOut(777))]);
    core.apply(vec![Intent::RenameGroup(ids[1], "Gone".into()), Intent::RemoveGroup(ids[1])]);
    assert_eq!(core.lock().undo_len(), steps);
    assert_eq!(*now(&core), *p);
}
