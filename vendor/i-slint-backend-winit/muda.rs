// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

// cSpell: ignore nsapp
use super::CustomEvent;
use super::WinitWindowAdapter;
use crate::SlintEvent;
use core::pin::Pin;
use i_slint_core::api::LogicalPosition;
use i_slint_core::items::MenuEntry;
use i_slint_core::menus::MenuVTable;
use i_slint_core::properties::{PropertyDirtyHandler, PropertyTracker};
use muda::ContextMenu;
use std::rc::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

pub struct MudaAdapter {
    entries: Vec<MenuEntry>,
    tracker: Option<Pin<Box<PropertyTracker<false, MudaPropertyTracker>>>>,
    menu: Option<muda::Menu>,
    // Bubble: the menu's layout and its native items, in the order of `entries`, so a
    // change that keeps the layout updates the items in place (see `update_in_place`).
    shape: Vec<Shape>,
    handles: Vec<Handle>,
    // Bubble: the window the menu bar belongs to (Windows), to repaint its frame.
    #[allow(dead_code)]
    hwnd: isize,
    // Bubble: on a Mac, when a change may be made that has to wait for an open menu to
    // close (see `put_change_off`), and what is needed to look again.
    settle: crate::menu_plan::Settle,
    look_again: i_slint_core::timers::Timer,
    window_adapter_weak: Weak<WinitWindowAdapter>,
}

/// Bubble: how many menus of the bar are not the app's own entries: the app menu, first in
/// the bar and only on a Mac. It is never taken out of the bar or given another title once
/// it is there: macOS draws it bold by a mark it keeps in place of the menu's title.
const APP_MENUS: usize = if cfg!(target_os = "macos") { 1 } else { 0 };

/// Bubble: how soon to look again whether an open menu has closed: a little over the wait
/// after that, so that one more look is enough.
const LOOK_AGAIN: core::time::Duration =
    crate::menu_plan::AFTER_CLOSING.saturating_add(core::time::Duration::from_millis(10));

// Bubble: what makes two menus the same layout: kind, depth and shortcut of each entry.
#[derive(Clone, PartialEq, Eq)]
struct Shape {
    depth: usize,
    kind: u8,
    shortcut: String,
}

// Bubble: a native item, to update in place.
#[derive(Clone)]
enum Handle {
    None,
    Item(muda::MenuItem),
    Check(muda::CheckMenuItem),
    Icon(muda::IconMenuItem),
    Sub(muda::Submenu),
}

const KIND_SEPARATOR: u8 = 0;
const KIND_ITEM: u8 = 1;
const KIND_CHECK: u8 = 2;
const KIND_ICON: u8 = 3;
const KIND_SUB: u8 = 4;

fn entry_kind(entry: &MenuEntry) -> u8 {
    if entry.is_separator {
        KIND_SEPARATOR
    } else if entry.has_sub_menu {
        KIND_SUB
    } else if entry.checkable {
        KIND_CHECK
    } else if entry.icon.to_rgba8().is_some() {
        KIND_ICON
    } else {
        KIND_ITEM
    }
}

// Bubble: every entry of the tree in the order `generate_menu_entry` creates them.
// Bubble: at module level (it was inside `rebuild_menu`) so `update_in_place` can
// rebuild a submenu's contents too.
    fn generate_menu_entry(
        menu: vtable::VRef<'_, MenuVTable>,
        entry: &MenuEntry,
        depth: usize,
        map: &mut Vec<MenuEntry>,
        handles: &mut Vec<Handle>,
        shape: &mut Vec<Shape>,
        window_id: &str,
        muda_type: MudaType,
    ) -> Box<dyn muda::IsMenuItem> {
        let id = muda::MenuId(format!("{window_id}|{}|{}", map.len(), muda_type));
        map.push(entry.clone());
        let slot = handles.len();
        handles.push(Handle::None);
        shape.push(Shape {
            depth,
            kind: entry_kind(entry),
            shortcut: entry.shortcut.to_string(),
        });
        if entry.is_separator {
            Box::new(muda::PredefinedMenuItem::separator())
        } else if !entry.has_sub_menu {
            let accelerator = keys_to_accelerator(&entry.shortcut);

            let err_handler = |err| {
                i_slint_core::debug_log!(
                    "Warning: Could not set accelerator {} for menu item {}: {err}",
                    entry.shortcut,
                    entry.title
                )
            };

            // the top level always has a sub menu regardless of entry.has_sub_menu
            if entry.checkable {
                let check_menu = muda::CheckMenuItem::with_id(
                    id.clone(),
                    &entry.title,
                    entry.enabled,
                    entry.checked,
                    None,
                );
                check_menu.set_key_accelerator(accelerator).map_err(err_handler).ok();
                handles[slot] = Handle::Check(check_menu.clone());
                Box::new(check_menu)
            } else if let Some(rgba) = entry.icon.to_rgba8() {
                let icon = muda::Icon::from_rgba(
                    rgba.as_bytes().to_vec(),
                    rgba.width(),
                    rgba.height(),
                )
                .ok();
                let icon_menu = muda::IconMenuItem::with_id(
                    id.clone(),
                    &entry.title,
                    entry.enabled,
                    icon,
                    None,
                );
                icon_menu.set_key_accelerator(accelerator).map_err(err_handler).ok();
                handles[slot] = Handle::Icon(icon_menu.clone());
                Box::new(icon_menu)
            } else {
                let menu_item =
                    muda::MenuItem::with_id(id.clone(), &entry.title, entry.enabled, None);
                menu_item.set_key_accelerator(accelerator).map_err(err_handler).ok();
                handles[slot] = Handle::Item(menu_item.clone());
                Box::new(menu_item)
            }
        } else {
            let sub_menu = muda::Submenu::with_id(id.clone(), &entry.title, entry.enabled);
            handles[slot] = Handle::Sub(sub_menu.clone());
            if depth < 15 {
                let mut sub_entries = Default::default();
                menu.sub_menu(Some(entry), &mut sub_entries);
                for e in sub_entries {
                    sub_menu
                        .append(&*generate_menu_entry(
                            menu,
                            &e,
                            depth + 1,
                            map,
                            handles,
                            shape,
                            window_id,
                            muda_type,
                        ))
                        .unwrap();
                }
            } else {
                // infinite menu depth is possible, but we want to limit the amount of item passed to muda
                sub_menu
                    .append(&muda::MenuItem::new(
                        "<Error: Menu Depth limit reached>",
                        false,
                        None,
                    ))
                    .unwrap();
            }
            Box::new(sub_menu)
        }
    }


fn collect_entries(menu: vtable::VRef<'_, MenuVTable>, out: &mut Vec<(MenuEntry, usize)>) {
    fn walk(
        menu: vtable::VRef<'_, MenuVTable>,
        entry: MenuEntry,
        depth: usize,
        out: &mut Vec<(MenuEntry, usize)>,
    ) {
        let sub = !entry.is_separator && entry.has_sub_menu && depth < 15;
        let parent = entry.clone();
        out.push((entry, depth));
        if sub {
            let mut children = Default::default();
            menu.sub_menu(Some(&parent), &mut children);
            for c in children {
                walk(menu, c, depth + 1, out);
            }
        }
    }
    if !menu.visible() {
        return;
    }
    let mut top = Default::default();
    menu.sub_menu(None, &mut top);
    for e in top {
        walk(menu, e, 0, out);
    }
}

// Bubble: menu entries and their depths as `menu_plan` compares them.
fn rows<'a>(
    entries: impl Iterator<Item = (&'a MenuEntry, usize)>,
) -> Vec<crate::menu_plan::Row<'a>> {
    entries
        .map(|(e, depth)| crate::menu_plan::Row {
            title: e.title.as_str(),
            depth,
            active: e.enabled && !e.is_separator && !e.has_sub_menu,
        })
        .collect()
}

/// Bubble: whether a menu is held open (Mac): the main run loop is then in its
/// event-tracking mode. So it is while a window is being resized, which does no harm here.
fn menu_held_open() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSRunLoop::currentRunLoop()
            .currentMode()
            .is_some_and(|m| m.to_string() == "NSEventTrackingRunLoopMode")
    }
    #[cfg(not(target_os = "macos"))]
    false
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, strum::EnumString, strum::Display)]
pub enum MudaType {
    Menubar,
    Context,
}

static MUDA_SET_EVENT_HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Returns true when `SLINT_NO_MUDA` is set, in which case the menu bar and the context menus
/// are rendered by Slint. That's the only way to exercise these code paths on macOS and Windows.
pub fn is_disabled() -> bool {
    std::env::var_os("SLINT_NO_MUDA").is_some()
}

struct MudaPropertyTracker {
    window_adapter_weak: Weak<WinitWindowAdapter>,
}

impl PropertyDirtyHandler for MudaPropertyTracker {
    fn notify(self: Pin<&Self>) {
        let win = self.window_adapter_weak.clone();
        i_slint_core::timers::Timer::single_shot(Default::default(), move || {
            if let Some(win) = win.upgrade() {
                win.rebuild_menubar();
            }
        })
    }
}

impl MudaAdapter {
    pub fn setup(
        menubar: &vtable::VRc<MenuVTable>,
        winit_window: &Window,
        proxy: EventLoopProxy<SlintEvent>,
        window_adapter_weak: Weak<WinitWindowAdapter>,
    ) -> Self {
        install_event_handler_if_necessary(proxy);

        let tracker =
            Some(Box::pin(PropertyTracker::new_with_dirty_handler(MudaPropertyTracker {
                window_adapter_weak: window_adapter_weak.clone(),
            })));

        let mut s = Self { entries: Default::default(), tracker, menu: None, shape: Vec::new(), handles: Vec::new(), hwnd: 0, settle: Default::default(), look_again: Default::default(), window_adapter_weak };
        s.rebuild_menu(Some(winit_window), Some(menubar), MudaType::Menubar);
        s
    }

    pub fn show_context_menu(
        context_menu: &vtable::VRc<MenuVTable>,
        winit_window: &Window,
        position: LogicalPosition,
        proxy: EventLoopProxy<SlintEvent>,
    ) -> Option<Self> {
        install_event_handler_if_necessary(proxy);

        let mut s = Self { entries: Default::default(), tracker: None, menu: None, shape: Vec::new(), handles: Vec::new(), hwnd: 0, settle: Default::default(), look_again: Default::default(), window_adapter_weak: Weak::new() };
        s.rebuild_menu(Some(winit_window), Some(context_menu), MudaType::Context);

        match winit_window.window_handle().ok()?.as_raw() {
            #[cfg(target_os = "windows")]
            RawWindowHandle::Win32(handle) => {
                let position = i_slint_core::api::WindowPosition::Logical(position);
                let position = crate::winitwindowadapter::position_to_winit(&position);
                unsafe {
                    s.menu
                        .as_ref()
                        .expect("context menus should always have a menu")
                        .show_context_menu_for_hwnd(handle.hwnd.get(), Some(position));
                }
                Some(s)
            }
            #[cfg(target_os = "macos")]
            RawWindowHandle::AppKit(handle) => {
                // muda assumes a non-flipped NSView and flips Y internally. But winit's view
                // has isFlipped=true, so we pre-flip Y to compensate.
                let h =
                    winit_window.inner_size().to_logical::<f64>(winit_window.scale_factor()).height;
                let position = Some(winit::dpi::Position::Logical(
                    winit::dpi::LogicalPosition::new(position.x as f64, h - position.y as f64),
                ));
                unsafe {
                    s.menu
                        .as_ref()
                        .expect("context menus should always have a menu")
                        .show_context_menu_for_nsview(handle.ns_view.as_ptr(), position)
                };
                Some(s)
            }
            _ => None,
        }
    }

    // Bubble: without a window only for `MenuBarAlone`, here and in what this calls.
    pub fn rebuild_menu(
        &mut self,
        winit_window: Option<&Window>,
        menu_tree: Option<&vtable::VRc<MenuVTable>>,
        muda_type: MudaType,
    ) {
        if self.update_in_place(winit_window, menu_tree, muda_type) {
            return;
        }
        let must_set_window_redraw =
            winit_window.filter(|w| cfg!(windows) && w.is_visible() == Some(true));
        if let Some(winit_window) = must_set_window_redraw {
            win32_set_window_redraw(winit_window, false);
        }

        // clear the menu
        self.entries.clear();
        self.shape.clear();
        self.handles.clear();

        if let Some(menu_tree) = menu_tree {
            let mut build_menu = || {
                let mut menu_entries = Default::default();
                if vtable::VRc::borrow(menu_tree).visible() {
                    vtable::VRc::borrow(menu_tree).sub_menu(None, &mut menu_entries);
                }

                if menu_entries.is_empty() && muda_type == MudaType::Menubar {
                    self.menu = None;
                } else if let Some(menu) = self.menu.as_ref() {
                    // Bubble: all but the app menu on a Mac (see `APP_MENUS`).
                    while menu.remove_at(APP_MENUS).is_some() {}
                } else {
                    self.menu = Some(muda::Menu::new());

                    if muda_type == MudaType::Menubar
                        && let Some(menu) = self.menu.as_ref()
                    {
                        #[cfg(target_os = "windows")]
                        if let Some(winit_window) = winit_window
                            && let RawWindowHandle::Win32(handle) =
                                winit_window.window_handle().unwrap().as_raw()
                        {
                            let theme = match winit_window.theme() {
                                Some(winit::window::Theme::Dark) => muda::MenuTheme::Dark,
                                Some(winit::window::Theme::Light) => muda::MenuTheme::Light,
                                None => muda::MenuTheme::Auto,
                            };
                            // Bubble: the app's own choice of theme, if it made one.
                            let theme = app_menu_bar_theme().unwrap_or(theme);
                            unsafe {
                                menu.init_for_hwnd_with_theme(handle.hwnd.get(), theme).unwrap()
                            };
                            // Bubble: attaching a menu bar changes the window's frame;
                            // tell Windows so, or a window drawn through Direct3D 12
                            // showed a black bar until it was resized.
                            self.hwnd = handle.hwnd.get();
                            win32_refresh_frame(self.hwnd);
                        }

                        #[cfg(target_os = "macos")]
                        {
                            menu.init_for_nsapp();
                            // Until we have menu roles, always create an app menu on macOS.
                            // Bubble: here, once, rather than at every rebuild.
                            create_default_app_menu(menu).unwrap();
                        }
                    }
                }

                let window_id = winit_window.map_or(0, |w| u64::from(w.id())).to_string();
                if let Some(menu) = self.menu.as_ref() {
                    for (i, e) in menu_entries.into_iter().enumerate() {
                        let item = generate_menu_entry(
                            vtable::VRc::borrow(menu_tree),
                            &e,
                            0,
                            &mut self.entries,
                            &mut self.handles,
                            &mut self.shape,
                            &window_id,
                            muda_type,
                        );
                        // Bubble: on a Mac by position, before any menu the app added to the
                        // native bar itself (Bubble's Window menu, which stays last).
                        if cfg!(target_os = "macos") && muda_type == MudaType::Menubar {
                            menu.insert(&*item, APP_MENUS + i).unwrap();
                        } else {
                            menu.append(&*item).unwrap();
                        }
                    }
                }
            };

            if let Some(tracker) = self.tracker.as_ref() {
                tracker.as_ref().evaluate(build_menu);
            } else {
                build_menu()
            }
        }

        if let Some(winit_window) = must_set_window_redraw {
            win32_set_window_redraw(winit_window, true);
        }
    }

    /// Bubble: when the menu bar keeps its layout (the same entries, kinds, depths and
    /// shortcuts in the same order), set each native item's text, enabled and checked
    /// state in place and return true. Rebuilding throws the native menu away and, on
    /// Windows, turns drawing off for the whole window while it does (WM_SETREDRAW),
    /// which flashed the window when it is drawn through Direct3D 12; Bubble changes
    /// which items are enabled on every Edit toggle and page change. On a Mac it made the
    /// app's name flicker between bold and normal weight, and pulled away an open menu.
    fn update_in_place(
        &mut self,
        winit_window: Option<&Window>,
        menu_tree: Option<&vtable::VRc<MenuVTable>>,
        muda_type: MudaType,
    ) -> bool {
        if muda_type != MudaType::Menubar
            || self.menu.is_none()
            || self.shape.is_empty()
        {
            return false;
        }
        let Some(menu_tree) = menu_tree else { return false };
        let mut flat = Vec::new();
        {
            let mut collect = || {
                flat.clear();
                collect_entries(vtable::VRc::borrow(menu_tree), &mut flat);
            };
            if let Some(tracker) = self.tracker.as_ref() {
                tracker.as_ref().evaluate(collect);
            } else {
                collect();
            }
        }
        let new_layout = flat.len() != self.shape.len()
            || flat.iter().zip(&self.shape).any(|((e, depth), s)| {
                s.depth != *depth || s.kind != entry_kind(e) || s.shortcut != e.shortcut.to_string()
            });
        // On a Mac a new title waits as a new layout does: with a full list of backups every
        // title moves down a row when a new one comes in, under the pointer in an open menu.
        if cfg!(target_os = "macos") {
            let new_title =
                || flat.iter().zip(&self.entries).any(|((e, _), old)| e.title != old.title);
            if !new_layout && !new_title() {
                self.settle.cancel();
            } else if self.put_change_off() {
                return true;
            }
        }
        if new_layout {
            return self.refill_submenus(winit_window, menu_tree, muda_type, &flat);
        }
        // Compared with the native item, not the previous entry: muda flips a check
        // item's mark itself when it is clicked, and the app may leave its state as it
        // was (a refused command, the grid size already chosen).
        for ((entry, _), (old, handle)) in flat.iter().zip(self.entries.iter().zip(&self.handles)) {
            let text = old.title != entry.title;
            macro_rules! sync {
                ($i:expr) => {{
                    if text {
                        $i.set_text(&entry.title);
                    }
                    if $i.is_enabled() != entry.enabled {
                        $i.set_enabled(entry.enabled);
                    }
                }};
            }
            match handle {
                Handle::None => {}
                Handle::Item(i) => sync!(i),
                Handle::Check(i) => {
                    sync!(i);
                    if i.is_checked() != entry.checked {
                        i.set_checked(entry.checked);
                    }
                }
                // An item's icon is not compared: Bubble's menus have none.
                Handle::Icon(i) => sync!(i),
                Handle::Sub(i) => sync!(i),
            }
        }
        self.entries = flat.into_iter().map(|(e, _)| e).collect();
        // muda redraws the bar only for top-level changes: repaint it once here.
        win32_draw_menu_bar(self.hwnd);
        true
    }

    /// Bubble: on a Mac, whether a new layout or title must wait: while a menu is held open
    /// (Slint's timers run then too) and a moment after, see `menu_plan::Settle`. The whole
    /// bar stays as it is meanwhile, and `invoke` finds what a click on it means now.
    fn put_change_off(&mut self) -> bool {
        if self.settle.may_change(menu_held_open(), std::time::Instant::now()) {
            return false;
        }
        let win = self.window_adapter_weak.clone();
        self.look_again.start(i_slint_core::timers::TimerMode::SingleShot, LOOK_AGAIN, move || {
            if let Some(win) = win.upgrade() {
                win.rebuild_menubar();
            }
        });
        true
    }

    /// Bubble: when only what is inside the menus changed (a submenu gained or lost
    /// items: the backup list, Open Recent, a page's unusual grid size), and the menu
    /// bar's own entries are the same kinds in the same order, empty each top-level
    /// menu and fill it again. Its contents are not drawn until it opens, so drawing
    /// need not be turned off for the window (which flashed it; see `update_in_place`).
    fn refill_submenus(
        &mut self,
        winit_window: Option<&Window>,
        menu_tree: &vtable::VRc<MenuVTable>,
        muda_type: MudaType,
        flat: &[(MenuEntry, usize)],
    ) -> bool {
        let top_now: Vec<u8> =
            flat.iter().filter(|(_, d)| *d == 0).map(|(e, _)| entry_kind(e)).collect();
        let top_before: Vec<u8> =
            self.shape.iter().filter(|s| s.depth == 0).map(|s| s.kind).collect();
        if top_now != top_before || top_now.iter().any(|k| *k != KIND_SUB) {
            return false;
        }
        let tops: Vec<(MenuEntry, muda::Submenu)> = self
            .entries
            .iter()
            .zip(&self.handles)
            .zip(&self.shape)
            .filter(|(_, s)| s.depth == 0)
            .filter_map(|((e, h), _)| match h {
                Handle::Sub(m) => Some((e.clone(), m.clone())),
                _ => None,
            })
            .collect();
        let new_tops: Vec<MenuEntry> =
            flat.iter().filter(|(_, d)| *d == 0).map(|(e, _)| e.clone()).collect();
        if tops.len() != new_tops.len() {
            return false;
        }
        let window_id = winit_window.map_or(0, |w| u64::from(w.id())).to_string();
        let mut entries = Vec::new();
        let mut handles = Vec::new();
        let mut shape = Vec::new();
        let mut fill = || {
            for ((_, sub), entry) in tops.iter().zip(&new_tops) {
                while sub.remove_at(0).is_some() {}
                if entry.title.as_str() != sub.text() {
                    sub.set_text(&entry.title);
                }
                if sub.is_enabled() != entry.enabled {
                    sub.set_enabled(entry.enabled);
                }
                entries.push(entry.clone());
                handles.push(Handle::Sub(sub.clone()));
                shape.push(Shape {
                    depth: 0,
                    kind: KIND_SUB,
                    shortcut: entry.shortcut.to_string(),
                });
                let mut children = Default::default();
                vtable::VRc::borrow(menu_tree).sub_menu(Some(entry), &mut children);
                for (i, c) in children.into_iter().enumerate() {
                    let item = generate_menu_entry(
                        vtable::VRc::borrow(menu_tree),
                        &c,
                        1,
                        &mut entries,
                        &mut handles,
                        &mut shape,
                        &window_id,
                        muda_type,
                    );
                    // On a Mac by position, before anything macOS added to the menu itself
                    // (Edit's Emoji & Symbols), which the emptying above leaves in place.
                    if cfg!(target_os = "macos") {
                        sub.insert(&*item, i).ok();
                    } else {
                        sub.append(&*item).ok();
                    }
                }
            }
        };
        if let Some(tracker) = self.tracker.as_ref() {
            tracker.as_ref().evaluate(fill);
        } else {
            fill();
        }
        self.entries = entries;
        self.handles = handles;
        self.shape = shape;
        true
    }

    pub fn invoke(&self, menubar: &vtable::VRc<MenuVTable>, entry_id: usize) {
        // Bubble: on a Mac the menu bar can still show what the app has since changed (see
        // `put_change_off`), so find the item that was chosen in the menu as it is now. If it
        // is gone, turned off or has another title by now, or if two items with its title fit
        // and rows have moved, the click does nothing.
        if cfg!(target_os = "macos") && self.tracker.is_some() {
            let mut flat = Vec::new();
            collect_entries(vtable::VRc::borrow(menubar), &mut flat);
            let shown = rows(self.entries.iter().zip(self.shape.iter().map(|s| s.depth)));
            let now = rows(flat.iter().map(|(e, d)| (e, *d)));
            if let Some(i) = crate::menu_plan::find_again(&shown, entry_id, &now) {
                vtable::VRc::borrow(menubar).activate(&flat[i].0);
            }
            return;
        }
        let Some(entry) = &self.entries.get(entry_id) else { return };
        vtable::VRc::borrow(menubar).activate(entry);
    }

    #[cfg(target_os = "windows")]
    pub fn set_menubar_theme(
        &self,
        winit_window: &Window,
        theme: i_slint_core::items::ColorScheme,
    ) {
        let theme = match theme {
            i_slint_core::items::ColorScheme::Dark => muda::MenuTheme::Dark,
            i_slint_core::items::ColorScheme::Light => muda::MenuTheme::Light,
            i_slint_core::items::ColorScheme::Unknown | _ => muda::MenuTheme::Auto,
        };
        // Bubble: the app's own choice of theme, if it made one.
        let theme = app_menu_bar_theme().unwrap_or(theme);
        if let RawWindowHandle::Win32(handle) = winit_window.window_handle().unwrap().as_raw()
            && let Some(menu) = self.menu.as_ref()
        {
            unsafe { menu.set_theme_for_hwnd(handle.hwnd.get(), theme).unwrap() };
        }
    }

    #[cfg(target_os = "macos")]
    pub fn setup_default_menu_bar() -> Result<Self, i_slint_core::api::PlatformError> {
        let menu_bar = muda::Menu::new();
        create_default_app_menu(&menu_bar)?;
        menu_bar.init_for_nsapp();
        Ok(Self { entries: Vec::new(), menu: Some(menu_bar), tracker: None, shape: Vec::new(), handles: Vec::new(), hwnd: 0, settle: Default::default(), look_again: Default::default(), window_adapter_weak: Weak::new() })
    }

    /// Bubble: the Mac's menu bar is taken down if it is this one. macOS keeps the bar itself
    /// alive but not what its items point to, which goes with this: a click or a shortcut
    /// would then use freed memory. Another window's bar is left alone. An empty one takes its
    /// place: with none, a window without menus would put up a default one meanwhile
    /// (`activation_changed`), and again each time it is activated.
    #[cfg(target_os = "macos")]
    pub fn take_down(&self) {
        let Some(mtm) = objc2::MainThreadMarker::new() else { return };
        let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
        let shown = app.mainMenu();
        if let (Some(menu), Some(shown)) = (self.menu.as_ref(), shown)
            && core::ptr::eq(menu.ns_menu(), objc2::rc::Retained::as_ptr(&shown).cast())
        {
            app.setMainMenu(Some(&objc2_app_kit::NSMenu::new(mtm)));
        }
    }

    #[cfg(target_os = "macos")]
    pub fn window_activation_changed(&self, is_active: bool) {
        if is_active && let Some(menu) = self.menu.as_ref() {
            menu.init_for_nsapp();
        }
    }
}

/// Bubble: the Mac's menu bar kept up to date as for a window, without one: for Bubble's
/// test of it (`app/menu_bar_tests.rs`). The app asks for each update itself.
#[cfg(all(target_os = "macos", feature = "menu-bar-alone"))]
pub struct MenuBarAlone {
    adapter: MudaAdapter,
    menubar: vtable::VRc<MenuVTable>,
}

#[cfg(all(target_os = "macos", feature = "menu-bar-alone"))]
impl MenuBarAlone {
    /// The process gets a menu bar with these menus. On the main thread.
    pub fn new(menubar: vtable::VRc<MenuVTable>) -> Self {
        let tracker = Some(Box::pin(PropertyTracker::new_with_dirty_handler(MudaPropertyTracker {
            window_adapter_weak: Weak::new(),
        })));
        let mut adapter = MudaAdapter {
            entries: Default::default(),
            tracker,
            menu: None,
            shape: Vec::new(),
            handles: Vec::new(),
            hwnd: 0,
            settle: Default::default(),
            look_again: Default::default(),
            window_adapter_weak: Weak::new(),
        };
        adapter.rebuild_menu(None, Some(&menubar), MudaType::Menubar);
        Self { adapter, menubar }
    }

    /// As when an entry of the app's menus has changed.
    pub fn update(&mut self) {
        self.adapter.rebuild_menu(None, Some(&self.menubar), MudaType::Menubar);
    }

    /// As when the window is let go of, to be made again.
    pub fn take_down(&self) {
        self.adapter.take_down();
    }

    /// What it was made from, for the next one.
    pub fn let_go(self) -> vtable::VRc<MenuVTable> {
        self.menubar
    }

    /// A click on the item the bar shows with this title.
    pub fn click(&self, title: &str) {
        let shown = self.adapter.entries.iter().position(|e| e.title == title);
        self.adapter.invoke(&self.menubar, shown.expect("no such item in the bar"));
    }
}

fn key_string_to_key(string: &str) -> muda::accelerator::Key {
    use muda::accelerator::Key;
    macro_rules! key_string_to_code_impl {
        ($($char:literal # $_name:ident # $($_shifted:ident)? $(=> $($muda:ident)? # $($_qt:ident)|* # $($_winit:ident $(($_pos:ident))?)|* # $($_xkb:ident)|*)?;)*) => {
            match string.chars().next() {
                $($($(Some($char) => Key::$muda,)?)?)*
                _ => Key::Character(string.to_owned()),
            }
        };
    }
    i_slint_common::for_each_keys!(key_string_to_code_impl)
}

fn keys_to_accelerator(
    keys: &i_slint_core::input::Keys,
) -> Option<muda::accelerator::KeyAccelerator> {
    use muda::accelerator::*;

    if *keys == i_slint_core::input::Keys::default() {
        return None;
    }

    let shortcut = i_slint_core::input::KeysInner::from_pub(keys);

    let mut modifiers = Modifiers::empty();
    if shortcut.modifiers.control {
        if i_slint_core::is_apple_platform() {
            modifiers |= Modifiers::SUPER;
        } else {
            modifiers |= Modifiers::CONTROL;
        }
    }
    if shortcut.modifiers.alt {
        modifiers |= Modifiers::ALT;
    }
    if shortcut.modifiers.shift {
        modifiers |= Modifiers::SHIFT;
    }
    if shortcut.modifiers.meta {
        if i_slint_core::is_apple_platform() {
            modifiers |= Modifiers::CONTROL;
        } else {
            modifiers |= Modifiers::SUPER;
        }
    }
    let key = key_string_to_key(&shortcut.key);

    Some(KeyAccelerator::new(Some(modifiers), key))
}

fn install_event_handler_if_necessary(proxy: EventLoopProxy<SlintEvent>) {
    // `MenuEvent::set_event_handler()` in `muda` seems to use `OnceCell`, which is an
    // can only be set a single time.  Therefore, we need to take care to only call this
    // a single time
    //
    // Arguably, `set_event_handler()` is unsafe
    if !MUDA_SET_EVENT_HANDLER_INSTALLED.load(Ordering::Relaxed) {
        muda::MenuEvent::set_event_handler(Some(move |e| {
            let _ = proxy.send_event(SlintEvent(CustomEvent::Muda(e)));
        }));

        MUDA_SET_EVENT_HANDLER_INSTALLED.store(true, Ordering::Relaxed);
    }
}

#[cfg(target_os = "macos")]
fn create_default_app_menu(menu_bar: &muda::Menu) -> Result<(), i_slint_core::api::PlatformError> {
    // Bubble: the app's own name from the start (it was "App"). Giving the menu another
    // title once it is in the bar loses the mark macOS draws its name bold by.
    let name = std::env::current_exe()
        .ok()
        .and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "App".into());
    let app_menu = muda::Submenu::new(&name, true);
    menu_bar
        .append(&app_menu)
        .and_then(|_| {
            app_menu.append_items(&[
                &muda::PredefinedMenuItem::about(None, None),
                &muda::PredefinedMenuItem::separator(),
                &muda::PredefinedMenuItem::services(None),
                &muda::PredefinedMenuItem::separator(),
                &muda::PredefinedMenuItem::hide(None),
                &muda::PredefinedMenuItem::hide_others(None),
                &muda::PredefinedMenuItem::show_all(None),
                &muda::PredefinedMenuItem::separator(),
                &muda::PredefinedMenuItem::quit(None),
            ])
        })
        .map_err(|menu_bar_err| {
            i_slint_core::api::PlatformError::Other(menu_bar_err.to_string())
        })?;
    Ok(())
}

/// Bubble: a changed frame (a menu bar attached) recalculated and repainted, as a
/// resize would.
#[allow(unused_variables, dead_code)]
fn win32_refresh_frame(hwnd: isize) {
    #[cfg(target_os = "windows")]
    if hwnd != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Gdi::{RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow};
        use windows::Win32::UI::WindowsAndMessaging::{
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        };
        let hwnd = HWND(hwnd as *mut std::os::raw::c_void);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            let _ = RedrawWindow(Some(hwnd), None, None, RDW_FRAME | RDW_INVALIDATE | RDW_UPDATENOW);
        }
    }
}

/// Bubble: the menu bar theme the app chose (`crate::set_menu_bar_theme`), if any.
#[cfg(target_os = "windows")]
fn app_menu_bar_theme() -> Option<muda::MenuTheme> {
    match crate::MENU_BAR_THEME.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(muda::MenuTheme::Light),
        2 => Some(muda::MenuTheme::Dark),
        _ => None,
    }
}

/// Bubble: the menu bar repainted.
#[allow(unused_variables)]
fn win32_draw_menu_bar(hwnd: isize) {
    #[cfg(target_os = "windows")]
    if hwnd != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::DrawMenuBar;
        unsafe {
            let _ = DrawMenuBar(HWND(hwnd as *mut std::os::raw::c_void));
        }
    }
}

/// On Windows, we need to disable window redraw while rebuilding the menu, otherwise
/// we might see flickering
#[allow(unused_variables)]
fn win32_set_window_redraw(winit_window: &Window, redraw: bool) {
    #[cfg(target_os = "windows")]
    if let RawWindowHandle::Win32(handle) = winit_window.window_handle().unwrap().as_raw() {
        use std::os::raw::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Foundation::WPARAM;
        use windows::Win32::UI::WindowsAndMessaging::DrawMenuBar;
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
        use windows::Win32::UI::WindowsAndMessaging::WM_SETREDRAW;

        let hwnd = HWND(handle.hwnd.get() as *mut c_void);

        unsafe {
            SendMessageW(hwnd, WM_SETREDRAW, Some(WPARAM(redraw as usize)), None);
        }

        if redraw {
            unsafe {
                let _ = DrawMenuBar(hwnd);
            }
        }
    }
}
