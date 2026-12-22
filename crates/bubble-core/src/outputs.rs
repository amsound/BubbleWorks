//! Which device channels Bubble plays on (Audio ▸ Outputs, or Settings ▸ Audio).
//!
//! Each device's channels are a pool. Stereo pairs, single mono channels and 5.1
//! blocks take channels from it. Outputs are lettered by their place in the list
//! (A, B, …); carts name the letter, and each machine says what the letter is.

use std::collections::HashMap;

use crate::app::Core;
use crate::prefs::OutputPref;

/// Channels taken on `device` by `list` (index = channel).
pub fn used(list: &[OutputPref], device: &str, channels: u16) -> Vec<bool> {
    let mut u = vec![false; channels as usize];
    for o in list.iter().filter(|o| o.device == device) {
        for c in o.first_channel..o.first_channel + o.channels {
            if let Some(x) = u.get_mut(c as usize) {
                *x = true;
            }
        }
    }
    u
}

/// First channel of `len` consecutive free channels.
pub fn free_run(used: &[bool], len: usize) -> Option<u16> {
    (0..used.len().saturating_sub(len - 1))
        .find(|&s| used[s..s + len].iter().all(|u| !u))
        .map(|s| s as u16)
}

/// Device order (system default first), then channel.
pub fn sort_outputs(list: &mut [OutputPref], devices: &[String]) {
    let pos = |d: &str| devices.iter().position(|x| x == d).unwrap_or(usize::MAX);
    list.sort_by_key(|o| (pos(&o.device), o.first_channel, o.channels));
}

/// The channel choices for output `index` of `list` on a device with `channels`
/// channels: (first channel, width), stereo pairs first, then mono, then 5.1, each
/// with whether it is free (not taken by another output).
pub fn channel_choices(
    list: &[OutputPref],
    index: usize,
    device: &str,
    channels: u16,
) -> Vec<(u16, u16, bool)> {
    let others: Vec<OutputPref> = list
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != index)
        .map(|(_, o)| o.clone())
        .collect();
    let taken = used(&others, device, channels);
    let free = |first: u16, width: u16| (first..first + width).all(|c| !taken[c as usize]);
    let mut out = Vec::new();
    for p in 0..channels / 2 {
        out.push((p * 2, 2, free(p * 2, 2)));
    }
    for c in 0..channels {
        out.push((c, 1, free(c, 1)));
    }
    if channels >= 6 {
        for s in 0..=channels - 6 {
            if s % 2 == 0 {
                out.push((s, 6, free(s, 6)));
            }
        }
    }
    out
}

/// "Ch 1+2", as [`OutputPref::channel_text`] says it.
pub fn channel_text(first: u16, width: u16) -> String {
    OutputPref {
        device: String::new(),
        first_channel: first,
        channels: width,
        alias: String::new(),
    }
    .channel_text()
}

/// A new output: the first free stereo pair (or mono channel) on the first device
/// that has one, the system default first. `devices` are (name, channels), "" being
/// the system default.
pub fn next_free(list: &[OutputPref], devices: &[(String, u16)]) -> Option<OutputPref> {
    for (d, n) in devices {
        let taken = used(list, d, *n);
        for width in [2usize, 1] {
            if let Some(first) = free_run(&taken, width) {
                return Some(OutputPref {
                    device: d.clone(),
                    first_channel: first,
                    channels: width as u16,
                    alias: String::new(),
                });
            }
        }
    }
    None
}

/// Old letter → new letter for every output whose letter changes. `origins` gives,
/// for each new output in order, the place it had among the `old_len` old outputs
/// (None: added). An output keeps its carts whatever its device or channels become;
/// carts on a removed output stay on its letter, not set up (owner, 2026-12-19: no
/// delete moves a tile).
pub fn letter_changes(old_len: usize, origins: &[Option<usize>]) -> HashMap<String, String> {
    (0..old_len)
        .filter_map(|i| {
            let from = bubble_project::output_letter(i);
            let to = bubble_project::output_letter(origins.iter().position(|o| *o == Some(i))?);
            (from != to).then(|| (from.to_string(), to.to_string()))
        })
        .collect()
}

/// What Apply in Settings ▸ Audio does to carts playing now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyEffect {
    /// The sample rate or buffer changed: every device reopens, everything stops.
    StopsAll,
    /// Carts playing on these outputs (0 = A, letters as they are now) stop.
    Stops(Vec<usize>),
    /// Nothing that plays now changes.
    StopsNothing,
}

impl Core {
    /// What applying `list` (`origins` as for [`Core::set_outputs`]) with this rate and
    /// buffer would do to carts playing now. An output whose device or channels change,
    /// or that is removed, stops what plays on it: from then on its carts play as now
    /// set up. So does an output on a device that has to reopen (it needs more
    /// channels, or nothing uses it any more), and a missing output playing on the
    /// stand-in when another output now takes the stand-in's channels.
    pub fn apply_effect(
        &self,
        list: &[OutputPref],
        origins: &[Option<usize>],
        rate: u32,
        buffer: Option<u32>,
    ) -> ApplyEffect {
        if rate != self.prefs.rate() || buffer != self.prefs.buffer_frames {
            return ApplyEffect::StopsAll;
        }
        // As audio plays them: an output on the test device is where Output A is.
        let list = &crate::prefs::playing_outputs(list)[..];
        let place = |o: &OutputPref| (o.device.clone(), o.first_channel, o.channels);
        let need = |name: &str| {
            list.iter()
                .filter(|o| o.device == name)
                .map(|o| o.first_channel + o.channels)
                .max()
        };
        let closing: Vec<&str> = self
            .audio_keys
            .iter()
            .zip(&self.audio)
            .filter(|(k, a)| match need(k) {
                Some(n) => n > a.wanted_channels,
                None => !k.is_empty(),
            })
            .map(|(k, _)| k.as_str())
            .collect();
        let stand_in_taken = self.stand_in_taken(list, &[]);
        let stops: Vec<usize> = self
            .prefs
            .playing_outputs()
            .iter()
            .enumerate()
            .filter(|(i, o)| {
                let now = origins
                    .iter()
                    .position(|g| *g == Some(*i))
                    .and_then(|j| list.get(j));
                now.is_none_or(|n| place(n) != place(o))
                    || closing.contains(&o.device.as_str())
                    || (stand_in_taken && self.watch.rerouted.contains(i))
            })
            .map(|(i, _)| i)
            .collect();
        if stops.is_empty() {
            ApplyEffect::StopsNothing
        } else {
            ApplyEffect::Stops(stops)
        }
    }

    /// Makes `list` this machine's outputs and restarts audio. `origins` says where
    /// each output of `list` was in the outputs in use (None: added). Letters are
    /// places in the list. Settings never moves an output to another place (a deleted
    /// one leaves its letter not set up, D-82), so carts keep their letters; an output
    /// that did move would take its carts with it (one undo step). Changing an
    /// output's device or channels keeps its letter and its carts.
    ///
    /// Only devices whose outputs changed are reopened: carts playing on the others
    /// carry on. `restart_all` (the sample rate or buffer changed) reopens every one.
    pub fn set_outputs(
        &mut self,
        list: Vec<OutputPref>,
        origins: &[Option<usize>],
        custom_order: bool,
        restart_all: bool,
    ) {
        debug_assert_eq!(list.len(), origins.len());
        // Whatever plays on a changed output stops now (before the letters move), so
        // nothing keeps playing as it was set up before.
        if let ApplyEffect::Stops(outs) = self.apply_effect(
            &list,
            origins,
            self.prefs.rate(),
            self.prefs.buffer_frames,
        ) {
            let n = self.lock().kill_outputs(&outs);
            if n > 0 {
                crate::log::info(&format!(
                    "outputs changed: stopped {n} cart(s) on {}",
                    crate::app::audio_out::outputs_text(&outs)
                ));
            }
        }
        let map = letter_changes(self.prefs.effective_outputs().len(), origins);
        if !map.is_empty() {
            let n = self.lock().remap_outputs(&map);
            crate::log::info(&format!("outputs changed: {map:?}; {n} cart(s) updated"));
        }
        // Places kept at the end hold no letters after them: not saved.
        let mut list = list;
        while list.len() > 1 && list.last().is_some_and(|o| o.is_not_set_up()) {
            list.pop();
        }
        self.prefs.outputs = list;
        self.prefs.outputs_custom_order = custom_order;
        self.save_prefs();
        if restart_all {
            self.open_audio();
        } else {
            self.log_test_device();
            self.rebuild_audio(&[], true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(device: &str, first: u16, ch: u16) -> OutputPref {
        OutputPref {
            device: device.into(),
            first_channel: first,
            channels: ch,
            alias: String::new(),
        }
    }

    #[test]
    fn choices_mark_what_other_outputs_take() {
        let list = vec![out("D", 0, 2), out("D", 2, 2)];
        let c = channel_choices(&list, 1, "D", 6);
        // Stereo 1–2 is the other output's; 3–4 is this one's own, so free.
        assert_eq!(&c[..3], &[(0, 2, false), (2, 2, true), (4, 2, true)]);
        assert!(c.contains(&(0, 1, false)) && c.contains(&(2, 1, true)));
        assert_eq!(c.iter().filter(|x| x.1 == 6).count(), 1);
    }

    #[test]
    fn a_new_output_takes_the_next_free_pair() {
        let list = vec![out("", 0, 2)];
        let devs = vec![(String::new(), 2), ("D".to_string(), 4)];
        assert_eq!(next_free(&list, &devs), Some(out("D", 0, 2)));
        let full = vec![out("", 0, 2), out("D", 0, 2), out("D", 2, 1)];
        assert_eq!(next_free(&full, &devs), Some(out("D", 3, 1)));
    }

    #[test]
    fn the_test_device_is_one_pool_of_its_own() {
        // B-085: outputs on the test device take its 16 channels between them, and
        // nothing from a real device's.
        let t = OutputPref::TEST_DEVICE;
        let list = vec![out("D", 0, 2), out(t, 0, 2), out(t, 2, 2)];
        let c = channel_choices(&list, 2, t, OutputPref::TEST_DEVICE_CHANNELS);
        assert_eq!(&c[..3], &[(0, 2, false), (2, 2, true), (4, 2, true)]);
        assert_eq!(c.iter().filter(|x| x.1 == 2).count(), 8);
        assert!(channel_choices(&list, 0, "D", 4)[..2] == [(0, 2, true), (2, 2, true)]);
        // A new output takes a real device first, the test device only when none has
        // room.
        let devs = vec![("D".to_string(), 2), (t.to_string(), 16)];
        assert_eq!(next_free(&list[..1], &devs[..1]), None);
        assert_eq!(next_free(&list, &devs), Some(out(t, 4, 2)));
    }

    #[test]
    fn carts_follow_outputs_and_removed_ones_stay() {
        // Was A, B, C; now C, A (B removed): B's carts stay on B, not set up.
        let m = letter_changes(3, &[Some(2), Some(0)]);
        assert_eq!(m["A"], "B");
        assert_eq!(m["C"], "A");
        assert!(!m.contains_key("B"));
        // The last of three removed: nothing moves.
        assert!(letter_changes(3, &[Some(0), Some(1)]).is_empty());
    }

    #[test]
    fn changing_a_device_or_channels_keeps_the_letter() {
        // B and C moved to other devices or channels in place: no letter changes, so
        // no cart moves (they used to go to Output A).
        assert!(letter_changes(4, &[Some(0), Some(1), Some(2), Some(3)]).is_empty());
        // B removed and a new output added at the end: C → B, D → C; B's stay.
        let m = letter_changes(4, &[Some(0), Some(2), Some(3), None]);
        assert_eq!(m.len(), 2);
        assert_eq!((m["C"].as_str(), m["D"].as_str()), ("B", "C"));
    }
}
