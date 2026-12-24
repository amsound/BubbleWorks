//! The shared menu model (`bubble_core::menu`) as Slint `MenuBar` data.
//!
//! macOS shows the menu natively and handles its shortcuts. Elsewhere Bubble handles
//! the shortcuts itself ([`Shortcuts`]), so they never fire while
//! a text field has the keyboard (Ctrl+C/V/X/Z stay with the field); Windows' native
//! menu shows them after a tab.

use bubble_core::menu::{Cmd, Item, Menu};
use slint::{Keys, ModelRc, VecModel};

use crate::keys;
use crate::{MenuEntryData, MenuSlot, MenuTop};

/// The title Slint gives separators inside its menu model (`i_slint_common::
/// MENU_SEPARATOR_PLACEHOLDER_TITLE`). A Slint `MenuBar` cannot choose between an item
/// and a separator per model row, so separators are items with this title.
pub const SEPARATOR: &str = "\u{E001}⸺";

/// Slots per top-level menu in `ui/main.slint` (a run of items, then a submenu).
const SLOTS: usize = 6;

/// The menus for Slint, and the command behind each entry id.
pub struct Built {
    pub tops: Vec<MenuTop>,
    pub cmds: Vec<Cmd>,
}

struct Slot {
    items: Vec<MenuEntryData>,
    sub_title: String,
    sub: Vec<MenuEntryData>,
}

pub fn build(menu: &Menu) -> Built {
    let mut cmds = Vec::new();
    let tops = menu
        .tops
        .iter()
        .map(|top| {
            let mut slots: Vec<Slot> = vec![Slot::new()];
            for it in &top.items {
                match it {
                    Item::Sub { label, items } => {
                        let sub = items.iter().map(|i| entry(i, &mut cmds, false)).collect();
                        let last = slots.last_mut().expect("a slot");
                        last.sub_title = label.clone();
                        last.sub = sub;
                        slots.push(Slot::new());
                    }
                    _ => {
                        let e = entry(it, &mut cmds, true);
                        slots.last_mut().expect("a slot").items.push(e);
                    }
                }
            }
            if slots.len() > SLOTS {
                bubble_core::log::info(&format!(
                    "menu {}: {} groups, only {SLOTS} shown",
                    top.title,
                    slots.len()
                ));
            }
            MenuTop {
                title: top.title.as_str().into(),
                slots: ModelRc::new(VecModel::from(
                    slots
                        .into_iter()
                        .take(SLOTS)
                        .map(|s| MenuSlot {
                            items: ModelRc::new(VecModel::from(s.items)),
                            sub_title: s.sub_title.into(),
                            sub: ModelRc::new(VecModel::from(s.sub)),
                        })
                        .collect::<Vec<_>>(),
                )),
            }
        })
        .collect();
    Built { tops, cmds }
}

impl Slot {
    fn new() -> Self {
        Slot {
            items: Vec::new(),
            sub_title: String::new(),
            sub: Vec::new(),
        }
    }
}

fn entry(it: &Item, cmds: &mut Vec<Cmd>, top_level: bool) -> MenuEntryData {
    match it {
        Item::Separator => MenuEntryData {
            id: -1,
            title: SEPARATOR.into(),
            enabled: false,
            ..Default::default()
        },
        // Nested submenus are not used by the model; show the name only.
        Item::Sub { label, .. } => MenuEntryData {
            id: -1,
            title: label.as_str().into(),
            enabled: false,
            ..Default::default()
        },
        Item::Action {
            label,
            cmd,
            accel,
            checked,
            enabled,
        } => {
            let id = cmds.len() as i32;
            cmds.push(cmd.clone());
            let mut title = label.clone();
            let mut shortcut = Keys::default();
            if let Some(a) = accel {
                if cfg!(target_os = "macos") && top_level {
                    shortcut = keys_for(a).unwrap_or_default();
                } else if cfg!(windows) {
                    title = format!("{title}\t{}", keys::accel_label(a));
                }
            }
            MenuEntryData {
                id,
                title: title.into(),
                enabled: *enabled,
                checkable: checked.is_some(),
                checked: checked.unwrap_or(false),
                shortcut,
            }
        }
    }
}

/// "CmdOrCtrl+Shift+S" as Slint keys (Slint's Control is ⌘ on a Mac).
fn keys_for(accel: &str) -> Option<Keys> {
    let parts: Vec<&str> = accel.split('+').collect();
    let (key, mods) = parts.split_last()?;
    let mut out: Vec<&str> = mods
        .iter()
        .map(|m| match *m {
            "CmdOrCtrl" => "Control",
            "Option" => "Alt",
            m => m,
        })
        .collect();
    let lower = key.to_ascii_lowercase();
    let k: &str = match *key {
        "Comma" => ",",
        _ => &lower,
    };
    out.push(k);
    match Keys::from_parts(out.iter().copied()) {
        Ok(k) => Some(k),
        Err(e) => {
            bubble_core::log::info(&format!("menu shortcut {accel}: {e}"));
            None
        }
    }
}

/// The keys pressed with ⌘ (with Shift too, and what they type) for the items `of` fits, on
/// or off, and for Settings… in the Mac's app menu.
pub fn mac_keys(menu: &Menu, of: impl Fn(&Cmd) -> bool) -> Vec<(bool, char)> {
    let mut keys = vec![(false, ',')];
    let mut lists: Vec<&[Item]> = menu.tops.iter().map(|t| t.items.as_slice()).collect();
    while let Some(items) = lists.pop() {
        for it in items {
            match it {
                Item::Sub { items, .. } => lists.push(items),
                Item::Action { cmd, accel: Some(a), .. } if of(cmd) => {
                    let key = a.rsplit('+').next().unwrap_or_default();
                    keys.extend(key.chars().next().map(|c| (a.contains("Shift+"), c.to_ascii_lowercase())));
                }
                _ => {}
            }
        }
    }
    keys
}

/// The menu shortcuts Bubble runs itself (all platforms but macOS).
pub struct Shortcuts {
    list: Vec<(
        bool,
        bool,
        bool,
        slint::winit_030::winit::keyboard::KeyCode,
        Cmd,
    )>,
}

impl Shortcuts {
    pub fn new(menu: &Menu) -> Self {
        fn walk(items: &[Item], out: &mut Vec<(&'static str, Cmd)>) {
            for it in items {
                match it {
                    Item::Sub { items, .. } => walk(items, out),
                    Item::Action {
                        cmd,
                        accel: Some(a),
                        enabled: true,
                        ..
                    } => out.push((a, cmd.clone())),
                    _ => {}
                }
            }
        }
        let mut found = Vec::new();
        for top in &menu.tops {
            walk(&top.items, &mut found);
        }
        let list = found
            .into_iter()
            .filter_map(|(a, cmd)| keys::parse_accel(a).map(|(c, s, alt, k)| (c, s, alt, k, cmd)))
            .collect();
        Shortcuts { list }
    }

    /// The shortcuts without the command key or Alt: (Shift, key).
    pub fn plain(&self) -> Vec<(bool, slint::winit_030::winit::keyboard::KeyCode)> {
        self.list
            .iter()
            .filter(|(c, _, a, _, _)| !c && !a)
            .map(|(_, s, _, k, _)| (*s, *k))
            .collect()
    }

    /// The command for a key press with these modifiers, if any.
    pub fn find(
        &self,
        key: slint::winit_030::winit::keyboard::KeyCode,
        m: slint::winit_030::winit::keyboard::ModifiersState,
    ) -> Option<Cmd> {
        let (c, s, a) = (keys::command(m), m.shift_key(), m.alt_key());
        self.list
            .iter()
            .find(|(cc, ss, aa, k, _)| *k == key && *cc == c && *ss == s && *aa == a)
            .map(|x| x.4.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submenus_get_their_own_slots() {
        let menu = Menu {
            tops: vec![bubble_core::menu::Top {
                title: "Session".into(),
                items: vec![
                    Item::action("A", Cmd::AddPage),
                    Item::Separator,
                    Item::sub("Mouse", vec![Item::action("T", Cmd::MouseToggle)]),
                    Item::sub(
                        "Scope",
                        vec![Item::action("G", Cmd::ScopeGlobal).check(true)],
                    ),
                    Item::action("B", Cmd::StopAll),
                ],
            }],
        };
        let b = build(&menu);
        assert_eq!(b.cmds.len(), 4);
        use slint::Model;
        let slots = &b.tops[0].slots;
        assert_eq!(slots.row_count(), 3);
        let first = slots.row_data(0).unwrap();
        assert_eq!(first.items.row_count(), 2);
        assert_eq!(first.items.row_data(1).unwrap().title, SEPARATOR);
        assert_eq!(first.sub_title, "Mouse");
        let second = slots.row_data(1).unwrap();
        assert_eq!(second.sub_title, "Scope");
        assert!(second.sub.row_data(0).unwrap().checked);
        assert_eq!(
            slots.row_data(2).unwrap().items.row_data(0).unwrap().title,
            "B"
        );
    }

    #[test]
    fn shortcuts_become_slint_keys() {
        assert!(keys_for("CmdOrCtrl+Shift+S").is_some());
        assert!(keys_for("CmdOrCtrl+Comma").is_some());
    }

    // The Mac menu bar's change of layout (vendored winit backend, B-137).
    #[cfg(any(windows, target_os = "macos"))]
    mod layout {
        use i_slint_backend_winit::menu_plan::{Row, Settle, find_again};
        use std::time::{Duration, Instant};

        #[test]
        fn waits_for_an_open_menu_and_a_moment_after() {
            let start = Instant::now();
            let at = |ms| start + Duration::from_millis(ms);
            let mut s = Settle::default();
            assert!(!s.may_change(true, at(0)));
            assert!(!s.may_change(true, at(500)));
            assert!(!s.may_change(false, at(600)), "a click may be on its way");
            // More looks do not shorten the wait.
            assert!(!s.may_change(false, at(601)));
            assert!(!s.may_change(false, at(699)));
            assert!(s.may_change(false, at(700)));
            // The next change starts again; so does a menu opened in between.
            assert!(!s.may_change(false, at(701)));
            assert!(!s.may_change(true, at(790)));
            assert!(!s.may_change(false, at(801)));
            s.cancel();
            assert!(!s.may_change(false, at(950)));
            assert!(s.may_change(false, at(1050)));
        }

        fn row(title: &str, depth: usize) -> Row<'_> {
            Row {
                title,
                depth,
                active: true,
            }
        }

        #[test]
        fn a_click_on_the_old_layout_finds_the_same_item() {
            let old = [
                row("File", 0),
                row("Backups", 1),
                row("10:00", 2),
                row("Save", 1),
                row("Edit", 0),
                row("Clear", 1),
            ];
            let mut now = vec![
                row("File", 0),
                row("Backups", 1),
                row("10:05", 2),
                row("10:00", 2),
                row("Save", 1),
                row("Edit", 0),
                row("Clear", 1),
            ];
            assert_eq!(find_again(&old, 2, &now), Some(3));
            assert_eq!(find_again(&old, 3, &now), Some(4));
            assert_eq!(find_again(&old, 5, &now), Some(6));
            assert_eq!(find_again(&old, 9, &now), None);
            // Off by now, there twice, or only in another menu: nothing rather than a guess.
            now[4].active = false;
            assert_eq!(find_again(&old, 3, &now), None);
            now[2].title = "10:00";
            assert_eq!(find_again(&old, 2, &now), None);
            now.remove(6);
            now.insert(5, row("Clear", 1));
            assert_eq!(find_again(&old, 5, &now), None);
        }

        #[test]
        fn a_click_in_a_full_backup_list_keeps_to_its_title() {
            // A new version came in and the oldest went: as many rows, each one down.
            let old = [row("Backups", 0), row("11:00", 1), row("10:00", 1), row("09:00", 1)];
            let now = [row("Backups", 0), row("12:00", 1), row("11:00", 1), row("10:00", 1)];
            assert_eq!(find_again(&old, 1, &now), Some(2));
            assert_eq!(find_again(&old, 2, &now), Some(3));
            assert_eq!(find_again(&old, 3, &now), None);
        }

        #[test]
        fn two_items_with_one_title_work_while_nothing_moves() {
            let mut rows = [row("Backups", 0), row("11:00", 1), row("11:00", 1)];
            assert_eq!(find_again(&rows, 2, &rows), Some(2));
            let old = rows.clone();
            rows[2].active = false;
            assert_eq!(find_again(&old, 2, &rows), None);
        }
    }
}
